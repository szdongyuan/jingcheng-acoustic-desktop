//! One background initial analysis of a sealed develop recording. Capture can
//! preempt the worker at a cancellation boundary without giving up its WAV.

use crate::develop_ai_analysis::{self, DevelopAiRunner};
use crate::develop_analysis_artifacts;
use crate::develop_analysis_result;
use crate::develop_analysis_store::{
    check_initial_analysis_input, next_automatic_initial_analysis, AnalysisFailure, AnalysisPhase,
    AnalysisStore, AnalysisTerminal, AutomaticInitialAnalysis, InitialAttempt,
    IMPORTED_INGRESS_SCHEMA, MANUAL_INGRESS_SCHEMA,
};
use crate::develop_capture_recovery_rpc::{open_analysis_capture, AnalysisCaptureInput};
use crate::develop_import_analysis::{self, VerifiedImportInput};
use crate::develop_run_judgment::{develop_run_id, develop_uuid};
use crate::runtime_resources::{BackgroundIo, RuntimeResources, Work};
use crate::{try_device_write_gate, DeviceWriteGate};
use jingchen_backend::develop_analysis_inputs::FrozenDevelopAnalysis;
use jingchen_backend::develop_goldens::DevelopGoldens;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

type Result<T> = std::result::Result<T, (&'static str, String)>;
const RECENT_FINISHED_ANALYSES: usize = 24;
const MAX_CONCURRENT_ANALYSES: usize = 6;
const MAX_ARCHIVED_DETAIL_BYTES: usize = 4096;

#[derive(Default)]
pub(crate) struct AnalysisJobs {
    jobs: Vec<Job>,
    ai: Arc<DevelopAiRunner>,
    finished: VecDeque<FinishedJob>,
    wake_handle: crate::WakeHandle,
}

#[derive(Clone, Copy)]
pub(crate) enum AnalysisMode {
    Manual,
    Factory,
    Automatic,
    Imported,
}

enum PreparedInitialAnalysis {
    Captured {
        source: AnalysisCaptureInput,
        frozen: FrozenDevelopAnalysis,
    },
    Imported(VerifiedImportInput),
}

#[derive(Clone, Copy)]
pub(crate) struct AnalysisInputPaths<'a> {
    pub(crate) configuration: &'a Path,
    pub(crate) runs: &'a Path,
}

/// A wake-up is only a hint. The actual queue is derived from the immutable run
/// and registered audio, so a restart before the first attempt can rediscover it.
/// The background lookup never takes a lease that can reject a capture.
#[derive(Default)]
pub(crate) struct InitialAnalysisDispatch {
    session: Option<u64>,
    pending: bool,
    rescan: bool,
    after: Option<(String, String)>,
    retry_at: Option<Instant>,
    lookup: Option<Receiver<Result<Option<AutomaticInitialAnalysis>>>>,
    candidate: Option<AutomaticInitialAnalysis>,
    wake_handle: crate::WakeHandle,
}

impl InitialAnalysisDispatch {
    pub(crate) fn set_wake_handle(&mut self, wake_handle: crate::WakeHandle) {
        self.wake_handle = wake_handle;
    }

    pub(crate) fn set_session(&mut self, session: Option<u64>) {
        let wake_handle = self.wake_handle.clone();
        *self = Self {
            session,
            pending: session.is_some(),
            wake_handle,
            ..Self::default()
        };
    }

    pub(crate) fn schedule_lookup(&mut self, session: u64) {
        if self.session == Some(session) {
            self.rescan |= self.pending;
            self.pending = true;
        }
    }

    pub(crate) fn pending(&self) -> bool {
        self.pending
    }

    pub(crate) fn advance(
        &mut self,
        jobs: &mut AnalysisJobs,
        paths: AnalysisInputPaths<'_>,
        gate: &Arc<Mutex<DeviceWriteGate>>,
        resources: &Arc<RuntimeResources>,
    ) {
        let Some(session) = self.session.filter(|_| self.pending) else {
            return;
        };
        if jobs.in_flight_count() >= MAX_CONCURRENT_ANALYSES
            || self.retry_at.is_some_and(|when| Instant::now() < when)
        {
            return;
        }
        if let Some(lookup) = &self.lookup {
            let reply = match lookup.try_recv() {
                Ok(reply) => reply,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => Err(worker_error("分析候选读取线程异常退出")),
            };
            self.lookup = None;
            match reply {
                Ok(Some(candidate)) => self.candidate = Some(candidate),
                Ok(None) => {
                    self.after = None;
                    self.pending = std::mem::take(&mut self.rescan);
                    return;
                }
                Err(_) => {
                    self.retry_at = Some(Instant::now() + Duration::from_secs(1));
                    return;
                }
            }
        }
        if let Some(candidate) = self.candidate.take() {
            let params = json!({"run_id":candidate.run_id, "audio_id":candidate.audio_id});
            let mode = if candidate.imported { AnalysisMode::Imported } else { AnalysisMode::Automatic };
            match jobs.start(
                paths,
                &params,
                session,
                Arc::clone(gate),
                resources,
                mode,
            ) {
                Ok(_) => self.after = Some((candidate.accepted_at, candidate.run_id)),
                Err(_) => {
                    self.candidate = Some(candidate);
                    self.retry_at = Some(Instant::now() + Duration::from_secs(1));
                }
            }
            return;
        }
        let path = paths.runs.to_path_buf();
        let after = self.after.clone();
        let wake = self.wake_handle.clone();
        let (send, receive) = mpsc::sync_channel(1);
        if thread::Builder::new()
            .name("develop-analysis-lookup".into())
            .spawn(move || {
                let _background = BackgroundIo::enter();
                let reply = path.try_exists().map_err(worker_error).and_then(|exists| {
                    if !exists {
                        return Ok(None);
                    }
                    next_automatic_initial_analysis(
                        &path,
                        after.as_ref().map(|(at, run)| (at.as_str(), run.as_str())),
                    )
                });
                let _ = send.send(reply);
                wake.wake();
            })
            .is_ok()
        {
            self.lookup = Some(receive);
        } else {
            self.retry_at = Some(Instant::now() + Duration::from_secs(1));
        }
    }
}

struct Job {
    session: u64,
    mode: AnalysisMode,
    run_id: String,
    audio_id: String,
    attempt_id: String,
    control: Arc<Control>,
    worker: JoinHandle<()>,
}

struct Control {
    canceled: AtomicBool,
    attempt_registered: AtomicBool,
    status: Mutex<Status>,
}

struct Status {
    phase: &'static str,
    revision: Option<i64>,
    judgment: Option<&'static str>,
    detail: Option<String>,
}

struct FinishedJob {
    session: u64,
    run_id: String,
    audio_id: String,
    attempt_id: String,
    status: Status,
}

