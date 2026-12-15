//! Session-owned, read-only archive inference and comparison export jobs.

use crate::ai_package_files::ProgramSources;
use crate::ai_runtime::{ArchiveRuntimeError, CommandSpec, RunError, Supervisor};
use crate::develop_archive_ai::{
    self as core, ArchiveAiRow, ArchiveJudgment, ChannelMode, ComparisonReport, DiffKind,
    PreparedArchiveSpecimen, ProtectedExportPaths, RowStatus,
};
use rusqlite::OptionalExtension;
use serde::Serialize;
use serde_json::{json, Value};
use std::fmt::Display;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::{fs, io};

type RpcError = (&'static str, String);
type RpcResult<T> = Result<T, RpcError>;
const MAX_RESPONSE_BYTES: usize = 256 * 1024;
const MAX_PAGE_BYTES: usize = 4 * 1024 * 1024;
const WORKER_POLL: Duration = Duration::from_millis(10);
const WORKDIR_CLEANUP_RETRY: Duration = Duration::from_millis(100);
const CANCELLED: &str = "ARCHIVE_AI_CANCELLED";

pub(crate) fn authorize_archive_ai(role: Option<&str>) -> RpcResult<()> {
    match role {
        Some("管理员" | "工程师") => Ok(()),
        None => Err(("UNAUTHENTICATED", "请先登录".into())),
        _ => Err(("FORBIDDEN", "仅管理员或工程师可执行批量 AI 模型推理".into())),
    }
}

fn invalid(message: impl Into<String>) -> RpcError {
    ("INVALID_ARGUMENT", message.into())
}
fn missing() -> RpcError {
    ("ARCHIVE_AI_NOT_FOUND", "当前会话没有该批量 AI 任务".into())
}
fn busy() -> RpcError {
    ("ARCHIVE_AI_BUSY", "批量 AI 推理或导出仍在运行".into())
}
fn database_error(error: impl Display) -> RpcError {
    ("DATABASE_ERROR", error.to_string())
}
fn startup_error(error: impl Display) -> RpcError {
    ("ARCHIVE_AI_STARTUP_FAILED", error.to_string())
}
fn worker_error(error: impl Display) -> RpcError {
    ("ARCHIVE_AI_WORKER_FAILED", error.to_string())
}
fn fatal_error(error: Option<&RpcError>) -> Value {
    error.map_or(
        Value::Null,
        |(code, message)| json!({"code":code,"message":message}),
    )
}
fn probability(value: &Value) -> Option<f64> {
    value.as_f64().filter(|n| (0.0..=1.0).contains(n))
}
fn ms(duration: Duration) -> u64 {
    duration.as_millis().min(u128::from(u64::MAX)) as u64
}
fn new_id() -> RpcResult<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(worker_error)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

struct FrozenToolchain {
    id: String,
    name: String,
    version: String,
    default_threshold: Option<f64>,
    recipe: Result<Value, &'static str>,
}

fn freeze(config_db: &Path, id: &str) -> RpcResult<FrozenToolchain> {
    let mut db = crate::database::open_configuration(config_db, true).map_err(database_error)?;
    let tx = db.transaction().map_err(database_error)?;
    let (enabled, name, version) = tx.query_row(
        "SELECT enabled, display_name, version FROM main.ai_toolchain_table WHERE toolchain_id=?1 COLLATE BINARY",
        [id], |row| {
            let text = |key| crate::ai_settings::read_text(row, key, crate::ai_settings::MAX_TEXT_BYTES);
            Ok((row.get::<_, i64>(0)?, text("display_name"), text("version")))
        },
    ).optional().map_err(database_error)?.ok_or_else(|| invalid("所选 AI 工具链不存在"))?;
    match enabled {
        0 => return Err(("TOOLCHAIN_DISABLED", "所选 AI 工具链已停用".into())),
        1 => {}
        _ => return Err(database_error("AI 工具链启用状态无效")),
    }
    let name = name
        .map_err(database_error)?
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| id.into());
    let version = version.map_err(database_error)?.unwrap_or_default();
    let recipe = crate::develop_capture_plan::freeze_toolchain(&tx, id, None);
    if let Err("无法读取 AI 工具链登记") = recipe {
        return Err(database_error("无法读取 AI 工具链登记"));
    }
    tx.commit().map_err(database_error)?;
    let default_threshold = recipe
        .as_ref()
        .ok()
        .and_then(|tool| probability(&tool["params"]["decision_threshold"]));
    // A broken persisted recipe is a startup failure, not a bad selection.
    Ok(FrozenToolchain {
        id: id.into(),
        name,
        version,
        default_threshold,
        recipe,
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Running,
    Cancelling,
    Completed,
    Cancelled,
    Failed,
}

impl Phase {
    fn active(self) -> bool {
        matches!(self, Self::Running | Self::Cancelling)
    }
}

#[derive(Default)]
struct Counts {
    ok: usize,
    ng: usize,
    ok_to_ng: usize,
    ng_to_ok: usize,
    skipped: usize,
    failed: usize,
    cancelled: usize,
}

struct JobState {
    phase: Phase,
    rows: Vec<Arc<ArchiveAiRow>>,
    source_wavs: Option<Arc<Vec<PathBuf>>>,
    counts: Counts,
    current: Option<usize>,
    effective_threshold: Option<f64>,
    threshold_varies: bool,
    finished: Option<Instant>,
    error: Option<RpcError>,
}

impl JobState {
    fn record(&mut self, i: usize, row: Arc<ArchiveAiRow>) {
        match row.status {
            RowStatus::Ok => {
                match row.new_judgment.expect("successful row has a judgment") {
                    ArchiveJudgment::Pass => self.counts.ok += 1,
                    ArchiveJudgment::Fail => self.counts.ng += 1,
                }
                match row.diff_kind {
                    DiffKind::OkToNg => self.counts.ok_to_ng += 1,
                    DiffKind::NgToOk => self.counts.ng_to_ok += 1,
                    _ => {}
                }
                if !self.threshold_varies {
                    if self.effective_threshold.is_some()
                        && self.effective_threshold != row.effective_threshold
                    {
                        self.threshold_varies = true;
                        self.effective_threshold = None;
                    } else {
                        self.effective_threshold = row.effective_threshold;
                    }
                }
            }
            RowStatus::Skipped => self.counts.skipped += 1,
            RowStatus::Failed => self.counts.failed += 1,
            _ => unreachable!("only settled inference rows are recorded"),
        }
        self.rows[i] = row;
    }
}

struct ArchiveAiJob {
    id: String,
    tool: FrozenToolchain,
    channel: ChannelMode,
    threshold_override: Option<f64>,
    run_ids: Vec<String>,
    config_db: PathBuf,
    run_db: PathBuf,
    started: Instant,
    stop: Arc<AtomicBool>,
    state: Mutex<JobState>,
}

impl ArchiveAiJob {
    fn channel_fields(&self) -> (&'static str, Option<u8>) {
        match self.channel {
            ChannelMode::PrimaryAcoustic => ("primary_acoustic", None),
            ChannelMode::ExplicitChannel(ch) => ("explicit_channel", Some(ch)),
            ChannelMode::OriginalConfig => ("original_config", None),
        }
    }

    fn status(&self) -> Value {
        let state = self.state.lock().unwrap();
        let counts = &state.counts;
        let succeeded = counts.ok + counts.ng;
        let (mode, explicit) = self.channel_fields();
        let current = state.current.map(|i| &state.rows[i]);
        json!({"job_id":self.id,"phase":state.phase,"toolchain_id":self.tool.id,"toolchain_name":self.tool.name,
            "toolchain_version":self.tool.version,"channel_mode":mode,"explicit_channel":explicit,
            "effective_threshold":state.effective_threshold,"threshold_is_override":self.threshold_override.is_some(),
            "threshold_varies":state.threshold_varies,"total_runs":self.run_ids.len(),
            "completed_runs":succeeded + counts.skipped + counts.failed,"succeeded_runs":succeeded,
            "new_ok_count":counts.ok,"new_ng_count":counts.ng,"ok_to_ng_count":counts.ok_to_ng,"ng_to_ok_count":counts.ng_to_ok,
            "skipped_count":counts.skipped,"failed_count":counts.failed,"cancelled_count":counts.cancelled,
            "current_run_id":current.map(|row| &row.run_id),"current_sn":current.map(|row| &row.sn),
            "elapsed_ms":ms(state.finished.unwrap_or_else(Instant::now).duration_since(self.started)),
            "fatal_error":fatal_error(state.error.as_ref())})
    }

    fn cancel(&self) -> Phase {
        let mut state = self.state.lock().unwrap();
        if state.phase == Phase::Running {
            self.stop.store(true, Ordering::Release);
            state.phase = Phase::Cancelling;
        }
        state.phase
    }
}

fn pending_row(sequence: usize, run_id: &str) -> ArchiveAiRow {
    ArchiveAiRow {
        sequence,
        run_id: run_id.into(),
        accepted_at: String::new(),
        sn: String::new(),
        model: String::new(),
        used_channel_display: String::new(),
        original_judgment: None,
        original_ai_score: None,
        status: RowStatus::Pending,
        effective_threshold: None,
        new_score: None,
        new_judgment: None,
        new_label: None,
        diff_kind: DiffKind::Pending,
        duration_ms: 0,
        note: String::new(),
    }
}

// Serialize publications with revocation. No external I/O while this fence is held.
struct Control {
    epoch: u64,
    session_epoch: Arc<Mutex<u64>>,
    stop: Arc<AtomicBool>,
}

impl Control {
    fn cancelled(&self) -> bool {
        self.stop.load(Ordering::Acquire)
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

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
enum ExportFormat {
    Csv,
    Xlsx,
}

struct ExportTask {
    id: String,
    result: Arc<Mutex<Option<RpcResult<()>>>>,
}

#[derive(Default)]
pub(crate) struct ArchiveAiManager {
    session_epoch: Arc<Mutex<u64>>,
    workers: Vec<Worker>,
    deferred_cleanup: Arc<DeferredCleanup>,
    job: Option<Arc<ArchiveAiJob>>,
    export: Option<(ExportTask, PathBuf, ExportFormat)>,
}

impl ArchiveAiManager {
    pub(crate) fn call(
        &mut self,
        method: &str,
        params: &Value,
        config_db: &Path,
        run_db: &Path,
        auth: Option<(&str, u64)>,
        capture_busy: bool,
    ) -> RpcResult<Value> {
        authorize_archive_ai(auth.map(|(role, _)| role))?;
        let (_, session) = auth.expect("authorized archive user has a session");
        if !params.is_object() {
            return Err(invalid("批量 AI 请求参数须为对象"));
        }
        self.reap();
        match method {
            "runs.archive_ai_picker_scope" => Ok(json!({"session":session.to_string()})),
            "runs.archive_ai_toolchains" => {
                Ok(json!({"toolchains":core::list_archive_ai_toolchains(config_db)?}))
            }
            "runs.archive_ai_start" => self.start(params, config_db, run_db, capture_busy),
            "runs.archive_ai_status" if params["job_id"].is_null() => Ok(self
                .job
                .as_ref()
                .map_or_else(|| json!({"phase":"idle","job_id":null}), |job| job.status())),
            "runs.archive_ai_status" => Ok(self.job(&params["job_id"])?.status()),
            "runs.archive_ai_results" => results(self.job(&params["job_id"])?, params),
            "runs.archive_ai_cancel" => {
                let job = self.job(&params["job_id"])?;
                Ok(json!({"job_id":job.id,"phase":job.cancel()}))
            }
            "runs.archive_ai_export_start" => self.export_start(params, session),
            "runs.archive_ai_export_status" => self.export_status(&params["export_id"]),
            _ => Err(("METHOD_NOT_FOUND", "未知批量 AI 操作".into())),
        }
    }

    fn job(&self, id: &Value) -> RpcResult<&Arc<ArchiveAiJob>> {
        self.job
            .as_ref()
            .filter(|job| id.as_str() == Some(job.id.as_str()))
            .ok_or_else(missing)
    }

    fn export_active(&self) -> bool {
        self.export
            .as_ref()
            .is_some_and(|(task, _, _)| task.result.lock().unwrap().is_none())
    }

    fn start(
        &mut self,
        params: &Value,
        config_db: &Path,
        run_db: &Path,
        capture_busy: bool,
    ) -> RpcResult<Value> {
        if capture_busy {
            return Err(("CAPTURE_BUSY", "当前正在录音或工位已布防".into()));
        }
        if self
            .job
            .as_ref()
            .is_some_and(|job| job.state.lock().unwrap().phase.active())
            || self.export_active()
        {
            return Err(busy());
        }
        let raw_ids = params["run_ids"]
            .as_array()
            .filter(|ids| (1..=10_000).contains(&ids.len()))
            .ok_or_else(|| invalid("请选择 1 到 10,000 条运行记录"))?;
        let run_ids = raw_ids
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| invalid("运行编号无效"))
            })
            .collect::<RpcResult<Vec<_>>>()?;
        core::validate_archive_run_ids(&run_ids)?;
        let toolchain_id = params["toolchain_id"]
            .as_str()
            .filter(|id| crate::ai_settings::valid_id(id))
            .ok_or_else(|| invalid("AI 工具链编号无效"))?;
        let explicit = if params["explicit_channel"].is_null() {
            None
        } else {
            Some(
                params["explicit_channel"]
                    .as_u64()
                    .filter(|ch| (1..=8).contains(ch))
                    .ok_or_else(|| invalid("物理通道须为 CH1 到 CH8"))? as u8,
            )
        };
        let channel = match params["channel_mode"].as_str() {
            Some("primary_acoustic") => ChannelMode::PrimaryAcoustic,
            Some("original_config") => ChannelMode::OriginalConfig,
            Some("explicit_channel") => ChannelMode::ExplicitChannel(
                explicit.ok_or_else(|| invalid("请选择物理通道 CH1 到 CH8"))?,
            ),
            _ => return Err(invalid("通道选择方式无效")),
        };
        let threshold_override = if params["threshold_override"].is_null() {
            None
        } else {
            Some(
                probability(&params["threshold_override"])
                    .ok_or_else(|| invalid("临时阈值须为 0.00 到 1.00 之间的数字"))?,
            )
        };
        let tool = freeze(config_db, toolchain_id)?;
        let state = JobState {
            phase: Phase::Running,
            rows: run_ids
                .iter()
                .enumerate()
                .map(|(i, id)| Arc::new(pending_row(i + 1, id)))
                .collect(),
            source_wavs: None,
            counts: Counts::default(),
            current: None,
            effective_threshold: threshold_override.or(tool.default_threshold),
            threshold_varies: false,
            finished: None,
            error: None,
        };
        let job = Arc::new(ArchiveAiJob {
            id: new_id()?,
            tool,
            channel,
            threshold_override,
            run_ids,
            config_db: config_db.into(),
            run_db: run_db.into(),
            started: Instant::now(),
            stop: Arc::default(),
            state: Mutex::new(state),
        });
        let (mode, explicit) = job.channel_fields();
        let ack = json!({"job_id":job.id,"phase":"running","total_runs":job.run_ids.len(),
            "toolchain_id":job.tool.id,"toolchain_name":job.tool.name,"channel_mode":mode,"explicit_channel":explicit,
            "effective_threshold_override":threshold_override,"default_threshold":job.tool.default_threshold});
        let worker_job = Arc::clone(&job);
        let deferred_cleanup = Arc::clone(&self.deferred_cleanup);
        self.spawn(Arc::clone(&job.stop), move |control| {
            batch_worker(&worker_job, &control, &deferred_cleanup)
        })?;
        self.job = Some(job);
        Ok(ack)
    }

    fn export_start(&mut self, params: &Value, session: u64) -> RpcResult<Value> {
        if params
            .get("session")
            .is_some_and(|value| value.as_str() != Some(session.to_string().as_str()))
        {
            return Err((
                "AUTH_SESSION_CHANGED",
                "登录会话已变化，请重新选择导出位置".into(),
            ));
        }
        if self.export_active() {
            return Err(busy());
        }
        let job = Arc::clone(self.job(&params["job_id"])?);
        {
            let state = job.state.lock().unwrap();
            if !matches!(state.phase, Phase::Completed | Phase::Cancelled) || state.rows.is_empty()
            {
                return Err(invalid("仅可导出已完成或已取消的推理结果"));
            }
        }
        let format = match params["format"].as_str() {
            Some("csv") => ExportFormat::Csv,
            Some("xlsx") => ExportFormat::Xlsx,
            _ => return Err(invalid("导出格式须为 csv 或 xlsx")),
        };
        let target = params["target_path"]
            .as_str()
            .filter(|path| !path.contains('\0'))
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or_else(|| invalid("请选择有效的绝对导出路径"))?;
        let task = ExportTask {
            id: new_id()?,
            result: Arc::default(),
        };
        let result = Arc::clone(&task.result);
        let output = target.clone();
        let deferred_cleanup = Arc::clone(&self.deferred_cleanup);
        self.spawn(Arc::default(), move |control| {
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                deferred_cleanup.reap();
                export_comparison(&job, &output, format, &control)
            }))
            .unwrap_or_else(|_| Err(("EXPORT_IO_FAILED", "对比报告导出异常退出".into())));
            control.publish(|| *result.lock().unwrap() = Some(outcome));
        })?;
        let ack = json!({"export_id":task.id,"phase":"running"});
        self.export = Some((task, target, format));
        Ok(ack)
    }

    fn export_status(&self, id: &Value) -> RpcResult<Value> {
        let (task, path, format) = self
            .export
            .as_ref()
            .filter(|(task, _, _)| id.as_str() == Some(task.id.as_str()))
            .ok_or_else(missing)?;
        let result = task.result.lock().unwrap();
        let (phase, error) = match result.as_ref() {
            None => (Phase::Running, None),
            Some(Ok(())) => (Phase::Completed, None),
            Some(Err(error)) if error.0 == CANCELLED => (Phase::Cancelled, Some(error)),
            Some(Err(error)) => (Phase::Failed, Some(error)),
        };
        Ok(
            json!({"export_id":task.id,"phase":phase,"target_path":path,"format":format,"fatal_error":fatal_error(error)}),
        )
    }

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
            .name("archive-ai".into())
            .spawn(move || run(control))
            .map_err(|error| worker_error(format!("无法启动批量 AI 工作线程：{error}")))?;
        self.workers.push(Worker { stop, thread });
        Ok(())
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

    fn cancel_workers(&self) {
        if let Some(job) = &self.job {
            job.cancel();
        }
        for worker in &self.workers {
            worker.stop.store(true, Ordering::Release);
        }
    }

    pub(crate) fn try_shutdown(&mut self, timeout: Duration) -> bool {
        self.cancel_workers();
        let start = Instant::now();
        loop {
            self.reap();
            let drained = self.workers.is_empty();
            let remaining = timeout.saturating_sub(start.elapsed());
            if drained || remaining.is_zero() {
                return drained;
            }
            thread::sleep(remaining.min(WORKER_POLL));
        }
    }

    pub(crate) fn revoke_session(&mut self) {
        *self.session_epoch.lock().unwrap() += 1;
        self.cancel_workers();
        self.job = None;
        self.export = None;
    }

    pub(crate) fn shutdown(&mut self) {
        self.revoke_session();
        for worker in self.workers.drain(..) {
            let _ = worker.thread.join();
        }
        self.deferred_cleanup.reap();
    }
}

