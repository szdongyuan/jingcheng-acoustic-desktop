//! Session-owned offline workers. Only the configuration store is opened here.

use std::{
    collections::BTreeSet,
    fmt::Write as _,
    fs, io,
    panic::{catch_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use serde_json::{json, Value};

use crate::{
    ai_dataset_eval::{
        self as core, AnalysisWindow, ChannelMapping, DatasetScan, EvalError, EvalRecipe,
        ExportMode, ExportOptions, ExportReport, ExportSample, ExportSelection, Label, Outcome,
        Sample, SampleStatus, SampleStft,
    },
    ai_inference::legacy_decision,
    ai_package_files::ProgramSources,
    ai_runtime::{CommandSpec, ExecutionMode, Supervisor},
    csv_text::quoted_field,
    database, positive_config_id,
};

type RpcError = (&'static str, String);
type RpcResult<T> = Result<T, RpcError>;
type EvalResult<T> = Result<T, EvalError>;
const MAX_PAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_PATH_PREVIEW_BYTES: usize = 96 * 1024;
const WORKER_POLL: Duration = Duration::from_millis(10);

pub(crate) fn authorize(role: Option<&str>) -> RpcResult<()> {
    match role {
        Some("管理员" | "工程师") => Ok(()),
        None => Err(("UNAUTHENTICATED", "请先登录".into())),
        _ => Err(("FORBIDDEN", "仅工程师与管理员可使用测试集评估".into())),
    }
}

fn invalid(message: impl Into<String>) -> RpcError {
    ("INVALID_ARGUMENT", message.into())
}
fn missing() -> RpcError {
    (
        "DATASET_EVAL_NOT_FOUND",
        "当前会话没有该测试集评估任务".into(),
    )
}
fn busy() -> RpcError {
    ("DATASET_EVAL_BUSY", "此类测试集评估任务仍在运行".into())
}
fn worker_error(detail: impl std::fmt::Display) -> RpcError {
    ("DATASET_EVAL_WORKER", detail.to_string())
}
fn into_eval((code, message): RpcError) -> EvalError {
    EvalError {
        code,
        message,
        scan_summary: None,
        scan_warnings: Vec::new(),
    }
}

fn nonempty(value: &Value, max: usize) -> Option<&str> {
    value
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= max && !s.contains('\0'))
}

fn id(value: &Value) -> RpcResult<&str> {
    nonempty(value, 128).ok_or_else(|| invalid("测试集评估任务编号无效"))
}

fn path(value: &Value) -> RpcResult<PathBuf> {
    nonempty(value, 131_072)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| invalid("请选择有效的绝对路径"))
}

fn index(value: &Value) -> RpcResult<usize> {
    value
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| invalid("索引无效"))
}

fn flag(params: &Value, key: &str, default: bool) -> RpcResult<bool> {
    params.get(key).map_or(Ok(default), |v| {
        v.as_bool()
            .ok_or_else(|| invalid(format!("{key} 必须是布尔值")))
    })
}

fn probability(value: &Value) -> Option<f64> {
    value.as_f64().filter(|v| (0.0..=1.0).contains(v))
}

fn threshold(value: &Value) -> RpcResult<f64> {
    probability(value).ok_or_else(|| invalid("阈值必须在 0 到 1 之间"))
}

fn new_id() -> RpcResult<String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(worker_error)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn freeze(db_path: &Path, config_id: i64, toolchain_id: &str) -> RpcResult<EvalRecipe> {
    let mut db =
        database::open_configuration(db_path, true).map_err(|error| ("DATABASE_ERROR", error))?;
    let tx = db
        .transaction()
        .map_err(|e| ("DATABASE_ERROR", e.to_string()))?;
    core::read_eval_config_and_toolchain(&tx, config_id, toolchain_id)
        .map_err(|error| (error.code, error.message))
}

fn page(params: &Value, total: usize, mut row: impl FnMut(usize) -> Value) -> RpcResult<Value> {
    let offset = params.get("offset").map(index).transpose()?.unwrap_or(0);
    let limit = params.get("limit").map(index).transpose()?.unwrap_or(100);
    if limit == 0 {
        return Err(invalid("分页条数必须大于零"));
    }
    // Reserve space for the envelope, integers, and commas; budget the actual
    // JSON bytes (including escaping and UTF-8), not a count of Rust characters.
    let mut remaining = MAX_PAGE_BYTES - 256;
    let mut items = Vec::new();
    for i in offset..total.min(offset.saturating_add(limit.min(1000))) {
        let item = row(i);
        let bytes = serde_json::to_vec(&item).map_err(worker_error)?.len() + 1;
        if bytes > remaining {
            if items.is_empty() {
                return Err(worker_error("单条测试集评估记录超出分页限额"));
            }
            break;
        }
        remaining -= bytes;
        items.push(item);
    }
    let next_offset = offset + items.len();
    Ok(
        json!({"total":total,"offset":offset,"next_offset":next_offset,"has_more":next_offset < total,"items":items}),
    )
}

fn sample_row(sample: &Sample, mapping: &ChannelMapping) -> Value {
    let mut bytes = 0;
    let paths: Vec<_> = sample
        .files
        .iter()
        .map(|path| path.to_string_lossy())
        .take_while(|path| {
            bytes += serde_json::to_vec(path)
                .expect("path preview serializes as text")
                .len()
                + 1;
            bytes <= MAX_PATH_PREVIEW_BYTES
        })
        .collect();
    // Both numeric channel arrays are bounded by the 20,000-file scan cap
    // (or the WAV column cap); their fixed-width fields jointly fit in 4 MiB.
    json!({"sample_id":sample.sample_id,"name":sample.name,"true_label":sample.true_label,
        "morphology":sample.morphology,"source_files":paths,"source_file_count":sample.files.len(),
        "source_files_truncated":paths.len() < sample.files.len(), "channels":sample.channels,
        "sample_rate_hz":sample.sample_rate_hz,"audio_frames":sample.audio_frames,
        "unready_reason":sample.unready_reason,"channel_mapping":mapping})
}

fn diagnostic_row(path: &Path, message: &str) -> Value {
    json!({"path":path.to_string_lossy(), "message":message.chars().take(8192).collect::<String>()})
}

// A publication and an epoch change serialize on the same short-lived lock.
// No worker holds this lock while performing a filesystem or AI operation.
struct Control {
    epoch: u64,
    session_epoch: Arc<Mutex<u64>>,
    stop: Arc<AtomicBool>,
}

impl Control {
    fn cancelled(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn check_cancelled(&self) -> EvalResult<()> {
        if self.cancelled() {
            return Err(into_eval(("CANCELLED", "测试集评估已取消".into())));
        }
        Ok(())
    }

    fn publish(&self, update: impl FnOnce()) {
        let epoch = self.session_epoch.lock().unwrap();
        if *epoch == self.epoch {
            update();
        }
    }
}

struct Worker {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

struct Task<T> {
    id: String,
    result: Arc<Mutex<Option<Arc<EvalResult<T>>>>>,
}

impl<T> Task<T> {
    fn result(&self) -> Option<Arc<EvalResult<T>>> {
        self.result.lock().unwrap().clone()
    }
}

struct Scan {
    task: Task<Scanned>,
    dataset_dir: PathBuf,
    recipe: EvalRecipe,
    first_channel_only: bool,
    exclude_notlabel: bool,
}

struct Scanned {
    dataset: DatasetScan,
    mappings: Vec<ChannelMapping>,
}

#[derive(Clone)]
struct ResultRow {
    status: SampleStatus,
    score: Option<f64>,
    raw_passed: Option<bool>,
    window: Option<Arc<AnalysisWindow>>,
    duration_ms: Option<u64>,
    message: Option<Arc<str>>,
}

impl Default for ResultRow {
    fn default() -> Self {
        Self {
            status: SampleStatus::Pending,
            score: None,
            raw_passed: None,
            window: None,
            duration_ms: None,
            message: None,
        }
    }
}

#[derive(PartialEq)]
enum Phase {
    Running,
    Cancelling,
    Completed,
    Cancelled,
    Failed,
}

impl Phase {
    fn active(&self) -> bool {
        matches!(self, Self::Running | Self::Cancelling)
    }
    fn name(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Cancelling => "cancelling",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }
}

struct JobState {
    phase: Phase,
    rows: Vec<ResultRow>,
    succeeded: usize,
    failed: usize,
    attempted: usize,
    remaining: usize,
    current: Option<usize>,
    started: Instant,
    elapsed: Option<Duration>,
    default_threshold: Option<f64>,
    fatal_error: Option<EvalError>,
}

struct Job {
    id: String,
    scan: Arc<Scan>,
    scanned: Arc<EvalResult<Scanned>>,
    stop: Arc<AtomicBool>,
    state: Mutex<JobState>,
}

impl Job {
    fn scanned(&self) -> &Scanned {
        self.scanned
            .as_ref()
            .as_ref()
            .expect("job was admitted on a ready scan")
    }

    fn sample(&self, params: &Value) -> RpcResult<(usize, &Sample, usize)> {
        let sample_id = index(&params["sample_id"])?;
        let channel_index = index(&params["channel_index"])?;
        let sample = sample_id
            .checked_sub(1)
            .and_then(|i| self.scanned().dataset.samples.get(i))
            .filter(|sample| channel_index < sample.channels.len())
            .ok_or_else(|| invalid("样本或通道不属于该评估任务"))?;
        Ok((sample_id, sample, channel_index))
    }

    fn status(&self) -> Value {
        let state = self.state.lock().unwrap();
        let elapsed = ms(state.elapsed.unwrap_or_else(|| state.started.elapsed()));
        let eta_ms = (state.phase == Phase::Running && state.attempted > 0)
            .then(|| elapsed.saturating_mul(state.remaining as u64) / state.attempted as u64);
        json!({"job_id":self.id,"scan_id":self.scan.task.id,"phase":state.phase.name(),
            "total_samples":state.rows.len(),"completed_samples":state.succeeded + state.failed,
            "succeeded_samples":state.succeeded,"failed_samples":state.failed,
            "pending_samples":state.rows.len() - state.succeeded - state.failed,
            "current_sample_name":state.current.map(|i| &self.scanned().dataset.samples[i].name),
            "elapsed_ms":elapsed,"eta_ms":eta_ms,"fatal_error":state.fatal_error,
            "default_threshold":state.default_threshold.or_else(|| (!state.phase.active()).then_some(0.5))})
    }
}

fn ms(duration: Duration) -> u64 {
    duration.as_millis().min(u128::from(u64::MAX)) as u64
}

pub(crate) struct DatasetPlayback {
    pub job_id: String,
    pub sample_id: usize,
    pub channel_index: usize,
    pub path: PathBuf,
    pub wav_channel: u16,
}

struct Stft {
    task: Task<SampleStft>,
    job_id: String,
    sample_id: usize,
    channel_index: usize,
}

#[derive(Default)]
pub(crate) struct AiDatasetEvalManager {
    session_epoch: Arc<Mutex<u64>>,
    workers: Vec<Worker>,
    scan: Option<Arc<Scan>>,
    job: Option<Arc<Job>>,
    stft: Option<Stft>,
    export: Option<(Task<ExportReport>, PathBuf)>,
    csv: Option<(Task<()>, PathBuf)>,
}

impl AiDatasetEvalManager {
    fn spawn(
        &mut self,
        stop: Arc<AtomicBool>,
        run: impl FnOnce(Control) + Send + 'static,
    ) -> RpcResult<()> {
        let control = Control {
            epoch: *self.session_epoch.lock().unwrap(),
            session_epoch: Arc::clone(&self.session_epoch),
            stop: Arc::clone(&stop),
        };
        let thread = thread::Builder::new()
            .name("ai-dataset-eval".into())
            .spawn(move || run(control))
            .map_err(worker_error)?;
        self.workers.push(Worker { stop, thread });
        Ok(())
    }