impl FinishedJob {
    fn snapshot(job: &Job) -> Result<Self> {
        if !job.worker.is_finished() {
            return Err(("ANALYSIS_BUSY", "已有一条录音分析正在运行".into()));
        }
        let status = job.control.status.lock().map_err(worker_error)?;
        let terminal_or_unknown = matches!(
            status.phase,
            "succeeded" | "no_result" | "failed" | "canceled" | "interrupted" | "commit_pending"
        );
        let detail = if terminal_or_unknown {
            status.detail.as_deref().map(bounded_detail)
        } else {
            Some(format!(
                "分析线程已退出，原结果待核对（此前阶段：{}）",
                status.phase
            ))
        };
        Ok(Self {
            session: job.session,
            run_id: job.run_id.clone(),
            audio_id: job.audio_id.clone(),
            attempt_id: job.attempt_id.clone(),
            status: Status {
                phase: if terminal_or_unknown {
                    status.phase
                } else {
                    "outcome_unknown"
                },
                revision: status.revision,
                judgment: if terminal_or_unknown {
                    status.judgment
                } else {
                    None
                },
                detail,
            },
        })
    }

    fn value(&self) -> Value {
        status_value(&self.run_id, &self.audio_id, &self.attempt_id, &self.status)
    }
}

fn bounded_detail(detail: &str) -> String {
    let mut end = detail.len().min(MAX_ARCHIVED_DETAIL_BYTES);
    while !detail.is_char_boundary(end) {
        end -= 1;
    }
    let mut result = detail[..end].to_owned();
    if end != detail.len() {
        result.push('…');
    }
    result
}

fn status_value(run_id: &str, audio_id: &str, attempt_id: &str, status: &Status) -> Value {
    json!({
        "run_id":run_id, "audio_id":audio_id, "attempt_id":attempt_id,
        "phase":status.phase, "causal_revision":status.revision.map(|revision|revision.to_string()),
        "judgment":status.judgment, "detail":status.detail,
    })
}

impl Control {
    fn update(&self, update: impl FnOnce(&mut Status)) {
        let mut status = self
            .status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        update(&mut status);
    }
}

struct Committer<'a> {
    control: &'a Control,
    resources: &'a Arc<RuntimeResources>,
    work: Work,
    session_gate: &'a Mutex<DeviceWriteGate>,
    session: u64,
}

impl Committer<'_> {
    fn write<T>(
        &self,
        live_session: bool,
        canceled: &impl Fn() -> bool,
        mut action: impl FnMut() -> Result<T>,
    ) -> Result<T> {
        let mut delay_ms = 25;
        let mut uncertain = false;
        loop {
            let before_commit = || {
                if live_session && !uncertain && canceled() {
                    Err(("ANALYSIS_ADMISSION_CANCELED", "分析已让出录音资源".into()))
                } else {
                    Ok(())
                }
            };
            before_commit()?;
            let result = (|| {
                let _storage = self.resources.begin(self.work)?;
                let _session = if live_session && !uncertain {
                    let guard = try_device_write_gate(self.session_gate)?;
                    if guard.session_generation != self.session {
                        return Err(("AUTH_SESSION_CHANGED", "分析会话已变化".into()));
                    }
                    Some(guard)
                } else {
                    None
                };
                before_commit()?;
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(&mut action)).unwrap_or_else(
                    |_| {
                        Err((
                            "ANALYSIS_STORE_COMMIT_UNCERTAIN",
                            "分析登记异常，正在核对原提交".into(),
                        ))
                    },
                )
            })();
            match result {
                Err((
                    code @ ("ANALYSIS_STORE_COMMIT_UNCERTAIN"
                    | "ANALYSIS_STORE_DATABASE"
                    | "BACKEND_BUSY"
                    | "STORAGE_BUSY"
                    | "CAPTURE_BUSY"),
                    detail,
                )) => {
                    if code == "ANALYSIS_STORE_COMMIT_UNCERTAIN" {
                        uncertain = true;
                        self.control
                            .attempt_registered
                            .store(true, Ordering::Release);
                    }
                    self.control.update(|status| {
                        status.phase = "commit_pending";
                        status.detail = Some(detail);
                    });
                    thread::sleep(Duration::from_millis(delay_ms));
                    delay_ms = (delay_ms * 2).min(500);
                }
                result => return result,
            }
        }
    }
}

fn live_status(job: &Job) -> Result<Value> {
    if job.worker.is_finished() {
        return Ok(FinishedJob::snapshot(job)?.value());
    }
    let status = job.control.status.lock().map_err(worker_error)?;
    Ok(status_value(
        &job.run_id,
        &job.audio_id,
        &job.attempt_id,
        &status,
    ))
}

impl AnalysisJobs {
    pub(crate) fn set_wake_handle(&mut self, wake_handle: crate::WakeHandle) {
        self.wake_handle = wake_handle;
    }

    pub(crate) fn reap(&mut self) {
        let _ = self.reap_finished();
    }

    fn reap_finished(&mut self) -> Result<()> {
        let jobs = std::mem::take(&mut self.jobs);
        let mut active = Vec::with_capacity(jobs.len());
        for job in jobs {
            if job.worker.is_finished() {
                let snapshot = FinishedJob::snapshot(&job)?;
                let _ = job.worker.join();
                self.remember_finished(snapshot);
            } else {
                active.push(job);
            }
        }
        self.jobs = active;
        Ok(())
    }

    pub(crate) fn start(
        &mut self,
        paths: AnalysisInputPaths<'_>,
        params: &Value,
        session: u64,
        session_gate: Arc<Mutex<DeviceWriteGate>>,
        resources: &Arc<RuntimeResources>,
        mode: AnalysisMode,
    ) -> Result<Value> {
        let run_id = run_identifier(&params["run_id"])?;
        let audio_id = identifier(&params["audio_id"])?;
        if let Some(existing) = self
            .jobs
            .iter()
            .rev()
            .find(|job| job.run_id == run_id && job.audio_id == audio_id)
        {
            if existing.session == session
                && (!existing.worker.is_finished()
                    || existing.control.attempt_registered.load(Ordering::Acquire))
            {
                return live_status(existing);
            }
            if !existing.worker.is_finished() {
                return Err(("ANALYSIS_BUSY", "该录音已有分析正在运行".into()));
            }
        }
        self.reap_finished()?;
        if self.jobs.len() >= MAX_CONCURRENT_ANALYSES {
            return Err(("ANALYSIS_BUSY", "并发录音分析已达上限，请稍后再试".into()));
        }
        let capture_generation = resources.capture_generation();
        if capture_generation & 1 != 0 && !matches!(mode, AnalysisMode::Factory | AnalysisMode::Automatic) {
            return Err(("CAPTURE_BUSY", "录音保存后可以开始分析".into()));
        }
        let attempt_id = crate::develop_capture_rpc::new_uuid()?;
        let control = Arc::new(Control {
            canceled: AtomicBool::new(false),
            attempt_registered: AtomicBool::new(false),
            status: Mutex::new(Status {
                phase: "verifying",
                revision: None,
                judgment: None,
                detail: None,
            }),
        });
        let worker_control = Arc::clone(&control);
        let worker_resources = Arc::clone(resources);
        let worker_ai = Arc::clone(&self.ai);
        let worker_wake = self.wake_handle.clone();
        let worker_ids = (run_id.clone(), audio_id.clone(), attempt_id.clone());
        let configuration = paths.configuration.to_path_buf();
        let runs = paths.runs.to_path_buf();
        let worker = thread::Builder::new()
            .name("develop-analysis".into())
            .spawn(move || {
                jingchen_backend::audio_output::lower_compute_thread_priority();
                let preempted = || {
                    matches!(mode, AnalysisMode::Manual)
                        && worker_resources.capture_generation() != capture_generation
                };
                let result = run_analysis(
                    AnalysisInputPaths {
                        configuration: &configuration,
                        runs: &runs,
                    },
                    worker_ids,
                    worker_control.clone(),
                    &worker_resources,
                    capture_generation,
                    mode,
                    session,
                    session_gate,
                    &worker_ai,
                );
                if let Err((code, detail)) = result {
                    worker_control.update(|status| {
                        status.phase = if code == "ANALYSIS_STORE_COMMIT_UNCERTAIN" {
                            "commit_pending"
                        } else if !worker_control.attempt_registered.load(Ordering::Acquire)
                            && worker_control.canceled.load(Ordering::Acquire)
                        {
                            "canceled"
                        } else if !worker_control.attempt_registered.load(Ordering::Acquire)
                            && preempted()
                        {
                            "interrupted"
                        } else {
                            "failed"
                        };
                        status.detail = Some(detail);
                    });
                }
                worker_wake.wake();
            })
            .map_err(worker_error)?;
        self.jobs.push(Job {
            session,
            mode,
            run_id,
            audio_id,
            attempt_id,
            control,
            worker,
        });
        live_status(self.jobs.last().expect("pushed job"))
    }

