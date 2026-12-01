//! Bounded, lower-priority analysis of committed recordings. Only the short
//! publication of a definitive judgment needs a cooperating storage lease.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use jingchen_backend::capture_manifest::{
    CommittedJudgment, JudgmentLabel, JudgmentSource, ManifestError, ManifestStore,
};
use jingchen_backend::record_analysis::imported::RecordedReview;
#[cfg(all(test, feature = "production-audio"))]
use jingchen_backend::record_analysis::analyze_reserved_recording_for_execution_with_golden;
use jingchen_backend::record_analysis::{
    analyze_reserved_recording_for_execution_with_golden_options, compute_committed_recording_hd_stft,
    AnalysisOptions, ChannelRole, CheckStatus, CommittedAnalysis, JudgmentStatus, RecordAnalysis,
    ReservedRecordAnalysis, SteadySegmentStatus, VerifiedCommittedRecording,
};
use serde::Serialize;
use serde_json::{json, Value};

use crate::plc_profile::{AcousticPeak, ResultMetrics, StftScore};
use crate::runtime_resources::{RuntimeResources, Work};
use crate::{ai_inference, ai_runtime};

const ACOUSTIC_CAPACITY_DETAIL: &str = "录音声学分析窗口超出处理容量";
const ACOUSTIC_UNAVAILABLE_DETAIL: &str = "必需的声学检查无法完成";
pub(crate) const HD_REPLY_LIMIT: usize = jingchen_backend::dsp::MAX_HD_STFT_WIRE_BYTES;
// IDs, JSON-RPC wrapper, and the bounded current-meter trace added by capture_rpc.
const STATUS_EXTRAS_BYTES: usize = 128 * 1024;

#[derive(Clone, Default)]
enum DisplayStft {
    #[default]
    Loading,
    Ready(Arc<Value>),
    Error,
}

#[derive(Clone, Default)]
enum Phase {
    #[default]
    Queued,
    Running,
    Complete {
        result: Arc<RecordAnalysis>,
        judgment: Result<Option<JudgmentLabel>, String>,
    },
    AcousticCapacity,
    AcousticUnavailable,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum FactoryJudgment {
    Pending,
    Unavailable(String),
    Persisted {
        label: JudgmentLabel,
        metrics: ResultMetrics,
    },
}

#[derive(Default)]
pub(crate) struct Progress {
    phase: Mutex<Phase>,
    ai: Mutex<Option<ai_inference::Review>>,
    stft: Mutex<DisplayStft>,
    #[cfg(all(test, feature = "production-audio"))]
    before_display_stft: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    cancelled: AtomicBool,
    yield_ai: AtomicBool,
}

impl Progress {
    pub(crate) fn request_ai_yield(&self) {
        self.yield_ai.store(true, Ordering::Release);
    }

    pub(crate) fn ai_running(&self) -> bool {
        self.ai
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .is_some_and(|review| review.module_status == "running")
    }

    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        *self.stft.lock().unwrap_or_else(|error| error.into_inner()) = DisplayStft::Error;
    }

    fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    fn set(&self, phase: Phase) {
        *self.phase.lock().unwrap_or_else(|error| error.into_inner()) = phase;
    }

    fn set_ai(&self, review: ai_inference::Review) {
        *self.ai.lock().unwrap_or_else(|error| error.into_inner()) = Some(review);
    }