    fn task<T: Send + Sync + 'static>(
        &mut self,
        run: impl FnOnce(&Control) -> EvalResult<T> + Send + 'static,
    ) -> RpcResult<Task<T>> {
        let task = Task {
            id: new_id()?,
            result: Arc::default(),
        };
        let result = Arc::clone(&task.result);
        self.spawn(Arc::default(), move |control| {
            let outcome = catch_unwind(AssertUnwindSafe(|| run(&control)))
                .unwrap_or_else(|_| Err(into_eval(worker_error("测试集评估任务异常退出"))));
            control.publish(|| *result.lock().unwrap() = Some(Arc::new(outcome)));
        })?;
        Ok(task)
    }

    fn reap(&mut self) {
        let mut i = 0;
        while i < self.workers.len() {
            if self.workers[i].thread.is_finished() {
                let _ = self.workers.swap_remove(i).thread.join();
            } else {
                i += 1;
            }
        }
    }

    // A timed-out handoff leaves every join handle and cancellation token
    // owned by the manager, so later RPCs/EOF can confirm teardown.
    pub(crate) fn try_shutdown(&mut self, timeout: Duration) -> bool {
        self.cancel_workers();
        let began = Instant::now();
        loop {
            self.reap();
            if self.workers.is_empty() {
                return true;
            }
            let remaining = timeout.saturating_sub(began.elapsed());
            if remaining.is_zero() {
                return false;
            }
            thread::sleep(remaining.min(WORKER_POLL));
        }
    }

    fn cancel_workers(&self) {
        if let Some(job) = &self.job {
            let mut state = job.state.lock().unwrap();
            if state.phase == Phase::Running {
                state.phase = Phase::Cancelling;
                job.stop.store(true, Ordering::Release);
            }
        }
        for worker in &self.workers {
            worker.stop.store(true, Ordering::Release);
        }
    }

    pub(crate) fn revoke_session(&mut self) {
        *self.session_epoch.lock().unwrap() += 1;
        self.cancel_workers();
        self.scan = None;
        self.job = None;
        self.stft = None;
        self.export = None;
        self.csv = None;
    }

    pub(crate) fn shutdown(&mut self) {
        self.revoke_session();
        for worker in self.workers.drain(..) {
            let _ = worker.thread.join();
        }
    }

    fn scan_by_id(&self, scan_id: &Value) -> RpcResult<Arc<Scan>> {
        let scan_id = id(scan_id)?;
        self.scan
            .iter()
            .chain(self.job.iter().map(|job| &job.scan))
            .find(|scan| scan.task.id == scan_id)
            .cloned()
            .ok_or_else(missing)
    }

    fn job_by_id(&self, job_id: &Value) -> RpcResult<Arc<Job>> {
        let job_id = id(job_id)?;
        self.job
            .as_ref()
            .filter(|job| job.id == job_id)
            .cloned()
            .ok_or_else(missing)
    }

    pub(crate) fn playback(&self, params: &Value) -> RpcResult<DatasetPlayback> {
        let job = self.job_by_id(&params["job_id"])?;
        let (sample_id, sample, channel_index) = job.sample(params)?;
        let channel = &sample.channels[channel_index];
        Ok(DatasetPlayback {
            job_id: job.id.clone(),
            sample_id,
            channel_index,
            path: sample.files[channel.file_index].clone(),
            wav_channel: channel.wav_channel_index as u16,
        })
    }

    pub(crate) fn call(
        &mut self,
        method: &str,
        params: &Value,
        db_path: &Path,
        session: u64,
        capture_busy: bool,
    ) -> RpcResult<Value> {
        self.reap();
        match method {
            "ai.dataset_eval_picker_scope" => Ok(json!({"session":session.to_string()})),
            "ai.dataset_eval_scan" => self.scan(params, db_path),
            "ai.dataset_eval_scan_status" => self.scan_status(params),
            "ai.dataset_eval_scan_rows" => self.scan_rows(params),
            "ai.dataset_eval_start" => self.start(params, db_path, capture_busy),
            "ai.dataset_eval_status" => match params.get("job_id").filter(|value| !value.is_null())
            {
                Some(id) => Ok(self.job_by_id(id)?.status()),
                None => Ok(self
                    .job
                    .as_ref()
                    .map_or_else(|| json!({"job_id":null,"phase":"idle"}), |job| job.status())),
            },
            "ai.dataset_eval_results" => self.results(params),
            "ai.dataset_eval_cancel" => {
                let job = self.job_by_id(&params["job_id"])?;
                let mut state = job.state.lock().unwrap();
                if state.phase == Phase::Running {
                    state.phase = Phase::Cancelling;
                    job.stop.store(true, Ordering::Release);
                }
                Ok(json!({"job_id":job.id,"phase":state.phase.name()}))
            }
            "ai.dataset_eval_stft_start" => self.stft_start(params),
            "ai.dataset_eval_stft_status" => self.stft_status(params),
            "ai.dataset_eval_export_errors" => self.export_errors(params),
            "ai.dataset_eval_export_status" => self.export_status(params),
            "ai.dataset_eval_export_error_rows" => self.export_error_rows(params),
            "ai.dataset_eval_export_csv_file" => self.csv_start(params, session),
            "ai.dataset_eval_csv_status" => self.csv_status(params),
            _ => Err(("METHOD_NOT_FOUND", "未知的测试集评估操作".into())),
        }
    }

    fn scan(&mut self, params: &Value, db_path: &Path) -> RpcResult<Value> {
        if self
            .scan
            .as_ref()
            .is_some_and(|scan| scan.task.result().is_none())
        {
            return Err(busy());
        }
        let dataset_dir = path(&params["dataset_dir"])?;
        let first_channel_only = flag(params, "first_channel_only", false)?;
        let exclude_notlabel = flag(params, "exclude_notlabel", false)?;
        let config_id = positive_config_id(&params["config_id"])?;
        let toolchain_id = params["toolchain_id"]
            .as_str()
            .filter(|id| crate::ai_settings::valid_id(id))
            .ok_or_else(|| invalid("AI 工具链编号无效"))?;
        let recipe = freeze(db_path, config_id, toolchain_id)?;
        let config = recipe.config.clone();
        let dir = dataset_dir.clone();
        let task = self.task(move |control| {
            let dataset = core::scan_dataset(&dir, exclude_notlabel, &|| control.cancelled())?;
            let mut mappings = Vec::with_capacity(dataset.samples.len());
            for sample in &dataset.samples {
                control.check_cancelled()?;
                mappings.push(core::resolve_channel_mapping(
                    sample,
                    &config,
                    first_channel_only,
                ));
            }
            Ok(Scanned { dataset, mappings })
        })?;
        let ack = json!({"scan_id":task.id,"phase":"scanning"});
        self.scan = Some(Arc::new(Scan {
            task,
            dataset_dir,
            recipe,
            first_channel_only,
            exclude_notlabel,
        }));
        Ok(ack)
    }

    fn scan_status(&self, params: &Value) -> RpcResult<Value> {
        let scan = self.scan_by_id(&params["scan_id"])?;
        let tool = &scan.recipe.toolchain;
        let mut config = json!(scan.recipe.config);
        config["config_id"] = json!(scan.recipe.config.config_id.to_string());
        let mut reply = json!({"scan_id":scan.task.id,"phase":"scanning","dataset_dir":scan.dataset_dir,
            "first_channel_only":scan.first_channel_only,"exclude_notlabel":scan.exclude_notlabel,
            "toolchain":{"toolchain_id":tool["toolchain_id"],"execution_mode":tool["execution_mode"],"execution_revision":tool["execution_revision"]},
            "config":config,"summary":null,"warning_count":0,"error":null});
        if let Some(result) = scan.task.result() {
            match result.as_ref() {
                Ok(scan) => {
                    reply["phase"] = json!("ready");
                    reply["summary"] = json!(scan.dataset.summary);
                    reply["warning_count"] = json!(scan.dataset.warnings.len());
                }
                Err(error) => {
                    reply["phase"] = json!("failed");
                    reply["summary"] = json!(error.scan_summary);
                    reply["warning_count"] = json!(error.scan_warnings.len());
                    reply["error"] = json!({"code":error.code,"message":error.message});
                }
            }
        }
        Ok(reply)
    }

    fn scan_rows(&self, params: &Value) -> RpcResult<Value> {
        let scan = self.scan_by_id(&params["scan_id"])?;
        let result = scan.task.result().ok_or_else(busy)?;
        match (params["kind"].as_str(), result.as_ref()) {
            (Some("samples"), Ok(data)) => page(params, data.dataset.samples.len(), |i| {
                sample_row(&data.dataset.samples[i], &data.mappings[i])
            }),
            (Some("samples"), Err(_)) => page(params, 0, |_| unreachable!()),
            (Some("warnings"), result) => {
                let rows = match result {
                    Ok(data) => &data.dataset.warnings,
                    Err(error) => &error.scan_warnings,
                };
                page(params, rows.len(), |i| {
                    diagnostic_row(&rows[i].path, &rows[i].message)
                })
            }
            _ => Err(invalid("扫描分页类型必须是 samples 或 warnings")),
        }
    }