    fn remember_finished(&mut self, previous: FinishedJob) {
        if self.finished.len() >= RECENT_FINISHED_ANALYSES {
            self.finished.pop_front();
        }
        self.finished.push_back(previous);
    }

    pub(crate) fn status(&self, session: u64) -> Result<Value> {
        let mut jobs: Vec<Value> = self
            .jobs
            .iter()
            .filter(|job| job.session == session)
            .filter_map(|job| live_status(job).ok())
            .collect();
        for finished in self.finished.iter().filter(|job| job.session == session) {
            jobs.push(finished.value());
        }
        let active = self
            .jobs
            .iter()
            .rev()
            .find(|job| job.session == session && !job.worker.is_finished());
        let mut reply = if let Some(job) = active.or_else(|| self.jobs.iter().rev().find(|job| job.session == session))
        {
            live_status(job)?
        } else {
            self.finished
                .iter()
                .rev()
                .find(|job| job.session == session)
                .map_or_else(|| json!({"phase":"idle"}), FinishedJob::value)
        };
        reply["jobs"] = Value::Array(jobs);
        Ok(reply)
    }

    /// Exact session and run/audio identity. The current job takes precedence
    /// over older attempts with the same pair; unavailable history is idle.
    pub(crate) fn status_for_run(
        &self,
        session: u64,
        run_id: &Value,
        audio_id: &Value,
    ) -> Result<Value> {
        let run_id = run_identifier(run_id)?;
        let audio_id = identifier(audio_id)?;
        if let Some(job) = self.jobs.iter().rev().find(|job| {
            job.session == session && job.run_id == run_id && job.audio_id == audio_id
        }) {
            return live_status(job);
        }
        Ok(self
            .finished
            .iter()
            .rev()
            .find(|job| job.session == session && job.run_id == run_id && job.audio_id == audio_id)
            .map_or_else(|| json!({"phase":"idle"}), FinishedJob::value))
    }

    pub(crate) fn stop(&self, session: u64, attempt: &Value) -> Result<Value> {
        let requested = identifier(attempt)?;
        let job = self
            .jobs
            .iter()
            .rev()
            .find(|job| job.session == session && job.attempt_id == requested)
            .ok_or(("ANALYSIS_STALE", "这次分析已结束或已切换运行".into()))?;
        if matches!(job.mode, AnalysisMode::Factory) {
            return Err(("PLC_ANALYSIS_OWNED", "这条分析由 PLC 检测控制，请等候工位完成".into()));
        }
        job.control.canceled.store(true, Ordering::Release);
        live_status(job)
    }

    pub(crate) fn stop_session(&self) {
        for job in &self.jobs {
            job.control.canceled.store(true, Ordering::Release);
        }
    }

    pub(crate) fn finished(&self) -> bool {
        self.jobs.iter().all(|job| job.worker.is_finished())
    }

    pub(crate) fn in_flight_count(&self) -> usize {
        self.jobs.iter().filter(|job| !job.worker.is_finished()).count()
    }

    pub(crate) fn try_shutdown(&self) -> bool {
        self.stop_session();
        self.finished() && self.ai.shutdown()
    }

    pub(crate) fn shutdown(&mut self) {
        self.stop_session();
        let jobs = std::mem::take(&mut self.jobs);
        for job in jobs {
            if let Ok(snapshot) = FinishedJob::snapshot(&job) {
                let _ = job.worker.join();
                self.remember_finished(snapshot);
            } else {
                let _ = job.worker.join();
            }
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while !self.ai.shutdown() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
        }
    }
}