    fn ai_review(&self) -> Option<ai_inference::Review> {
        self.ai
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub(crate) fn fail(&self, detail: impl Into<String>) {
        self.set(Phase::Failed(detail.into()));
    }

    pub(crate) fn settled(&self) -> bool {
        let phase = self.phase.lock().unwrap_or_else(|error| error.into_inner());
        matches!(*phase, Phase::Complete { .. } | Phase::Failed(_))
    }

    pub(crate) fn completed_result(&self) -> Option<Arc<RecordAnalysis>> {
        let phase = self.phase.lock().unwrap_or_else(|error| error.into_inner());
        match &*phase {
            Phase::Complete { result, .. } => Some(Arc::clone(result)),
            _ => None,
        }
    }

    /// Called when the factory coordinator has released the previous run.
    /// A receipt-only AI attempt can yield without delaying the new capture.
    pub(crate) fn prepare_next_factory_capture(&self) -> bool {
        let phase = self.phase.lock().unwrap_or_else(|error| error.into_inner());
        match *phase {
            Phase::Complete { .. } | Phase::Failed(_) => true,
            Phase::AcousticCapacity | Phase::AcousticUnavailable => {
                self.request_ai_yield();
                true
            }
            Phase::Queued | Phase::Running => false,
        }
    }

    pub(crate) fn factory_judgment(&self) -> FactoryJudgment {
        let phase = self
            .phase
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        match phase {
            Phase::Queued | Phase::Running => FactoryJudgment::Pending,
            Phase::AcousticCapacity => {
                FactoryJudgment::Unavailable(ACOUSTIC_CAPACITY_DETAIL.into())
            }
            Phase::AcousticUnavailable => {
                FactoryJudgment::Unavailable(ACOUSTIC_UNAVAILABLE_DETAIL.into())
            }
            Phase::Failed(detail)
            | Phase::Complete {
                judgment: Err(detail),
                ..
            } => FactoryJudgment::Unavailable(detail),
            Phase::Complete {
                result,
                judgment: Ok(None),
            } => {
                let reason = match result.judgment.status {
                    JudgmentStatus::NotConfigured => "未配置自动判定限值",
                    JudgmentStatus::Unavailable => "自动判定有未完成的检查",
                    JudgmentStatus::Ok | JudgmentStatus::Ng => "未确认自动判定已经入库",
                };
                FactoryJudgment::Unavailable(reason.into())
            }
            Phase::Complete {
                result,
                judgment: Ok(Some(label)),
            } => {
                let channels = result.channels.iter().filter(|channel| channel.calibrated);
                let acoustic = channels
                    .clone()
                    .filter(|channel| channel.role == ChannelRole::Sound);
                let failed = |channel: &jingchen_backend::record_analysis::ChannelAnalysis| {
                    channel
                        .steady_segment
                        .as_ref()
                        .is_some_and(|steady| steady.status == SteadySegmentStatus::Failed)
                };
                let max_spl_db = AcousticPeak::reduce(
                    acoustic
                        .clone()
                        .map(|channel| (channel.spl_max_db, failed(channel))),
                );
                let max_loudness_sone = AcousticPeak::reduce(acoustic.clone().map(|channel| {
                    (
                        channel.loudness.as_ref().and_then(|trace| trace.max_sone),
                        failed(channel),
                    )
                }));
                // The frozen channel order gives the primary acoustic lane.
                // Use the next scored acoustic lane if that lane has no score.
                let stft_score = acoustic
                    .filter_map(|channel| channel.stft_score.as_ref())
                    .map(|score| score.summary_score)
                    .find(|value| (0.0..=100.0).contains(value))
                    .map(StftScore::Measured)
                    .unwrap_or_else(|| {
                        if result
                            .channels
                            .iter()
                            .any(|channel| channel.stft_score_enabled)
                        {
                            StftScore::Unavailable
                        } else {
                            StftScore::Disabled
                        }
                    });
                let vibration_rms = channels
                    .filter(|channel| channel.role == ChannelRole::Vibration)
                    .filter_map(|channel| channel.vibration.as_ref())
                    .map(|vibration| vibration.overall_rms)
                    .find(|value| value.is_finite() && *value >= 0.0);
                FactoryJudgment::Persisted {
                    label,
                    metrics: ResultMetrics {
                        stft_score,
                        max_spl_db,
                        max_loudness_sone,
                        vibration_rms,
                        ai_score: self
                            .ai_review()
                            .filter(|review| review.module_status == "success")
                            .and_then(|review| review.score),
                    },
                }
            }
        }
    }

    fn set_stft(&self, stft: DisplayStft) {
        let mut state = self.stft.lock().unwrap_or_else(|error| error.into_inner());
        if !self.cancelled() {
            *state = stft;
        }
    }

    fn spawn_display_stft(
        self: &Arc<Self>,
        compute: impl FnOnce(&Progress) -> Result<Value, String> + Send + 'static,
    ) {
        let progress = Arc::clone(self);
        if let Err(error) = thread::Builder::new().name("legacy-hd-stft".into()).spawn(move || {
            jingchen_backend::audio_output::lower_compute_thread_priority();
            let _background = crate::runtime_resources::BackgroundIo::enter();
            if progress.cancelled() {
                return;
            }
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| compute(&progress)));
            if progress.cancelled() {
                return;
            }
            let state = match result {
                Ok(Ok(data)) => DisplayStft::Ready(Arc::new(data)),
                Ok(Err(detail)) => {
                    eprintln!("录音时频图不可用：{detail}");
                    DisplayStft::Error
                }
                Err(_) => {
                    eprintln!("录音时频图计算异常终止");
                    DisplayStft::Error
                }
            };
            progress.set_stft(state);
        }) {
            eprintln!("无法启动录音时频图线程：{error}");
            self.set_stft(DisplayStft::Error);
        }
    }

    pub(crate) fn snapshot(&self, job_id: &str, config_id: i64, audio_data_id: &str) -> Value {
        // Keep result expansion out of the progress lock. Cancelling data
        // visualization must never wait on JSON or stdout.
        let phase = self
            .phase
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let mut status = json!({"job_id":job_id,"config_id":config_id.to_string(),"audio_data_id":audio_data_id});
        status["phase"] = json!(match &phase {
            Phase::Queued => "queued",
            Phase::Running | Phase::AcousticUnavailable => "running",
            Phase::Complete { .. } => "complete",
            Phase::AcousticCapacity | Phase::Failed(_) => "failed",
        });
        if let Some(review) = self.ai_review() {
            status["ai"] = json!(review);
        }
        match phase {
            Phase::Complete { result, judgment } => {
                status["result"] = json!(result.as_ref());
                if let Err(detail) = judgment {
                    status["judgment_save_error"] = json!(detail);
                }
                let stft = self.stft.lock().unwrap_or_else(|error| error.into_inner()).clone();
                status["stft_state"] = match stft {
                    DisplayStft::Loading => json!("loading"),
                    DisplayStft::Ready(data) => {
                        status["stft"] = (*data).clone();
                        json!("ready")
                    }
                    DisplayStft::Error => json!("error"),
                };
            }
            Phase::AcousticCapacity => status["detail"] = json!(ACOUSTIC_CAPACITY_DETAIL),
            Phase::AcousticUnavailable => status["detail"] = json!(ACOUSTIC_UNAVAILABLE_DETAIL),
            Phase::Failed(detail) => status["detail"] = json!(detail),
            _ => {}
        }
        status
    }
}

struct Task {
    database_path: PathBuf,
    request_id: String,
    progress: Arc<Progress>,
    epoch: u64,
    receipt_revision: u64,
}

#[derive(Clone)]
pub(crate) struct Submitter {
    tasks: mpsc::SyncSender<Task>,
    control: Arc<WorkerControl>,
    epoch: u64,
}

impl Submitter {
    pub(crate) fn submit(
        &self,
        database_path: PathBuf,
        request_id: String,
        progress: Arc<Progress>,
    ) {
        if progress.cancelled() || !self.control.active(self.epoch) {
            return;
        }
        let task = Task {
            database_path,
            request_id,
            progress,
            epoch: self.epoch,
            receipt_revision: self.control.review_revision.load(Ordering::Acquire),
        };
        // Count before sending because the single owner can receive immediately.
        self.control
            .production_pending
            .fetch_add(1, Ordering::AcqRel);
        if let Err(error) = self.tasks.try_send(task) {
            self.control
                .production_pending
                .fetch_sub(1, Ordering::AcqRel);
            match error {
                mpsc::TrySendError::Full(task) => task.progress.fail("分析队列已满，录音已入库"),
                mpsc::TrySendError::Disconnected(task) => task.progress.fail("录音分析线程不可用"),
            }
        }
    }
}

#[derive(Clone, Serialize)]
pub(crate) struct ReviewAiSnapshot {
    pub(crate) phase: &'static str,
    pub(crate) review: ai_inference::Review,
    pub(crate) check: CheckStatus,
    pub(crate) persisted: bool,
}

impl ReviewAiSnapshot {
    fn unavailable(
        phase: &'static str,
        module_status: &'static str,
        detail: Option<String>,
    ) -> Self {
        Self {
            phase,
            review: ai_inference::Review::state(module_status, detail),
            check: CheckStatus::Unavailable,
            persisted: false,
        }
    }
}

