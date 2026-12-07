//! A session-owned microphone measurement and its explicit save operation.

use std::fs::{File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use jingchen_backend::cpal_input::{HostKind, InputConfig};
use jingchen_backend::mic_calibration::{
    self, MeasureError, Measurement, Phase, Progress, Reference,
};
use serde_json::{json, Value};
use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

use crate::hardware_assets::{self, CalibrationTarget};
use crate::runtime_resources::{RuntimeResources, Work};
use crate::test_run_plan::DEFAULT_CAPTURE_BUFFER_LIMITS;
use crate::{auth, database, device_write_guard, import_audio_rpc, DeviceWriteGate};

#[cfg(feature = "production-audio")]
#[path = "develop_mic_calibration.rs"]
mod develop;

type RpcError = (&'static str, String);

#[derive(Default)]
pub(crate) struct CalibrationJobs {
    current: Option<Arc<Job>>,
    worker: Option<JoinHandle<()>>,
}

#[derive(PartialEq, Eq)]
struct Request {
    id: String,
    hardware_id: i64,
    channel_index: u16,
    reference: Reference,
    target: RequestTarget,
}

#[derive(PartialEq, Eq)]
enum RequestTarget {
    Legacy,
    #[cfg(feature = "production-audio")]
    Managed(develop::Revisions),
}

impl Request {
    fn parse(params: &Value) -> Result<Self, RpcError> {
        let hardware_id = params["hardware_id"]
            .as_i64()
            .filter(|id| (1..=(1_i64 << 53) - 1).contains(id))
            .ok_or(("INVALID_ARGUMENT", "输入硬件 ID 无效".into()))?;
        Self::parse_target(params, hardware_id, RequestTarget::Legacy)
    }

    fn parse_target(
        params: &Value,
        hardware_id: i64,
        target: RequestTarget,
    ) -> Result<Self, RpcError> {
        let id = job_id(&params["job_id"])?.to_owned();
        let channel_index = params["channel_index"]
            .as_u64()
            .and_then(|index| u16::try_from(index).ok())
            .ok_or(("INVALID_ARGUMENT", "校准通道无效".into()))?;
        let reference = match params["reference_db"].as_u64() {
            Some(94) => Reference::Db94,
            Some(114) => Reference::Db114,
            _ => return Err(("INVALID_ARGUMENT", "请选择 94 或 114 dB 标准声压".into())),
        };
        Ok(Self {
            id,
            hardware_id,
            channel_index,
            reference,
            target,
        })
    }

    fn reference_db(&self) -> u16 {
        match self.reference {
            Reference::Db94 => 94,
            Reference::Db114 => 114,
        }
    }
}

struct Job {
    epoch: u64,
    request: Request,
    cancel: Arc<AtomicBool>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    progress: Option<Progress>,
    outcome: Option<Outcome>,
    #[cfg(feature = "production-audio")]
    display: develop::CalibrationDisplay,
    #[cfg(feature = "production-audio")]
    v_peak: Option<f64>,
}

enum Outcome {
    Measured(Reading, Box<SaveTarget>),
    Saved(Reading, Option<Value>),
    SaveUncertain(Reading, RpcError),
    Failed(RpcError),
    Cancelled,
}

struct Reading {
    measurement: Measurement,
    value: ReadingValue,
}

enum ReadingValue {
    Deviation(String),
    #[cfg(feature = "production-audio")]
    Correction(develop::Correction),
}

enum SaveTarget {
    Legacy(LegacyTarget),
    #[cfg(feature = "production-audio")]
    Managed(develop::SaveTarget),
}

struct LegacyTarget {
    path: PathBuf,
    _database: File,
    target: CalibrationTarget,
}

impl CalibrationJobs {
    pub(crate) fn start(
        &mut self,
        epoch: u64,
        path: &Path,
        params: &Value,
        resources: &Arc<RuntimeResources>,
        before_capture: impl FnOnce() -> Result<(), RpcError>,
    ) -> Result<Value, RpcError> {
        let request = Request::parse(params)?;
        let path = path.to_owned();
        self.launch(epoch, request, resources, before_capture, move |job| {
            job.measure(&path)
        })
    }

    #[cfg(feature = "production-audio")]
    pub(crate) fn start_develop(
        &mut self,
        epoch: u64,
        path: &Path,
        data: &Path,
        params: &Value,
        resources: &Arc<RuntimeResources>,
    ) -> Result<Value, RpcError> {
        let request = develop::parse(params)?;
        let path = path.to_owned();
        let data = data.to_owned();
        let fleet = resources.resident_sources();
        self.launch(
            epoch,
            request,
            resources,
            || Ok(()),
            move |job| develop::measure(job, &path, &data, &fleet),
        )
    }

    fn launch(
        &mut self,
        epoch: u64,
        request: Request,
        resources: &Arc<RuntimeResources>,
        before_capture: impl FnOnce() -> Result<(), RpcError>,
        measure: impl FnOnce(&Job) -> Outcome + Send + 'static,
    ) -> Result<Value, RpcError> {
        self.reap();
        if let Some(current) = self.same_job(epoch, Some(&request.id)) {
            if current.request == request {
                return Ok(current.snapshot());
            }
            return Err((
                "CALIBRATION_CHANGED",
                "录音校准编号已用于另一测量请求".into(),
            ));
        }
        if self.worker.is_some() {
            return Err(("CALIBRATION_BUSY", "录音校准正在进行或释放设备".into()));
        }
        before_capture()?;
        let lease = resources.begin(Work::Capture)?;
        let job = Arc::new(Job {
            epoch,
            request,
            cancel: Arc::new(AtomicBool::new(false)),
            state: Mutex::new(State::default()),
        });
        let worker_job = Arc::clone(&job);
        let worker = thread::Builder::new()
            .name("mic-calibration".into())
            .spawn(move || {
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| measure(&worker_job)))
                        .unwrap_or_else(|_| {
                            Outcome::Failed((
                                "CALIBRATION_CAPTURE_FAILED",
                                "录音校准线程异常终止".into(),
                            ))
                        });
                // Terminal results are visible only after the operation's audio
                // and storage admission leases have been returned.
                drop(lease);
                let mut state = worker_job.lock();
                let result = if worker_job.cancel.load(Ordering::Acquire)
                    && matches!(&result, Outcome::Measured(..))
                {
                    Outcome::Cancelled
                } else {
                    result
                };
                state.outcome = Some(result);
            })
            .map_err(|error| {
                (
                    "CALIBRATION_CAPTURE_FAILED",
                    format!("无法启动校准采集线程：{error}"),
                )
            })?;
        self.worker = Some(worker);
        let snapshot = job.snapshot();
        self.current = Some(job);
        Ok(snapshot)
    }

    pub(crate) fn status(&self, epoch: u64, params: &Value) -> Result<Value, RpcError> {
        let id = params.get("job_id").map(job_id).transpose()?;
        Ok(self
            .same_job(epoch, id)
            .map_or_else(idle_snapshot, |job| job.snapshot()))
    }

    pub(crate) fn cancel(&self, epoch: u64, params: &Value) -> Result<Value, RpcError> {
        let job = self.exact_job(epoch, params)?;
        job.cancel.store(true, Ordering::Release);
        {
            let mut state = job.lock();
            if matches!(&state.outcome, Some(Outcome::Measured(..))) {
                state.outcome = Some(Outcome::Cancelled);
            }
        }
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
        }
        Ok(job.snapshot())
    }

    pub(crate) fn apply(
        &self,
        epoch: u64,
        params: &Value,
        resources: &Arc<RuntimeResources>,
        gate: &Mutex<DeviceWriteGate>,
    ) -> Result<Value, RpcError> {
        let job = self.exact_job(epoch, params)?;
        let mut state = job.lock();
        let (reading, target) = match &state.outcome {
            Some(Outcome::Measured(reading, target)) => (reading, target),
            Some(Outcome::Saved(..) | Outcome::SaveUncertain(..)) => {
                return Ok(state.snapshot(&job.request, false));
            }
            _ => return Err(("CALIBRATION_NOT_READY", "没有可保存的录音校准结果".into())),
        };
        let _lease = resources.begin(match target.as_ref() {
            SaveTarget::Legacy(_) => Work::CalibrationSave,
            #[cfg(feature = "production-audio")]
            SaveTarget::Managed(_) => Work::DeviceChange,
        })?;
        let _session = device_write_guard(gate, epoch)?;
        let result = match (target.as_ref(), &reading.value) {
            (SaveTarget::Legacy(target), ReadingValue::Deviation(deviation)) => {
                let fingerprint = auth::device_binding_fingerprint()
                    .map_err(|error| ("AUTH_DEVICE_ERROR", error))?;
                let mut conn = database::open_device_settings(&target.path, false)
                    .map_err(|error| ("DATABASE_ERROR", error))?;
                hardware_assets::save_measured_calibration(
                    &mut conn,
                    &target.target,
                    &fingerprint,
                    deviation,
                )
                .map(|_| None)
            }
            #[cfg(feature = "production-audio")]
            (SaveTarget::Managed(target), ReadingValue::Correction(correction)) => {
                target.save(correction.correction_db).map(Some)
            }
            #[cfg(feature = "production-audio")]
            _ => return Err(("CALIBRATION_CHANGED", "校准结果与保存目标不匹配".into())),
        };
        let saved = match result {
            Ok(asset) => Ok(asset),
            Err(error @ ("COMMIT_UNCERTAIN" | "MANAGED_INPUT_COMMIT_UNCERTAIN", _)) => Err(error),
            Err(
                error @ (
                    "STALE_CALIBRATION_TARGET"
                    | "HARDWARE_REBIND_REQUIRED"
                    | "INVALID_CALIBRATION_MAPPING"
                    | "MANAGED_INPUT_STALE"
                    | "NATIVE_BINDING_STALE",
                    _,
                ),
            ) => {
                state.outcome = Some(Outcome::Failed(error));
                return Ok(state.snapshot(&job.request, false));
            }
            Err(error) => return Err(error),
        };
        let Some(Outcome::Measured(reading, _)) = state.outcome.take() else {
            unreachable!("the measured reading is locked until save returns");
        };
        state.outcome = Some(match saved {
            Ok(asset) => Outcome::Saved(reading, asset),
            Err(error) => Outcome::SaveUncertain(reading, error),
        });
        Ok(state.snapshot(&job.request, false))
    }

    pub(crate) fn revoke(&mut self) {
        if let Some(job) = self.current.take() {
            job.cancel.store(true, Ordering::Release);
            if let Some(worker) = &self.worker {
                worker.thread().unpark();
            }
        }
        self.reap();
    }

    pub(crate) fn try_shutdown(&mut self, timeout: Duration) -> bool {
        self.revoke();
        let started = Instant::now();
        while self.worker.is_some() {
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return false;
            }
            thread::sleep(remaining.min(Duration::from_millis(10)));
            self.reap();
        }
        true
    }

    pub(crate) fn drain_on_disconnect(&mut self) {
        self.revoke();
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
            let _ = self
                .worker
                .take()
                .expect("finished calibration worker")
                .join();
        }
    }

    fn same_job(&self, epoch: u64, id: Option<&str>) -> Option<&Job> {
        self.current
            .as_deref()
            .filter(|job| job.epoch == epoch && id.is_none_or(|id| job.request.id == id))
    }

    fn exact_job(&self, epoch: u64, params: &Value) -> Result<&Job, RpcError> {
        let id = job_id(&params["job_id"])?;
        self.same_job(epoch, Some(id)).ok_or((
            "CALIBRATION_CHANGED",
            "录音校准任务已变化，请核对状态".into(),
        ))
    }
}