    fn start(&mut self, params: &Value, db_path: &Path, capture_busy: bool) -> RpcResult<Value> {
        if capture_busy {
            return Err(("CAPTURE_BUSY", "当前正在录音或工位已布防".into()));
        }
        if self
            .job
            .as_ref()
            .is_some_and(|job| job.state.lock().unwrap().phase.active())
        {
            return Err(busy());
        }
        let scan = self.scan_by_id(&params["scan_id"])?;
        let scanned = scan.task.result().ok_or_else(busy)?;
        let count = scanned
            .as_ref()
            .as_ref()
            .map_err(|e| (e.code, e.message.clone()))?
            .dataset
            .samples
            .len();
        let toolchain_id = scan.recipe.toolchain["toolchain_id"].as_str().unwrap();
        let fresh = freeze(db_path, scan.recipe.config.config_id, toolchain_id)?;
        if fresh.toolchain != scan.recipe.toolchain {
            return Err(("STALE_AI_TOOLCHAIN", "AI 工具链已变化，请重新扫描".into()));
        }
        if fresh.config_snapshot != scan.recipe.config_snapshot {
            return Err(invalid("检测配置已变化，请重新扫描"));
        }
        let mut initial = JobState {
            phase: Phase::Running,
            rows: vec![ResultRow::default(); count],
            succeeded: 0,
            failed: 0,
            attempted: 0,
            remaining: count,
            current: None,
            started: Instant::now(),
            elapsed: None,
            default_threshold: scan.recipe.default_threshold,
            fatal_error: None,
        };
        let queue = if let Some(prior) = params
            .get("retry_failed_from_job_id")
            .filter(|v| !v.is_null())
        {
            let old = self.job_by_id(prior)?;
            if old.scan.task.id != scan.task.id {
                return Err(invalid("只能重试相同扫描和配置中的失败样本"));
            }
            let old = old.state.lock().unwrap();
            let mut failed = Vec::new();
            for (i, row) in old.rows.iter().enumerate() {
                match row.status {
                    SampleStatus::Ok => {
                        initial.rows[i] = row.clone();
                        initial.succeeded += 1;
                    }
                    SampleStatus::Failed => failed.push(i),
                    SampleStatus::Pending => {}
                }
            }
            if failed.is_empty() {
                return Err(invalid("没有可重试的失败样本"));
            }
            initial.remaining = failed.len();
            initial.default_threshold = old.default_threshold;
            failed
        } else {
            (0..count).collect()
        };
        let job = Arc::new(Job {
            id: new_id()?,
            scan,
            scanned,
            stop: Arc::default(),
            state: Mutex::new(initial),
        });
        let ack = json!({"job_id":job.id,"phase":"running","default_threshold":job.state.lock().unwrap().default_threshold});
        let owner = Arc::clone(&job);
        self.spawn(Arc::clone(&job.stop), move |control| {
            let result = catch_unwind(AssertUnwindSafe(|| run_batch(&owner, queue, &control)))
                .unwrap_or_else(|_| Err(worker_error("测试集推理任务异常退出")));
            control.publish(|| {
                let mut state = owner.state.lock().unwrap();
                state.phase = if control.cancelled() {
                    Phase::Cancelled
                } else if result.is_ok() {
                    Phase::Completed
                } else {
                    Phase::Failed
                };
                state.elapsed = Some(state.started.elapsed());
                state.current = None;
                state.fatal_error = result.err().map(into_eval);
            });
        })?;
        self.job = Some(job);
        Ok(ack)
    }

    fn results(&self, params: &Value) -> RpcResult<Value> {
        let job = self.job_by_id(&params["job_id"])?;
        let data = job.scanned();
        page(params, data.dataset.samples.len(), |i| {
            let row = job.state.lock().unwrap().rows[i].clone();
            let mut item = sample_row(&data.dataset.samples[i], &data.mappings[i]);
            item["status"] = json!(row.status);
            item["score"] = json!(row.score);
            item["raw_passed"] = json!(row.raw_passed);
            item["window"] = json!(row.window.as_deref());
            item["duration_ms"] = json!(row.duration_ms);
            item["message"] = json!(row.message.as_deref());
            item
        })
    }

    fn stft_start(&mut self, params: &Value) -> RpcResult<Value> {
        if self
            .stft
            .as_ref()
            .is_some_and(|stft| stft.task.result().is_none())
        {
            return Err(busy());
        }
        let job = self.job_by_id(&params["job_id"])?;
        let (sample_id, _, channel_index) = job.sample(params)?;
        let job_id = job.id.clone();
        let task = self.task(move |control| {
            core::compute_sample_stft(
                &job.scanned().dataset.samples[sample_id - 1],
                channel_index,
                &|| control.cancelled(),
            )
        })?;
        let ack = json!({"stft_id":task.id,"phase":"running"});
        self.stft = Some(Stft {
            task,
            job_id,
            sample_id,
            channel_index,
        });
        Ok(ack)
    }

    fn stft_status(&self, params: &Value) -> RpcResult<Value> {
        let expected = id(&params["stft_id"])?;
        let stft = self
            .stft
            .as_ref()
            .filter(|stft| stft.task.id == expected)
            .ok_or_else(missing)?;
        let result = stft.task.result();
        let mut reply = task_status("stft_id", &stft.task.id, result.as_deref());
        reply["job_id"] = json!(stft.job_id);
        reply["sample_id"] = json!(stft.sample_id);
        reply["channel_index"] = json!(stft.channel_index);
        if let Some(Ok(data)) = result.as_deref() {
            reply["stft"] = json!(data);
        }
        Ok(reply)
    }

    fn export_errors(&mut self, params: &Value) -> RpcResult<Value> {
        if self
            .export
            .as_ref()
            .is_some_and(|(task, _)| task.result().is_none())
        {
            return Err(busy());
        }
        enum Selection<C, S> {
            Categories(C),
            SampleIds(S),
        }
        let sample_ids = params.get("sample_ids");
        let categories = params.get("categories");
        let scope = match (sample_ids, categories) {
            (Some(_), Some(_)) => return Err(invalid("请不要同时指定导出类别和样本编号")),
            (None, None) => return Err(invalid("请选择导出类别或样本")),
            (Some(value), None) => Selection::SampleIds(value),
            (None, Some(value)) => Selection::Categories(value),
        };
        let job = self.job_by_id(&params["job_id"])?;
        let export_dir = path(&params["export_dir"])?;
        let threshold = threshold(&params["threshold"])?;
        let selection = match scope {
            Selection::SampleIds(value) => {
                let invalid_ids = || invalid("选择的导出样本编号无效");
                let list = value
                    .as_array()
                    .filter(|list| (1..=core::MAX_WAV_FILES).contains(&list.len()))
                    .ok_or_else(invalid_ids)?;
                let total_samples = job.scanned().dataset.samples.len();
                let ids = list
                    .iter()
                    .map(|item| {
                        item.as_u64()
                            .and_then(|n| usize::try_from(n).ok())
                            .filter(|id| (1..=total_samples).contains(id))
                            .ok_or_else(invalid_ids)
                    })
                    .collect::<RpcResult<BTreeSet<_>>>()?;
                Selection::SampleIds(ids.into_iter().collect::<Vec<_>>())
            }
            Selection::Categories(value) => {
                let list = value
                    .as_array()
                    .filter(|list| !list.is_empty() && list.len() <= 4)
                    .ok_or_else(|| invalid("请选择错误音频类别"))?;
                let categories = list
                    .iter()
                    .map(|item| match item.as_str() {
                        Some("NG_to_OK") => Ok(Outcome::NgToOk),
                        Some("OK_to_NG") => Ok(Outcome::OkToNg),
                        Some("FAILED") => Ok(Outcome::Failed),
                        Some("NOTLABEL_as_NG") => Ok(Outcome::NotLabelAsNg),
                        _ => Err(invalid("错误音频导出类别无效")),
                    })
                    .collect::<RpcResult<Vec<_>>>()?;
                Selection::Categories(categories)
            }
        };
        let mode = match params["mode"].as_str() {
            Some("raw_all_channels") => ExportMode::RawAllChannels,
            Some("ai_selected_only") => ExportMode::AiSelectedOnly,
            _ => return Err(invalid("错误音频导出模式无效")),
        };
        let summary_csv = flag(params, "summary_csv", false)?;
        let dir = export_dir.clone();
        let task = self.task(move |control| {
            let data = job.scanned();
            let rows = job.state.lock().unwrap().rows.clone();
            let samples = data
                .dataset
                .samples
                .iter()
                .zip(&data.mappings)
                .zip(rows)
                .map(|((sample, mapping), row)| ExportSample {
                    sample,
                    mapping,
                    status: row.status,
                    score: row.score,
                    raw_passed: row.raw_passed,
                })
                .collect::<Vec<_>>();
            let options = ExportOptions {
                dataset_dir: &data.dataset.dataset_dir,
                export_dir: &dir,
                selection: match &selection {
                    Selection::Categories(categories) => ExportSelection::Categories(categories),
                    Selection::SampleIds(ids) => ExportSelection::SampleIds(ids),
                },
                threshold,
                mode,
                summary_csv,
            };
            core::export_error_audio(&options, &samples, &|| control.cancelled())
        })?;
        let ack = json!({"export_id":task.id,"phase":"running"});
        self.export = Some((task, export_dir));
        Ok(ack)
    }

    fn export_status(&self, params: &Value) -> RpcResult<Value> {
        let (task, dir) = owned_task(&self.export, &params["export_id"])?;
        let result = task.result();
        let mut reply = task_status("export_id", &task.id, result.as_deref());
        reply["export_dir"] = json!(dir);
        if let Some(Ok(report)) = result.as_deref() {
            reply["exported_samples"] = json!(report.exported_samples);
            reply["copied_files"] = json!(report.copied_files);
            reply["category_counts"] = json!(report.category_counts);
            reply["summary_csv_path"] = json!(report.summary_csv_path);
            reply["error_count"] = json!(report.errors.len());
        }
        Ok(reply)
    }

    fn export_error_rows(&self, params: &Value) -> RpcResult<Value> {
        let (task, _) = owned_task(&self.export, &params["export_id"])?;
        let result = task.result().ok_or_else(busy)?;
        let rows = result
            .as_ref()
            .as_ref()
            .map_or(&[][..], |report| report.errors.as_slice());
        page(params, rows.len(), |i| {
            diagnostic_row(&rows[i].path, &rows[i].message)
        })
    }

    fn csv_start(&mut self, params: &Value, session: u64) -> RpcResult<Value> {
        if let Some(scope) = params.get("session") {
            if scope.as_str() != Some(session.to_string().as_str()) {
                return Err((
                    "AUTH_SESSION_CHANGED",
                    "测试集选择会话已变化，请重新选择".into(),
                ));
            }
        }
        if self
            .csv
            .as_ref()
            .is_some_and(|(task, _)| task.result().is_none())
        {
            return Err(busy());
        }
        let job = self.job_by_id(&params["job_id"])?;
        let target = path(&params["target_path"])?;
        let threshold = threshold(&params["threshold"])?;
        let exclude_notlabel = flag(params, "exclude_notlabel", false)?;
        let output = target.clone();
        let task = self.task(move |control| {
            write_detail_csv(&job, &output, threshold, exclude_notlabel, control)
        })?;
        let ack = json!({"csv_id":task.id,"phase":"running"});
        self.csv = Some((task, target));
        Ok(ack)
    }

    fn csv_status(&self, params: &Value) -> RpcResult<Value> {
        let (task, target) = owned_task(&self.csv, &params["csv_id"])?;
        let mut reply = task_status("csv_id", &task.id, task.result().as_deref());
        reply["target_path"] = json!(target);
        Ok(reply)
    }
}

impl Drop for AiDatasetEvalManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn owned_task<'a, T>(
    slot: &'a Option<(Task<T>, PathBuf)>,
    expected: &Value,
) -> RpcResult<&'a (Task<T>, PathBuf)> {
    let expected = id(expected)?;
    slot.as_ref()
        .filter(|(task, _)| task.id == expected)
        .ok_or_else(missing)
}

fn task_status<T>(key: &str, id: &str, outcome: Option<&EvalResult<T>>) -> Value {
    let (phase, error) = match outcome {
        None => ("running", None),
        Some(Ok(_)) => ("completed", None),
        Some(Err(error)) if error.code == "CANCELLED" => ("cancelled", Some(error)),
        Some(Err(error)) => ("failed", Some(error)),
    };
    json!({(key):id,"phase":phase,"fatal_error":error})
}