pub(crate) struct ReviewAiProgress(Mutex<ReviewAiSnapshot>);

impl Default for ReviewAiProgress {
    fn default() -> Self {
        Self(Mutex::new(ReviewAiSnapshot::unavailable(
            "queued", "queued", None,
        )))
    }
}

impl ReviewAiProgress {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn snapshot(&self) -> ReviewAiSnapshot {
        self.state().clone()
    }

    pub(crate) fn fail(&self, detail: impl Into<String>) {
        self.fail_with_status("preflight_error", detail.into());
    }

    fn state(&self) -> MutexGuard<'_, ReviewAiSnapshot> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn start(&self) -> bool {
        let mut snapshot = self.state();
        if snapshot.phase != "queued" {
            return false;
        }
        *snapshot = ReviewAiSnapshot::unavailable("running", "running", None);
        true
    }

    fn finish(&self, result: ReviewAiSnapshot) {
        let mut snapshot = self.state();
        if matches!(snapshot.phase, "queued" | "running") {
            *snapshot = result;
        }
    }

    fn fail_with_status(&self, module_status: &'static str, detail: String) {
        self.finish(ReviewAiSnapshot::unavailable(
            "failed",
            module_status,
            Some(detail),
        ));
    }

    fn cancel(&self, detail: &str) {
        self.finish(ReviewAiSnapshot::unavailable(
            "cancelled",
            "cancelled",
            Some(detail.into()),
        ));
    }
}

pub(crate) struct ReviewAiTask {
    pub(crate) database_path: PathBuf,
    pub(crate) recording_request: String,
    pub(crate) audio_data_id: String,
    pub(crate) config_id: i64,
    pub(crate) frames: Range<u64>,
    pub(crate) cancelled: Arc<AtomicBool>,
    pub(crate) parent_cancelled: Arc<AtomicBool>,
    pub(crate) progress: Arc<ReviewAiProgress>,
}

impl ReviewAiTask {
    fn revoked(&self) -> bool {
        self.cancelled.load(Ordering::Acquire) || self.parent_cancelled.load(Ordering::Acquire)
    }
}

struct QueuedReview {
    task: ReviewAiTask,
    epoch: u64,
    revision: u64,
}

#[derive(Clone)]
pub(crate) struct ReviewAiSubmitter {
    control: Arc<WorkerControl>,
    epoch: u64,
}

impl ReviewAiSubmitter {
    pub(crate) fn submit(&self, task: ReviewAiTask) -> Result<(), (&'static str, String)> {
        if task.frames.is_empty() {
            return Err(("INVALID_ARGUMENT", "AI 复核帧区间无效".into()));
        }
        let old = {
            let mut pending = self.control.review_slot();
            if !self.control.active(self.epoch) || task.revoked() {
                return Err(("STALE_AI_REVIEW", "录音复核已结束，请重新选择录音".into()));
            }
            let revision = self.control.review_revision.load(Ordering::Acquire);
            if pending.as_ref().is_some_and(|queued| {
                self.control.active(queued.epoch)
                    && queued.revision == revision
                    && !queued.task.revoked()
            }) {
                return Err(("AI_REVIEW_BUSY", "已有一个 AI 复核等待处理".into()));
            }
            pending.replace(QueuedReview {
                task,
                epoch: self.epoch,
                revision,
            })
        };
        if let Some(old) = old {
            old.task.progress.cancel("复核范围或登录会话已变化");
        }
        Ok(())
    }
}

pub(crate) struct AnalysisWorker {
    tasks: mpsc::SyncSender<Task>,
    thread: JoinHandle<()>,
    control: Arc<WorkerControl>,
}

#[derive(Default)]
struct WorkerControl {
    stop: AtomicBool,
    epoch: AtomicU64,
    production_pending: AtomicUsize,
    review: Mutex<Option<QueuedReview>>,
    review_revision: AtomicU64,
    review_publishing: Mutex<bool>,
    published: Condvar,
}

impl WorkerControl {
    fn active(&self, epoch: u64) -> bool {
        !self.stop.load(Ordering::Acquire) && self.epoch.load(Ordering::Acquire) == epoch
    }

    fn production_waiting(&self) -> bool {
        self.production_pending.load(Ordering::Acquire) != 0
    }

    fn review_slot(&self) -> MutexGuard<'_, Option<QueuedReview>> {
        self.review
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn take_review(&self) -> Option<QueuedReview> {
        let mut pending = self.review_slot();
        if self.production_waiting() {
            return None;
        }
        pending.take()
    }

    fn publication_state(&self) -> MutexGuard<'_, bool> {
        self.review_publishing
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn begin_receipt_publication(
        &self,
        cancelled: impl FnOnce() -> bool,
    ) -> Option<ReviewPublication<'_>> {
        let mut publishing = self.publication_state();
        if cancelled() {
            return None;
        }
        *publishing = true;
        Some(ReviewPublication(self))
    }

    fn yield_review_for_capture(&self, timeout: Duration) -> Result<(), (&'static str, String)> {
        self.review_revision.fetch_add(1, Ordering::AcqRel);
        let (publishing, _) = self
            .published
            .wait_timeout_while(self.publication_state(), timeout, |publishing| *publishing)
            .unwrap_or_else(|error| error.into_inner());
        if *publishing {
            Err((
                "AI_REVIEW_YIELD_PENDING",
                "正在结束 AI 复核凭证入库，请稍后开始录音".into(),
            ))
        } else {
            Ok(())
        }
    }
}

struct ReviewPublication<'a>(&'a WorkerControl);

impl Drop for ReviewPublication<'_> {
    fn drop(&mut self) {
        *self.0.publication_state() = false;
        self.0.published.notify_all();
    }
}

