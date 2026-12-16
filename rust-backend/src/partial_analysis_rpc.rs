//! Scoped, read-only analysis of verified early-stop recordings.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use jingchen_backend::capture_manifest::VerifiedPartialRecording;
use jingchen_backend::record_analysis::{
    analyze_verified_partial_recording, AnalysisError, RecordAnalysis,
};
use serde_json::{json, Value};

use crate::runtime_resources::{lower_current_thread_priority, RuntimeResources};

const YIELDED: &str = "早停分析已让位给新的录音";
const CLOSED: &str = "早停分析工作器已关闭";

#[derive(Clone)]
enum Phase {
    Queued,
    Running,
    Complete(Arc<RecordAnalysis>),
    Failed(String),
}

impl Phase {
    fn name(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Complete(_) => "complete",
            Self::Failed(_) => "failed",
        }
    }
}

#[derive(Default)]
pub(crate) struct Progress {
    phase: Mutex<Option<Phase>>,
    revoked: AtomicBool,
}

impl Progress {
    pub(crate) fn completed_result(&self) -> Option<Arc<RecordAnalysis>> {
        let phase = self.state();
        match phase.as_ref() {
            Some(Phase::Complete(result)) if !self.revoked() => Some(Arc::clone(result)),
            _ => None,
        }
    }

    pub(crate) fn phase(&self) -> Option<&'static str> {
        let state = self.state();
        if self.revoked() {
            return None;
        }
        state.as_ref().map(Phase::name)
    }

    pub(crate) fn snapshot(&self, job_id: &str, config_id: i64, request_id: &str) -> Option<Value> {
        // Chart expansion must not hold the progress lock or grow the
        // worker's queue. The ID from the reserved file has no business row.
        let phase = self.state().clone()?;
        if self.revoked() {
            return None;
        }
        let mut status = json!({
            "job_id": job_id,
            "config_id": config_id.to_string(),
            "request_id": request_id,
            "phase": phase.name(),
        });
        match phase {
            Phase::Complete(result) => {
                status["result"] = json!({
                    "sample_rate": result.sample_rate,
                    "start_frame": result.start_frame,
                    "end_frame": result.end_frame,
                    "channels": &result.channels,
                    "dashboard_layout": &result.dashboard_layout,
                    "judgment": &result.judgment,
                });
            }
            Phase::Failed(detail) => status["detail"] = json!(detail),
            _ => {}
        }
        (!self.revoked()).then_some(status)
    }

    pub(crate) fn cancel(&self) {
        self.revoked.store(true, Ordering::Release);
        let previous = self.state().take();
        drop(previous);
    }

    /// Called after eligibility is established, including when the worker
    /// could not start. A stale or completed job cannot be failed again.
    pub(crate) fn fail(&self, detail: impl Into<String>) {
        let failed = Phase::Failed(detail.into());
        let mut state = self.state();
        if !self.revoked() && !matches!(*state, Some(Phase::Complete(_) | Phase::Failed(_))) {
            *state = Some(failed);
        }
    }

    fn state(&self) -> MutexGuard<'_, Option<Phase>> {
        self.phase.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(crate) fn revoked(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
    }

    fn queue(&self) -> bool {
        let mut state = self.state();
        if self.revoked() || state.is_some() {
            return false;
        }
        *state = Some(Phase::Queued);
        true
    }

    fn start(&self) -> bool {
        let mut state = self.state();
        if self.revoked() || !matches!(*state, Some(Phase::Queued)) {
            return false;
        }
        *state = Some(Phase::Running);
        true
    }

    fn finish(&self, result: RecordAnalysis) {
        let mut state = self.state();
        if !self.revoked() && matches!(*state, Some(Phase::Running)) {
            *state = Some(Phase::Complete(Arc::new(result)));
        }
    }
}

// One pending task and one running task. The revision changes at the same
// time as the pending slot, so an older worker can detect replacement even
// after the newer task has been taken out of the slot.
struct Inbox<T> {
    pending: Mutex<Option<T>>,
    ready: Condvar,
    revision: AtomicU64,
    closed: AtomicBool,
}

