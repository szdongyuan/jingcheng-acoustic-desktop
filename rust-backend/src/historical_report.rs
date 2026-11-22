//! A session owns one cancellable report and its private result database.

mod export;
mod query;
mod results;
mod statistics;

use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Condvar, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use std::{
    fs,
    io::{BufWriter, Write},
};

use jingchen_backend::export::ExportControl;
use jingchen_backend::record_analysis::archive_metrics::{self, ArchiveMeasurements};
use jingchen_backend::record_analysis::AnalysisError;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tempfile::{NamedTempFile, TempDir};

use crate::runtime_resources::{lower_current_thread_priority, RuntimeResources, Work};
use crate::DeviceWriteGate;

type RpcError = (&'static str, String);

#[derive(Default)]
pub(crate) struct HistoricalReports {
    job: Option<Arc<Job>>,
    worker: Option<JoinHandle<()>>,
}

impl HistoricalReports {
    pub(crate) fn start(
        &mut self,
        epoch: u64,
        params: &Value,
        database: &Path,
        resources: &Arc<RuntimeResources>,
    ) -> Result<Value, RpcError> {
        let request_id = request_id(params)?;
        let filters = filters(params)?;
        if let Some(job) = self
            .job
            .as_ref()
            .filter(|job| job.epoch == epoch && job.request_id == request_id)
        {
            if filters != job.filters {
                return Err((
                    "REPORT_REQUEST_CONFLICT",
                    "此统计请求已用于其他筛选条件".into(),
                ));
            }
            return Ok(job.status());
        }
        self.reap();
        if self.worker.is_some() {
            return Err(("REPORT_BUSY", "已有统计任务，请在任务结束后重试".into()));
        }
        if resources.capture_active() {
            return Err(("CAPTURE_BUSY", "录音完成后可开始历史统计".into()));
        }
        let job = Arc::new(Job::new(epoch, request_id, filters));
        let task = Arc::clone(&job);
        let previous = self.job.take();
        let database = database.to_path_buf();
        let resources = Arc::clone(resources);
        let worker = thread::Builder::new()
            .name("historical-report".into())
            .spawn(move || {
                lower_current_thread_priority();
                drop(previous);
                let result = std::panic::catch_unwind(|| generate(&task, &database, &resources));
                let mut state = task.state.lock().unwrap_or_else(|error| error.into_inner());
                state.phase = if task.stop.load(Ordering::Acquire) || resources.capture_active() {
                    Phase::Cancelled
                } else {
                    match result {
                        Ok(Ok(report)) => Phase::Complete(Arc::new(report)),
                        Ok(Err(message)) => Phase::Failed(message),
                        Err(_) => Phase::Failed("历史统计任务异常终止".into()),
                    }
                };
            })
            .map_err(|error| ("REPORT_ERROR", format!("无法启动统计任务：{error}")))?;
        self.worker = Some(worker);
        self.job = Some(Arc::clone(&job));
        Ok(job.status())
    }

    fn job(&self, epoch: u64, params: &Value) -> Result<&Arc<Job>, RpcError> {
        let request_id = request_id(params)?;
        self.job
            .as_ref()
            .filter(|job| job.epoch == epoch && job.request_id == request_id)
            .ok_or(("REPORT_NOT_FOUND", "当前会话没有此统计任务".into()))
    }

    pub(crate) fn status(
        &self,
        epoch: u64,
        params: &Value,
        cancel: bool,
    ) -> Result<Value, RpcError> {
        let job = self.job(epoch, params)?;
        if cancel {
            job.stop.store(true, Ordering::Release);
        }
        Ok(job.status())
    }

    pub(crate) fn completed(&self, epoch: u64, params: &Value) -> Result<ReportResult, RpcError> {
        let job = self.job(epoch, params)?;
        let state = job.state.lock().unwrap_or_else(|error| error.into_inner());
        let Phase::Complete(report) = &state.phase else {
            return Err(("REPORT_NOT_READY", "统计结果尚不可用".into()));
        };
        Ok(ReportResult {
            job: Arc::clone(job),
            report: Arc::clone(report),
        })
    }

    /// Stop long file work immediately. Wait only while a live database
    /// snapshot is being handed off to the private report database.
    pub(crate) fn yield_for_capture(&self, timeout: Duration) -> Result<(), RpcError> {
        let Some(job) = self.job.as_ref() else {
            return Ok(());
        };
        let state = job.state.lock().unwrap_or_else(|error| error.into_inner());
        if !matches!(state.phase, Phase::Running) {
            return Ok(());
        }
        job.stop.store(true, Ordering::Release);
        let (state, _) = job
            .changed
            .wait_timeout_while(state, timeout, |state| state.snapshot)
            .unwrap_or_else(|error| error.into_inner());
        if state.snapshot {
            return Err((
                "REPORT_YIELD_PENDING",
                "正在结束历史统计的数据库读取，请稍后开始录音".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn revoke(&mut self) {
        if let Some(job) = self.job.take() {
            job.stop.store(true, Ordering::Release);
            job.revoked.store(true, Ordering::Release);
        }
        self.reap();
    }

    pub(crate) fn try_shutdown(&mut self) -> bool {
        self.revoke();
        self.worker.is_none()
    }

    pub(crate) fn disconnect(&mut self) {
        self.revoke();
        // This worker can only read business data and holds no capture or
        // publication authority. Avoid waiting on a disconnected WAV path.
        self.worker.take();
    }

    fn reap(&mut self) {
        if self.worker.as_ref().is_some_and(JoinHandle::is_finished) {
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }
}

struct Job {
    epoch: u64,
    request_id: String,
    filters: Value,
    stop: AtomicBool,
    revoked: AtomicBool,
    state: Mutex<State>,
    changed: Condvar,
}

struct State {
    phase: Phase,
    processed: u64,
    total: Option<u64>,
    message: &'static str,
    snapshot: bool,
}

enum Phase {
    Running,
    Complete(Arc<Completed>),
    Failed(String),
    Cancelled,
}

impl Job {
    fn new(epoch: u64, request_id: &str, filters: Value) -> Self {
        Self {
            epoch,
            request_id: request_id.into(),
            filters,
            stop: AtomicBool::new(false),
            revoked: AtomicBool::new(false),
            state: Mutex::new(State {
                phase: Phase::Running,
                processed: 0,
                total: None,
                message: "正在读取符合条件的历史记录",
                snapshot: false,
            }),
            changed: Condvar::new(),
        }
    }

    fn status(&self) -> Value {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let (phase, message) = match &state.phase {
            Phase::Running => ("running", state.message),
            Phase::Complete(_) => ("complete", ""),
            Phase::Failed(message) => ("failed", message.as_str()),
            Phase::Cancelled => ("cancelled", "统计已取消"),
        };
        let mut response = json!({"request_id":self.request_id,"phase":phase,"processed":state.processed,"total":state.total,"message":message});
        if let Phase::Complete(report) = &state.phase {
            response["report"] = report.summary.clone();
        }
        response
    }

    fn progress(&self, processed: u64, total: Option<u64>, message: &'static str) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.processed = processed;
        state.total = total;
        state.message = message;
    }

    fn begin_snapshot(&self) -> Result<Snapshot<'_>, String> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        check_cancelled(&|| self.stop.load(Ordering::Acquire))?;
        state.snapshot = true;
        Ok(Snapshot(self))
    }
}

struct Snapshot<'a>(&'a Job);

impl Drop for Snapshot<'_> {
    fn drop(&mut self) {
        let mut state = self
            .0
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.snapshot = false;
        self.0.changed.notify_all();
    }
}

struct Completed {
    _directory: TempDir,
    path: PathBuf,
    summary: Value,
}

pub(crate) struct ReportResult {
    job: Arc<Job>,
    report: Arc<Completed>,
}

impl ReportResult {
    pub(crate) fn page(
        &self,
        params: &Value,
        resources: &RuntimeResources,
    ) -> Result<Value, RpcError> {
        let cancelled = || self.job.revoked.load(Ordering::Acquire) || resources.capture_active();
        let db = self.open().map_err(report_error)?;
        results::page(&db, params, &cancelled).map_err(report_error)
    }

    fn open(&self) -> Result<Connection, String> {
        Connection::open_with_flags(
            &self.report.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|error| format!("无法读取统计结果：{error}"))
    }

    pub(crate) fn save(
        &self,
        target: &Path,
        control: &ExportControl,
        resources: &Arc<RuntimeResources>,
        gate: &Mutex<DeviceWriteGate>,
    ) -> Result<Value, RpcError> {
        let cancelled = || {
            control.is_cancelled()
                || self.job.revoked.load(Ordering::Acquire)
                || resources.capture_active()
        };
        check_cancelled(&cancelled).map_err(report_error)?;
        let html = report_target(target)?;
        let csv = html.with_extension("csv");
        let parent = html.parent().expect("report_target verifies the parent");
        no_existing_target(&html)?;
        no_existing_target(&csv)?;
        let db = self.open().map_err(report_error)?;
        let mut html_temp = NamedTempFile::new_in(parent).map_err(output_error)?;
        let mut csv_temp = NamedTempFile::new_in(parent).map_err(output_error)?;
        self.write_files(&db, &mut html_temp, &mut csv_temp, &cancelled)?;
        check_cancelled(&cancelled).map_err(report_error)?;
        html_temp.as_file().sync_all().map_err(output_error)?;
        check_cancelled(&cancelled).map_err(report_error)?;
        csv_temp.as_file().sync_all().map_err(output_error)?;

        no_existing_target(&html)?;
        no_existing_target(&csv)?;
        let result = control.commit(|| {
            {
                let _session = crate::device_write_guard(gate, self.job.epoch)
                    .map_err(|(_, message)| message)?;
                check_cancelled(&cancelled)?;
            }
            // Both destinations must be new names. No business files or rows
            // can be replaced, and rename must not hold recording's leases.
            csv_temp
                .persist_noclobber(&csv)
                .map_err(|error| format!("无法发布 CSV 明细：{}", error.error))?;
            html_temp.persist_noclobber(&html).map_err(|error| {
                format!(
                    "HTML 发布失败（{}），CSV 明细已保留在 {}",
                    error.error,
                    csv.display()
                )
            })?;
            Ok(())
        });
        result.map_err(report_error)?;
        Ok(json!({"cancelled":false,"html_path":html,"csv_path":csv}))
    }

    fn write_files(
        &self,
        db: &Connection,
        html: &mut NamedTempFile,
        csv: &mut NamedTempFile,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), RpcError> {
        let mut out = BufWriter::new(csv.as_file_mut());
        export::write_csv_header(&mut out).map_err(output_error)?;
        results::visit_rows(db, results::RowKind::All, cancelled, |row| {
            export::write_csv_row(&mut out, &row).map_err(|error| error.to_string())
        })
        .map_err(report_error)?;
        out.flush().map_err(output_error)?;

        let mut out = BufWriter::new(html.as_file_mut());
        export::write_html_header(&mut out, &self.report.summary, &self.job.filters)
            .map_err(output_error)?;
        for (row_kind, html_kind) in [
            (results::RowKind::Failure, export::HtmlDetailKind::Failure),
            (results::RowKind::Outlier, export::HtmlDetailKind::Outlier),
        ] {
            let mut table =
                export::write_html_detail_start(&mut out, html_kind).map_err(output_error)?;
            results::visit_rows(db, row_kind, cancelled, |row| {
                table.write_row(&row).map_err(|error| error.to_string())
            })
            .map_err(report_error)?;
            table.finish().map_err(output_error)?;
        }
        export::write_html_footer(&mut out).map_err(output_error)?;
        out.flush().map_err(output_error)
    }
}

fn report_target(path: &Path) -> Result<PathBuf, RpcError> {
    let invalid = || ("INVALID_ARGUMENT", "请选择有效的 .html 目标文件".into());
    if !path.is_absolute()
        || !path
            .extension()
            .and_then(|value| value.to_str())
            .is_some_and(|value| value.eq_ignore_ascii_case("html"))
    {
        return Err(invalid());
    }
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|value| {
            !value
                .chars()
                .any(|character| character.is_control() || r#"<>:"/\|?*"#.contains(character))
        })
        .ok_or_else(invalid)?;
    let parent = path
        .parent()
        .ok_or_else(invalid)?
        .canonicalize()
        .map_err(output_error)?;
    if !parent.is_dir() {
        return Err(invalid());
    }
    Ok(parent.join(name))
}

fn no_existing_target(path: &Path) -> Result<(), RpcError> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(_) => Err((
            "REPORT_TARGET_EXISTS",
            format!("{} 已存在，请选择新的报告文件名", path.display()),
        )),
        Err(error) => Err(output_error(error)),
    }
}

fn output_error(error: std::io::Error) -> RpcError {
    ("REPORT_EXPORT_ERROR", format!("无法写入统计报告：{error}"))
}

pub(crate) fn model_page(
    database: &Path,
    params: &Value,
    resources: &Arc<RuntimeResources>,
) -> Result<Value, RpcError> {
    let _lease = resources.begin(Work::DatabaseRead)?;
    let deadline = std::time::Instant::now() + Duration::from_millis(150);
    let db = crate::database::open_report_source(
        database,
        Arc::new(move || std::time::Instant::now() >= deadline),
    )
    .map_err(report_error)?;
    query::models(&db, params).map_err(report_error)
}

fn generate(
    job: &Arc<Job>,
    database: &Path,
    resources: &Arc<RuntimeResources>,
) -> Result<Completed, String> {
    let live_job = Arc::clone(job);
    let live_resources = Arc::clone(resources);
    let cancelled: query::CancelCheck =
        Arc::new(move || live_job.stop.load(Ordering::Acquire) || live_resources.capture_active());
    check_cancelled(&*cancelled)?;
    let database = database
        .canonicalize()
        .map_err(|error| format!("无法定位录音数据库：{error}"))?;
    let directory = tempfile::Builder::new()
        .prefix("jingchen-statistics-")
        .tempdir()
        .map_err(|error| format!("无法创建临时统计目录：{error}"))?;
    let path = directory.path().join("results.db");
    let mut store =
        Connection::open(&path).map_err(|error| format!("无法创建统计存储：{error}"))?;
    let store_cancellation = Arc::clone(&cancelled);
    store.progress_handler(5_000, Some(move || store_cancellation()));
    store
        .execute_batch("PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;")
        .map_err(|error| error.to_string())?;
    let (total, source) = {
        let _snapshot = job.begin_snapshot()?;
        let _lease = resources
            .begin(Work::DatabaseRead)
            .map_err(|(_, message)| message)?;
        query::snapshot(
            &database,
            &mut store,
            &job.filters,
            Arc::clone(&cancelled),
            |count| {
                job.progress(count, None, "正在读取符合条件的历史记录");
            },
        )?
    };
    results::initialize(&store)?;
    let mut sequence = 0;
    let mut processed = 0;
    let mut legacy_calibration_records = 0;
    job.progress(0, Some(total), "正在计算 WAV 指标");
    let legacy_root = crate::database::configured_base_directory();
    while let Some(input) = query::input_after(&store, sequence)? {
        check_cancelled(&*cancelled)?;
        sequence = input.sequence;
        let measurement = measure_input(
            &store,
            &source,
            &database,
            &legacy_root,
            &input,
            Arc::clone(&cancelled),
        );
        check_cancelled(&*cancelled)?;
        match measurement {
            Ok((metrics, legacy_calibration)) => {
                legacy_calibration_records += u64::from(legacy_calibration);
                results::append(&mut store, sequence, metrics)?;
            }
            Err(message) => results::append_issue(&store, sequence, false, &message)?,
        }
        processed += 1;
        job.progress(processed, Some(total), "正在计算 WAV 指标");
    }
    job.progress(processed, Some(total), "正在汇总分布和离群记录");
    let generated_at: String = store
        .query_row(
            "SELECT strftime('%Y-%m-%d %H:%M:%S','now','+8 hours')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    let mut summary = results::summarize(&mut store, &job.filters, &generated_at, &*cancelled)?;
    summary["legacy_calibration_records"] = json!(legacy_calibration_records);
    Ok(Completed {
        _directory: directory,
        path,
        summary,
    })
}

fn measure_input(
    store: &Connection,
    source: &Connection,
    database: &Path,
    legacy_root: &Path,
    input: &query::Input,
    cancel: query::CancelCheck,
) -> Result<(ArchiveMeasurements, bool), String> {
    let cancelled = move || cancel();
    if let Some(metrics) = archive_metrics::measure_native_archive(
        database,
        &input.audio_data_id,
        &input.file_path,
        cancelled.clone(),
    )
    .map_err(|error| error.to_string())?
    {
        return Ok((metrics, false));
    }
    if input.config_too_large {
        return Err("录音配置快照超过 8 MiB".into());
    }
    let config: Value = input
        .config_content
        .as_ref()
        .and_then(|content| serde_json::from_str(content).ok())
        .filter(Value::is_object)
        .ok_or("旧录音缺少有效的配置快照")?;
    if input.file_path.is_empty() {
        return Err("WAV 文件路径缺失".into());
    }
    let path = legacy_root.join(&input.file_path);
    let sample_rate = u32::try_from(input.sample_rate)
        .ok()
        .filter(|&rate| rate > 0)
        .ok_or("入库的 WAV 采样率无效")?;
    let hardware_id = &config["input_hardware_device_id"];
    let hardware_id = hardware_id
        .as_i64()
        .or_else(|| hardware_id.as_str()?.trim().parse().ok());
    let calibration = query::calibration(store, hardware_id)?;
    let verify = || match query::verify_input(source, input) {
        Ok(true) => Ok(()),
        Ok(false) => Err(AnalysisError::Unavailable(
            "旧 WAV 打开后发现入库路径或配置已变化",
        )),
        Err(_) => Err(AnalysisError::Unavailable("无法复核旧 WAV 的入库快照")),
    };
    let metrics = archive_metrics::measure_legacy_archive(
        &path,
        sample_rate,
        &config,
        &calibration,
        verify,
        cancelled,
    )
    .map_err(|error: AnalysisError| error.to_string())?;
    let used_calibration = metrics.used_calibration(&calibration);
    Ok((metrics, used_calibration))
}

pub(crate) fn request_id(params: &Value) -> Result<&str, RpcError> {
    params["request_id"]
        .as_str()
        .filter(|id| id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or(("INVALID_ARGUMENT", "统计请求编号无效".into()))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Filters {
    #[serde(default)]
    product_models: Vec<String>,
    start_time: Option<String>,
    end_time: Option<String>,
    barcode: Option<String>,
    #[serde(default)]
    barcode_regex: bool,
    labels: Vec<Label>,
}

#[derive(Deserialize, Serialize)]
enum Label {
    #[serde(rename = "OK")]
    Ok,
    #[serde(rename = "NG")]
    Ng,
    #[serde(rename = "not_labeled")]
    Unlabelled,
}

fn filters(params: &Value) -> Result<Value, RpcError> {
    let filters: Filters = serde_json::from_value(params["filters"].clone())
        .map_err(|_| ("INVALID_ARGUMENT", "统计筛选条件无效".into()))?;
    if matches!((&filters.start_time, &filters.end_time), (Some(start), Some(end)) if start > end) {
        return Err(("INVALID_ARGUMENT", "开始时间不能晚于结束时间".into()));
    }
    Ok(json!(filters))
}

fn check_cancelled(cancelled: &dyn Fn() -> bool) -> Result<(), String> {
    if cancelled() {
        return Err("统计已取消".into());
    }
    Ok(())
}

fn report_error(message: String) -> RpcError {
    ("REPORT_ERROR", message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_fences_live_snapshot_and_takes_database_admission() {
        let job = Arc::new(Job::new(7, "0123456789abcdef0123456789abcdef", json!({})));
        let resources = Arc::new(RuntimeResources::default());
        let worker_job = Arc::clone(&job);
        let worker_resources = Arc::clone(&resources);
        let (ready, started) = std::sync::mpsc::sync_channel(0);
        let worker = thread::spawn(move || {
            let _snapshot = worker_job.begin_snapshot().unwrap();
            let _read = worker_resources.begin(Work::DatabaseRead).unwrap();
            ready.send(()).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(1);
            while !worker_job.stop.load(Ordering::Acquire) {
                assert!(std::time::Instant::now() < deadline);
                thread::yield_now();
            }
        });
        started.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(resources.begin(Work::Capture).is_err());
        let reports = HistoricalReports {
            job: Some(job.clone()),
            worker: Some(worker),
        };
        reports
            .yield_for_capture(Duration::from_millis(150))
            .unwrap();
        let _capture = resources.begin(Work::Capture).unwrap();
        assert!(job.begin_snapshot().is_err());
        reports.worker.unwrap().join().unwrap();
    }
}