impl AnalysisWorker {
    pub(crate) fn start(resources: Arc<RuntimeResources>) -> std::io::Result<Self> {
        let data_root = crate::database::configured_base_directory().join("data");
        let golden_root = data_root.join("golden_samples");
        let ai_root = data_root.join("ai_runs");
        let control = Arc::new(WorkerControl::default());
        let worker_control = Arc::clone(&control);
        let (sender, tasks) = mpsc::sync_channel::<Task>(1);
        let thread = thread::Builder::new()
            .name("record-analysis".into())
            .spawn(move || {
                crate::runtime_resources::lower_current_thread_priority();
                let mut supervisor = ai_runtime::Supervisor::default();
                let mut owner_epoch = worker_control.epoch.load(Ordering::Acquire);
                let mut registry_generation = resources.ai_registry_generation();
                while !worker_control.stop.load(Ordering::Acquire) {
                    let task = tasks.recv_timeout(Duration::from_millis(80));
                    let epoch = worker_control.epoch.load(Ordering::Acquire);
                    let generation = resources.ai_registry_generation();
                    if owner_epoch != epoch || registry_generation != generation {
                        supervisor.shutdown();
                        owner_epoch = epoch;
                        registry_generation = generation;
                    }
                    match task {
                        Ok(task) => {
                            worker_control
                                .production_pending
                                .fetch_sub(1, Ordering::AcqRel);
                            if worker_control.active(task.epoch) && !task.progress.cancelled() {
                                run(
                                    task,
                                    &resources,
                                    &golden_root,
                                    &ai_root,
                                    &worker_control,
                                    &mut supervisor,
                                );
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if let Some(review) = worker_control.take_review() {
                                run_review(
                                    review,
                                    &resources,
                                    &ai_root,
                                    &worker_control,
                                    &mut supervisor,
                                );
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                let review = worker_control.review_slot().take();
                if let Some(review) = review {
                    review.task.progress.cancel("复核工作器已关闭");
                }
                if !supervisor.shutdown() {
                    eprintln!("AI 工具链结束状态尚未确认");
                }
            })?;
        Ok(Self {
            tasks: sender,
            thread,
            control,
        })
    }

    pub(crate) fn submitter(&self) -> Submitter {
        Submitter {
            tasks: self.tasks.clone(),
            control: Arc::clone(&self.control),
            epoch: self.control.epoch.load(Ordering::Acquire),
        }
    }

    pub(crate) fn review_submitter(&self) -> ReviewAiSubmitter {
        ReviewAiSubmitter {
            control: Arc::clone(&self.control),
            epoch: self.control.epoch.load(Ordering::Acquire),
        }
    }

    /// Preempt optional review, waiting only if a receipt currently owns or
    /// is about to acquire the storage lease. Inference never holds this gate.
    pub(crate) fn yield_review_for_capture(
        &self,
        timeout: Duration,
    ) -> Result<(), (&'static str, String)> {
        self.control.yield_review_for_capture(timeout)
    }

    pub(crate) fn end_session(&self) {
        self.control.epoch.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn shutdown(self) {
        self.control.stop.store(true, Ordering::Release);
        drop(self.tasks);
        let _ = self.thread.join();
    }
}

fn run_review(
    queued: QueuedReview,
    resources: &Arc<RuntimeResources>,
    ai_root: &Path,
    control: &Arc<WorkerControl>,
    supervisor: &mut ai_runtime::Supervisor,
) {
    let QueuedReview {
        task,
        epoch,
        revision,
    } = queued;
    let task = Arc::new(task);
    let progress = &task.progress;
    let interruption = {
        let task = Arc::clone(&task);
        let control = Arc::clone(control);
        let resources = Arc::clone(resources);
        let registry_generation = resources.ai_registry_generation();
        move || {
            if !control.active(epoch) || task.revoked() {
                Some("复核范围或登录会话已变化")
            } else if control.review_revision.load(Ordering::Acquire) != revision
                || resources.capture_active()
            {
                Some("AI 复核已让位给新的录音")
            } else if control.production_waiting() {
                Some("AI 复核已让位给生产分析")
            } else if resources.ai_registry_generation() != registry_generation {
                Some("AI 工具链已变化，请重新复核")
            } else {
                None
            }
        }
    };
    let cancelled = {
        let interruption = interruption.clone();
        move || interruption().is_some()
    };
    let observe_cancellation = || {
        if let Some(detail) = interruption() {
            progress.cancel(detail);
            true
        } else {
            false
        }
    };
    if observe_cancellation() || !progress.start() {
        return;
    }
    let database_path = match task.database_path.canonicalize() {
        Ok(path) => path,
        Err(error) => {
            progress.fail(format!("无法定位录音数据库：{error}"));
            return;
        }
    };
    let verified = std::panic::catch_unwind(|| {
        RecordedReview::open_for_ai(
            &database_path,
            &task.recording_request,
            &task.audio_data_id,
            task.config_id,
            cancelled.clone(),
        )
        .map_err(|error| error.to_string())
    })
    .unwrap_or_else(|_| Err("AI 复核录音核验异常终止".into()));
    if observe_cancellation() {
        return;
    }
    let verified = match verified {
        Ok(recording) => recording,
        Err(detail) => {
            progress.fail(detail);
            return;
        }
    };
    let trial = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        ai_inference::execute_review(
            supervisor,
            &database_path,
            ai_root,
            verified.manifest(),
            task.frames.clone(),
            &cancelled,
        )
    }));
    let trial = match trial {
        Ok(result) => result,
        Err(_) => {
            supervisor.shutdown();
            Err("AI 复核推理异常终止".into())
        }
    };
    if observe_cancellation() {
        return;
    }
    let trial = match trial {
        Ok(trial) => trial,
        Err(detail) => {
            progress.fail(detail);
            return;
        }
    };
    let saved = publish_ai_receipt(control, resources, &cancelled, || {
        trial.persist_review(
            &database_path,
            &task.recording_request,
            verified.manifest(),
            cancelled.clone(),
        )
    });
    match saved {
        Ok(true) => progress.finish(ReviewAiSnapshot {
            phase: "complete",
            review: trial.review,
            check: trial.check,
            persisted: true,
        }),
        Ok(false) => progress.cancel(interruption().unwrap_or("AI 复核已取消")),
        Err(detail) => {
            if !observe_cancellation() {
                progress.fail_with_status(
                    "persistence_error",
                    format!("AI 复核凭证入库待核对：{detail}"),
                );
            }
        }
    }
}

fn publish_ai_receipt(
    control: &WorkerControl,
    resources: &Arc<RuntimeResources>,
    cancelled: &impl Fn() -> bool,
    write: impl FnOnce() -> Result<CommittedJudgment, ManifestError>,
) -> Result<bool, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(_publication) = control.begin_receipt_publication(cancelled) else {
            return Ok(false);
        };
        let _lease = resources
            .begin(Work::Storage)
            .map_err(|(_, detail)| detail)?;
        if cancelled() {
            return Ok(false);
        }
        write().map(|_| true).map_err(|error| error.to_string())
    }))
    .unwrap_or_else(|_| Err("AI 执行凭证提交结果待核对".into()))
}