impl<T> Inbox<T> {
    fn new() -> Self {
        Self {
            pending: Mutex::new(None),
            ready: Condvar::new(),
            revision: AtomicU64::new(0),
            closed: AtomicBool::new(false),
        }
    }

    fn offer(&self, task: T) -> Result<Option<T>, T> {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.closed.load(Ordering::Acquire) {
            return Err(task);
        }
        self.revision.fetch_add(1, Ordering::AcqRel);
        let previous = pending.replace(task);
        drop(pending);
        self.ready.notify_one();
        Ok(previous)
    }

    fn receive(&self) -> Option<(u64, T)> {
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut pending = self
            .ready
            .wait_while(pending, |task| {
                task.is_none() && !self.closed.load(Ordering::Acquire)
            })
            .unwrap_or_else(|error| error.into_inner());
        let task = pending.take()?;
        Some((self.revision.load(Ordering::Acquire), task))
    }

    fn close(&self) -> Option<T> {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.closed.store(true, Ordering::Release);
        let previous = pending.take();
        drop(pending);
        self.ready.notify_one();
        previous
    }

    fn interruption(&self, revision: u64, resources: &RuntimeResources) -> Option<&'static str> {
        if self.closed.load(Ordering::Acquire) {
            Some(CLOSED)
        } else if self.revision.load(Ordering::Acquire) != revision || resources.capture_active() {
            Some(YIELDED)
        } else {
            None
        }
    }
}

struct Task {
    database_path: PathBuf,
    proof: Arc<VerifiedPartialRecording>,
    progress: Arc<Progress>,
}

#[derive(Clone)]
pub(crate) struct Submitter(Arc<Inbox<Task>>);

impl Submitter {
    pub(crate) fn submit(
        &self,
        database_path: PathBuf,
        proof: Arc<VerifiedPartialRecording>,
        progress: Arc<Progress>,
    ) {
        if !progress.queue() {
            return;
        }
        match self.0.offer(Task {
            database_path,
            proof,
            progress,
        }) {
            Ok(Some(old)) => old.progress.fail(YIELDED),
            Ok(None) => {}
            Err(task) => task.progress.fail(CLOSED),
        }
    }
}

pub(crate) struct PartialAnalysisWorker {
    inbox: Arc<Inbox<Task>>,
    thread: Option<JoinHandle<()>>,
}

impl PartialAnalysisWorker {
    pub(crate) fn start(resources: Arc<RuntimeResources>) -> std::io::Result<Self> {
        let golden_root = crate::database::configured_base_directory()
            .join("data")
            .join("golden_samples");
        let inbox = Arc::new(Inbox::new());
        let worker = Arc::clone(&inbox);
        let thread = thread::Builder::new()
            .name("partial-record-analysis".into())
            .spawn(move || {
                lower_current_thread_priority();
                while let Some((revision, task)) = worker.receive() {
                    run(task, &golden_root, &worker, &resources, revision);
                }
            })?;
        Ok(Self {
            inbox,
            thread: Some(thread),
        })
    }

    pub(crate) fn submitter(&self) -> Submitter {
        Submitter(Arc::clone(&self.inbox))
    }

    pub(crate) fn shutdown(mut self) {
        self.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    fn close(&self) {
        if let Some(task) = self.inbox.close() {
            task.progress.fail(CLOSED);
        }
    }
}

impl Drop for PartialAnalysisWorker {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.close();
        }
    }
}