fn run_analysis(
    paths: AnalysisInputPaths<'_>,
    ids: (String, String, String),
    control: Arc<Control>,
    resources: &Arc<RuntimeResources>,
    capture_generation: u64,
    mode: AnalysisMode,
    session: u64,
    session_gate: Arc<Mutex<DeviceWriteGate>>,
    ai_runner: &DevelopAiRunner,
) -> Result<()> {
    let (run_id, audio_id, attempt_id) = ids;
    let path = paths.runs;
    let store = AnalysisStore::new(path);
    let imported = matches!(mode, AnalysisMode::Imported);
    let audio = if imported {
        store.registered_imported_audio(&run_id, &audio_id)?
    } else {
        store.registered_audio(&run_id, &audio_id)?
    };
    let interrupted = || {
        matches!(mode, AnalysisMode::Manual) && capture_generation != resources.capture_generation()
    };
    let stopped = || control.canceled.load(Ordering::Acquire);
    let setup_canceled = || interrupted() || stopped();
    let committer = Committer {
        control: &control,
        resources,
        work: if matches!(
            mode,
            AnalysisMode::Factory | AnalysisMode::Automatic | AnalysisMode::Imported
        ) {
            Work::FactoryAnalysisCommit
        } else {
            Work::AnalysisCommit
        },
        session_gate: &session_gate,
        session,
    };
    let envelope: Value = serde_json::from_str(audio.frozen_inputs().0).map_err(worker_error)?;
    let uses_ai = check_initial_analysis_input(&envelope)?;
    let (mut prepared, timeout_seconds) = if imported {
        if envelope["workorder"]["import_ingress"]["schema"].as_str() != Some(IMPORTED_INGRESS_SCHEMA) {
            return Err(("ANALYSIS_STALE", "这条导入音频未登记自动分析".into()));
        }
        let source = develop_import_analysis::open(path, &run_id, &audio_id, &setup_canceled)?;
        source.require_initial_source(&audio)?;
        let timeout = envelope["analysis"]["execution_timeout_seconds"].as_f64()
            .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
            .ok_or_else(|| worker_error("导入分析时限无效"))?;
        (PreparedInitialAnalysis::Imported(source), timeout)
    } else {
        let source = open_analysis_capture(path, &audio, {
            let control = Arc::clone(&control);
            let resources = Arc::clone(resources);
            move || {
                control.canceled.load(Ordering::Acquire)
                    || (matches!(mode, AnalysisMode::Manual)
                        && resources.capture_generation() != capture_generation)
            }
        })?;
        if source.run_state != "ACTIVE" || source.causal_revision != 0 || source.registered_audio() != &audio {
            return Err(("ANALYSIS_STALE", "录音的初次分析已开始或运行已变化".into()));
        }
        if matches!(mode, AnalysisMode::Automatic) {
            let manual = envelope["workorder"]["manual_ingress"]["schema"].as_str() == Some(MANUAL_INGRESS_SCHEMA);
            if !manual && !crate::config_scan::valid_scanner_evidence(audio.config_id, &envelope) {
                return Err(("ANALYSIS_STALE", "这条录音未登记自动分析".into()));
            }
        }
        let frozen = FrozenDevelopAnalysis::decode(
            source.pcm_facts(), source.config_json(), source.calibration_json(),
        ).map_err(worker_error)?;
        let timeout = frozen.execution_timeout_seconds();
        (PreparedInitialAnalysis::Captured { source, frozen }, timeout)
    };
    if uses_ai {
        develop_ai_analysis::preflight(paths.configuration, &envelope, &setup_canceled)?;
    }
    let execution_limit = Duration::try_from_secs_f64(timeout_seconds).map_err(worker_error)?;
    if setup_canceled() {
        return Err(("ANALYSIS_STOPPED", "录音分析尚未入队".into()));
    }
    let attempt = InitialAttempt {
        attempt_id,
        audio,
        queued_at: SystemTime::now(),
    };
    let queued = committer.write(true, &setup_canceled, || store.queue(&attempt, 0))?;
    control.attempt_registered.store(true, Ordering::Release);
    if queued.attempt_state != "QUEUED" {
        return Err(("ANALYSIS_STALE", "原分析尝试已经变化".into()));
    }
    control.update(|status| {
        status.phase = "queued";
        status.revision = Some(queued.causal_revision);
        status.detail = None;
    });
    if setup_canceled() {
        return settle_unfinished(
            &store,
            &attempt,
            queued.causal_revision,
            AnalysisPhase::Queued,
            attempt.queued_at,
            &committer,
            canceled_analysis(stopped()),
        );
    }

    let started_at = SystemTime::now().max(attempt.queued_at);
    let running = match committer.write(true, &setup_canceled, || {
        store.start(&attempt, queued.causal_revision, started_at)
    }) {
        Err(("ANALYSIS_ADMISSION_CANCELED" | "AUTH_SESSION_CHANGED" | "SHUTTING_DOWN", _)) => {
            return settle_unfinished(
                &store,
                &attempt,
                queued.causal_revision,
                AnalysisPhase::Queued,
                attempt.queued_at,
                &committer,
                canceled_analysis(stopped()),
            );
        }
        result => result?,
    };
    if running.attempt_state != "RUNNING" {
        return Err(("ANALYSIS_STALE", "分析尝试已不处于运行中".into()));
    }
    let revision = running.causal_revision;
    control.update(|status| {
        status.phase = "running";
        status.revision = Some(revision);
        status.detail = None;
    });
    let start = Instant::now();
    let canceled = || setup_canceled() || start.elapsed() >= execution_limit;
    let settle_failure = |failure| {
        settle_unfinished(
            &store,
            &attempt,
            revision,
            AnalysisPhase::Running,
            started_at,
            &committer,
            failure,
        )
    };
    let options = jingchen_backend::record_analysis::AnalysisOptions { include_display_stft: false };
    let computation =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<Option<_>> {
            let can_decide_segmentation = jingchen_backend::record_analysis::has_steady_segment_candidate(&envelope["config"]);
            let (source, frozen) = match &mut prepared {
                PreparedInitialAnalysis::Captured { source, frozen } => (source, frozen),
                PreparedInitialAnalysis::Imported(source) => {
                    let reopened = (|| -> Result<Option<DevelopGoldens>> { Ok(match source.golden_references() {
                        Some(reference) if reference["state"].as_str() == Some("frozen") => {
                            let data = path.parent().ok_or_else(|| golden_error("运行目录无效"))?;
                            let evidence: jingchen_backend::develop_goldens::ImportGoldenEvidence =
                                serde_json::from_value(reference["evidence"].clone())
                                    .map_err(golden_error)?;
                            Some(
                                DevelopGoldens::reopen_for_import(
                                    &data.join("golden_samples"),
                                    &envelope["config"],
                                    source.mapped_channels(),
                                    &evidence,
                                    &canceled,
                                )
                                .map_err(golden_error)?,
                            )
                        }
                        _ => None,
                    }) })();
                    let (mut goldens, missing_golden_error) = defer_golden_failure(reopened, can_decide_segmentation)?;
                    let measured = source.analyze_for_attempt_with_goldens(
                        revision,
                        goldens.as_mut(),
                        uses_ai,
                        options,
                        &canceled,
                    )?;
                    let missing_golden_error = missing_golden_error.or_else(|| {
                        (can_decide_segmentation && !measured.unverified_golden_channels.is_empty())
                            .then(|| golden_error("本次导入缺少已核验的黄金样本"))
                    });
                    require_golden_or_steady_ng(missing_golden_error, &measured.analysis.judgment)?;
                    let ai = if uses_ai {
                        let runs_root = path
                            .parent()
                            .ok_or_else(|| worker_error("运行目录无效"))?
                            .join("ai_runs");
                        Some(ai_runner.execute_imported(
                            paths.configuration,
                            &runs_root,
                            source,
                            &attempt,
                            execution_limit.saturating_sub(start.elapsed()),
                            canceled,
                        )?)
                    } else {
                        None
                    };
                    return develop_analysis_result::project_imported_with_ai(
                        measured,
                        &attempt,
                        &envelope,
                        ai.as_ref(),
                    )
                    .map_err(worker_error);
                }
            };
            let reopened = (|| -> Result<Option<DevelopGoldens>> {
                let required_goldens = frozen.has_required_goldens().map_err(golden_error)?;
                Ok(match source.golden_references() {
                Some(reference) if reference["state"].as_str() == Some("frozen") => {
                    let verified = (|| {
                        let data = path.parent().ok_or_else(|| golden_error("运行目录无效"))?;
                        let evidence = serde_json::from_value(reference["evidence"].clone())
                            .map_err(golden_error)?;
                        frozen
                            .reopen_goldens(&data.join("golden_samples"), &evidence, &canceled)
                            .map_err(golden_error)
                    })();
                    match verified {
                        Ok(goldens) => Some(goldens),
                        Err(error) if required_goldens => return Err(error),
                        Err(_) => None,
                    }
                }
                references if required_goldens => {
                    let detail = references
                        .and_then(|reference| reference["detail"].as_str())
                        .unwrap_or("本次录音没有冻结的黄金样本凭据");
                    return Err(golden_error(detail));
                }
                    _ => None,
                })
            })();
            let (mut goldens, missing_golden_error) = defer_golden_failure(reopened, can_decide_segmentation)?;
            let decoded = source
                .with_verified_pcm(&canceled, |mut pcm| {
                    if let Some(goldens) = &mut goldens {
                        frozen.analyze_verified_pcm_with_goldens_options(&mut pcm, goldens, options, canceled)
                    } else {
                        frozen.analyze_verified_pcm_options(&mut pcm, options, canceled)
                    }
                })?
                .map_err(worker_error)?;
            require_golden_or_steady_ng(missing_golden_error, &decoded.judgment)?;
            let duration =
                attempt.audio.frame_count as f64 / f64::from(attempt.audio.sample_rate_hz);
            let ai = if uses_ai {
                let runs_root = path
                    .parent()
                    .ok_or_else(|| worker_error("运行目录无效"))?
                    .join("ai_runs");
                Some(ai_runner.execute(
                    paths.configuration,
                    &runs_root,
                    source,
                    &attempt,
                    execution_limit.saturating_sub(start.elapsed()),
                    canceled,
                )?)
            } else {
                None
            };
            develop_analysis_result::project_with_ai_and_current(
                &decoded,
                &attempt,
                &envelope,
                duration,
                ai.as_ref(),
                source.current_trace_json(),
            )
            .map_err(worker_error)
        }))
        .unwrap_or_else(|_| Err(worker_error("Rust 声学分析异常终止")));
    if canceled() {
        let reason = if setup_canceled() {
            canceled_analysis(stopped())
        } else {
            Failure::failed("ANALYSIS_TIMEOUT", "声学分析超时")
        };
        return settle_failure(reason);
    }
    let projected = match computation {
        Ok(Some(projected)) => projected,
        Ok(None) => {
            return settle_failure(Failure {
                state: AnalysisFailure::NoResult,
                code: if uses_ai {
                    "ANALYSIS_AI_NO_RESULT"
                } else {
                    "ANALYSIS_NO_RESULT"
                },
                detail: if uses_ai {
                    "本次声学和 AI 分析未能形成完整判定"
                } else {
                    "当前测量与配置无法形成完整判定"
                }
                .into(),
            })
        }
        Err((code, detail)) => return settle_failure(Failure::failed(code, detail)),
    };
    let artifact = match develop_analysis_artifacts::publish_for_attempt(
        path,
        &attempt,
        projected.judgment,
        &projected.result,
        &canceled,
    ) {
        Ok(artifact) => artifact,
        Err((code, detail)) => {
            let reason = if setup_canceled() {
                canceled_analysis(stopped())
            } else {
                Failure::failed(code, detail)
            };
            return settle_failure(reason);
        }
    };
    if canceled() {
        let reason = if setup_canceled() {
            canceled_analysis(stopped())
        } else {
            Failure::failed("ANALYSIS_TIMEOUT", "声学分析超时")
        };
        return settle_failure(reason);
    }
    let terminal = AnalysisTerminal::Succeeded {
        artifact: &artifact,
        summary: None,
    };
    let terminal_at = SystemTime::now().max(started_at);
    control.update(|status| status.phase = "saving");
    // Execution has finished. An overlapping station may own storage until
    // its capture has settled, without invalidating this completed result.
    let receipt = match committer.write(true, &setup_canceled, || {
        store.finish(
            &attempt,
            revision,
            AnalysisPhase::Running,
            &terminal,
            terminal_at,
        )
    }) {
        Err(("ANALYSIS_ADMISSION_CANCELED" | "AUTH_SESSION_CHANGED" | "SHUTTING_DOWN", _)) => {
            return settle_failure(canceled_analysis(!interrupted()));
        }
        result => result?,
    };
    control.update(|status| {
        status.phase = "succeeded";
        status.revision = Some(receipt.causal_revision);
        status.judgment = Some(projected.judgment);
        status.detail = None;
    });
    Ok(())
}