fn write_detail_csv(
    job: &Job,
    target: &Path,
    threshold: f64,
    exclude_notlabel: bool,
    control: &Control,
) -> EvalResult<()> {
    let data = job.scanned();
    let rows = job.state.lock().unwrap().rows.clone();
    let mut text = String::from("sample_id,sample_name,true_label,status,score,raw_passed,threshold,prediction,outcome,message\r\n");
    for (sample, row) in data.dataset.samples.iter().zip(rows) {
        control.check_cancelled()?;
        if exclude_notlabel && sample.true_label == Label::NotLabel {
            continue;
        }
        let prediction = core::predict_sample(row.status, row.score, row.raw_passed, threshold);
        let outcome = core::classify_outcome(sample.true_label, prediction);
        let key = |value: Value| {
            value
                .as_str()
                .expect("enum is serialized as a string")
                .to_owned()
        };
        write!(
            text,
            "{},{},{},{},{},{},{},{},{},{}\r\n",
            sample.sample_id,
            quoted_field(&sample.name),
            key(json!(sample.true_label)),
            key(json!(row.status)),
            row.score.map_or_else(String::new, |n| n.to_string()),
            row.raw_passed
                .map_or_else(String::new, |passed| passed.to_string()),
            threshold,
            key(json!(prediction)),
            key(json!(outcome)),
            quoted_field(row.message.as_deref().unwrap_or(""))
        )
        .unwrap();
    }
    core::write_csv_atomic(&data.dataset.dataset_dir, target, &text, &|| {
        control.cancelled()
    })
}

fn remove_work_dir(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        outcome => outcome,
    }
}

struct WorkDir(PathBuf);

impl WorkDir {
    fn create(path: PathBuf) -> RpcResult<Self> {
        fs::create_dir(&path).map_err(worker_error)?;
        Ok(Self(path))
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        if let Err(error) = remove_work_dir(&self.0) {
            eprintln!("测试集工作目录仍在释放 ({}): {error}", self.0.display());
            while remove_work_dir(&self.0).is_err() {
                thread::sleep(WORKER_POLL);
            }
        }
    }
}

#[derive(Default)]
struct OwnedSupervisor(Supervisor);

impl OwnedSupervisor {
    fn drain(&mut self) {
        while !self.0.shutdown() {
            thread::sleep(WORKER_POLL);
        }
    }
}

impl Drop for OwnedSupervisor {
    fn drop(&mut self) {
        self.drain();
    }
}

fn run_batch(job: &Job, queue: Vec<usize>, control: &Control) -> RpcResult<()> {
    if control.cancelled() {
        return Ok(());
    }
    let root = WorkDir::create(std::env::temp_dir().join(format!("jc_eval_{}", job.id)))?;
    let samples = root.0.join("samples");
    fs::create_dir(&samples).map_err(worker_error)?;
    let recipe = &job.scan.recipe;
    let tool = &recipe.toolchain;
    let package = Path::new(tool["package_dir"].as_str().unwrap());
    let sources =
        match ProgramSources::collect(package, &root.0.join("program"), &|| control.cancelled()) {
            Ok(sources) => sources,
            Err(_) if control.cancelled() => return Ok(()),
            Err(error) => return Err(worker_error(format!("无法打开 AI 工具链目录：{error}"))),
        };
    let command = CommandSpec {
        entrypoint: tool["entrypoint"].as_str().unwrap().into(),
        package_dir: sources.path().to_owned(),
        mode: serde_json::from_value(tool["execution_mode"].clone())
            .expect("frozen AI execution mode"),
        identity: tool["execution_revision"].as_str().unwrap().into(),
    };
    let timeout = Duration::from_secs_f64(tool["timeout_seconds"].as_f64().unwrap());
    let data = job.scanned();
    // The supervisor drops before the workspace guard even if the worker panics.
    let mut supervisor = OwnedSupervisor::default();
    for i in queue {
        if control.cancelled() {
            break;
        }
        control.publish(|| job.state.lock().unwrap().current = Some(i));
        let sample = &data.dataset.samples[i];
        let mapping = &data.mappings[i];
        let mut dir = None;
        let mut window = None;
        let started = Instant::now();
        let result = catch_unwind(AssertUnwindSafe(|| {
            dir = Some(
                WorkDir::create(samples.join(sample.sample_id.to_string()))
                    .map_err(|(_, message)| message)?,
            );
            let dir = &dir.as_ref().unwrap().0;
            let specimen = core::prepare_specimen_wav(
                sample,
                &recipe.config,
                mapping,
                &dir.join("specimen.wav"),
                &|| control.cancelled(),
            )
            .map_err(|e| e.message)?;
            let request_id = format!("{}-{}", job.id, sample.sample_id);
            let request =
                request_payload(job, sample, mapping, &specimen, command.mode, &request_id);
            window = Some(Arc::new(specimen.window));
            let request = request?;
            let response = supervisor
                .0
                .run(&command, dir, &request, timeout, || control.cancelled())
                .response
                .map_err(|e| e.to_string())?;
            parse_response(&response, &request_id)
        }))
        .unwrap_or_else(|_| Err("样本推理异常退出".into()));
        // Record a successful response before cleanup can block. Cancellation
        // can prevent a sample from finishing, but cannot erase its result.
        control.publish(|| {
            let mut state = job.state.lock().unwrap();
            if result.is_err() && control.cancelled() {
                return;
            }
            let duration_ms = Some(ms(started.elapsed()));
            state.rows[i] = match result {
                Ok((score, raw_passed, threshold)) => {
                    state.succeeded += 1;
                    state.default_threshold = state.default_threshold.or(threshold);
                    ResultRow {
                        status: SampleStatus::Ok,
                        score,
                        raw_passed,
                        window,
                        duration_ms,
                        message: None,
                    }
                }
                Err(message) => {
                    state.failed += 1;
                    ResultRow {
                        status: SampleStatus::Failed,
                        window,
                        duration_ms,
                        message: Some(message.chars().take(4096).collect::<String>().into()),
                        ..Default::default()
                    }
                }
            };
            state.attempted += 1;
            state.remaining -= 1;
        });
        if let Some(dir) = dir {
            if remove_work_dir(&dir.0).is_err() {
                // A tool may still hold a specimen. Close its process tree
                // before retrying removal; never publish a terminal state early.
                supervisor.drain();
            }
            drop(dir);
        }
    }
    Ok(())
}

fn request_payload(
    job: &Job,
    sample: &Sample,
    mapping: &ChannelMapping,
    specimen: &core::PreparedSpecimen,
    mode: ExecutionMode,
    request_id: &str,
) -> Result<Value, String> {
    let config = &job.scan.recipe.config;
    let tool = &job.scan.recipe.toolchain;
    let path = specimen
        .path
        .to_str()
        .ok_or("AI 音频路径不是有效的 Unicode")?;
    let columns: Vec<_> = (0..specimen.channels).collect();
    let source: Vec<_> = mapping
        .mapped_channels
        .iter()
        .map(|row| row.source_channel_number - 1)
        .collect();
    let channel_map: Vec<_> = columns
        .iter()
        .zip(&source)
        .map(|(logical, physical)| json!({"logical_channel":logical,"source_channel":physical}))
        .collect();
    let window = &specimen.window;
    // Keep the configured offset on the wire. Reconstructing it from a
    // floored frame can shift the window one more frame for legacy tools.
    let mut window_info = json!({"final_window_offset_ms":config.analysis_window_offset_ms,
        "final_window_duration_ms":window.effective_window_duration_ms});
    if mode == ExecutionMode::Oneshot {
        let default_duration_ms = config.analysis_duration * 1000.0;
        window_info["window_overridden"] =
            json!(default_duration_ms != window.effective_window_duration_ms);
        window_info["default_window_offset_ms"] = json!(config.analysis_window_offset_ms);
        window_info["default_window_duration_ms"] = json!(default_duration_ms);
    }
    Ok(
        json!({"protocol_version":1,"request_id":request_id,"test_run_id":job.id,"toolchain_id":tool["toolchain_id"],
        "segments":[{"segment_id":sample.sample_id.to_string(),"role":"device_1","audio_path":path,
            "channels":columns,"source_channels":source,"channel_map":channel_map,"sample_rate":specimen.sample_rate_hz,
            "duration_ms":window.effective_window_duration_ms,"metadata":{"window_start_frame":window.window_start_frame,
            "window_end_frame_exclusive":window.window_end_frame_exclusive,"pcm16_sha256":specimen.pcm16_sha256}}],
        "context":{"config_id":config.config_id,"dataset_eval":true},"params":tool["params"],"window_info":window_info}),
    )
}

type V1Decision = (Option<f64>, Option<bool>, Option<f64>);