impl Job {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn snapshot(&self) -> Value {
        self.lock()
            .snapshot(&self.request, self.cancel.load(Ordering::Acquire))
    }

    fn measure(&self, path: &Path) -> Outcome {
        if self.cancel.load(Ordering::Acquire) {
            return Outcome::Cancelled;
        }
        let (target, config) = match prepare(path, &self.request) {
            Ok(prepared) => prepared,
            Err(error) => return Outcome::Failed(error),
        };
        match mic_calibration::measure(
            &config,
            target.target.physical_index,
            self.request.reference,
            &self.cancel,
            |progress| self.lock().progress = Some(progress),
        ) {
            Ok(measurement) => {
                let deviation = measurement.deviation_pa_per_v.to_string();
                Outcome::Measured(
                    Reading {
                        measurement,
                        value: ReadingValue::Deviation(deviation),
                    },
                    Box::new(SaveTarget::Legacy(target)),
                )
            }
            Err(error) => measurement_failed(error),
        }
    }
}

impl State {
    fn snapshot(&self, request: &Request, stopping: bool) -> Value {
        let (phase, reading, error) = match &self.outcome {
            Some(Outcome::Measured(reading, _)) => ("measured", Some(reading), None),
            Some(Outcome::Saved(reading, _)) => ("saved", Some(reading), None),
            Some(Outcome::SaveUncertain(reading, error)) => {
                ("save_uncertain", Some(reading), Some(error))
            }
            Some(Outcome::Failed(error)) => ("failed", None, Some(error)),
            Some(Outcome::Cancelled) => ("cancelled", None, None),
            None if stopping => ("closing", None, None),
            None => (
                match self.progress.as_ref().map(|progress| &progress.phase) {
                    Some(Phase::Capturing) => "recording",
                    Some(Phase::Closing) => "closing",
                    Some(Phase::Opening) | None => "preparing",
                },
                None,
                None,
            ),
        };
        let frames = reading
            .map(|reading| reading.measurement.received_frames)
            .or_else(|| {
                self.progress
                    .as_ref()
                    .map(|progress| progress.received_frames)
            })
            .unwrap_or(0);
        let target = reading
            .map(|reading| reading.measurement.target_frames)
            .or_else(|| {
                self.progress
                    .as_ref()
                    .map(|progress| progress.target_frames)
            })
            .unwrap_or(0);
        let deviation = reading.and_then(|reading| match &reading.value {
            ReadingValue::Deviation(value) => Some(value.as_str()),
            #[cfg(feature = "production-audio")]
            ReadingValue::Correction(_) => None,
        });
        let mut snapshot = json!({
            "phase":phase, "job_id":request.id, "hardware_id":request.hardware_id,
            "channel_index":request.channel_index, "reference_db":request.reference_db(),
            "captured_frames":frames, "target_frames":target,
            "deviation_pa_per_v":deviation,
            "rms":reading.map(|reading| reading.measurement.rms),
            "window_start_frame":reading.map(|reading| reading.measurement.window_start_frame),
            "window_end_frame":reading.map(|reading| reading.measurement.window_end_frame),
            "error":error.map(|(code, message)| json!({"code":code,"message":message})),
        });
        if let Some(Outcome::Saved(_, Some(asset))) = &self.outcome {
            snapshot["managed_input"] = asset.clone();
        }
        #[cfg(feature = "production-audio")]
        if let RequestTarget::Managed(revisions) = &request.target {
            let correction = reading.and_then(|reading| match &reading.value {
                ReadingValue::Correction(correction) => Some(correction),
                ReadingValue::Deviation(_) => None,
            });
            snapshot["hardware_id"] = json!(request.hardware_id.to_string());
            snapshot["expected_hardware_revision"] = json!(revisions.hardware.to_string());
            snapshot["expected_calibration_revision"] = json!(revisions.calibration.to_string());
            snapshot["expected_binding_revision"] = json!(revisions.binding.to_string());
            snapshot["correction_db"] = json!(correction.map(|value| value.correction_db));
            snapshot["measured_dbfs"] = json!(correction.map(|value| value.measured_dbfs));
            snapshot["weighting"] = json!(revisions.weighting.as_str());
            snapshot["v_peak"] = json!(self.v_peak);
            let envelope: Vec<Value> = self
                .display
                .envelope
                .iter()
                .map(|bin| match bin {
                    Some([min, max]) => json!({"min": min, "max": max}),
                    None => json!({"min": null, "max": null}),
                })
                .collect();
            snapshot["envelope"] = Value::Array(envelope);
            snapshot["live_rms"] = json!(self.display.live_rms);
            return snapshot;
        }
        snapshot
    }
}