fn run(
    task: Task,
    resources: &Arc<RuntimeResources>,
    golden_root: &Path,
    ai_root: &Path,
    control: &Arc<WorkerControl>,
    supervisor: &mut ai_runtime::Supervisor,
) {
    task.progress.set(Phase::Running);
    let epoch = task.epoch;
    let active = || control.active(epoch) && !task.progress.cancelled();
    let analysis = std::panic::catch_unwind(|| {
        let progress = Arc::clone(&task.progress);
        let resources = Arc::clone(resources);
        let control = Arc::clone(control);
        analyze_reserved_recording_for_execution_with_golden_options(
            &task.database_path,
            &task.request_id,
            golden_root,
            AnalysisOptions { include_display_stft: false },
            move || progress.cancelled() || !control.active(epoch) || resources.capture_active(),
        )
    });
    if !active() {
        return;
    }
    match analysis {
        Ok(Ok(CommittedAnalysis::Complete(mut analysis))) => {
            let judgment = if let Some(recording) = analysis.ai_recording() {
                let judgment = &analysis.result().judgment;
                if judgment.has_unavailable_acoustic_checks()
                    && !judgment.has_steady_segment_failure()
                {
                    task.progress.set(Phase::AcousticUnavailable);
                }
                let trial = execute_configured_ai(
                    &task,
                    ai_root,
                    recording,
                    supervisor,
                    configured_ai_cancellation(&task, resources, control),
                );
                if !active() {
                    if let Ok(trial) = &trial {
                        trial.retain_pending(&task.request_id, "session_or_recording_changed");
                    }
                    return;
                }
                match trial {
                    Ok(trial) => {
                        analysis.apply_ai_check(trial.check, trial.review.detail.clone());
                        // Publication is the only AI step that reserves storage.
                        let saved = std::panic::catch_unwind(|| {
                            save_ai_judgment(&task, resources, control, &analysis, &trial)
                        })
                        .unwrap_or_else(|_| Err("AI 执行凭证或判定提交结果待核对".into()));
                        match &saved {
                            Ok(_) => task.progress.set_ai(trial.review),
                            Err(_) => {
                                trial.retain_pending(
                                    &task.request_id,
                                    "database_outcome_unconfirmed",
                                );
                                let detail = "AI 执行凭证或判定尚未确认入库";
                                analysis
                                    .apply_ai_check(CheckStatus::Unavailable, Some(detail.into()));
                                task.progress.set_ai(ai_inference::Review::state(
                                    "persistence_error",
                                    Some(detail.into()),
                                ));
                            }
                        }
                        saved
                    }
                    Err(detail) => {
                        analysis.apply_ai_check(CheckStatus::Unavailable, Some(detail.clone()));
                        task.progress
                            .set_ai(ai_inference::Review::state("process_error", Some(detail)));
                        Ok(None)
                    }
                }
            } else {
                std::panic::catch_unwind(|| save_automatic_judgment(&task, resources, &analysis))
                    .unwrap_or_else(|_| Err("自动判定提交结果待核对".into()))
            };
            if active() {
                let capture_generation = resources.capture_generation();
                task.progress.set(Phase::Complete {
                    result: Arc::new(analysis.into_result()),
                    judgment,
                });
                let resources = Arc::clone(resources);
                let control = Arc::clone(control);
                let Task { progress, database_path, request_id, .. } = task;
                progress.spawn_display_stft(move |progress| {
                    let cancelled = || progress.cancelled() || !control.active(epoch)
                        || resources.capture_active() || resources.capture_generation() != capture_generation;
                    let baseline = progress.snapshot("", 0, "");
                    let base_len = serde_json::to_vec(&baseline).map_err(|error| error.to_string())?.len();
                    let budget = HD_REPLY_LIMIT.checked_sub(base_len + STATUS_EXTRAS_BYTES)
                        .ok_or_else(|| "录音分析状态超过传输容量".to_owned())?;
                    #[cfg(all(test, feature = "production-audio"))]
                    {
                        let before_compute = progress.before_display_stft.lock().unwrap().take();
                        if let Some(before_compute) = before_compute {
                            before_compute();
                        }
                    }
                    let channels = compute_committed_recording_hd_stft(&database_path, &request_id, budget, cancelled)
                        .map_err(|error| error.to_string())?;
                    if cancelled() {
                        return Err("录音时频图计算已取消".into());
                    }
                    serde_json::to_value(channels).map_err(|error| error.to_string())
                });
            }
        }
        Ok(Ok(CommittedAnalysis::AcousticCapacity(recording))) => {
            task.progress
                .set_ai(ai_inference::Review::state("queued", None));
            task.progress.set(Phase::AcousticCapacity);
            run_configured_ai_without_judgment(
                &task, resources, ai_root, control, supervisor, &recording,
            );
            if active() {
                task.progress.fail(ACOUSTIC_CAPACITY_DETAIL);
            }
        }
        Ok(Err(error)) => task.progress.fail(error.to_string()),
        Err(_) => task
            .progress
            .fail("录音分析异常终止，原 WAV 和入库记录已保留"),
    }
}

fn configured_ai_cancellation(
    task: &Task,
    resources: &Arc<RuntimeResources>,
    control: &Arc<WorkerControl>,
) -> impl Fn() -> bool + Clone + Send + Sync + 'static {
    let epoch = task.epoch;
    let progress = Arc::clone(&task.progress);
    let resources = Arc::clone(resources);
    let control = Arc::clone(control);
    move || {
        !control.active(epoch)
            || progress.cancelled()
            || progress.yield_ai.load(Ordering::Acquire)
            || resources.capture_active()
    }
}