type GoldenFailure = (&'static str, String);

fn defer_golden_failure<T>(
    goldens: Result<Option<T>>,
    can_decide_segmentation: bool,
) -> Result<(Option<T>, Option<GoldenFailure>)> {
    match goldens {
        Ok(value) => Ok((value, None)),
        Err(error) if can_decide_segmentation => Ok((None, Some(error))),
        Err(error) => Err(error),
    }
}

fn require_golden_or_steady_ng(
    error: Option<GoldenFailure>,
    judgment: &jingchen_backend::record_analysis::RecordJudgment,
) -> Result<()> {
    match error {
        Some(error) if !judgment.has_steady_segment_failure() => Err(error),
        _ => Ok(()),
    }
}

fn golden_error(error: impl std::fmt::Display) -> (&'static str, String) {
    ("ANALYSIS_GOLDEN_UNAVAILABLE", error.to_string())
}

struct Failure {
    state: AnalysisFailure,
    code: &'static str,
    detail: String,
}

impl Failure {
    fn failed(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            state: AnalysisFailure::Failed,
            code,
            detail: detail.into(),
        }
    }
}

fn canceled_analysis(requested: bool) -> Failure {
    if requested {
        Failure {
            state: AnalysisFailure::Canceled,
            code: "ANALYSIS_CANCELED",
            detail: "分析已取消，原录音仍已保存".into(),
        }
    } else {
        Failure {
            state: AnalysisFailure::Interrupted,
            code: "CAPTURE_PREEMPTED_ANALYSIS",
            detail: "开始了新的录音，后台分析已让出资源".into(),
        }
    }
}

fn settle_unfinished(
    store: &AnalysisStore<'_>,
    attempt: &InitialAttempt,
    revision: i64,
    phase: AnalysisPhase,
    phase_at: SystemTime,
    committer: &Committer<'_>,
    failure: Failure,
) -> Result<()> {
    let terminal = AnalysisTerminal::Unsuccessful {
        state: failure.state,
        code: failure.code.into(),
        summary: Some(failure.detail.clone()),
    };
    let terminal_at = SystemTime::now().max(phase_at);
    let receipt = committer.write(false, &|| false, || {
        store.finish(attempt, revision, phase, &terminal, terminal_at)
    })?;
    committer.control.update(|status| {
        status.phase = match failure.state {
            AnalysisFailure::Canceled => "canceled",
            AnalysisFailure::Interrupted => "interrupted",
            AnalysisFailure::NoResult => "no_result",
            AnalysisFailure::Failed => "failed",
        };
        status.revision = Some(receipt.causal_revision);
        status.detail = Some(failure.detail);
    });
    Ok(())
}

fn run_identifier(value: &Value) -> Result<String> {
    value
        .as_str()
        .filter(|id| develop_run_id(id))
        .map(str::to_owned)
        .ok_or(("INVALID_ARGUMENT", "分析的录音、运行或尝试编号无效".into()))
}