fn measurement_failed(error: MeasureError) -> Outcome {
    match error {
        MeasureError::Cancelled => Outcome::Cancelled,
        MeasureError::Capture(detail) => Outcome::Failed(("CALIBRATION_CAPTURE_FAILED", detail)),
        MeasureError::Signal(detail) => Outcome::Failed(("CALIBRATION_SIGNAL_INVALID", detail)),
    }
}

fn pin_database(path: &Path) -> Result<(PathBuf, File), RpcError> {
    let path = path
        .canonicalize()
        .map_err(|error| ("DATABASE_ERROR", format!("无法定位校准数据库：{error}")))?;
    let database = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(&path)
        .map_err(|error| {
            (
                "DATABASE_ERROR",
                format!("无法保留校准使用的数据库：{error}"),
            )
        })?;
    Ok((path, database))
}

fn prepare(path: &Path, request: &Request) -> Result<(LegacyTarget, InputConfig), RpcError> {
    let (path, database) = pin_database(path)?;
    let mut conn =
        database::open_device_settings(&path, true).map_err(|error| ("DATABASE_ERROR", error))?;
    let fingerprint =
        auth::device_binding_fingerprint().map_err(|error| ("AUTH_DEVICE_ERROR", error))?;
    let target = hardware_assets::calibration_target(
        &mut conn,
        request.hardware_id,
        request.channel_index,
        &fingerprint,
    )?;
    let host = match target.hostapi.as_str() {
        "Windows WASAPI" => HostKind::Wasapi,
        "ASIO" => HostKind::Asio,
        _ => {
            return Err((
                "HARDWARE_MISMATCH",
                "录音校准需要本机 WASAPI 或 ASIO 输入".into(),
            ))
        }
    };
    let input = InputConfig {
        dyblue: None,
        host,
        device_id: target.device_id.clone(),
        sample_rate: target.sample_rate,
        channels: target.channels,
        channel_scales_v: vec![1.0; usize::from(target.channels)],
        max_callback_frames: DEFAULT_CAPTURE_BUFFER_LIMITS.max_callback_frames,
        queue_capacity: DEFAULT_CAPTURE_BUFFER_LIMITS.queue_capacity,
    };
    Ok((
        LegacyTarget {
            path,
            _database: database,
            target,
        },
        input,
    ))
}