impl Drop for ArchiveAiManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn results(job: &ArchiveAiJob, params: &Value) -> RpcResult<Value> {
    let index = |key, default| -> RpcResult<usize> {
        params.get(key).map_or(Ok(default), |value| {
            value
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| invalid(format!("分页参数 {key} 无效")))
        })
    };
    let offset = index("offset", 0)?;
    let limit = index("limit", 100)?.min(1000);
    if limit == 0 {
        return Err(invalid("分页条数必须大于零"));
    }
    let filter: fn(DiffKind) -> bool = match params.get("filter") {
        None => |_| true,
        Some(value) => match value.as_str() {
            Some("all") => |_| true,
            Some("diff") => |kind| matches!(kind, DiffKind::OkToNg | DiffKind::NgToOk),
            Some("ok_to_ng") => |kind| kind == DiffKind::OkToNg,
            Some("ng_to_ok") => |kind| kind == DiffKind::NgToOk,
            Some("error") => |kind| {
                matches!(
                    kind,
                    DiffKind::Skipped | DiffKind::Failed | DiffKind::Cancelled
                )
            },
            _ => return Err(invalid("对比结果筛选方式无效")),
        },
    };
    let search = params
        .get("search")
        .map(|value| value.as_str().ok_or_else(|| invalid("搜索条件须为文本")))
        .transpose()?
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    // Clone just the handles. No lock is held during search and serialization.
    let rows = job.state.lock().unwrap().rows.clone();
    let total = rows.len();
    let matching = rows
        .iter()
        .filter(|row| {
            filter(row.diff_kind)
                && (search.is_empty()
                    || [&row.run_id, &row.sn, &row.model]
                        .iter()
                        .any(|text| text.to_lowercase().contains(&search)))
        })
        .collect::<Vec<_>>();
    let filtered_total = matching.len();
    let mut items = Vec::new();
    let mut remaining = MAX_PAGE_BYTES - 256; // response envelope, commas and counters
    for row in matching.into_iter().skip(offset).take(limit) {
        let item = serde_json::to_value(row.as_ref()).map_err(worker_error)?;
        let bytes = serde_json::to_vec(&item).map_err(worker_error)?.len() + 1;
        if bytes > remaining {
            if items.is_empty() {
                return Err(worker_error("单条批量 AI 结果超出分页限额"));
            }
            break;
        }
        remaining -= bytes;
        items.push(item);
    }
    let next_offset = offset + items.len();
    Ok(
        json!({"total":total,"filtered_total":filtered_total,"offset":offset,"next_offset":next_offset,
        "has_more":next_offset < filtered_total,"items":items}),
    )
}