fn identifier(value: &Value) -> Result<String> {
    value
        .as_str()
        .filter(|id| develop_uuid(id))
        .map(str::to_owned)
        .ok_or(("INVALID_ARGUMENT", "分析的录音、运行或尝试编号无效".into()))
}

fn worker_error(error: impl std::fmt::Display) -> (&'static str, String) {
    ("ANALYSIS_WORKER", error.to_string())
}

#[cfg(all(test, feature = "production-audio"))]
pub(crate) mod publication_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    const RUN: &str = "00000000-0000-4000-8000-000000000001";
    const AUDIO: &str = "00000000-0000-4000-8000-000000000002";
    const OTHER_RUN: &str = "00000000-0000-4000-8000-000000000003";
    const ATTEMPT: &str = "00000000-0000-4000-8000-000000000004";

    fn control(phase: &'static str) -> Arc<Control> {
        Arc::new(Control {
            canceled: AtomicBool::new(false),
            attempt_registered: AtomicBool::new(true),
            status: Mutex::new(Status {
                phase,
                revision: Some(2),
                judgment: Some("PASS"),
                detail: None,
            }),
        })
    }

    fn finished_job(session: u64, run_id: &str, phase: &'static str) -> Job {
        let worker = thread::spawn(|| {});
        let deadline = Instant::now() + Duration::from_secs(2);
        while !worker.is_finished() {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        Job {
            session,
            mode: AnalysisMode::Manual,
            run_id: run_id.into(),
            audio_id: AUDIO.into(),
            attempt_id: ATTEMPT.into(),
            control: control(phase),
            worker,
        }
    }

    #[test]
    fn multi_ai_unavailable_is_reported_before_strict_decode_or_enqueue() {
        let root = tempfile::tempdir().unwrap();
        let (source, attempt) = crate::develop_ai_analysis::tests::native_fixture_with_analysis(
            root.path(),
            json!({"algorithm_revision":crate::develop_capture_plan::AI_UNAVAILABLE_REVISION,
                "toolchain":null,"ai_models":null,"ai_strategy":null}),
            None,
            32,
            false,
            "offline",
        );
        assert!(FrozenDevelopAnalysis::decode(
            source.pcm_facts(),
            source.config_json(),
            source.calibration_json()
        )
        .is_err());
        drop(source);
        let runs = root.path().join("run_v2.db");
        let resources = Arc::new(RuntimeResources::default());
        let err = run_analysis(
            AnalysisInputPaths {
                configuration: &runs,
                runs: &runs,
            },
            (
                attempt.audio.run_id,
                attempt.audio.audio_id,
                attempt.attempt_id,
            ),
            control("starting"),
            &resources,
            resources.capture_generation(),
            AnalysisMode::Manual,
            0,
            Arc::new(Mutex::new(DeviceWriteGate::new().unwrap())),
            &DevelopAiRunner::default(),
        )
        .unwrap_err();
        assert_eq!(err.0, "ANALYSIS_AI_UNAVAILABLE", "{err:?}");
    }

    #[test]
    fn initial_captured_and_imported_analysis_commit_without_display_stft() {
        use crate::develop_historical_stft::tests as fixtures;
        use rusqlite::Connection;
        for captured in [true, false] {
            let f = fixtures::fixture_for_initial_analysis(captured);
            let resources = Arc::new(RuntimeResources::default());
            let gate = Arc::new(Mutex::new(DeviceWriteGate::new().unwrap()));
            let mut jobs = AnalysisJobs::default();
            let request = json!({"run_id":fixtures::RUN,"audio_id":fixtures::AUDIO});
            jobs.start(AnalysisInputPaths {configuration: &f.db, runs: &f.db}, &request, 0,
                gate, &resources, if captured {AnalysisMode::Manual} else {AnalysisMode::Imported}).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while !jobs.finished() {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(10));
            }
            let status = jobs.status_for_run(0, &request["run_id"], &request["audio_id"]).unwrap();
            assert_eq!(status["phase"], "succeeded", "{status}");
            assert_eq!(status["judgment"], "PASS");
            let db = Connection::open(&f.db).unwrap();
            let (attempt, judgment, payload): (String, String, String) = db.query_row(
                "SELECT attempt_id,judgment,result_payload_json FROM analysis_attempt WHERE state='SUCCEEDED'",
                [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            ).unwrap();
            let saved = crate::develop_run_judgment::read_saved_result::<Value>(
                &f.db, &payload, &attempt, &judgment, 12 * 1024 * 1024, &|| false,
            ).unwrap().result;
            let charts = saved["chart_payload"].as_object().unwrap();
            assert_eq!(charts.len(), 2);
            assert!(charts.values().all(|chart| chart.get("stft").is_none()));
            let sound = &charts[if captured {"3"} else {"0"}];
            assert!(charts.values().all(|chart| chart.get("stft_score").is_none()));
            assert!(saved["summary_payload"]["rows"].as_array().unwrap().iter()
                .all(|row| row["item_key"] != "stft_score"));
            assert!(sound["spl"]["leq_db"].is_number());
            assert!(sound["loudness"]["average"].is_number());
            assert_eq!(sound["spl"]["steady_status"], "disabled");
            assert_eq!(sound["loudness"]["steady_status"], "disabled");
            if captured {
                for chart in charts.values() {
                    assert_eq!(chart["current_trace"]["times_sec"], json!([1.516]));
                }
            }
            jobs.shutdown();
        }
    }

    #[test]
    fn completed_analysis_is_retained_when_another_run_starts() {
        let mut jobs = AnalysisJobs::default();
        jobs.jobs.push(finished_job(7, RUN, "succeeded"));
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing.db");
        let resources = Arc::new(RuntimeResources::default());
        let gate = Arc::new(Mutex::new(DeviceWriteGate::new().unwrap()));
        jobs.start(
            AnalysisInputPaths {
                configuration: &missing,
                runs: &missing,
            },
            &json!({"run_id":OTHER_RUN,"audio_id":AUDIO}),
            7,
            gate,
            &resources,
            AnalysisMode::Manual,
        )
        .unwrap();
        let old = jobs.status_for_run(7, &json!(RUN), &json!(AUDIO)).unwrap();
        assert_eq!(old["phase"], "succeeded");
        assert_eq!(old["judgment"], "PASS");
        assert_eq!(old["attempt_id"], ATTEMPT);
        assert_eq!(
            jobs.status_for_run(8, &json!(RUN), &json!(AUDIO)).unwrap()["phase"],
            "idle"
        );
        for job in jobs.jobs.drain(..) {
            job.worker.join().unwrap();
        }
    }

    #[test]
    fn active_job_wins_over_older_pair_and_allows_other_runs_concurrently() {
        let mut jobs = AnalysisJobs::default();
        let old = finished_job(7, RUN, "failed");
        jobs.remember_finished(FinishedJob::snapshot(&old).unwrap());
        let (release, wait) = mpsc::sync_channel::<()>(0);
        jobs.jobs.push(Job {
            session: 7,
            mode: AnalysisMode::Manual,
            run_id: RUN.into(),
            audio_id: AUDIO.into(),
            attempt_id: ATTEMPT.into(),
            control: control("running"),
            worker: thread::spawn(move || {
                let _ = wait.recv();
            }),
        });
        assert_eq!(
            jobs.status_for_run(7, &json!(RUN), &json!(AUDIO)).unwrap()["phase"],
            "running"
        );
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing.db");
        let resources = Arc::new(RuntimeResources::default());
        let gate = Arc::new(Mutex::new(DeviceWriteGate::new().unwrap()));
        // Another session cannot hijack the active (RUN, AUDIO) job.
        let error = jobs
            .start(
                AnalysisInputPaths {
                    configuration: &missing,
                    runs: &missing,
                },
                &json!({"run_id":RUN,"audio_id":AUDIO}),
                8,
                Arc::clone(&gate),
                &resources,
                AnalysisMode::Factory,
            )
            .unwrap_err();
        assert_eq!(error.0, "ANALYSIS_BUSY");
        // Another run starts concurrently without displacing the active one.
        jobs.start(
            AnalysisInputPaths {
                configuration: &missing,
                runs: &missing,
            },
            &json!({"run_id":OTHER_RUN,"audio_id":AUDIO}),
            7,
            gate,
            &resources,
            AnalysisMode::Factory,
        )
        .unwrap();
        assert_eq!(jobs.jobs.len(), 2);
        assert!(!jobs.jobs[0].worker.is_finished());
        release.send(()).unwrap();
        for job in jobs.jobs.drain(..) {
            job.worker.join().unwrap();
        }
    }

    #[test]
    fn history_is_bounded_and_an_unfinished_status_is_never_a_terminal() {
        let mut jobs = AnalysisJobs::default();
        for number in 1..=25 {
            let run = format!("00000000-0000-4000-8000-{number:012x}");
            let old = finished_job(7, &run, "succeeded");
            jobs.remember_finished(FinishedJob::snapshot(&old).unwrap());
        }
        assert_eq!(jobs.finished.len(), RECENT_FINISHED_ANALYSES);
        assert_eq!(
            jobs.status_for_run(7, &json!(RUN), &json!(AUDIO)).unwrap()["phase"],
            "idle"
        );
        let late = "00000000-0000-4000-8000-000000000019";
        assert_eq!(
            jobs.status_for_run(7, &json!(late), &json!(AUDIO)).unwrap()["phase"],
            "succeeded"
        );
        let unknown = finished_job(7, OTHER_RUN, "running");
        let unknown = FinishedJob::snapshot(&unknown).unwrap().value();
        assert_eq!(unknown["phase"], "outcome_unknown");
        assert!(unknown["judgment"].is_null());
        assert!(bounded_detail(&"校".repeat(5000)).len() <= MAX_ARCHIVED_DETAIL_BYTES + 3);
    }

    #[test]
    fn steady_segment_failure_defers_missing_goldens_without_resolving_pending_ai() {
        use jingchen_backend::record_analysis::{
            CheckStatus, JudgmentCheck, JudgmentMetric, JudgmentStatus, RecordJudgment,
        };
        let missing = golden_error("required reference cannot be reopened");
        assert!(defer_golden_failure::<()>(Err(missing.clone()), false).is_err());
        let (goldens, error) = defer_golden_failure::<()>(Err(missing.clone()), true).unwrap();
        assert!(goldens.is_none());
        let mut judgment = RecordJudgment {
            status: JudgmentStatus::Unavailable,
            checks: vec![
                JudgmentCheck {
                    source_channel: None,
                    metric: JudgmentMetric::Ai,
                    status: CheckStatus::Unavailable,
                    detail: None,
                },
                JudgmentCheck {
                    source_channel: Some(0),
                    metric: JudgmentMetric::Fft,
                    status: CheckStatus::Unavailable,
                    detail: None,
                },
            ],
        };
        assert_eq!(
            require_golden_or_steady_ng(error.clone(), &judgment),
            Err(missing)
        );
        judgment.checks.push(JudgmentCheck {
            source_channel: Some(0),
            metric: JudgmentMetric::SteadySegment,
            status: CheckStatus::Ng,
            detail: Some("4段平稳段分段失败".into()),
        });
        assert!(require_golden_or_steady_ng(error, &judgment).is_ok());
        assert_eq!(judgment.status, JudgmentStatus::Unavailable);
    }

    #[test]
    fn steady_segment_only_without_scalar_limits_or_ai_settles_pass_and_fail() {
        publish_steady_capture(true, "PASS", "ok", "OK", None);
        publish_steady_capture(false, "FAIL", "failed", "NG", None);
    }

    #[test]
    fn multi_ai_captured_worker_publishes_success_and_all_fault_as_real_verdicts() {
        publish_steady_capture(true, "PASS", "ok", "OK", Some("pass"));
        publish_steady_capture(true, "FAIL", "ok", "OK", Some("missing"));
    }

    fn publish_steady_capture(
        segmented: bool,
        expected_judgment: &str,
        expected_steady_status: &str,
        expected_row_status: &str,
        multi_release: Option<&str>,
    ) {
        use crate::develop_analysis_rpc::publication_tests::{
            install_passing_ai, steady_samples, RATE,
        };
        use jingchen_backend::develop_capture_audio::{
            DevelopAudioSpec, DevelopAudioWriter, ProjectedChunk,
        };
        use jingchen_backend::wav_store::WavSpec;
        use rusqlite::{params, Connection};

        {
            let directory = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(directory.path()).unwrap();
            let runs = root.join("run_v2.db");
            crate::develop_capture_store::ensure_initialized(&runs).unwrap();
            let run_id = crate::develop_capture_rpc::new_uuid().unwrap();
            let audio_id = crate::develop_capture_rpc::new_uuid().unwrap();
            let save_job_id = crate::develop_capture_rpc::new_uuid().unwrap();
            let samples = steady_samples(segmented);
            let wav = WavSpec {
                sample_rate: RATE,
                channels: 1,
                expected_frames: samples.len() as u64,
            };
            let mut config = json!({
                "schema": "analysis-input/v1",
                "workorder": {},
                "config": {
                    "config_id": 1,
                    "input_hardware_device_id": 1,
                    "input_device_samplerate": RATE,
                    "selected_channels": [0],
                    "channels": [{
                        "channel_index": 0,
                        "stft_score_enabled": true,
                        "steady_segment_config": {"enabled": true}
                    }],
                },
                "channel_mapping": {"schema": "audio-channel-map/v1", "channel_order": [0]},
                "analysis": {
                    "window_start_seconds": 0.0,
                    "window_end_seconds": 8.0,
                    "algorithm_revision": "legacy-judgment/v1",
                    "execution_timeout_seconds": 30.0,
                    "queue_timeout_seconds": null,
                    "toolchain": null,
                }
            });
            let configuration = root.join("settings.db");
            if let Some(release) = multi_release {
                let db = Connection::open(&configuration).unwrap();
                let package = root.join("package");
                install_passing_ai(&db, &package);
                std::fs::write(package.join("release"), release).unwrap();
                db.execute_batch("CREATE TABLE managed_audio_input_table(hardware_id INTEGER);
                    CREATE TABLE users_table(user_name,access_level,password);
                    CREATE TABLE test_config_table(config_id,config_name);
                    CREATE TABLE channel_config_table(channel_config_id,config_id,channel_index);
                    INSERT INTO ai_toolchain_table SELECT 'second','Second',version,entrypoint,package_dir,
                        protocol_version,execution_mode,default_timeout_ms,params_json,enabled,updated_time FROM ai_toolchain_table;").unwrap();
                let models: Vec<_> = ["steady-fixture", "second"].iter().map(|id| json!({
                    "toolchain_id":id,"enabled":true,"is_deciding":true,"timeout_ms":null,"decision_threshold":null
                })).collect();
                let cfg = serde_json::from_value(
                    json!({"strategy":"all_pass","min_pass_count":null,"models":models}),
                )
                .unwrap();
                let tx = db.unchecked_transaction().unwrap();
                crate::develop_capture_plan::freeze_multi_ai(&tx, &cfg, Some(1))
                    .unwrap()
                    .apply(&mut config);
            }
            let hardware = json!({"hardware_id": "1", "alias": "Fixture"});
            let binding = json!({"hardware_id": "1", "binding_revision": "7", "sample_rate_hz": RATE, "channel_count": 1});
            let calibration = json!({"hardware_id": 1, "calibration_revision": 1, "channels": [[0, true, 1, 94.0]]});
            let spec = DevelopAudioSpec {
                run_id: run_id.clone(),
                audio_id: audio_id.clone(),
                save_job_id: save_job_id.clone(),
                source_identity: crate::develop_capture_plan::capture_source_identity(1, 7, &run_id),
                source_generation: 42,
                wav,
                source_channels: vec![0],
                calibration_trailer: Vec::new(),
                context: json!({
                    "config": config,
                    "hardware": hardware,
                    "binding": binding,
                    "calibration": calibration,
                    "frame_origin": "resident_cursor"
                }),
            };
            let mut writer = DevelopAudioWriter::create(&root, "STEADY.WAV", spec, 512 * 1024).unwrap();
            let identity = writer.identity().clone();
            writer.activate(&identity).unwrap();
            writer
                .bind_window(100, json!({"mode": "resident_cursor", "trigger_clock_verified": false}))
                .unwrap();
            writer
                .append_projected(
                    ProjectedChunk {
                        source_generation: 42,
                        first_source_frame: 100,
                        samples: Arc::from(samples),
                    },
                    &|| false,
                )
                .unwrap();
            writer.seal_complete().unwrap();
            drop(writer);
            let db = Connection::open(&runs).unwrap();
            db.execute(
                "INSERT INTO run(run_id,ingress_kind,trigger_source,state,causal_revision,config_id,hardware_id,
                 config_snapshot_json,hardware_snapshot_json,calibration_snapshot_json,judgment_source,accepted_at,updated_at)
                 VALUES (?1,'CAPTURED','MANUAL','ACTIVE',0,1,1,?2,?3,?4,'NONE','2026-01-01','2026-01-01')",
                params![
                    run_id,
                    config.to_string(),
                    json!({"managed_input": hardware, "native_binding": binding, "capture_artifacts": identity}).to_string(),
                    calibration.to_string()
                ],
            )
            .unwrap();
            db.execute(
                "INSERT INTO audio(audio_id,save_job_id,run_id,source_kind,source_identity,content_revision,final_path,
                 container_format,sample_rate_hz,channel_count,frame_count,duration_ms,byte_size,closed_verified_at,created_at)
                 VALUES (?1,?2,?3,'CAPTURED_AUDIO',?4,1,?5,'WAV_IEEE_FLOAT',?6,1,?7,8000,?8,'2026-01-01','2026-01-01')",
                params![
                    audio_id,
                    save_job_id,
                    run_id,
                    identity.source_identity,
                    identity.logical_wav_path.to_str().unwrap(),
                    RATE,
                    wav.expected_frames,
                    std::fs::metadata(&identity.logical_wav_path).unwrap().len()
                ],
            )
            .unwrap();
            drop(db);

            let resources = Arc::new(RuntimeResources::default());
            let gate = Arc::new(Mutex::new(DeviceWriteGate::new().unwrap()));
            let mut jobs = AnalysisJobs::default();
            let request = json!({"run_id": run_id, "audio_id": audio_id});
            jobs.start(
                AnalysisInputPaths {
                    configuration: &configuration,
                    runs: &runs,
                },
                &request,
                0,
                gate,
                &resources,
                AnalysisMode::Manual,
            )
            .unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while !jobs.finished() {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(10));
            }
            let status = jobs.status_for_run(0, &request["run_id"], &request["audio_id"]).unwrap();
            assert_eq!(status["phase"], "succeeded", "{status}");
            assert_eq!(status["judgment"], expected_judgment);
            let db = Connection::open(&runs).unwrap();
            let (run_state, run_judgment, attempt_id, payload): (String, String, String, String) = db
                .query_row(
                    "SELECT r.state, r.judgment, a.attempt_id, a.result_payload_json
                     FROM run r JOIN analysis_attempt a ON a.run_id=r.run_id WHERE r.run_id=?1",
                    [&run_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .unwrap();
            assert_eq!(run_state, "SUCCEEDED");
            assert_eq!(run_judgment, expected_judgment);
            let saved = crate::develop_run_judgment::read_saved_result::<Value>(
                &runs,
                &payload,
                &attempt_id,
                &run_judgment,
                12 * 1024 * 1024,
                &|| false,
            )
            .unwrap()
            .result;
            if let Some(release) = multi_release {
                let ai = &saved["review"]["ai_result"];
                assert_eq!(ai["models"].as_array().unwrap().len(), 2);
                assert_eq!(
                    ai["status"],
                    if release == "pass" {
                        "success"
                    } else {
                        "fault"
                    }
                );
                assert_eq!(ai["passed"], release == "pass");
                assert_eq!(ai["score"], json!((release == "pass").then_some(0.95)));
            }
            let summary = &saved["summary_payload"];
            assert_eq!(summary["steady_segment"]["status"], expected_steady_status);
            let rows = summary["rows"].as_array().unwrap();
            assert!(rows.iter().all(|row| row["item_key"] != "stft_score"));
            let steady_row = rows.iter().find(|row| row["item_key"] == "steady_segment").unwrap();
            assert_eq!(steady_row["status"], expected_row_status);
            assert_eq!(steady_row["constrained"], true);
            jobs.shutdown();
        }
    }

    #[test]
    fn latest_finished_attempt_wins_for_the_same_run_and_audio() {
        let mut jobs = AnalysisJobs::default();
        let older = finished_job(7, RUN, "failed");
        let newer = finished_job(7, RUN, "succeeded");
        jobs.remember_finished(FinishedJob::snapshot(&older).unwrap());
        jobs.remember_finished(FinishedJob::snapshot(&newer).unwrap());
        assert_eq!(
            jobs.status_for_run(7, &json!(RUN), &json!(AUDIO)).unwrap()["phase"],
            "succeeded"
        );
    }
}