fn execute_configured_ai(
    task: &Task,
    ai_root: &Path,
    recording: &VerifiedCommittedRecording,
    supervisor: &mut ai_runtime::Supervisor,
    cancelled: impl Fn() -> bool + Send + Sync,
) -> Result<ai_inference::Trial, String> {
    task.progress
        .set_ai(ai_inference::Review::state("running", None));
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        ai_inference::execute(
            supervisor,
            &task.database_path,
            ai_root,
            recording,
            cancelled,
        )
    }))
    .unwrap_or_else(|_| {
        supervisor.shutdown();
        Err("AI 推理异常终止".into())
    })
}

fn run_configured_ai_without_judgment(
    task: &Task,
    resources: &Arc<RuntimeResources>,
    ai_root: &Path,
    control: &Arc<WorkerControl>,
    supervisor: &mut ai_runtime::Supervisor,
    recording: &VerifiedCommittedRecording,
) {
    let cancelled = receipt_cancellation(task, resources, control);
    let cancelled_status =
        || ai_inference::Review::state("cancelled", Some("AI 执行已让位给新的录音或会话".into()));
    if cancelled() {
        task.progress.set_ai(cancelled_status());
        return;
    }
    let trial = match execute_configured_ai(task, ai_root, recording, supervisor, &cancelled) {
        Ok(trial) => trial,
        Err(detail) => {
            let status = if cancelled() {
                cancelled_status()
            } else {
                ai_inference::Review::state("process_error", Some(detail))
            };
            task.progress.set_ai(status);
            return;
        }
    };
    let saved = task
        .database_path
        .canonicalize()
        .map_err(|error| error.to_string())
        .and_then(|database_path| {
            publish_ai_receipt(control, resources, &cancelled, || {
                trial.persist_configured_receipt(
                    &database_path,
                    &task.request_id,
                    recording,
                    cancelled.clone(),
                )
            })
        });
    let status = match saved {
        Ok(true) => trial.review,
        Ok(false) => {
            trial.retain_pending(&task.request_id, "session_or_recording_changed");
            cancelled_status()
        }
        Err(detail) => {
            trial.retain_pending(&task.request_id, "database_outcome_unconfirmed");
            if cancelled() {
                cancelled_status()
            } else {
                ai_inference::Review::state(
                    "persistence_error",
                    Some(format!("AI 执行凭证入库待核对：{detail}")),
                )
            }
        }
    };
    task.progress.set_ai(status);
}

fn receipt_cancellation(
    task: &Task,
    resources: &Arc<RuntimeResources>,
    control: &Arc<WorkerControl>,
) -> impl Fn() -> bool + Clone + Send + Sync + 'static {
    let revision = task.receipt_revision;
    let stop = configured_ai_cancellation(task, resources, control);
    let control = Arc::clone(control);
    move || stop() || control.review_revision.load(Ordering::Acquire) != revision
}

fn automatic_label(analysis: &ReservedRecordAnalysis) -> Option<JudgmentLabel> {
    match analysis.verified_status() {
        Some(JudgmentStatus::Ok) => Some(JudgmentLabel::Ok),
        Some(JudgmentStatus::Ng) => Some(JudgmentLabel::Ng),
        _ => None,
    }
}

fn confirmed_label(saved: CommittedJudgment, wanted: JudgmentLabel) -> Option<JudgmentLabel> {
    // A manual decision is still the business record.
    (saved.label.as_deref() == Some(wanted.as_str())
        && saved.label_source.as_deref() == Some(JudgmentSource::Auto.as_str()))
    .then_some(wanted)
}

fn save_ai_judgment(
    task: &Task,
    resources: &Arc<RuntimeResources>,
    control: &Arc<WorkerControl>,
    analysis: &ReservedRecordAnalysis,
    trial: &ai_inference::Trial,
) -> Result<Option<JudgmentLabel>, String> {
    let database_path = task
        .database_path
        .canonicalize()
        .map_err(|error| format!("无法定位录音数据库：{error}"))?;
    let judgment = &analysis.result().judgment;
    if judgment.has_unavailable_acoustic_checks()
        && !(judgment.has_steady_segment_failure()
            && analysis.verified_status() == Some(JudgmentStatus::Ng))
    {
        let recording = analysis.ai_recording().ok_or("录音缺少已核验的 AI 任务")?;
        let cancelled = receipt_cancellation(task, resources, control);
        let saved = publish_ai_receipt(control, resources, &cancelled, || {
            trial.persist_configured_receipt(
                &database_path,
                &task.request_id,
                recording,
                cancelled.clone(),
            )
        })?;
        return saved
            .then_some(None)
            .ok_or("AI 执行结果待核对，录音优先".into());
    }
    let _lease = resources
        .begin(Work::Storage)
        .map_err(|(_, detail)| format!("AI 执行凭证尚未保存：{detail}"))?;
    if task.progress.cancelled() {
        return Ok(None);
    }
    let label = automatic_label(analysis);
    let manifest = analysis.ai_manifest().ok_or("录音缺少已冻结的 AI 任务")?;
    let saved = trial
        .persist(&database_path, &task.request_id, manifest, label)
        .map_err(|error| format!("AI 执行凭证或判定入库待核对：{error}"))?;
    Ok(label.and_then(|label| confirmed_label(saved, label)))
}

fn save_automatic_judgment(
    task: &Task,
    resources: &Arc<RuntimeResources>,
    analysis: &ReservedRecordAnalysis,
) -> Result<Option<JudgmentLabel>, String> {
    let Some(label) = automatic_label(analysis) else {
        return Ok(None);
    };
    if task.progress.cancelled() {
        return Ok(None);
    }
    // Calculating a label holds no recording resources. Take a short storage
    // lease only for publication and never wait behind concurrent capture.
    let _lease = resources
        .begin(Work::Storage)
        .map_err(|(_, detail)| format!("自动判定尚未保存：{detail}"))?;
    if task.progress.cancelled() {
        return Ok(None);
    }
    let database_path = task
        .database_path
        .canonicalize()
        .map_err(|error| format!("无法定位录音数据库：{error}"))?;
    let saved = ManifestStore::write_committed_judgment(
        &database_path,
        &task.request_id,
        &analysis.result().audio_data_id,
        label,
        JudgmentSource::Auto,
    )
    .map_err(|error| format!("自动判定入库待核对：{error}"))?;
    // An existing manual judgment intentionally wins over an automatic
    // write. A successful call alone is not proof of the expected PLC result.
    if saved.label.as_deref() != Some(label.as_str())
        || saved.label_source.as_deref() != Some(JudgmentSource::Auto.as_str())
    {
        return Err("录音已有其他判定，无法确认本次自动判定入库".into());
    }
    Ok(Some(label))
}