fn idle_snapshot() -> Value {
    json!({
        "phase":"idle", "job_id":null, "hardware_id":null, "channel_index":null, "reference_db":null,
        "captured_frames":0, "target_frames":0, "deviation_pa_per_v":null, "rms":null,
        "window_start_frame":null, "window_end_frame":null, "error":null,
    })
}

fn job_id(value: &Value) -> Result<&str, RpcError> {
    let id = import_audio_rpc::identifier(value, "录音校准任务编号无效")?;
    if id.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return Err(("INVALID_ARGUMENT", "录音校准任务编号无效".into()));
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    const REQUEST: &str = "9e13ad98c420446f9210a0af1b2a6307";
    const OTHER: &str = "317f21d168e44d8dbe23cd344da6dd50";

    fn request() -> Value {
        json!({"job_id":REQUEST, "hardware_id":1, "channel_index":5, "reference_db":114})
    }

    #[test]
    fn calibration_shares_capture_admission_and_exposes_no_unstarted_job() {
        let directory = tempfile::tempdir().unwrap();
        let absent = directory.path().join("absent.sqlite");
        let resources = Arc::new(RuntimeResources::default());
        let mut jobs = CalibrationJobs::default();
        let recording = resources.begin(Work::Capture).unwrap();
        let error = jobs
            .start(2, &absent, &request(), &resources, || Ok(()))
            .unwrap_err();
        assert_eq!(error.0, "CAPTURE_BUSY");
        assert_eq!(jobs.status(2, &json!({})).unwrap()["phase"], "idle");
        drop(recording);
        let stop_pending = jobs
            .start(2, &absent, &request(), &resources, || {
                Err(("PLAYBACK_STOPPING", "等待释放".into()))
            })
            .unwrap_err();
        assert_eq!(stop_pending.0, "PLAYBACK_STOPPING");
        assert!(!resources.capture_active());
        assert_eq!(jobs.status(2, &json!({})).unwrap()["phase"], "idle");
    }

    #[test]
    fn failed_preparation_releases_admission_and_job_identity_is_session_owned() {
        let directory = tempfile::tempdir().unwrap();
        let absent = directory.path().join("absent.sqlite");
        let resources = Arc::new(RuntimeResources::default());
        let mut jobs = CalibrationJobs::default();
        jobs.start(2, &absent, &request(), &resources, || Ok(()))
            .unwrap();
        let exact = json!({"job_id":REQUEST});
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let status = jobs.status(2, &exact).unwrap();
            if status["phase"] == "failed" {
                assert_eq!(status["error"]["code"], "DATABASE_ERROR");
                assert_eq!(status["deviation_pa_per_v"], Value::Null);
                assert!(status.get("weighting").is_none());
                assert!(status.get("v_peak").is_none());
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        assert!(!resources.capture_active());
        assert_eq!(
            jobs.status(2, &json!({"job_id":OTHER})).unwrap()["phase"],
            "idle"
        );
        assert_eq!(jobs.status(3, &exact).unwrap()["phase"], "idle");
        assert_eq!(jobs.cancel(3, &exact).unwrap_err().0, "CALIBRATION_CHANGED");
        assert_eq!(
            jobs.start(2, &absent, &request(), &resources, || panic!(
                "replayed measurement"
            ))
            .unwrap()["phase"],
            "failed"
        );
        let mut reused = request();
        reused["channel_index"] = json!(1);
        assert_eq!(
            jobs.start(2, &absent, &reused, &resources, || unreachable!())
                .unwrap_err()
                .0,
            "CALIBRATION_CHANGED"
        );
        assert!(jobs.try_shutdown(Duration::from_secs(1)));
        assert_eq!(jobs.status(2, &exact).unwrap()["phase"], "idle");
    }

    #[test]
    fn calibration_connections_bound_waits_on_a_legacy_database_lock() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("hardware.sqlite");
        let old_client = rusqlite::Connection::open(&path).unwrap();
        old_client
            .execute_batch("CREATE TABLE fixture (value INTEGER); INSERT INTO fixture VALUES(17);")
            .unwrap();
        let read = database::open_device_settings(&path, true).unwrap();
        let write = database::open_device_settings(&path, false).unwrap();
        for conn in [&read, &write] {
            let milliseconds: i64 = conn
                .pragma_query_value(None, "busy_timeout", |row| row.get(0))
                .unwrap();
            assert_eq!(milliseconds, 75);
        }
        old_client.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let read_error = read
            .query_row("SELECT value FROM fixture", [], |row| row.get::<_, i64>(0))
            .unwrap_err();
        let write_error = write.execute_batch("BEGIN IMMEDIATE").unwrap_err();
        for error in [read_error, write_error] {
            assert_eq!(
                error.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy)
            );
        }
    }
}