fn remove_work_dir(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

// Keep deferred paths across session revocation. Only workers and final
// shutdown retry deletion, making one pass without retry sleeps.
#[derive(Default)]
struct DeferredCleanup(Mutex<Vec<PathBuf>>);

impl DeferredCleanup {
    fn reap(&self) {
        let mut paths = std::mem::take(&mut *self.0.lock().unwrap());
        paths.retain(|path| {
            #[cfg(test)]
            tests::at_stage(path, "deferred_cleanup");
            remove_work_dir(path).is_err()
        });
        if !paths.is_empty() {
            self.0.lock().unwrap().append(&mut paths);
        }
    }
}

struct WorkDir<'a> {
    path: PathBuf,
    deferred: &'a DeferredCleanup,
}

impl Drop for WorkDir<'_> {
    fn drop(&mut self) {
        let start = Instant::now();
        while let Err(error) = remove_work_dir(&self.path) {
            let remaining = WORKDIR_CLEANUP_RETRY.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                eprintln!(
                    "批量 AI 工作目录已延迟清理 ({}): {error}",
                    self.path.display()
                );
                self.deferred
                    .0
                    .lock()
                    .unwrap()
                    .push(std::mem::take(&mut self.path));
                return;
            }
            thread::sleep(remaining.min(WORKER_POLL));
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

fn batch_worker(job: &ArchiveAiJob, control: &Control, deferred: &DeferredCleanup) {
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        deferred.reap();
        run_archive_batch(job, control, deferred)
    }))
    .unwrap_or_else(|_| Err(worker_error("批量 AI 推理异常退出")));
    // The supervisor has drained and the workspace is removed or queued for cleanup,
    // including on unwind.
    control.publish(|| {
        let mut state = job.state.lock().unwrap();
        state.phase = match outcome {
            Ok(()) if !control.cancelled() => Phase::Completed,
            Err(error) if error.0 != CANCELLED => {
                state.error = Some(error);
                Phase::Failed
            }
            _ => {
                let mut cancelled = 0;
                for row in &mut state.rows {
                    if row.status == RowStatus::Pending {
                        let row = Arc::make_mut(row);
                        row.status = RowStatus::Cancelled;
                        row.diff_kind = DiffKind::Cancelled;
                        row.note = "已取消（未执行）".into();
                        cancelled += 1;
                    }
                }
                state.counts.cancelled = cancelled;
                Phase::Cancelled
            }
        };
        state.current = None;
        state.finished = Some(Instant::now());
    });
}