fn run(
    task: Task,
    golden_root: &Path,
    inbox: &Arc<Inbox<Task>>,
    resources: &Arc<RuntimeResources>,
    revision: u64,
) {
    if let Some(reason) = inbox.interruption(revision, resources) {
        task.progress.fail(reason);
        return;
    }
    if !task.progress.start() {
        return;
    }
    let cancelled = {
        let progress = Arc::clone(&task.progress);
        let inbox = Arc::clone(inbox);
        let resources = Arc::clone(resources);
        move || progress.revoked() || inbox.interruption(revision, &resources).is_some()
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        analyze_verified_partial_recording(&task.database_path, &task.proof, golden_root, cancelled)
    }));
    if let Some(reason) = inbox.interruption(revision, resources) {
        task.progress.fail(reason);
        return;
    }
    match result {
        Ok(Ok(result)) => task.progress.finish(result),
        Ok(Err(AnalysisError::Cancelled)) => task.progress.fail(YIELDED),
        Ok(Err(error)) => task.progress.fail(error.to_string()),
        Err(_) => task.progress.fail("早停分析异常终止"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_resources::Work;
    use jingchen_backend::record_analysis::{JudgmentStatus, RecordJudgment};

    #[test]
    fn only_the_latest_queued_task_survives_and_capture_preempts_work() {
        let resources = Arc::new(RuntimeResources::default());
        let inbox = Inbox::new();
        assert_eq!(inbox.offer(1), Ok(None));
        let (first, task) = inbox.receive().unwrap();
        assert_eq!(task, 1);
        assert_eq!(inbox.interruption(first, &resources), None);
        assert_eq!(inbox.offer(2), Ok(None));
        assert_eq!(inbox.offer(3), Ok(Some(2)));
        assert_eq!(inbox.interruption(first, &resources), Some(YIELDED));
        let (current, task) = inbox.receive().unwrap();
        assert_eq!(task, 3);
        let capture = resources.begin(Work::Capture).unwrap();
        assert_eq!(inbox.interruption(current, &resources), Some(YIELDED));
        drop(capture);
        assert_eq!(inbox.offer(4), Ok(None));
        assert_eq!(inbox.close(), Some(4));
        assert_eq!(inbox.interruption(current, &resources), Some(CLOSED));
        assert_eq!(inbox.offer(5), Err(5));
        assert_eq!(inbox.receive(), None);
    }

    #[test]
    fn eligible_partial_result_carries_only_review_identity_until_revoked() {
        let progress = Progress::default();
        assert_eq!(progress.phase(), None);
        assert!(progress.snapshot("job", 1, "request").is_none());
        assert!(progress.queue());
        assert_eq!(progress.phase(), Some("queued"));
        assert!(!progress.queue());
        assert!(progress.start());
        assert_eq!(progress.phase(), Some("running"));
        progress.finish(RecordAnalysis {
            audio_data_id: "reserved-id-without-row".into(),
            sample_rate: 48_000,
            start_frame: 12,
            end_frame: 85,
            channels: Vec::new(),
            dashboard_layout: Value::Null,
            dashboard_channels: Vec::new(),
            judgment: RecordJudgment {
                status: JudgmentStatus::NotConfigured,
                checks: Vec::new(),
            },
        });
        let snapshot = progress
            .snapshot("job", 9_007_199_254_740_993, "request")
            .unwrap();
        assert_eq!(snapshot["phase"], "complete");
        assert_eq!(snapshot["config_id"], "9007199254740993");
        assert_eq!(snapshot["job_id"], "job");
        assert_eq!(snapshot["request_id"], "request");
        assert_eq!(snapshot["result"]["end_frame"], 85);
        assert!(snapshot.get("audio_data_id").is_none());
        assert!(snapshot["result"].get("audio_data_id").is_none());
        progress.cancel();
        progress.fail("late failure");
        assert_eq!(progress.phase(), None);
        assert!(progress.snapshot("job", 1, "request").is_none());
        assert!(!progress.queue());
    }

    #[test]
    fn closing_or_preempting_an_eligible_task_produces_a_failed_status() {
        let queued = Progress::default();
        assert!(queued.queue());
        queued.fail(YIELDED);
        assert_eq!(queued.phase(), Some("failed"));
        assert!(!queued.start());
        assert_eq!(
            queued.snapshot("job", 7, "request").unwrap()["detail"],
            YIELDED
        );

        let unavailable = Progress::default();
        unavailable.fail(CLOSED);
        assert_eq!(unavailable.phase(), Some("failed"));
        let revoked = Progress::default();
        revoked.cancel();
        revoked.fail(CLOSED);
        assert_eq!(revoked.phase(), None);
    }
}