fn parse_response(response: &Value, request_id: &str) -> Result<V1Decision, String> {
    if response["protocol_version"].as_u64() != Some(1)
        || response["request_id"].as_str() != Some(request_id)
    {
        return Err("AI 协议版本或请求编号不匹配".into());
    }
    let result = &response["ai_result"];
    if !result.is_object() {
        return Err("AI 响应缺少 ai_result".into());
    }
    let score = match &result["score"] {
        Value::Null => None,
        value => Some(probability(value).ok_or("AI 分数必须在 0 到 1 之间")?),
    };
    // Dataset V1 extends production's label-only fallback with documented aliases.
    let raw_passed = result["ai_label"].as_str().and_then(|label| {
        let label = match label.trim().to_ascii_uppercase().as_str() {
            "OK" | "通过" | "合格" | "正常" => "PASS",
            "NG" | "不通过" | "不合格" | "异常" => "FAIL",
            _ => label,
        };
        legacy_decision(label, None, 0.5)
    });
    if score.is_none() && raw_passed.is_none() {
        return Err("AI 响应没有分数或可识别的判定标签".into());
    }
    let default_threshold = [
        &result["extra"]["decision_threshold"],
        &result["extra"]["threshold"],
        &result["threshold"],
    ]
    .into_iter()
    .find_map(probability);
    Ok((score, raw_passed, default_threshold))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dataset_adapter_accepts_score_only_and_null_score_labels_and_checks_identity() {
        let response =
            |result| json!({"protocol_version":1,"request_id":"sample","ai_result":result});
        assert_eq!(parse_response(&response(json!({"score":0.8,"extra":{"decision_threshold":2,"threshold":0.65},"threshold":0.4})), "sample").unwrap(), (Some(0.8), None, Some(0.65)));
        assert_eq!(
            parse_response(
                &response(json!({"score":null,"ai_label":"不合格","threshold":0.4})),
                "sample"
            )
            .unwrap(),
            (None, Some(false), Some(0.4))
        );
        assert_eq!(
            parse_response(&response(json!({"ai_label":"OK"})), "sample").unwrap(),
            (None, Some(true), None)
        );
        for invalid in [
            json!({"score":-0.01,"ai_label":"OK"}),
            json!({"score":1.01}),
            json!({"score":"0.50","ai_label":"PASS"}),
            json!({"ai_label":"unknown"}),
        ] {
            assert!(parse_response(&response(invalid), "sample").is_err());
        }
        assert!(parse_response(&response(json!({"score":0.5})), "other").is_err());
    }

    use std::{
        fs,
        path::PathBuf,
        thread,
        time::{Duration, Instant},
    };

    struct Fixture {
        root: tempfile::TempDir,
        db: PathBuf,
        dataset: PathBuf,
        package: PathBuf,
        production: PathBuf,
    }

    impl Fixture {
        fn new(mode: &str, samples: &[(&str, usize)]) -> Self {
            let root = tempfile::tempdir().unwrap();
            let db = root.path().join("config.db");
            let dataset = root.path().join("dataset");
            let package = root.path().join("tool");
            let production = root.path().join("run_v2.db");
            let connection = rusqlite::Connection::open(&db).unwrap();
            connection.execute_batch(r#"
                CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, config_name TEXT, selected_channels TEXT,
                    analysis_window_offset_ms INTEGER, analysis_duration REAL, allow_incomplete_recording_analysis INTEGER);
                CREATE TABLE channel_config_table(channel_config_id INTEGER PRIMARY KEY, config_id INTEGER, channel_index INTEGER);
                CREATE TABLE ai_toolchain_table(toolchain_id TEXT PRIMARY KEY, enabled INTEGER, version TEXT, updated_time TEXT,
                    entrypoint TEXT, package_dir TEXT, execution_mode TEXT, protocol_version INTEGER, default_timeout_ms INTEGER, params_json TEXT);
                CREATE TABLE test_config_ai_binding_table(config_id INTEGER, toolchain_id TEXT, params_json TEXT, enabled INTEGER);
                CREATE TABLE managed_audio_input_table(device_id INTEGER);
                CREATE TABLE users_table(user_name TEXT, access_level TEXT, password TEXT);
                INSERT INTO test_config_table VALUES (1,'line','[0]',5,0.02,1);
                INSERT INTO test_config_ai_binding_table VALUES (1,'unrelated','{}',1);
            "#).unwrap();
            let powershell = PathBuf::from(std::env::var_os("SystemRoot").unwrap())
                .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
            connection.execute("INSERT INTO ai_toolchain_table VALUES ('free',1,'1','then',?1,?2,?3,1,5000,'{}')",
                (format!("\"{}\" -NoProfile -NonInteractive -ExecutionPolicy Bypass -File tool.ps1", powershell.display()), package.to_str().unwrap(), mode)).unwrap();
            fs::create_dir(&package).unwrap();
            fs::write(package.join("tool.ps1"), r#"
$ErrorActionPreference = 'Stop'
function Analyze($q, $dir) {
  $wav = $q.segments[0].audio_path
  if (!(Test-Path -LiteralPath $wav) -or !($wav.EndsWith('specimen.wav'))) { throw 'invalid specimen' }
  $requestFile = Join-Path (Split-Path $dir) 'request.json'
  if (!(Test-Path -LiteralPath $requestFile) -or !(Test-Path -LiteralPath $dir)) { throw 'missing work files' }
  Add-Content -LiteralPath 'requests.log' -Value "$PID|$wav"
  if ((Test-Path 'hold.flag') -and $q.segments[0].segment_id -eq '3') { Start-Sleep -Seconds 60 }
  $result = @{ score = 0.9; extra = @{ decision_threshold = 2; threshold = 0.7 } }
  if ($q.segments[0].segment_id -eq '2' -and !(Test-Path 'retry.flag')) { $result = @{ score = 2; ai_label = 'OK' } }
  if ($q.segments[0].segment_id -eq '3') { $result = @{ score = $null; ai_label = 'NG' } }
  if ($q.context.dataset_eval -ne $true -or $q.window_info.final_window_offset_ms -ne 5 -or $q.window_info.final_window_duration_ms -ne 20) { throw 'invalid request' }
  [IO.File]::WriteAllText($wav, 'the test child may alter the specimen')
  if ((Test-Path 'slow-cleanup.flag') -and $q.segments[0].segment_id -eq '1') {
    Set-Content -LiteralPath 'cleanup-ready.flag' -Value 'ready'
    while (!(Test-Path 'cleanup-release.flag')) { Start-Sleep -Milliseconds 10 }
  }
  return @{ protocol_version = 1; request_id = $q.request_id; ai_result = $result }
}
if ($args.Count -gt 0) {
  $q = Get-Content -Raw -LiteralPath $args[1] | ConvertFrom-Json
  $r = Analyze $q $args[5]
  [IO.File]::WriteAllText($args[3], ($r | ConvertTo-Json -Compress -Depth 10))
} else {
  while ($null -ne ($line = [Console]::ReadLine())) {
    $m = $line | ConvertFrom-Json
    if ((Test-Path 'formula-error.flag') -and $m.request.segments[0].segment_id -eq '5') {
      [Console]::WriteLine((@{ message_type = 'error'; request_id = $m.request_id; error = '  =probe,"quoted"' } | ConvertTo-Json -Compress))
      continue
    }
    $r = Analyze $m.request $m.artifacts_dir
    [Console]::WriteLine((@{ message_type = 'result'; request_id = $m.request_id; response = $r } | ConvertTo-Json -Compress -Depth 14))
  }
}
"#).unwrap();
            fs::create_dir_all(dataset.join("OK")).unwrap();
            for &(sample, frames) in samples {
                let data = (frames * 2) as u32;
                let mut wav = Vec::new();
                wav.extend_from_slice(b"RIFF");
                wav.extend((36 + data).to_le_bytes());
                wav.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
                wav.extend(8000u32.to_le_bytes());
                wav.extend(16000u32.to_le_bytes());
                wav.extend_from_slice(b"\x02\0\x10\0data");
                wav.extend(data.to_le_bytes());
                wav.resize(44 + data as usize, 0);
                fs::write(dataset.join("OK").join(sample), wav).unwrap();
            }
            let conn = rusqlite::Connection::open(&production).unwrap();
            conn.execute_batch("CREATE TABLE production_sentinel (value INTEGER); INSERT INTO production_sentinel VALUES (17);").unwrap();
            Self {
                root,
                db,
                dataset,
                package,
                production,
            }
        }

        fn call(
            &self,
            manager: &mut AiDatasetEvalManager,
            method: &str,
            params: Value,
        ) -> Result<Value, RpcError> {
            manager.call(
                &format!("ai.dataset_eval_{method}"),
                &params,
                &self.db,
                1,
                false,
            )
        }

        fn await_phase(
            &self,
            manager: &mut AiDatasetEvalManager,
            method: &str,
            params: Value,
            active: &[&str],
        ) -> Value {
            let deadline = Instant::now() + Duration::from_secs(25);
            loop {
                let status = self.call(manager, method, params.clone()).unwrap();
                if !active.contains(&status["phase"].as_str().unwrap()) {
                    return status;
                }
                assert!(Instant::now() < deadline, "{status}");
                thread::sleep(Duration::from_millis(10));
            }
        }

        fn scan(&self, manager: &mut AiDatasetEvalManager) -> Value {
            let ack = self.call(manager, "scan", json!({"dataset_dir":self.dataset,"config_id":"1","toolchain_id":"free","first_channel_only":false,"exclude_notlabel":false})).unwrap();
            assert_eq!(ack["phase"], "scanning");
            let status = self.await_phase(
                manager,
                "scan_status",
                json!({"scan_id":ack["scan_id"]}),
                &["scanning"],
            );
            assert_eq!(status["phase"], "ready", "{status}");
            assert!(status.get("samples").is_none());
            ack["scan_id"].clone()
        }
    }

    #[test]
    fn dataset_eval_real_processes_retry_only_failures_and_never_touch_production() {
        for mode in ["resident_process", "oneshot_process"] {
            let f = Fixture::new(
                mode,
                &[
                    ("a.wav", 240),
                    ("b.wav", 240),
                    ("c.wav", 240),
                    ("too-short.wav", 30),
                ],
            );
            let configured = if mode == "oneshot_process" {
                rusqlite::Connection::open(&f.db)
                    .unwrap()
                    .execute(
                        "UPDATE ai_toolchain_table SET params_json=?1",
                        [r#"{"decision_threshold":0.62}"#],
                    )
                    .unwrap();
                Some(0.62)
            } else {
                None
            };
            let production = fs::read(&f.production).unwrap();
            let original = fs::read(f.dataset.join("OK/a.wav")).unwrap();
            let mut eval = AiDatasetEvalManager::default();
            let scan = f.scan(&mut eval);
            let busy = eval
                .call(
                    "ai.dataset_eval_start",
                    &json!({"scan_id":scan}),
                    &f.db,
                    1,
                    true,
                )
                .unwrap_err();
            assert_eq!(busy.0, "CAPTURE_BUSY");
            let ack = f.call(&mut eval, "start", json!({"scan_id":scan})).unwrap();
            assert_eq!(ack["phase"], "running");
            assert_eq!(ack["default_threshold"], json!(configured));
            let job = &ack["job_id"];
            let end = f.await_phase(
                &mut eval,
                "status",
                json!({"job_id":job}),
                &["running", "cancelling"],
            );
            assert_eq!(end["phase"], "completed", "{end}");
            assert_eq!(end["default_threshold"], configured.unwrap_or(0.7));
            assert_eq!(end["failed_samples"], 2);
            let rows = f
                .call(
                    &mut eval,
                    "results",
                    json!({"job_id":job,"offset":0,"limit":4}),
                )
                .unwrap();
            assert_eq!(rows["items"][0]["score"], 0.9);
            assert_eq!(rows["items"][1]["status"], "failed");
            assert_eq!(rows["items"][1]["window"]["window_start_frame"], 40);
            assert_eq!(rows["items"][2]["raw_passed"], false);
            assert_eq!(rows["items"][3]["status"], "failed");
            assert!(rows["items"][3]["window"].is_null());
            let log = fs::read_to_string(f.package.join("requests.log")).unwrap();
            let runs: Vec<_> = log
                .lines()
                .map(|line| line.split_once('|').unwrap())
                .collect();
            assert_eq!(runs.len(), 3);
            assert_eq!(
                runs[0].0 == runs[1].0 && runs[1].0 == runs[2].0,
                mode == "resident_process"
            );
            for (i, (_, wav)) in runs.iter().enumerate() {
                let path = std::path::Path::new(wav);
                assert!(path.ends_with(format!(
                    "jc_eval_{}/samples/{}/specimen.wav",
                    job.as_str().unwrap(),
                    i + 1
                )));
                assert!(!path
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .exists());
            }
            fs::write(f.package.join("retry.flag"), "enable").unwrap();
            let retry = f
                .call(
                    &mut eval,
                    "start",
                    json!({"scan_id":scan,"retry_failed_from_job_id":job}),
                )
                .unwrap();
            let end = f.await_phase(
                &mut eval,
                "status",
                json!({"job_id":retry["job_id"]}),
                &["running", "cancelling"],
            );
            assert_eq!(end["succeeded_samples"], 3, "{end}");
            assert_eq!(
                fs::read_to_string(f.package.join("requests.log"))
                    .unwrap()
                    .lines()
                    .count(),
                4
            );
            assert_eq!(fs::read(f.dataset.join("OK/a.wav")).unwrap(), original);
            assert_eq!(fs::read(&f.production).unwrap(), production);
            assert_eq!(f.root.path().read_dir().unwrap().count(), 4);
        }
    }

    #[test]
    fn scan_and_result_pages_cap_pathological_groups_and_continue_at_the_first_unread_row() {
        let mut manager = AiDatasetEvalManager::default();
        let sample = Sample {
            sample_id: 1,
            name: "big group".into(),
            true_label: Label::Ok,
            morphology: core::Morphology::SplitChannels,
            files: Vec::new(),
            channels: vec![],
            sample_rate_hz: 8000,
            audio_frames: 240,
            unready_reason: None,
        };
        let paths: Vec<_> = (0..400)
            .map(|i| PathBuf::from(format!("C:/test/{}/{i}.wav", "数据\\".repeat(3000))))
            .collect();
        let data = Scanned {
            dataset: DatasetScan {
                dataset_dir: "C:/test".into(),
                summary: Default::default(),
                samples: (1..=50)
                    .map(|i| Sample {
                        sample_id: i,
                        files: paths[..if i == 1 { 400 } else { 8 }].to_vec(),
                        ..sample.clone()
                    })
                    .collect(),
                warnings: vec![],
            },
            mappings: (0..50)
                .map(|_| ChannelMapping {
                    strategy: core::MappingStrategy::MatchedCh,
                    mapped_channels: vec![],
                })
                .collect(),
        };
        let scanned = Arc::new(Ok(data));
        let scan = Arc::new(Scan {
            task: Task {
                id: "scan".into(),
                result: Arc::new(Mutex::new(Some(Arc::clone(&scanned)))),
            },
            dataset_dir: "C:/test".into(),
            recipe: EvalRecipe {
                config_snapshot: Value::Null,
                toolchain: Value::Null,
                default_threshold: None,
                config: core::EvalConfig {
                    config_id: 1,
                    selected_channels: vec![0],
                    analysis_window_offset_ms: 0,
                    analysis_duration: 0.02,
                    allow_incomplete_recording_analysis: true,
                },
            },
            first_channel_only: false,
            exclude_notlabel: false,
        });
        manager.job = Some(Arc::new(Job {
            id: "job".into(),
            scan,
            scanned,
            stop: Arc::default(),
            state: Mutex::new(JobState {
                phase: Phase::Completed,
                rows: vec![ResultRow::default(); 50],
                succeeded: 0,
                failed: 0,
                attempted: 0,
                remaining: 0,
                current: None,
                started: Instant::now(),
                elapsed: Some(Duration::ZERO),
                default_threshold: None,
                fatal_error: None,
            }),
        }));
        for method in ["scan_rows", "results", "export_error_rows"] {
            let errors = (1..=50)
                .map(|i| core::ExportError {
                    path: PathBuf::from(format!("{i}/{}", "数".repeat(30_000))),
                    message: "copy error".into(),
                })
                .collect();
            manager.export = Some((
                Task {
                    id: "export".into(),
                    result: Arc::new(Mutex::new(Some(Arc::new(Ok(ExportReport {
                        errors,
                        ..Default::default()
                    }))))),
                },
                "C:/export".into(),
            ));
            let mut offset = 0;
            let mut ids = Vec::new();
            loop {
                let params = json!({"scan_id":"scan","job_id":"job","export_id":"export","kind":"samples","offset":offset,"limit":100});
                let page = manager
                    .call(
                        &format!("ai.dataset_eval_{method}"),
                        &params,
                        Path::new("unused"),
                        1,
                        false,
                    )
                    .unwrap();
                assert!(serde_json::to_vec(&page).unwrap().len() <= MAX_PAGE_BYTES);
                for row in page["items"].as_array().unwrap() {
                    if method == "export_error_rows" {
                        ids.push(
                            row["path"]
                                .as_str()
                                .unwrap()
                                .split('/')
                                .next()
                                .unwrap()
                                .parse()
                                .unwrap(),
                        );
                    } else {
                        ids.push(row["sample_id"].as_u64().unwrap());
                        assert_eq!(
                            row["source_file_count"],
                            if row["sample_id"] == 1 { 400 } else { 8 }
                        );
                        assert_eq!(row["source_files_truncated"], true);
                    }
                }
                let next = page["next_offset"].as_u64().unwrap();
                assert_eq!(next as usize, ids.len());
                if offset == 0 {
                    assert_eq!(page["has_more"], true);
                }
                if page["has_more"] == false {
                    break;
                }
                assert!(next > offset);
                offset = next;
            }
            assert_eq!(ids, (1..=50).collect::<Vec<_>>());
        }
    }

    #[test]
    fn cancelled_resident_is_reaped_and_pending_samples_are_not_retried() {
        let f = Fixture::new(
            "resident_process",
            &[
                ("a.wav", 240),
                ("b.wav", 240),
                ("c.wav", 240),
                ("d.wav", 240),
            ],
        );
        fs::write(f.package.join("hold.flag"), "hold").unwrap();
        let mut eval = AiDatasetEvalManager::default();
        let scan = f.scan(&mut eval);
        let ack = f.call(&mut eval, "start", json!({"scan_id":scan})).unwrap();
        let job = &ack["job_id"];
        let deadline = Instant::now() + Duration::from_secs(10);
        let log = loop {
            if let Ok(log) = fs::read_to_string(f.package.join("requests.log")) {
                if log.lines().count() == 3 {
                    break log;
                }
            }
            assert!(
                Instant::now() < deadline,
                "resident did not enter the hold sample"
            );
            thread::sleep(Duration::from_millis(10));
        };
        let (pid, specimen) = log.lines().last().unwrap().split_once('|').unwrap();
        assert!(Path::new(specimen).exists());
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::{
            Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
            Storage::FileSystem::SYNCHRONIZE,
            System::Threading::{OpenProcess, WaitForSingleObject},
        };
        // Pin this exact process before signalling cancellation: reopening a
        // PID after teardown can accidentally open a different process.
        let child = unsafe { OpenProcess(SYNCHRONIZE, 0, pid.parse().unwrap()) };
        assert!(!child.is_null());
        let child = unsafe { OwnedHandle::from_raw_handle(child) };
        assert_eq!(
            unsafe { WaitForSingleObject(child.as_raw_handle(), 0) },
            WAIT_TIMEOUT
        );
        assert_eq!(
            f.call(&mut eval, "start", json!({"scan_id":scan}))
                .unwrap_err()
                .0,
            "DATASET_EVAL_BUSY"
        );
        assert_eq!(
            f.call(&mut eval, "cancel", json!({"job_id":job})).unwrap()["phase"],
            "cancelling"
        );
        let end = f.await_phase(&mut eval, "status", json!({}), &["running", "cancelling"]);
        assert_eq!(end["phase"], "cancelled");
        assert_eq!(end["pending_samples"], 2);
        assert_eq!(end["failed_samples"], 1);
        let batch = Path::new(specimen).ancestors().nth(3).unwrap();
        assert!(!batch.exists());
        assert_eq!(
            unsafe { WaitForSingleObject(child.as_raw_handle(), 0) },
            WAIT_OBJECT_0,
            "resident PID {pid} still running after confirmation"
        );
        let db = rusqlite::Connection::open(&f.db).unwrap();
        let retry = json!({"scan_id":scan,"retry_failed_from_job_id":job});
        db.execute("UPDATE ai_toolchain_table SET version='v2'", [])
            .unwrap();
        assert_eq!(
            f.call(&mut eval, "start", retry.clone()).unwrap_err().0,
            "STALE_AI_TOOLCHAIN"
        );
        db.execute("UPDATE ai_toolchain_table SET version='1'", [])
            .unwrap();
        db.execute("UPDATE test_config_table SET analysis_duration=0.03", [])
            .unwrap();
        assert_eq!(
            f.call(&mut eval, "start", retry.clone()).unwrap_err().0,
            "INVALID_ARGUMENT"
        );
        db.execute("UPDATE test_config_table SET analysis_duration=0.02", [])
            .unwrap();
        fs::write(f.package.join("retry.flag"), "enable").unwrap();
        f.call(&mut eval, "start", retry).unwrap();
        let end = f.await_phase(&mut eval, "status", json!({}), &["running", "cancelling"]);
        assert_eq!(end["succeeded_samples"], 2);
        assert_eq!(end["pending_samples"], 2);
        assert_eq!(
            fs::read_to_string(f.package.join("requests.log"))
                .unwrap()
                .lines()
                .count(),
            4
        );
    }

    #[test]
    fn cancelling_during_locked_sample_cleanup_preserves_the_successful_result() {
        use std::os::windows::{
            fs::OpenOptionsExt,
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        };
        use windows_sys::Win32::{
            Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
            Storage::FileSystem::{FILE_SHARE_READ, SYNCHRONIZE},
            System::Threading::{OpenProcess, WaitForSingleObject},
        };

        let f = Fixture::new("resident_process", &[("a.wav", 240), ("b.wav", 240)]);
        let db = rusqlite::Connection::open(&f.db).unwrap();
        db.execute("UPDATE ai_toolchain_table SET default_timeout_ms=15000", [])
            .unwrap();
        drop(db);
        fs::write(f.package.join("slow-cleanup.flag"), "hold").unwrap();
        let mut eval = AiDatasetEvalManager::default();
        let scan = f.scan(&mut eval);
        let ack = f.call(&mut eval, "start", json!({"scan_id":scan})).unwrap();
        let job = &ack["job_id"];
        let deadline = Instant::now() + Duration::from_secs(10);
        while !f.package.join("cleanup-ready.flag").exists() {
            assert!(
                Instant::now() < deadline,
                "resident did not reach the response gate"
            );
            thread::sleep(WORKER_POLL);
        }
        let log = fs::read_to_string(f.package.join("requests.log")).unwrap();
        let (pid, specimen) = log.lines().next().unwrap().split_once('|').unwrap();
        let child = unsafe { OpenProcess(SYNCHRONIZE, 0, pid.parse().unwrap()) };
        assert!(!child.is_null());
        let child = unsafe { OwnedHandle::from_raw_handle(child) };
        assert_eq!(
            unsafe { WaitForSingleObject(child.as_raw_handle(), 0) },
            WAIT_TIMEOUT
        );
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(specimen)
            .unwrap();
        fs::write(f.package.join("cleanup-release.flag"), "reply").unwrap();
        // The valid response leaves a resident warm. Its exit before cancellation
        // proves the batch already reached cleanup and tried to remove the locked file.
        assert_eq!(
            unsafe { WaitForSingleObject(child.as_raw_handle(), 5000) },
            WAIT_OBJECT_0
        );
        assert_eq!(
            f.call(&mut eval, "status", json!({"job_id":job})).unwrap()["phase"],
            "running"
        );
        assert_eq!(
            f.call(&mut eval, "cancel", json!({"job_id":job})).unwrap()["phase"],
            "cancelling"
        );
        assert!(!eval.try_shutdown(Duration::ZERO));
        assert!(Path::new(specimen).exists());
        let during_cleanup = f.call(&mut eval, "results", json!({"job_id":job})).unwrap();
        assert_eq!(during_cleanup["items"][0]["status"], "ok");
        drop(lock);
        let end = f.await_phase(
            &mut eval,
            "status",
            json!({"job_id":job}),
            &["running", "cancelling"],
        );
        assert_eq!(end["phase"], "cancelled");
        assert_eq!(end["succeeded_samples"], 1);
        assert_eq!(end["pending_samples"], 1);
        let rows = f.call(&mut eval, "results", json!({"job_id":job})).unwrap();
        assert_eq!(rows["items"][0]["status"], "ok");
        assert_eq!(rows["items"][0]["score"], 0.9);
        assert_eq!(rows["items"][1]["status"], "pending");
        assert!(!Path::new(specimen).ancestors().nth(3).unwrap().exists());
    }

    #[test]
    fn publication_holds_the_epoch_fence_through_the_state_update() {
        let session_epoch = Arc::new(Mutex::new(0));
        let control = Control {
            epoch: 0,
            session_epoch: Arc::clone(&session_epoch),
            stop: Arc::default(),
        };
        control.publish(|| assert!(session_epoch.try_lock().is_err()));
    }

    #[test]
    fn shutdown_retains_unfinished_workers_and_revocation_rejects_late_publication() {
        let mut eval = AiDatasetEvalManager::default();
        let (let_finish, wait) = std::sync::mpsc::channel();
        let task = eval
            .task(move |control| {
                wait.recv().unwrap();
                assert!(control.cancelled());
                Ok(17)
            })
            .unwrap();
        assert!(!eval.try_shutdown(Duration::ZERO));
        assert_eq!(eval.workers.len(), 1);
        eval.revoke_session();
        let_finish.send(()).unwrap();
        eval.shutdown();
        assert!(eval.workers.is_empty());
        assert!(task.result().is_none());
    }

    #[test]
    fn export_sample_ids_rpc_rejects_invalid_scopes_and_ids_before_spawning() {
        let f = Fixture::new("resident_process", &[("a.wav", 240)]);
        let mut eval = AiDatasetEvalManager::default();
        let scan = f.scan(&mut eval);
        let start = f.call(&mut eval, "start", json!({"scan_id":scan})).unwrap();
        f.await_phase(&mut eval, "status", json!({}), &["running", "cancelling"]);
        let export_dir = f.root.path().join("Export");
        fs::create_dir(&export_dir).unwrap();
        let mut params = json!({"job_id":start["job_id"],"export_dir":export_dir,"threshold":0.65,"mode":"raw_all_channels"});
        let cases = [
            (
                json!({"categories":["FAILED"],"sample_ids":[1]}),
                "请不要同时指定导出类别和样本编号",
            ),
            (
                json!({"sample_ids":[1],"categories":null}),
                "请不要同时指定导出类别和样本编号",
            ),
            (
                json!({"sample_ids":null,"categories":["FAILED"]}),
                "请不要同时指定导出类别和样本编号",
            ),
            (
                json!({"categories":null,"sample_ids":null}),
                "请不要同时指定导出类别和样本编号",
            ),
            (json!({}), "请选择导出类别或样本"),
            (json!({"categories":null}), "请选择错误音频类别"),
            (json!({"sample_ids":null}), "选择的导出样本编号无效"),
            (json!({"sample_ids":{}}), "选择的导出样本编号无效"),
            (json!({"sample_ids":[]}), "选择的导出样本编号无效"),
            (
                json!({"sample_ids":vec![1; core::MAX_WAV_FILES + 1]}),
                "选择的导出样本编号无效",
            ),
            (json!({"sample_ids":[1,1.0]}), "选择的导出样本编号无效"),
            (json!({"sample_ids":[1,"1"]}), "选择的导出样本编号无效"),
            (json!({"sample_ids":[1,true]}), "选择的导出样本编号无效"),
            (json!({"sample_ids":[1,-1]}), "选择的导出样本编号无效"),
            (json!({"sample_ids":[1,0]}), "选择的导出样本编号无效"),
            (json!({"sample_ids":[1,2]}), "选择的导出样本编号无效"),
        ];
        for (scopes, message) in cases {
            let mut request = params.clone();
            request
                .as_object_mut()
                .unwrap()
                .extend(scopes.as_object().unwrap().clone());
            let reply = eval.export_errors(&request);
            assert!(eval.export.is_none(), "spawned a worker for {scopes}");
            assert_eq!(reply, Err(invalid(message)), "{scopes}");
        }
        params["categories"] = json!(["FAILED"]);
        let ack = eval.export_errors(&params).unwrap();
        let receipt = f.await_phase(
            &mut eval,
            "export_status",
            json!({"export_id":ack["export_id"]}),
            &["running"],
        );
        assert_eq!(receipt["phase"], "completed", "{receipt}");
    }

    #[test]
    fn export_sample_ids_rpc_worker_copies_tp_ok_and_pending_rows() {
        let f = Fixture::new(
            "resident_process",
            &[("a.wav", 240), ("b.wav", 240), ("c.wav", 240)],
        );
        fs::write(f.package.join("hold.flag"), "hold").unwrap();
        let mut eval = AiDatasetEvalManager::default();
        let scan = f.scan(&mut eval);
        let start = f.call(&mut eval, "start", json!({"scan_id":scan})).unwrap();
        let job = &start["job_id"];
        let deadline = Instant::now() + Duration::from_secs(10);
        while !fs::read_to_string(f.package.join("requests.log"))
            .is_ok_and(|log| log.lines().count() == 3)
        {
            assert!(
                Instant::now() < deadline,
                "resident did not enter the hold sample"
            );
            thread::sleep(Duration::from_millis(10));
        }
        f.call(&mut eval, "cancel", json!({"job_id":job})).unwrap();
        let end = f.await_phase(&mut eval, "status", json!({}), &["running", "cancelling"]);
        assert_eq!(end["pending_samples"], 1, "{end}");
        assert_eq!(end["succeeded_samples"], 1, "{end}");
        let export_dir = f.root.path().join("Export");
        fs::create_dir(&export_dir).unwrap();
        let ack = f
            .call(
                &mut eval,
                "export_errors",
                json!({"job_id":job,"export_dir":export_dir,"threshold":0.65,
            "sample_ids":[3,1,3],"mode":"raw_all_channels","summary_csv":true}),
            )
            .unwrap();
        let receipt = f.await_phase(
            &mut eval,
            "export_status",
            json!({"export_id":ack["export_id"]}),
            &["running"],
        );
        assert_eq!(receipt["phase"], "completed", "{receipt}");
        assert_eq!(receipt["error_count"], 0);
        assert_eq!(receipt["exported_samples"], 2);
        assert_eq!(receipt["copied_files"], 2);
        assert_eq!(receipt["category_counts"], json!({"TP_OK":1,"PENDING":1}));
        for (folder, filename) in [("TP_OK", "a.wav"), ("PENDING", "c.wav")] {
            assert_eq!(
                fs::read(export_dir.join(folder).join(filename)).unwrap(),
                fs::read(f.dataset.join("OK").join(filename)).unwrap()
            );
        }
        assert_eq!(fs::read_dir(&export_dir).unwrap().count(), 3);
        assert!(fs::read_to_string(export_dir.join("summary.csv"))
            .unwrap()
            .starts_with('\u{feff}'));
    }

    #[test]
    fn worker_stft_and_exports_validate_identity_and_use_score_first_classification() {
        let f = Fixture::new(
            "resident_process",
            &[("a.wav", 240), ("b.wav", 240), ("c.wav", 240)],
        );
        let mut eval = AiDatasetEvalManager::default();
        let scan = f.scan(&mut eval);
        let start = f.call(&mut eval, "start", json!({"scan_id":scan})).unwrap();
        let job = &start["job_id"];
        let end = f.await_phase(&mut eval, "status", json!({}), &["running", "cancelling"]);
        assert_eq!(end["succeeded_samples"], 2, "{end}");
        assert_eq!(
            f.call(
                &mut eval,
                "stft_start",
                json!({"job_id":job,"sample_id":3,"channel_index":7})
            )
            .unwrap_err()
            .0,
            "INVALID_ARGUMENT"
        );
        let select = json!({"job_id":job,"sample_id":3,"channel_index":0,"path":"not chosen"});
        let authorized = eval.playback(&select).unwrap();
        assert_eq!(authorized.path, f.dataset.join("OK/c.wav"));
        let stft = f.call(&mut eval, "stft_start", select).unwrap();
        let status = f.await_phase(
            &mut eval,
            "stft_status",
            json!({"stft_id":stft["stft_id"]}),
            &["running"],
        );
        assert_eq!(status["phase"], "completed", "{status}");
        assert!(status["stft"]["levels_db"].as_array().unwrap().len() <= 96);
        let export_dir = f.root.path().join("Export");
        fs::create_dir(&export_dir).unwrap();
        fs::remove_file(f.dataset.join("OK/b.wav")).unwrap();
        let export = f
            .call(
                &mut eval,
                "export_errors",
                json!({"job_id":job,"export_dir":export_dir,"threshold":0.8,
            "categories":["OK_to_NG","FAILED"],"mode":"raw_all_channels","summary_csv":true}),
            )
            .unwrap();
        let status = f.await_phase(
            &mut eval,
            "export_status",
            json!({"export_id":export["export_id"]}),
            &["running"],
        );
        assert_eq!(status["phase"], "completed", "{status}");
        assert_eq!(status["copied_files"], 1);
        assert_eq!(status["error_count"], 1);
        assert!(status.get("errors").is_none());
        assert!(export_dir.join("OK_to_NG/c.wav").exists());
        let errors = f
            .call(
                &mut eval,
                "export_error_rows",
                json!({"export_id":export["export_id"]}),
            )
            .unwrap();
        assert_eq!(errors["total"], 1);
        assert!(errors["items"][0]["path"]
            .as_str()
            .unwrap()
            .ends_with("b.wav"));
        let target_path = f.root.path().join("details.csv");
        let mut csv = json!({"job_id":job,"threshold":0.95,"exclude_notlabel":true,"target_path":target_path,"session":"0"});
        assert_eq!(
            f.call(&mut eval, "export_csv_file", csv.clone())
                .unwrap_err()
                .0,
            "AUTH_SESSION_CHANGED"
        );
        csv["session"] = json!("1");
        let ack = f.call(&mut eval, "export_csv_file", csv).unwrap();
        let status = f.await_phase(
            &mut eval,
            "csv_status",
            json!({"csv_id":ack["csv_id"]}),
            &["running"],
        );
        assert_eq!(status["phase"], "completed", "{status}");
        let text = fs::read_to_string(target_path).unwrap();
        assert!(text.starts_with('\u{feff}'));
        assert!(
            text.contains("1,\"a.wav\",OK,ok,0.9,,0.95,NG,OK_to_NG"),
            "{text}"
        );
    }

    #[test]
    fn detail_csv_formula_prefixed_wav_names_and_summary_paths_are_safe() {
        let names = ["=cmd.wav", "+1.wav", "-2.wav", "@sum.wav"];
        let samples = names
            .into_iter()
            .chain(["diagnostic.wav"])
            .map(|name| (name, 240))
            .collect::<Vec<_>>();
        let f = Fixture::new("resident_process", &samples);
        fs::write(
            f.package.join("formula-error.flag"),
            "return an untrusted AI diagnostic",
        )
        .unwrap();
        fs::write(
            f.package.join("retry.flag"),
            "valid score for all scored samples",
        )
        .unwrap();
        let mut eval = AiDatasetEvalManager::default();
        let scan = f.scan(&mut eval);
        let start = f.call(&mut eval, "start", json!({"scan_id":scan})).unwrap();
        let job = &start["job_id"];
        let end = f.await_phase(&mut eval, "status", json!({"job_id":job}), &["running"]);
        assert_eq!(end["succeeded_samples"], 4, "{end}");
        assert_eq!(end["failed_samples"], 1, "{end}");

        let target = f.root.path().join("detail.csv");
        let csv = f
            .call(
                &mut eval,
                "export_csv_file",
                json!({"job_id":job,"threshold":0.95,"target_path":target}),
            )
            .unwrap();
        let status = f.await_phase(
            &mut eval,
            "csv_status",
            json!({"csv_id":csv["csv_id"]}),
            &["running"],
        );
        assert_eq!(status["phase"], "completed", "{status}");
        let detail = fs::read_to_string(target).unwrap();
        assert!(detail.starts_with('\u{feff}'));
        assert_eq!(detail.split_terminator("\r\n").count(), 6);
        assert!(detail.ends_with("\r\n"));
        assert!(
            detail.contains(",\"'  =probe,\"\"quoted\"\"\"\r\n"),
            "{detail}"
        );

        let export_dir = f.root.path().join("Export");
        fs::create_dir(&export_dir).unwrap();
        let export = f
            .call(
                &mut eval,
                "export_errors",
                json!({"job_id":job,"export_dir":export_dir,"threshold":0.95,
            "categories":["OK_to_NG"],"mode":"raw_all_channels","summary_csv":true}),
            )
            .unwrap();
        let report = f.await_phase(
            &mut eval,
            "export_status",
            json!({"export_id":export["export_id"]}),
            &["running"],
        );
        assert_eq!(report["copied_files"], 4, "{report}");
        let summary = fs::read_to_string(export_dir.join("summary.csv")).unwrap();
        assert!(summary.starts_with('\u{feff}'));
        assert_eq!(summary.split_terminator("\r\n").count(), 5);
        assert!(summary.ends_with("\r\n"));
        for name in names {
            assert!(detail.contains(&format!(",\"'{name}\",OK,ok,")), "{detail}");
            let source = f.dataset.join("OK").join(name);
            let destination = Path::new("OK_to_NG").join(name);
            // The summary cells begin with the absolute source and safe category,
            // not the formula-like leaf; these quoted paths must stay unchanged.
            assert!(
                summary.contains(&format!(
                    ",\"{}\",\"{}\"\r\n",
                    source.display(),
                    destination.display()
                )),
                "{summary}"
            );
        }
    }

    #[cfg(feature = "production-audio")]
    #[test]
    fn dispatcher_fences_roles_auth_shutdown_and_eof_while_cleanup_is_pending() {
        use crate::{
            runtime_resources::{RuntimeResources, Work},
            Backend, IncomingRequest, InputChannel, MainEvent, RpcSlotGate, WakeHandle,
            WindowsRpcContext,
        };
        use std::{io::Write, os::windows::fs::OpenOptionsExt, sync::mpsc};
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
        struct ReplySink(mpsc::Sender<Value>);
        impl Write for ReplySink {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                for line in bytes
                    .split(|&byte| byte == b'\n')
                    .filter(|line| !line.is_empty())
                {
                    self.0.send(serde_json::from_slice(line).unwrap()).unwrap();
                }
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let f = Fixture::new(
            "resident_process",
            &[("a.wav", 240), ("b.wav", 240), ("c.wav", 240)],
        );
        let db = rusqlite::Connection::open(&f.db).unwrap();
        let hash =
            crate::auth::legacy_hash(&crate::auth::mac_address().unwrap(), "fixture", "fixture");
        db.execute(
            "INSERT INTO users_table VALUES ('fixture','Engineer',?1),('fixture','Operator',?1)",
            [hash],
        )
        .unwrap();
        drop(db);
        fs::write(f.package.join("hold.flag"), "hold").unwrap();
        let (requests, input) = mpsc::channel();
        let (sink, replies) = mpsc::channel();
        let slots = Arc::new(RpcSlotGate::new(4));
        let wake = WakeHandle::default();
        wake.attach(requests.clone());
        let closed = Arc::new(AtomicBool::new(false));
        let windows = WindowsRpcContext::new(
            InputChannel {
                receiver: input,
                slots: Arc::clone(&slots),
            },
            wake,
            Arc::clone(&closed),
            f.root.path().join("data"),
        )
        .unwrap();
        let backend = Backend::new(f.db.clone());
        let resources = Arc::new(RuntimeResources::default());
        let owner = Arc::clone(&resources);
        let dispatcher = thread::spawn(move || {
            crate::serve(
                backend,
                crate::shared_output(ReplySink(sink)),
                owner,
                windows,
            )
        });
        let mut next_id = 0;
        let mut call = |method: &str, params: Value| {
            next_id += 1;
            assert!(slots.acquire());
            requests
                .send(MainEvent::Rpc(IncomingRequest::Valid(
                    json!({"id":next_id,"method":method,"params":params}),
                )))
                .unwrap();
            loop {
                let reply = replies.recv_timeout(Duration::from_secs(8)).unwrap();
                if reply["id"] == next_id {
                    break reply;
                }
            }
        };
        let methods = [
            "picker_scope",
            "scan",
            "scan_status",
            "scan_rows",
            "start",
            "status",
            "results",
            "cancel",
            "stft_start",
            "stft_status",
            "export_errors",
            "export_status",
            "export_error_rows",
            "export_csv_file",
            "csv_status",
            "play_sample",
            "stop_playback",
            "playback_status",
        ]
        .map(|method| format!("ai.dataset_eval_{method}"));
        for method in &methods {
            assert!(crate::develop_method_available(method));
        }
        assert_eq!(
            call("system.status", json!({}))["result"]["capabilities"]["ai_dataset_eval"],
            true
        );
        assert_eq!(
            call("ai.dataset_eval_status", json!({}))["error"]["code"],
            "UNAUTHENTICATED"
        );
        let login = |role| json!({"username":"fixture","password":"fixture","role":role});
        assert_eq!(
            call("auth.login", login("Operator"))["result"]["role"],
            "操作员"
        );
        for method in &methods {
            assert_eq!(
                call(method, json!({}))["error"]["code"],
                "FORBIDDEN",
                "{method}"
            );
        }
        assert_eq!(
            call("auth.login", login("Engineer"))["result"]["role"],
            "工程师"
        );
        let scope = call("ai.dataset_eval_picker_scope", json!({}))["result"]["session"].clone();
        let start = |call: &mut dyn FnMut(&str, Value) -> Value| {
            let scan = call(
                "ai.dataset_eval_scan",
                json!({"dataset_dir":f.dataset,"toolchain_id":"free","config_id":1}),
            );
            assert_eq!(scan["result"]["phase"], "scanning", "{scan}");
            let params = json!({"scan_id":scan["result"]["scan_id"]});
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let reply = call("ai.dataset_eval_scan_status", params.clone());
                if reply["result"]["phase"] == "ready" {
                    break;
                }
                assert!(
                    Instant::now() < deadline && reply["result"]["phase"] == "scanning",
                    "{reply}"
                );
                thread::sleep(WORKER_POLL);
            }
            for work in [Work::Capture, Work::DevelopArm] {
                let hold = resources.begin(work).unwrap();
                assert_eq!(
                    call("ai.dataset_eval_start", params.clone())["error"]["code"],
                    "CAPTURE_BUSY"
                );
                drop(hold);
            }
            let job = call("ai.dataset_eval_start", params);
            assert_eq!(job["result"]["phase"], "running", "{job}");
            let arm = resources.begin(Work::DevelopArm).unwrap();
            let play = call(
                "ai.dataset_eval_play_sample",
                json!({"job_id":job["result"]["job_id"],"sample_id":1,"channel_index":0}),
            );
            assert_eq!(play["error"]["code"], "CAPTURE_BUSY", "{play}");
            assert_eq!(
                call("ai.dataset_eval_playback_status", json!({}))["result"]["phase"],
                "idle"
            );
            drop(arm);
            let work = std::env::temp_dir().join(format!(
                "jc_eval_{}",
                job["result"]["job_id"].as_str().unwrap()
            ));
            loop {
                if fs::read_to_string(f.package.join("requests.log")).is_ok_and(|log| {
                    log.lines().any(|line| {
                        line.contains(job["result"]["job_id"].as_str().unwrap())
                            && line.ends_with(r"\3\specimen.wav")
                    })
                }) {
                    break;
                }
                assert!(Instant::now() < deadline, "tool did not enter hold sample");
                thread::sleep(WORKER_POLL);
            }
            let specimen = work.join("samples/3/specimen.wav");
            let lock = fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(specimen)
                .unwrap();
            (job["result"]["job_id"].clone(), work, lock)
        };
        let (old_job, work, lock) = start(&mut call);
        for (method, params) in [
            ("auth.logout", json!({})),
            ("auth.login", login("Operator")),
            ("system.shutdown", json!({})),
        ] {
            let reply = call(method, params);
            assert_eq!(
                reply["error"]["code"], "DATASET_EVAL_SHUTDOWN_PENDING",
                "{reply}"
            );
        }
        assert_eq!(
            call("ai.dataset_eval_status", json!({}))["result"]["phase"],
            "cancelling"
        );
        assert_eq!(
            call("ai.dataset_eval_picker_scope", json!({}))["result"]["session"],
            scope
        );
        drop(lock);
        assert_eq!(call("auth.logout", json!({}))["result"]["ok"], true);
        assert!(!work.exists());
        assert_eq!(
            call("auth.login", login("Engineer"))["result"]["role"],
            "工程师"
        );
        assert_ne!(
            call("ai.dataset_eval_picker_scope", json!({}))["result"]["session"],
            scope
        );
        assert_eq!(
            call("ai.dataset_eval_status", json!({"job_id":old_job}))["error"]["code"],
            "DATASET_EVAL_NOT_FOUND"
        );
        let (_, work, lock) = start(&mut call);
        closed.store(true, Ordering::Release);
        requests.send(MainEvent::Closed).unwrap();
        thread::sleep(Duration::from_millis(150));
        assert!(!dispatcher.is_finished());
        drop(lock);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !dispatcher.is_finished() {
            assert!(Instant::now() < deadline, "dispatcher did not drain on EOF");
            thread::sleep(WORKER_POLL);
        }
        dispatcher.join().unwrap();
        assert!(!work.exists());
    }

    #[test]
    fn only_engineers_and_admins_can_use_dataset_eval() {
        assert_eq!(authorize(None).unwrap_err().0, "UNAUTHENTICATED");
        assert_eq!(authorize(Some("操作员")).unwrap_err().0, "FORBIDDEN");
        assert!(authorize(Some("工程师")).is_ok());
        assert!(authorize(Some("管理员")).is_ok());
    }
}