fn run_archive_batch(
    job: &ArchiveAiJob,
    control: &Control,
    deferred: &DeferredCleanup,
) -> RpcResult<()> {
    if control.cancelled() {
        return Ok(());
    }
    let tool = job.tool.recipe.as_ref().map_err(startup_error)?;
    let path = std::env::temp_dir().join(format!("jc_archive_ai_{}", job.id));
    fs::create_dir(&path)
        .map_err(|error| worker_error(format!("无法创建批量 AI 工作目录：{error}")))?;
    let root = WorkDir { path, deferred };
    let package = Path::new(
        tool["package_dir"]
            .as_str()
            .expect("frozen package directory"),
    );
    let sources =
        match ProgramSources::collect(package, &root.path.join("program"), &|| control.cancelled())
        {
            Ok(sources) => sources,
            Err(_) if control.cancelled() => return Ok(()),
            Err(error) => return Err(startup_error(format!("无法打开 AI 工具链目录：{error}"))),
        };
    let command = CommandSpec {
        package_dir: sources.path().to_owned(),
        entrypoint: tool["entrypoint"]
            .as_str()
            .expect("frozen entrypoint")
            .into(),
        mode: serde_json::from_value(tool["execution_mode"].clone())
            .expect("frozen execution mode"),
        identity: tool["execution_revision"]
            .as_str()
            .expect("frozen execution revision")
            .into(),
    };
    if let Err(error) = Supervisor::preflight_command(&command) {
        return Err(startup_error(match error {
            ArchiveRuntimeError::LaunchFailed(message) => message,
            ArchiveRuntimeError::Runtime(error) => error.to_string(),
        }));
    }

    #[cfg(test)]
    tests::at_stage(&job.run_db, "snapshot");
    let snapshots =
        core::load_archive_run_snapshots(&job.run_db, &job.run_ids, &|| control.cancelled())?;
    let mut params = tool["params"].clone();
    if let Some(threshold) = job.threshold_override {
        params["decision_threshold"] = json!(threshold);
    }
    let timeout =
        Duration::from_secs_f64(tool["timeout_seconds"].as_f64().expect("frozen timeout"));
    let source_wavs = Arc::new(
        snapshots
            .iter()
            .filter_map(|run| run.source_wav.clone())
            .collect(),
    );
    let rows = snapshots
        .iter()
        .map(|run| {
            Arc::new(ArchiveAiRow {
                accepted_at: run.accepted_at.clone(),
                sn: run.sn.clone(),
                model: run.model.clone(),
                original_judgment: run.original_judgment,
                original_ai_score: run.original_ai_score,
                ..pending_row(run.sequence, &run.run_id)
            })
        })
        .collect::<Vec<_>>();
    control.publish(|| {
        let mut state = job.state.lock().unwrap();
        state.rows.clone_from(&rows);
        state.source_wavs = Some(source_wavs);
    });

    // Drop before the package pin and workspace, even on an unexpected panic.
    let mut supervisor = OwnedSupervisor::default();
    for (i, (snapshot, mut entry)) in snapshots.iter().zip(rows).enumerate() {
        if control.cancelled() {
            break;
        }
        control.publish(|| job.state.lock().unwrap().current = Some(i));
        let row = Arc::make_mut(&mut entry);
        let started = Instant::now();
        let mut work = None;
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            #[cfg(test)]
            tests::at_stage(&job.run_db, "row");
            let plan = match core::resolve_archive_channel_plan(snapshot, job.channel) {
                Ok(plan) => plan,
                Err(reason) => {
                    row.status = RowStatus::Skipped;
                    row.note = reason.0;
                    return Ok(());
                }
            };
            row.used_channel_display
                .clone_from(&plan.used_channel_display);
            let dir = root.path.join(format!("row-{}", row.sequence));
            fs::create_dir(&dir)
                .map_err(|error| RowError::Failed(format!("无法创建试样目录：{error}")))?;
            let dir = work.insert(dir);
            let audio = snapshot
                .audio
                .as_ref()
                .expect("channel plan requires audio");
            let specimen = core::prepare_archive_specimen_wav(
                audio,
                &plan,
                &dir.join("specimen.wav"),
                &|| control.cancelled(),
            )
            .map_err(|(code, message)| {
                if code == CANCELLED {
                    RowError::Cancelled
                } else {
                    RowError::Failed(message)
                }
            })?;
            let request =
                request_payload(job, row, &specimen, &params).map_err(RowError::Failed)?;
            let response = supervisor
                .0
                .run_with_response_limit(
                    &command,
                    dir,
                    &request,
                    timeout,
                    MAX_RESPONSE_BYTES,
                    || control.cancelled(),
                )
                .map_err(|error| match error {
                    ArchiveRuntimeError::LaunchFailed(message) => RowError::Startup(message),
                    ArchiveRuntimeError::Runtime(RunError::Cancelled) => RowError::Cancelled,
                    ArchiveRuntimeError::Runtime(error) => RowError::Failed(error.to_string()),
                })?;
            settle_decision(job, row, &response).map_err(RowError::Failed)
        }));
        match outcome {
            Ok(Ok(())) => {}
            Ok(Err(RowError::Cancelled)) => break,
            Ok(Err(RowError::Startup(message))) => return Err(startup_error(message)),
            Ok(Err(RowError::Failed(message))) => {
                row.status = RowStatus::Failed;
                row.note = message;
            }
            Err(_) => {
                supervisor.drain();
                row.status = RowStatus::Failed;
                row.note = "单条推理异常退出".into();
            }
        }
        row.note = row.note.chars().take(1000).collect();
        row.duration_ms = ms(started.elapsed());
        row.diff_kind = core::classify_diff(row.status, row.original_judgment, row.new_judgment);
        // Preserve the row before any delay releasing its specimen files.
        control.publish(|| job.state.lock().unwrap().record(i, entry));
        if let Some(work) = work {
            if remove_work_dir(&work).is_err() {
                supervisor.drain();
                drop(WorkDir {
                    path: work,
                    deferred,
                });
            }
        }
    }
    Ok(())
}

enum RowError {
    Startup(String),
    Failed(String),
    Cancelled,
}

fn request_payload(
    job: &ArchiveAiJob,
    row: &ArchiveAiRow,
    specimen: &PreparedArchiveSpecimen,
    params: &Value,
) -> Result<Value, String> {
    let path = specimen
        .path
        .to_str()
        .ok_or("AI 音频路径不是有效的 Unicode")?;
    let channels: Vec<_> = (0..specimen.channel_count).collect();
    let channel_map: Vec<_> = channels
        .iter()
        .zip(&specimen.source_channels)
        .map(|(logical, source)| json!({"logical_channel":logical,"source_channel":source}))
        .collect();
    Ok(
        json!({"protocol_version":1,"request_id":format!("{}-{}", job.id, row.sequence),
        "test_run_id":row.run_id,"toolchain_id":job.tool.id,"params":params,"context":{"archive_ai":true},
        "window_info":{"final_window_offset_ms":0,"final_window_duration_ms":specimen.cropped_duration_ms},
        "segments":[{"segment_id":row.run_id,"role":"device_1","audio_path":path,"channels":channels,
            "source_channels":specimen.source_channels,"channel_map":channel_map,"sample_rate":specimen.sample_rate_hz,
            "duration_ms":specimen.cropped_duration_ms,"metadata":{
                "window_start_frame":0,"window_end_frame_exclusive":specimen.cropped_frames,
                "original_window_start_frame":specimen.original_window_start_frame,
                "original_window_end_frame_exclusive":specimen.original_window_end_frame_exclusive,
                "pcm16_sha256":specimen.pcm16_sha256}}]}),
    )
}

fn settle_decision(
    job: &ArchiveAiJob,
    row: &mut ArchiveAiRow,
    response: &Value,
) -> Result<(), String> {
    let result = response["ai_result"]
        .as_object()
        .ok_or("AI 响应缺少 ai_result 对象")?;
    let score = match result.get("score") {
        None | Some(Value::Null) => None,
        Some(value) => Some(probability(value).ok_or("AI 评分须为 0 到 1 之间的有限数字")?),
    };
    row.new_label = match result.get("ai_label") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_str().ok_or("AI 标签须为文本")?.into()),
    };
    row.new_score = score;
    let extra = if job
        .threshold_override
        .or(job.tool.default_threshold)
        .is_some()
    {
        None
    } else {
        result
            .get("extra")
            .and_then(|value| value.get("decision_threshold"))
            .or_else(|| response["extra"].get("decision_threshold"))
            .filter(|value| !value.is_null())
            .map(|value| value.as_f64().ok_or("AI 返回的判定阈值须为数字"))
            .transpose()?
    };
    let decision = core::evaluate_archive_ai_decision(
        score,
        row.new_label.as_deref(),
        job.threshold_override,
        job.tool.default_threshold,
        extra,
    )
    .map_err(|(_, message)| message)?;
    row.effective_threshold = Some(decision.effective_threshold);
    row.new_judgment = Some(decision.judgment);
    row.status = RowStatus::Ok;
    row.note = "推理完成".into();
    Ok(())
}