#[cfg(all(test, feature = "production-audio"))]
mod publication_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use jingchen_backend::record_analysis::{
        ChannelAnalysis, LevelTrace, LoudnessTrace, RecordJudgment, ScoreTrace,
    };
    use jingchen_backend::vibration_payload::build_vibration_payload;

    fn review_task() -> ReviewAiTask {
        ReviewAiTask {
            database_path: PathBuf::from("unopened-review-fixture.db"),
            recording_request: "recording-request".into(),
            audio_data_id: "audio-id".into(),
            config_id: 1,
            frames: 2..5,
            cancelled: Arc::default(),
            parent_cancelled: Arc::default(),
            progress: Arc::new(ReviewAiProgress::new()),
        }
    }

    #[test]
    fn optional_ai_review_queue_yields_to_production_and_replaces_revoked_work() {
        let control = Arc::new(WorkerControl::default());
        let review = ReviewAiSubmitter {
            control: Arc::clone(&control),
            epoch: 0,
        };
        let head = review_task();
        let cancel_head = Arc::clone(&head.cancelled);
        let head_progress = Arc::clone(&head.progress);
        review.submit(head).unwrap();
        assert_eq!(
            review.submit(review_task()).unwrap_err().0,
            "AI_REVIEW_BUSY"
        );

        let (tx, rx) = mpsc::sync_channel(1);
        let production = Submitter {
            tasks: tx,
            control: Arc::clone(&control),
            epoch: 0,
        };
        production.submit(PathBuf::new(), "production".into(), Arc::default());
        assert!(control.take_review().is_none());
        let scheduled = rx.try_recv().unwrap();
        assert_eq!(scheduled.request_id, "production");
        assert_eq!(
            scheduled.receipt_revision,
            control.review_revision.load(Ordering::Acquire)
        );
        control.production_pending.fetch_sub(1, Ordering::AcqRel);

        cancel_head.store(true, Ordering::Release);
        let next = review_task();
        let expected = Arc::clone(&next.progress);
        review.submit(next).unwrap();
        assert_eq!(head_progress.snapshot().phase, "cancelled");
        assert!(Arc::ptr_eq(
            &control.take_review().unwrap().task.progress,
            &expected
        ));

        control.epoch.fetch_add(1, Ordering::AcqRel);
        assert_eq!(
            review.submit(review_task()).unwrap_err().0,
            "STALE_AI_REVIEW"
        );
    }

    #[test]
    fn acoustic_capacity_reports_plc_unavailable_while_ai_is_queued() {
        let progress = Progress::default();
        progress.set_ai(ai_inference::Review::state("queued", None));
        progress.set(Phase::AcousticCapacity);
        assert_eq!(
            progress.factory_judgment(),
            FactoryJudgment::Unavailable(ACOUSTIC_CAPACITY_DETAIL.into())
        );
        assert!(!progress.settled());
        let status = progress.snapshot("job", 1, "audio");
        assert_eq!(status["phase"], "failed");
        assert_eq!(status["detail"], ACOUSTIC_CAPACITY_DETAIL);
        assert_eq!(status["ai"]["module_status"], "queued");
        assert!(progress.prepare_next_factory_capture());
        assert!(progress.yield_ai.load(Ordering::Acquire));
        progress.fail(ACOUSTIC_CAPACITY_DETAIL);
        assert!(progress.settled());
    }

    #[test]
    fn next_factory_capture_can_take_priority_over_a_receipt_only_attempt() {
        let progress = Progress::default();
        progress.set(Phase::Running);
        assert!(!progress.prepare_next_factory_capture());
        assert!(!progress.yield_ai.load(Ordering::Acquire));
        progress.set(Phase::AcousticUnavailable);
        assert_eq!(
            progress.factory_judgment(),
            FactoryJudgment::Unavailable(ACOUSTIC_UNAVAILABLE_DETAIL.into())
        );
        assert!(progress.prepare_next_factory_capture());
        assert!(progress.yield_ai.load(Ordering::Acquire));
        assert!(!progress.settled());
    }

    #[test]
    fn optional_ai_review_capture_yield_only_waits_for_receipt_publication() {
        let control = WorkerControl::default();
        let resources = Arc::new(RuntimeResources::default());
        let running = ReviewAiProgress::new();
        assert!(running.start());
        let revision = control.review_revision.load(Ordering::Acquire);
        control.yield_review_for_capture(Duration::ZERO).unwrap();
        assert!(control
            .begin_receipt_publication(
                || control.review_revision.load(Ordering::Acquire) != revision
            )
            .is_none());
        let capture = resources.begin(Work::Capture).unwrap();
        drop(capture);

        let publication = control.begin_receipt_publication(|| false).unwrap();
        let storage = resources.begin(Work::Storage).unwrap();
        assert_eq!(
            control
                .yield_review_for_capture(Duration::ZERO)
                .unwrap_err()
                .0,
            "AI_REVIEW_YIELD_PENDING"
        );
        drop(storage);
        drop(publication);
        control.yield_review_for_capture(Duration::ZERO).unwrap();
        let _capture = resources.begin(Work::Capture).unwrap();
    }

    #[test]
    fn optional_ai_review_failure_exposes_an_unavailable_unpersisted_attempt() {
        let task = review_task();
        assert_eq!(task.progress.snapshot().review.module_status, "queued");
        assert!(task.progress.start());
        assert_eq!(task.progress.snapshot().review.module_status, "running");
        task.progress.fail("未找到已冻结工具链");
        let failure = task.progress.snapshot();
        assert_eq!(failure.phase, "failed");
        assert_eq!(failure.check, CheckStatus::Unavailable);
        assert!(!failure.persisted);
        assert_eq!(failure.review.detail.as_deref(), Some("未找到已冻结工具链"));
        assert!(!task.progress.start());
    }

    #[test]
    fn factory_publish_requires_a_persisted_label_and_calibrated_metrics() {
        let channel =
            |source_channel, role, calibrated, levels_db, spl_max_db, maximum| ChannelAnalysis {
                source_channel,
                role,
                calibrated,
                waveform: Vec::new(),
                fft: None,
                stft: None,
                stft_score: None,
                stft_score_enabled: role == ChannelRole::Sound,
                octave: None,
                spl_leq_db: Some(150.0),
                spl_min_db: None,
                spl_max_db: Some(spl_max_db),
                spl_trace: Some(LevelTrace {
                    times_sec: vec![0.0, 0.1],
                    levels_db,
                }),
                loudness: Some(LoudnessTrace {
                    times_sec: vec![0.1],
                    values: vec![60.0],
                    unit: "phon",
                    max: Some(65.0),
                    average: Some(60.0),
                    max_sone: Some(maximum),
                    average_sone: Some(4.0),
                }),
                steady_segment: None,
                vibration: None,
                warnings: Vec::new(),
            };
        let mut vibration = channel(
            2,
            ChannelRole::Vibration,
            true,
            vec![Some(111.0), None],
            111.0,
            100.0,
        );
        vibration.vibration = build_vibration_payload(2, &[0.25; 1024], 8000.0, Some(1.0)).unwrap();
        let score = |value| {
            Some(ScoreTrace {
                times_sec: vec![0.064],
                scores: vec![value],
                summary_score: value,
                summary_mode: "mean",
                percentile: None,
            })
        };
        let mut primary = channel(
            4,
            ChannelRole::Sound,
            true,
            vec![None, Some(139.0)],
            89.0,
            6.0,
        );
        primary.stft_score = score(73.125);
        let mut secondary = channel(
            1,
            ChannelRole::Sound,
            true,
            vec![None, Some(144.0)],
            70.0,
            2.75,
        );
        secondary.stft_score = score(20.0);
        let result = Arc::new(RecordAnalysis {
            audio_data_id: "fixture".into(),
            sample_rate: 8000,
            start_frame: 0,
            end_frame: 1024,
            dashboard_layout: Value::Null,
            channels: vec![
                primary,
                channel(
                    0,
                    ChannelRole::Sound,
                    false,
                    vec![None, Some(140.0)],
                    140.0,
                    150.0,
                ),
                vibration,
                secondary,
            ],
            judgment: RecordJudgment {
                status: JudgmentStatus::Ok,
                checks: Vec::new(),
            },
        });
        let progress = Progress::default();
        assert_eq!(progress.factory_judgment(), FactoryJudgment::Pending);
        progress.set(Phase::Complete {
            result: Arc::clone(&result),
            judgment: Ok(None),
        });
        assert!(matches!(
            progress.factory_judgment(),
            FactoryJudgment::Unavailable(_)
        ));
        progress.set(Phase::Complete {
            result: Arc::clone(&result),
            judgment: Err("核验待确认".into()),
        });
        assert_eq!(
            progress.factory_judgment(),
            FactoryJudgment::Unavailable("核验待确认".into())
        );
        assert_eq!(
            progress.snapshot("fixture-job", 1, "fixture")["judgment_save_error"],
            "核验待确认"
        );
        assert_eq!(progress.snapshot("fixture-job", 1, "fixture")["stft_state"], "loading");
        let progress = Arc::new(progress);
        progress.set(Phase::Complete {
            result,
            judgment: Ok(Some(JudgmentLabel::Ok)),
        });
        let (release, wait) = mpsc::channel();
        progress.spawn_display_stft(move |_| {
            wait.recv_timeout(Duration::from_secs(3)).unwrap();
            let mut dsp = jingchen_backend::dsp::DspEngine::new();
            let grid = dsp.compute_quantized_stft_grid_cancellable(&[0.125; 512], 8000.0, 1.5, 256, 64, &|| false).unwrap();
            grid.encode_tile(0, HD_REPLY_LIMIT, |tile| json!({"0":
                jingchen_backend::record_analysis::QuantizedStftChannelPayload { unit: "dB".into(), color_scale_db: None, tile }
            })).map_err(|error| error.to_string())
        });
        let status = || progress.snapshot("fixture-job", 1, "fixture");
        assert_eq!(status()["phase"], "complete");
        assert_eq!(status()["stft_state"], "loading");
        assert_eq!(
            progress.factory_judgment(),
            FactoryJudgment::Persisted {
                label: JudgmentLabel::Ok,
                metrics: ResultMetrics {
                    stft_score: StftScore::Measured(73.125),
                    max_spl_db: AcousticPeak::Measured(89.0),
                    max_loudness_sone: AcousticPeak::Measured(6.0),
                    vibration_rms: Some(0.25),
                    ai_score: None,
                },
            }
        );
        release.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let ready = loop {
            let status = status();
            if status["stft_state"] == "ready" { break status; }
            assert!(std::time::Instant::now() < deadline, "{status}");
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(ready["stft"]["0"]["unit"], "dB");
        assert_eq!(ready["stft"]["0"]["tile"]["time_start_sec"], 1.516);
        let wire = crate::encode_analysis_status(json!({"id":1,"result":ready})).unwrap();
        assert!(wire.len() < HD_REPLY_LIMIT);

        // A large outer envelope must not discard completion or judgment when
        // only the optional STFT pushes the real wire reply over the limit.
        let over = json!({"id":"escaped\n".repeat(1000),"result":{
            "phase":"complete","stft_state":"ready","stft":"x".repeat(HD_REPLY_LIMIT)}});
        let wire = crate::encode_analysis_status(over).unwrap();
        assert!(wire.len() < HD_REPLY_LIMIT);
        let bounded: Value = serde_json::from_slice(&wire).unwrap();
        assert_eq!(bounded["result"]["phase"], "complete");
        assert_eq!(bounded["result"]["stft_state"], "error");
        assert!(bounded["result"].get("stft").is_none());
    }

    #[test]
    fn next_recording_cancels_legacy_hd_stft_without_a_late_publication() {
        let old = Arc::new(Progress::default());
        let (started, running) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let (cancelled, acknowledged) = mpsc::channel();
        old.spawn_display_stft(move |progress| {
            started.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(3)).unwrap();
            cancelled.send(progress.cancelled()).unwrap();
            Ok(json!({"0":"late"}))
        });
        running.recv_timeout(Duration::from_secs(3)).unwrap();
        old.cancel();
        release.send(()).unwrap();
        assert!(acknowledged.recv_timeout(Duration::from_secs(3)).unwrap());
        assert!(matches!(*old.stft.lock().unwrap(), DisplayStft::Error));
    }
}