fn export_comparison(
    job: &ArchiveAiJob,
    target: &Path,
    format: ExportFormat,
    control: &Control,
) -> RpcResult<()> {
    #[cfg(test)]
    tests::at_stage(target, "export");
    let (rows, source_wavs) = {
        let state = job.state.lock().unwrap();
        (state.rows.clone(), state.source_wavs.clone())
    };
    // An early cancellation can precede the snapshot. Recover the protection
    // list off-thread before allowing export of those unexecuted rows.
    let source_wavs = match source_wavs {
        Some(paths) => paths,
        None => Arc::new(
            core::load_archive_run_snapshots(&job.run_db, &job.run_ids, &|| control.cancelled())?
                .into_iter()
                .filter_map(|row| row.source_wav)
                .collect(),
        ),
    };
    let rows = rows
        .iter()
        .map(|row| row.as_ref().clone())
        .collect::<Vec<_>>();
    let report = ComparisonReport {
        model_name: &job.tool.name,
        rows: &rows,
    };
    let protected = ProtectedExportPaths {
        run_db: &job.run_db,
        config_db: &job.config_db,
        source_wavs: &source_wavs,
    };
    let cancelled = || control.cancelled();
    match format {
        ExportFormat::Csv => {
            core::write_comparison_csv_atomic(target, &report, &protected, &cancelled)
        }
        ExportFormat::Xlsx => {
            core::write_comparison_xlsx_atomic(target, &report, &protected, &cancelled)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{params, Connection};
    use serde_json::json;
    use std::{
        fs,
        path::PathBuf,
        sync::{mpsc, Mutex},
        thread,
        time::Instant,
    };

    // Only interpose on worker boundaries; snapshots, WAVs, AI processes and
    // export writes otherwise use the same code as the dispatcher.
    struct Hook(PathBuf, &'static str, Box<dyn Fn() + Send + Sync>);
    static HOOKS: Mutex<Vec<Hook>> = Mutex::new(Vec::new());

    pub(super) fn at_stage(path: &Path, stage: &str) {
        let entry = {
            let mut hooks = HOOKS.lock().unwrap();
            hooks
                .iter()
                .position(|Hook(target, expected, _)| target == path && *expected == stage)
                .map(|index| hooks.swap_remove(index))
        };
        if let Some(Hook(_, _, hook)) = entry {
            hook();
        }
    }

    fn run_id(n: usize) -> String {
        format!("ARCHIVE_20261215_091204_{n:06}")
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        dir: PathBuf,
        config: PathBuf,
        runs: PathBuf,
        package: PathBuf,
    }

    impl Fixture {
        fn new(mode: &str) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let dir = temp.path().to_owned();
            let package = dir.join("package");
            fs::create_dir(&package).unwrap();
            fs::write(package.join("mock.py"), MOCK).unwrap();
            let config = dir.join("config.db");
            let conn = Connection::open(&config).unwrap();
            conn.execute_batch("CREATE TABLE managed_audio_input_table(x);
                CREATE TABLE test_config_table(config_id,config_name);
                CREATE TABLE channel_config_table(channel_config_id,config_id,channel_index);
                CREATE TABLE test_config_ai_binding_table(config_id);
                CREATE TABLE users_table(user_name,access_level,password);
                CREATE TABLE ai_toolchain_table(toolchain_id TEXT PRIMARY KEY, display_name TEXT, version TEXT,
                    execution_mode TEXT, default_timeout_ms INTEGER, enabled INTEGER, params_json TEXT,
                    entrypoint TEXT, package_dir TEXT, protocol_version INTEGER, updated_time TEXT);").unwrap();
            conn.execute("INSERT INTO ai_toolchain_table VALUES('mock','档案测试','v1',?1,1500,1,'{\"marker\":true}',?2,?3,1,'now')",
                params![mode, "python.exe -I mock.py", package.to_str().unwrap()]).unwrap();
            let data = dir.join("data");
            fs::create_dir(&data).unwrap();
            let runs = data.join("run_v2.db");
            Connection::open(&runs)
                .unwrap()
                .execute_batch(include_str!("develop_run_schema_v3.sql"))
                .unwrap();
            Self {
                _dir: temp,
                dir,
                config,
                runs,
                package,
            }
        }

        fn update(&self, sql: &str, value: &str) {
            Connection::open(&self.config)
                .unwrap()
                .execute(sql, [value])
                .unwrap();
        }

        fn seed(&self, n: usize, judgment: &str, physical: u16) -> PathBuf {
            let wav = self.dir.join(format!("source-{n}.wav"));
            let spec = jingchen_backend::wav_store::WavSpec {
                channels: 2,
                sample_rate: 1000,
                expected_frames: 8,
            };
            let mut bytes = spec.pcm16_finished_header().unwrap();
            for frame in 0..8i16 {
                for sample in [-frame, 100 + frame] {
                    bytes.extend_from_slice(&sample.to_le_bytes());
                }
            }
            fs::write(&wav, bytes).unwrap();
            let config = json!({"workorder":{"sn":format!("Unit-{n}"),"model":"Example"},
                "channel_mapping":{"schema":"audio-import-map/v2","source_channel_count":2,"assignments":[
                    {"mode":"config","channel_index":physical,"wav_channel_index":1}]}});
            let conn = Connection::open(&self.runs).unwrap();
            conn.execute("INSERT INTO run(run_id,ingress_kind,trigger_source,config_id,imported_source_identity,imported_source_path,
                imported_expected_frame_count,causal_revision,config_snapshot_json,hardware_snapshot_json,calibration_snapshot_json,
                state,judgment,judgment_source,manual_judgment_revision,judged_at,accepted_at,terminal_at,terminal_code,updated_at)
                VALUES(?1,'IMPORTED','IMPORT',1,'original','path',8,1,?2,?3,'{}','SUCCEEDED',?4,'MANUAL',1,'judged','accepted','done','OK','updated')",
                params![run_id(n), config.to_string(), r#"{"import_artifact":{"analysis_frame_range":{"start_frame":"2","end_frame":"5"}}}"#, judgment]).unwrap();
            conn.execute("INSERT INTO audio VALUES(?1,?1,?2,'IMPORTED_SOURCE','original',1,?3,'WAV_PCM',1000,2,8,8,?4,'closed','created')",
                params![format!("audio-{n}"), run_id(n), wav.to_str().unwrap(), fs::metadata(&wav).unwrap().len()]).unwrap();
            wav
        }

        fn call_as(
            &self,
            m: &mut ArchiveAiManager,
            method: &str,
            p: Value,
            auth: Option<(&str, u64)>,
            busy: bool,
        ) -> RpcResult<Value> {
            m.call(
                &format!("runs.archive_ai_{method}"),
                &p,
                &self.config,
                &self.runs,
                auth,
                busy,
            )
        }

        fn call(&self, m: &mut ArchiveAiManager, method: &str, p: Value) -> RpcResult<Value> {
            self.call_as(m, method, p, Some(("工程师", 42)), false)
        }

        fn start(&self, m: &mut ArchiveAiManager, ids: std::ops::RangeInclusive<usize>) -> Value {
            let ack = self.call(m, "start", request(ids)).unwrap();
            assert_eq!(ack["phase"], "running");
            assert_eq!(ack["toolchain_name"], "档案测试");
            ack["job_id"].clone()
        }

        fn finish(&self, m: &mut ArchiveAiManager, method: &str, p: Value) -> Value {
            wait_for(|| {
                let reply = self.call(m, method, p.clone()).unwrap();
                (!matches!(reply["phase"].as_str().unwrap(), "running" | "cancelling"))
                    .then_some(reply)
            })
        }
    }

    fn wait_for<T>(mut f: impl FnMut() -> Option<T>) -> T {
        let start = Instant::now();
        loop {
            if let Some(value) = f() {
                return value;
            }
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "worker did not settle"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn request(ids: std::ops::RangeInclusive<usize>) -> Value {
        json!({"run_ids":ids.map(run_id).collect::<Vec<_>>(), "toolchain_id":"mock", "channel_mode":"explicit_channel", "explicit_channel":4})
    }

    #[test]
    fn validates_roles_capture_toolchain_and_parameters_before_admission() {
        let f = Fixture::new("oneshot_process");
        let mut m = ArchiveAiManager::default();
        for method in [
            "picker_scope",
            "toolchains",
            "start",
            "status",
            "results",
            "cancel",
            "export_start",
            "export_status",
        ] {
            for (role, code) in [
                (None, "UNAUTHENTICATED"),
                (Some(("操作员", 42)), "FORBIDDEN"),
            ] {
                let e = f
                    .call_as(&mut m, method, json!({}), role, false)
                    .unwrap_err();
                assert_eq!(e.0, code);
                if code == "FORBIDDEN" {
                    assert_eq!(e.1, "仅管理员或工程师可执行批量 AI 模型推理");
                }
            }
        }
        assert_eq!(
            f.call_as(
                &mut m,
                "picker_scope",
                json!({}),
                Some(("管理员", 42)),
                false
            )
            .unwrap(),
            json!({"session":"42"})
        );
        assert_eq!(
            f.call(&mut m, "toolchains", json!({})).unwrap()["toolchains"][0],
            json!({"toolchain_id":"mock", "display_name":"档案测试", "version":"v1", "execution_mode":"oneshot_process", "default_timeout_ms":1500, "enabled":true, "default_threshold":null})
        );
        assert_eq!(
            f.call_as(&mut m, "start", request(1..=1), Some(("工程师", 42)), true)
                .unwrap_err()
                .0,
            "CAPTURE_BUSY"
        );
        for (key, bad) in [
            ("run_ids", json!([])),
            ("run_ids", json!(["../bad"])),
            ("run_ids", json!([run_id(1), run_id(1)])),
            (
                "run_ids",
                json!((1..=10001).map(run_id).collect::<Vec<_>>()),
            ),
            ("toolchain_id", json!("")),
            ("toolchain_id", json!("unknown")),
            ("channel_mode", json!("fake")),
            ("explicit_channel", Value::Null),
            ("explicit_channel", json!(9)),
            ("explicit_channel", json!(1.5)),
            ("threshold_override", json!(1.01)),
            ("threshold_override", json!(-0.01)),
            ("threshold_override", json!("0.9")),
        ] {
            let mut p = request(1..=1);
            p[key] = bad;
            assert_eq!(
                f.call(&mut m, "start", p).unwrap_err().0,
                "INVALID_ARGUMENT",
                "{key}"
            );
        }
        f.update("UPDATE ai_toolchain_table SET enabled=?1", "0");
        assert_eq!(
            f.call(&mut m, "start", request(1..=1)).unwrap_err().0,
            "TOOLCHAIN_DISABLED"
        );
        assert_eq!(
            f.call(&mut m, "status", json!({})).unwrap()["phase"],
            "idle"
        );
    }

    #[test]
    fn held_snapshot_does_not_hold_admission_status_cancel_or_session_handoff() {
        let f = Fixture::new("oneshot_process");
        let mut m = ArchiveAiManager::default();
        let (entered, ready) = mpsc::sync_channel(1);
        let (release, held) = mpsc::sync_channel::<()>(0);
        let held = Mutex::new(held);
        install_hook(&f.runs, "snapshot", move || {
            entered.send(()).unwrap();
            let _ = held.lock().unwrap().recv_timeout(Duration::from_secs(5));
        });
        let job = f.start(&mut m, 1..=2);
        ready.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(
            f.call(&mut m, "status", json!({"job_id":job})).unwrap()["phase"],
            "running"
        );
        assert_eq!(
            f.call(&mut m, "start", request(3..=3)).unwrap_err().0,
            "ARCHIVE_AI_BUSY"
        );
        assert_eq!(
            f.call(&mut m, "cancel", json!({"job_id":job})).unwrap()["phase"],
            "cancelling"
        );
        assert!(!m.try_shutdown(Duration::ZERO));
        release.send(()).unwrap();
        assert!(m.try_shutdown(Duration::from_secs(5)));
        let status = f.finish(&mut m, "status", json!({"job_id":job}));
        assert_eq!(
            (status["phase"].as_str(), status["cancelled_count"].as_u64()),
            (Some("cancelled"), Some(2))
        );
        let page = f
            .call(&mut m, "results", json!({"job_id":job,"filter":"error"}))
            .unwrap();
        assert_eq!(page["items"][1]["note"], "已取消（未执行）");
        let export = f
            .call(
                &mut m,
                "export_start",
                json!({"job_id":job,"format":"csv","target_path":f.dir.join("cancelled.csv")}),
            )
            .unwrap()["export_id"]
            .clone();
        assert_eq!(
            f.finish(&mut m, "export_status", json!({"export_id":export}))["phase"],
            "completed"
        );
        assert!(m.try_shutdown(Duration::from_secs(5)));
        m.revoke_session();
        assert_eq!(
            f.call_as(&mut m, "status", json!({}), Some(("管理员", 43)), false)
                .unwrap()["phase"],
            "idle"
        );
        for (method, p) in [
            ("status", json!({"job_id":job})),
            ("export_status", json!({"export_id":export})),
        ] {
            assert_eq!(
                f.call_as(&mut m, method, p, Some(("管理员", 43)), false)
                    .unwrap_err()
                    .0,
                "ARCHIVE_AI_NOT_FOUND"
            );
        }
    }

    fn install_hook(path: &Path, stage: &'static str, hook: impl Fn() + Send + Sync + 'static) {
        HOOKS
            .lock()
            .unwrap()
            .push(Hook(path.to_owned(), stage, Box::new(hook)));
    }

    const MOCK: &str = r#"
import hashlib, json, pathlib, struct, sys, time, wave

def reply(req):
    n = int(req['segments'][0]['segment_id'].split('_')[-1])
    assert req['protocol_version'] == 1 and req['toolchain_id'] == 'mock'
    s = req['segments'][0]
    w = req['window_info']
    assert s['channels'] == [0] and s['source_channels'] == [3]
    assert w['final_window_offset_ms'] == 0 and w['final_window_duration_ms'] == 3.0
    assert s['duration_ms'] == 3.0 and s['sample_rate'] == 1000
    with wave.open(s['audio_path'], 'rb') as wav:
        wav.setpos(round(w['final_window_offset_ms'] * wav.getframerate() / 1000))
        data = wav.readframes(round(w['final_window_duration_ms'] * wav.getframerate() / 1000))
        assert wav.getnchannels() == 1 and wav.getnframes() == 3
        assert struct.unpack('<hhh', data) == (102, 103, 104)
    assert s['metadata'] == dict(window_start_frame=0, window_end_frame_exclusive=3,
        original_window_start_frame=2, original_window_end_frame_exclusive=5, pcm16_sha256=hashlib.sha256(data).hexdigest())
    assert req['params']['marker'] == True
    if n == 8:
        assert req['params']['decision_threshold'] == 0.6
    else:
        assert 'decision_threshold' not in req['params']
    if n == 4:
        time.sleep(10)
    if n == 9:
        ready = pathlib.Path(s['audio_path']).with_name('ready')
        ready.touch()
        while not ready.with_name('continue').exists():
            time.sleep(0.01)
    result = dict(protocol_version=1, request_id=req['request_id'], ai_result=dict(
        score=0.48 if n == 2 else 0.74, ai_label='NG', extra=dict(decision_threshold=0.8 if n in (2, 8) else 0.6)))
    if n == 3:
        result['oversized'] = 'x' * (256 * 1024)
    if n == 5:
        result['request_id'] = 'wrong-request'
    return result

if '--response' in sys.argv:
    args = dict(zip(sys.argv[1::2], sys.argv[2::2]))
    request = json.loads(pathlib.Path(args['--request']).read_text(encoding='utf-8'))
    pathlib.Path(args['--response']).write_text(json.dumps(reply(request)), encoding='utf-8')
else:
    for line in sys.stdin:
        msg = json.loads(line)
        print(json.dumps(dict(message_type='result', request_id=msg['request_id'], response=reply(msg['request']))), flush=True)
"#;

    #[test]
    fn real_v1_modes_use_cropped_frames_score_first_and_isolate_bad_replies() {
        for mode in ["resident_process", "oneshot_process"] {
            let f = Fixture::new(mode);
            if mode == "oneshot_process" {
                fs::create_dir(f.package.join("tools")).unwrap();
                fs::copy(
                    std::env::var_os("ComSpec").unwrap(),
                    f.package.join("tools/cmd.exe"),
                )
                .unwrap();
                f.update(
                    "UPDATE ai_toolchain_table SET entrypoint=?1",
                    r".\tools\cmd.exe /d /c python.exe -I mock.py",
                );
            }
            for n in 1..=8 {
                f.seed(
                    n,
                    if n == 2 { "PASS" } else { "FAIL" },
                    if n == 6 { 0 } else { 3 },
                );
            }
            let before = fs::read(&f.runs).unwrap();
            let mut m = ArchiveAiManager::default();
            let job = f.start(&mut m, 1..=7);
            let status = f.finish(&mut m, "status", json!({"job_id":job}));
            for (k, v) in [
                ("phase", json!("completed")),
                ("completed_runs", json!(7)),
                ("succeeded_runs", json!(3)),
                ("new_ok_count", json!(2)),
                ("new_ng_count", json!(1)),
                ("ok_to_ng_count", json!(1)),
                ("ng_to_ok_count", json!(2)),
                ("failed_count", json!(3)),
                ("skipped_count", json!(1)),
                ("threshold_varies", json!(true)),
                ("effective_threshold", Value::Null),
            ] {
                assert_eq!(status[k], v, "{mode}: {status}");
            }
            assert!(!std::env::temp_dir()
                .join(format!("jc_archive_ai_{}", job.as_str().unwrap()))
                .exists());
            let page = f.call(&mut m, "results", json!({"job_id":job})).unwrap();
            let items = page["items"].as_array().unwrap();
            assert_eq!(items[0]["new_label"], "NG");
            assert_eq!(items[0]["new_judgment"], "PASS");
            assert_eq!(items[0]["effective_threshold"], 0.6);
            assert_eq!(items[1]["effective_threshold"], 0.8);
            assert!(items[2]["note"]
                .as_str()
                .unwrap()
                .contains(if mode == "resident_process" {
                    "过长"
                } else {
                    "长度"
                }));
            assert!(items[3]["note"].as_str().unwrap().contains("超时"));
            assert!(items[4]["note"].as_str().unwrap().contains("编号"));
            assert_eq!(items[5]["status"], "skipped");
            let page = f
                .call(
                    &mut m,
                    "results",
                    json!({"job_id":job,"filter":"diff","search":"eXaMpLe","limit":2}),
                )
                .unwrap();
            assert_eq!(page["filtered_total"], 3);
            assert_eq!(page["next_offset"], 2);
            assert_eq!(page["has_more"], true);
            for (filter, search, hits) in [
                ("ok_to_ng", "uNiT-2", 1),
                ("ng_to_ok", "aRcHiVe", 2),
                ("error", "", 4),
            ] {
                assert_eq!(
                    f.call(
                        &mut m,
                        "results",
                        json!({"job_id":job,"filter":filter,"search":search})
                    )
                    .unwrap()["filtered_total"],
                    hits
                );
            }
            for p in [
                json!({"job_id":job,"limit":0}),
                json!({"job_id":job,"offset":-1}),
                json!({"job_id":job,"filter":"fake"}),
                json!({"job_id":job,"search":false}),
            ] {
                assert_eq!(
                    f.call(&mut m, "results", p).unwrap_err().0,
                    "INVALID_ARGUMENT"
                );
            }
            let mut p = request(8..=8);
            p["threshold_override"] = json!(0.6);
            let ack = f.call(&mut m, "start", p).unwrap();
            assert_eq!(ack["effective_threshold_override"], 0.6);
            let overridden = f.finish(&mut m, "status", json!({"job_id":ack["job_id"]}));
            assert_eq!(overridden["threshold_is_override"], true);
            assert_eq!(overridden["new_ok_count"], 1);
            assert_eq!(fs::read(&f.runs).unwrap(), before);
        }
    }

    #[test]
    fn pagination_budgets_serialized_bytes_and_resumes_at_first_unread_row() {
        let f = Fixture::new("oneshot_process");
        for n in 1..=34 {
            f.seed(n, "FAIL", 0);
        }
        let db = Connection::open(&f.runs).unwrap();
        db.execute("UPDATE run SET config_snapshot_json=json_set(config_snapshot_json,'$.workorder.sn',?1)", ["\u{1}".repeat(25_000)]).unwrap();
        drop(db);
        let mut m = ArchiveAiManager::default();
        let job = f.start(&mut m, 1..=34);
        assert_eq!(
            f.finish(&mut m, "status", json!({"job_id":job}))["skipped_count"],
            34
        );
        let first = f
            .call(&mut m, "results", json!({"job_id":job,"limit":34}))
            .unwrap();
        let next = first["next_offset"].as_u64().unwrap();
        assert!(next > 0 && next < 34);
        assert!(serde_json::to_vec(&first).unwrap().len() <= 4 * 1024 * 1024);
        assert_eq!(first["filtered_total"], 34);
        let second = f
            .call(&mut m, "results", json!({"job_id":job,"offset":next}))
            .unwrap();
        assert_eq!(second["items"][0]["sequence"], next + 1);
        assert_eq!(second["has_more"], false);
    }

    #[test]
    fn cancellation_of_inflight_batch_preserves_finished_rows() {
        let f = Fixture::new("resident_process");
        for n in [7, 4, 8] {
            f.seed(n, "FAIL", 3);
        }
        let mut m = ArchiveAiManager::default();
        let mut p = request(1..=1);
        p["run_ids"] = json!([run_id(7), run_id(4), run_id(8)]);
        let job = f.call(&mut m, "start", p).unwrap()["job_id"].clone();
        wait_for(|| {
            let status = f.call(&mut m, "status", json!({"job_id":job})).unwrap();
            (status["current_run_id"] == run_id(4)
                && status["current_sn"] == "Unit-4"
                && status["succeeded_runs"] == 1)
                .then_some(())
        });
        assert_eq!(
            f.call(&mut m, "cancel", json!({"job_id":job})).unwrap()["phase"],
            "cancelling"
        );
        let status = f.finish(&mut m, "status", json!({"job_id":job}));
        assert_eq!(
            (
                status["phase"].as_str(),
                status["completed_runs"].as_u64(),
                status["cancelled_count"].as_u64()
            ),
            (Some("cancelled"), Some(1), Some(2))
        );
        let p = f.call(&mut m, "results", json!({"job_id":job})).unwrap();
        assert_eq!(p["items"][0]["status"], "ok");
        assert_eq!(p["items"][2]["status"], "cancelled");
    }

    #[test]
    fn diff_results_include_only_judgment_flips() {
        let f = Fixture::new("resident_process");
        for (n, judgment) in [(1, "FAIL"), (2, "PASS"), (7, "FAIL")] {
            f.seed(n, judgment, 3);
        }
        Connection::open(&f.runs).unwrap().execute(
            "UPDATE run SET judgment=NULL, judgment_source='NONE', manual_judgment_revision=NULL, judged_at=NULL WHERE run_id=?1",
            [run_id(7)],
        ).unwrap();
        let mut m = ArchiveAiManager::default();
        let mut p = request(1..=1);
        p["run_ids"] = json!([run_id(1), run_id(2), run_id(7)]);
        let job = f.call(&mut m, "start", p).unwrap()["job_id"].clone();
        let status = f.finish(&mut m, "status", json!({"job_id":job}));
        let all = f
            .call(&mut m, "results", json!({"job_id":job,"filter":"all"}))
            .unwrap();
        assert_eq!(all["filtered_total"], 3);
        assert_eq!(all["items"][2]["diff_kind"], "unjudged_to_decided");
        let diff = f
            .call(&mut m, "results", json!({"job_id":job,"filter":"diff"}))
            .unwrap();
        let flips =
            status["ok_to_ng_count"].as_u64().unwrap() + status["ng_to_ok_count"].as_u64().unwrap();
        assert_eq!(diff["filtered_total"], flips);
        let items = diff["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["diff_kind"], "ng_to_ok");
        assert_eq!(items[1]["diff_kind"], "ok_to_ng");
    }

    #[test]
    fn persistent_specimen_lock_does_not_block_settlement_or_shutdown() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

        let f = Fixture::new("resident_process");
        f.seed(9, "FAIL", 3);
        f.update(
            "UPDATE ai_toolchain_table SET default_timeout_ms=?1",
            "10000",
        );
        let mut m = ArchiveAiManager::default();
        for cancel in [true, false] {
            let job = f.start(&mut m, 9..=9);
            let root =
                std::env::temp_dir().join(format!("jc_archive_ai_{}", job.as_str().unwrap()));
            let row = root.join("row-1");
            // The external handle is acquired once the child has read the WAV.
            // Declare it after the manager so a failed assertion releases it before Drop.
            let lock = wait_for(|| {
                row.join("ready").exists().then(|| {
                    fs::OpenOptions::new()
                        .read(true)
                        .share_mode(FILE_SHARE_READ)
                        .open(row.join("specimen.wav"))
                        .unwrap()
                })
            });
            let began = Instant::now();
            if cancel {
                assert_eq!(
                    f.call(&mut m, "cancel", json!({"job_id":job})).unwrap()["phase"],
                    "cancelling"
                );
                assert!(
                    m.try_shutdown(Duration::from_secs(2)),
                    "external lock prevented cancellation drain"
                );
            } else {
                fs::write(row.join("continue"), []).unwrap();
            }
            let status = f.finish(&mut m, "status", json!({"job_id":job}));
            assert!(began.elapsed() < Duration::from_secs(3));
            assert_eq!(
                status["phase"],
                if cancel { "cancelled" } else { "completed" }
            );
            assert!(m.try_shutdown(Duration::from_secs(1)));
            assert!(row.join("specimen.wav").exists());
            if cancel {
                m.shutdown(); // even explicit shutdown must not wait for the external handle
                assert!(root.exists());
            }
            drop(lock);
            if cancel {
                let dispatcher = thread::current().id();
                let (entered, reaping) = mpsc::channel();
                let (release, resume) = mpsc::channel();
                let resume = Mutex::new(resume);
                install_hook(&root, "deferred_cleanup", move || {
                    let current = thread::current().id();
                    entered.send(current).unwrap();
                    if current != dispatcher {
                        let _ = resume.lock().unwrap().recv_timeout(Duration::from_secs(5));
                    }
                });

                assert_eq!(
                    f.call(&mut m, "status", json!({})).unwrap()["phase"],
                    "idle"
                );
                assert!(root.exists(), "status performed deferred deletion");
                assert!(m.try_shutdown(Duration::ZERO));
                assert!(root.exists(), "try_shutdown performed deferred deletion");

                let next = f.start(&mut m, 10..=10);
                assert_ne!(
                    reaping.recv_timeout(Duration::from_secs(3)).unwrap(),
                    dispatcher
                );
                let began = Instant::now();
                assert_eq!(
                    f.call(&mut m, "status", json!({"job_id":next})).unwrap()["phase"],
                    "running"
                );
                assert_eq!(
                    f.call(&mut m, "cancel", json!({"job_id":next})).unwrap()["phase"],
                    "cancelling"
                );
                assert!(!m.try_shutdown(Duration::from_millis(25)));
                assert!(
                    began.elapsed() < Duration::from_secs(2),
                    "deferred deletion stalled the dispatcher"
                );
                assert!(root.exists(), "cleanup should still be blocked");
                release.send(()).unwrap();
                assert!(m.try_shutdown(Duration::from_secs(2)));
                assert_eq!(
                    f.finish(&mut m, "status", json!({"job_id":next}))["phase"],
                    "cancelled"
                );
            } else {
                m.shutdown();
            }
            assert!(
                !root.exists(),
                "deferred cleanup did not remove {}",
                root.display()
            );
        }
    }

    #[test]
    fn preflight_rejects_an_os_unlaunchable_pe_even_if_all_rows_skip() {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetBinaryTypeW;

        let f = Fixture::new("oneshot_process");
        f.seed(1, "FAIL", 0);
        let mut image = fs::read(std::env::var_os("ComSpec").unwrap()).unwrap();
        let pe = u32::from_le_bytes(image[0x3c..0x40].try_into().unwrap()) as usize;
        assert_eq!(&image[pe..pe + 4], b"PE\0\0");
        // PE32 and PE32+ both place Subsystem 68 bytes into the optional header.
        let subsystem = pe + 24 + 68;
        image[subsystem..subsystem + 2].copy_from_slice(&u16::MAX.to_le_bytes());
        let bad = f.package.join("bad-subsystem.exe");
        fs::write(&bad, image).unwrap();
        let wide = bad.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
        let mut binary_type = 0;
        assert_ne!(
            unsafe { GetBinaryTypeW(wide.as_ptr(), &mut binary_type) },
            0
        );
        assert!(matches!(binary_type, 0 | 6)); // the previous preflight would accept it
        f.update(
            "UPDATE ai_toolchain_table SET entrypoint=?1",
            r".\bad-subsystem.exe",
        );
        let mut m = ArchiveAiManager::default();
        let job = f.start(&mut m, 1..=1);
        let status = f.finish(&mut m, "status", json!({"job_id":job}));
        assert_eq!(status["phase"], "failed", "{status}");
        assert_eq!(status["fatal_error"]["code"], "ARCHIVE_AI_STARTUP_FAILED");
        assert_eq!(status["completed_runs"], 0);
    }

    #[test]
    fn startup_preflight_and_worker_panics_always_settle() {
        let f = Fixture::new("oneshot_process");
        f.seed(1, "FAIL", 0); // skips if stage A is incorrectly deferred
        let mut m = ArchiveAiManager::default();
        fs::write(f.package.join("invalid.exe"), b"not a Windows image").unwrap();
        for entry in ["missing.exe", r".\invalid.exe", "python.exe -I mock.py"] {
            f.update("UPDATE ai_toolchain_table SET entrypoint=?1", entry);
            if entry.starts_with("python") {
                f.update(
                    "UPDATE ai_toolchain_table SET package_dir=?1",
                    f.dir.join("missing-directory").to_str().unwrap(),
                );
            }
            let job = f.start(&mut m, 1..=1);
            let status = f.finish(&mut m, "status", json!({"job_id":job}));
            assert_eq!(status["phase"], "failed", "{entry}: {status}");
            assert_eq!(status["fatal_error"]["code"], "ARCHIVE_AI_STARTUP_FAILED");
            assert_eq!(status["completed_runs"], 0);
            assert_eq!(
                f.call(
                    &mut m,
                    "export_start",
                    json!({"job_id":job,"format":"csv","target_path":f.dir.join("r.csv")})
                )
                .unwrap_err()
                .0,
                "INVALID_ARGUMENT"
            );
        }
        f.update(
            "UPDATE ai_toolchain_table SET package_dir=?1",
            f.package.to_str().unwrap(),
        );
        f.seed(7, "FAIL", 3);
        let launcher = f.package.join("gone.exe");
        fs::copy(std::env::var_os("ComSpec").unwrap(), &launcher).unwrap();
        f.update("UPDATE ai_toolchain_table SET entrypoint=?1", r".\gone.exe");
        install_hook(&f.runs, "row", move || fs::remove_file(&launcher).unwrap());
        let job = f.start(&mut m, 7..=7);
        assert_eq!(
            f.finish(&mut m, "status", json!({"job_id":job}))["fatal_error"]["code"],
            "ARCHIVE_AI_STARTUP_FAILED"
        );
        f.update(
            "UPDATE ai_toolchain_table SET entrypoint=?1",
            "python.exe -I mock.py",
        );
        install_hook(&f.runs, "snapshot", || panic!("outer injection"));
        let job = f.start(&mut m, 7..=7);
        assert_eq!(
            f.finish(&mut m, "status", json!({"job_id":job}))["phase"],
            "failed"
        );
        assert!(!std::env::temp_dir()
            .join(format!("jc_archive_ai_{}", job.as_str().unwrap()))
            .exists());
        install_hook(&f.runs, "row", || panic!("row injection"));
        let job = f.start(&mut m, 6..=7);
        let status = f.finish(&mut m, "status", json!({"job_id":job}));
        assert_eq!(
            (
                status["phase"].as_str(),
                status["failed_count"].as_u64(),
                status["succeeded_runs"].as_u64()
            ),
            (Some("completed"), Some(1), Some(1))
        );
        assert_eq!(
            f.call(&mut m, "results", json!({"job_id":job})).unwrap()["items"][0]["note"],
            "单条推理异常退出"
        );
        let target = f.dir.join("panic.csv");
        install_hook(&target, "export", || panic!("export injection"));
        let export = f
            .call(
                &mut m,
                "export_start",
                json!({"job_id":job,"format":"csv","target_path":target}),
            )
            .unwrap()["export_id"]
            .clone();
        let status = f.finish(&mut m, "export_status", json!({"export_id":export}));
        assert_eq!(status["phase"], "failed");
        assert!(status["fatal_error"].is_object());
        assert!(!target.exists());
    }

    #[test]
    fn direct_exports_are_session_owned_atomic_and_leave_results_on_failure() {
        let f = Fixture::new("oneshot_process");
        let wav = f.seed(7, "FAIL", 3);
        let mut m = ArchiveAiManager::default();
        let job = f.start(&mut m, 7..=7);
        assert_eq!(
            f.finish(&mut m, "status", json!({"job_id":job}))["succeeded_runs"],
            1
        );
        let results = f.call(&mut m, "results", json!({"job_id":job})).unwrap();
        let export = |m: &mut ArchiveAiManager, target: &Path, format| match f.call(
            m,
            "export_start",
            json!({"job_id":job,"format":format,"target_path":target,"session":"42"}),
        ) {
            Ok(ack) => {
                assert_eq!(ack["phase"], "running");
                let status = f.finish(m, "export_status", json!({"export_id":ack["export_id"]}));
                if status["phase"] == "completed" {
                    assert_eq!(status["target_path"], json!(target));
                    assert_eq!(status["format"], format);
                    Ok(())
                } else {
                    Err(status["fatal_error"]["code"].as_str().unwrap().to_owned())
                }
            }
            Err((code, _)) => Err(code.to_owned()),
        };
        let csv = f.dir.join("report.csv");
        assert_eq!(
            f.call(
                &mut m,
                "export_start",
                json!({"job_id":job,"format":"csv","target_path":csv,"session":"41"})
            )
            .unwrap_err()
            .0,
            "AUTH_SESSION_CHANGED"
        );
        export(&mut m, &csv, "csv").unwrap();
        assert!(fs::read_to_string(&csv)
            .unwrap()
            .starts_with("\u{feff}序号,运行编号"));
        let xlsx = f.dir.join("report.xlsx");
        export(&mut m, &xlsx, "xlsx").unwrap();
        assert!(zip::ZipArchive::new(fs::File::open(xlsx).unwrap())
            .unwrap()
            .by_name("xl/worksheets/sheet2.xml")
            .is_ok());
        let artifacts = f.runs.parent().unwrap().join("run_results");
        fs::create_dir(&artifacts).unwrap();
        let artifact = artifacts.join("artifact.csv");
        fs::write(&artifact, b"archive bytes").unwrap();
        assert_eq!(
            export(&mut m, &artifact, "csv").unwrap_err(),
            "EXPORT_DESTINATION_CONFLICT"
        );
        assert_eq!(fs::read(artifact).unwrap(), b"archive bytes");
        let audio_alias = f.dir.join("audio-alias.csv");
        fs::hard_link(&wav, &audio_alias).unwrap();
        assert_eq!(
            export(&mut m, &audio_alias, "csv").unwrap_err(),
            "EXPORT_DESTINATION_CONFLICT"
        );
        assert_eq!(
            export(&mut m, &f.dir.join("wrong.txt"), "csv").unwrap_err(),
            "INVALID_ARGUMENT"
        );
        use std::os::windows::fs::OpenOptionsExt;
        let original = fs::read(&csv).unwrap();
        let _lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&csv)
            .unwrap();
        assert_eq!(export(&mut m, &csv, "csv").unwrap_err(), "EXPORT_IO_FAILED");
        assert_eq!(fs::read(&csv).unwrap(), original);
        assert_eq!(
            f.call(&mut m, "results", json!({"job_id":job})).unwrap(),
            results
        );
    }
}
