//! Session-owned temporary WAV review. Only the brief configuration snapshot
//! uses database admission; the pinned WAV is decoded on a background worker.

use std::collections::HashSet;
use std::convert::Infallible;
use std::io::{self, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use jingchen_backend::audio_output::{legacy_output_fields_usable, FrozenOutput, OutputRoute};
use jingchen_backend::capture_manifest::{ManifestError, ManifestStore, VerifiedPartialRecording};
use jingchen_backend::capture_registry_v2::CaptureRegistryV2;
use jingchen_backend::config_read::get_consistent_config_with;
use jingchen_backend::playback_output::PlaybackHandle;
use jingchen_backend::playback_wav::WavInfo;
use jingchen_backend::record_analysis::imported::{
    default_window, selected_channels, ChannelAssignment, ImportAnalysis, ImportFrameRange,
    ImportRequest, ImportedSource, RecordedReview, RecordedReviewParts,
};
use jingchen_backend::record_analysis::AnalysisError;
use jingchen_backend::wav_calibration_metadata::{
    self, resolve_imported_wav_calibration, WavCalibrationError, WavCalibrationMetadata,
};
use serde_json::{json, Map, Value};

use crate::record_analysis_rpc::{
    Progress as RecordingProgress, ReviewAiProgress, ReviewAiSubmitter, ReviewAiTask,
};
use crate::runtime_resources::{RuntimeResources, Work};
use crate::spectrum_csv_rpc::SpectrumCsvRequest;
use crate::{auth, config_output, database};

type Error = (&'static str, String);

// Leave room for the protocol envelope and error/status fields within the
// application's 15 MiB response limit.
const MAX_RESULT_BYTES: usize = 12 * 1024 * 1024;

pub(crate) fn partial_recovery_page(
    db_path: &Path,
    params: &Value,
    resources: &Arc<RuntimeResources>,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<Value, Error> {
    let cursor = match params.get("cursor") {
        None | Some(Value::Null) => None,
        Some(Value::String(cursor)) => Some(cursor.as_str()),
        Some(_) => return Err(invalid("早停录音翻页位置无效")),
    };
    let check_available = || {
        ensure_idle(resources)?;
        if cancelled() {
            return Err((
                "AUTH_SESSION_CHANGED",
                "早停录音查询所属的会话已变化".into(),
            ));
        }
        Ok(())
    };
    let stop = {
        let cancelled = cancelled.clone();
        let resources = Arc::clone(resources);
        move || cancelled() || resources.capture_active()
    };
    check_available()?;
    // This indexed read-only snapshot is short and carries no capture or
    // storage lease. Terminal manifest inspection starts after it closes.
    let candidates = CaptureRegistryV2::partial_recovery_candidates(db_path, cursor, stop.clone());
    check_available()?;
    let candidates = candidates.map_err(|error| (error.code, error.message))?;
    let mut items = Vec::with_capacity(candidates.request_ids.len());
    for request_id in candidates.request_ids {
        check_available()?;
        let inspected =
            ManifestStore::inspect_recoverable_partial(db_path, &request_id, stop.clone());
        check_available()?;
        match inspected {
            Ok(Some(summary)) if summary.eligible && summary.request_id == request_id => {
                items.push(json!({
                    "request_id": summary.request_id,
                    "config_name": summary.config_name,
                    "record_date": summary.record_date,
                    "durable_frames": summary.durable_frames.to_string(),
                    "sample_rate": summary.sample_rate,
                }));
            }
            Err(ManifestError::Database(detail)) => return Err(database_error(detail)),
            _ => {}
        }
    }
    Ok(json!({"items":items,"next_cursor":candidates.next_cursor}))
}

#[derive(Default)]
pub(crate) struct ImportAudioEditor {
    state: Mutex<EditorState>,
}

#[derive(Default)]
struct EditorState {
    source: Option<Selection>,
    worker: Option<Worker>,
    closed: bool,
}

pub(crate) struct PreparedOpen {
    response: Value,
    input: PinnedInput,
}

pub(crate) struct RecordedReviewTarget {
    pub(crate) job_id: String,
    pub(crate) audio_data_id: String,
    pub(crate) config_id: i64,
    pub(crate) request_id: String,
    pub(crate) cancelled: Arc<AtomicBool>,
    pub(crate) ai: Option<RecordedAiContext>,
}

pub(crate) struct RecordedAiContext {
    pub(crate) production: Arc<RecordingProgress>,
    pub(crate) submitter: ReviewAiSubmitter,
}

pub(crate) struct PartialReviewTarget {
    pub(crate) job_id: String,
    pub(crate) config_id: i64,
    pub(crate) request_id: String,
    pub(crate) proof: Arc<VerifiedPartialRecording>,
    pub(crate) cancelled: Arc<AtomicBool>,
}

enum ReviewTarget {
    Committed(RecordedReviewTarget),
    Partial(PartialReviewTarget),
    RecoveredPartial(String),
}

#[derive(PartialEq, Eq)]
enum ReviewIdentity<'a> {
    Committed {
        job_id: &'a str,
        audio_data_id: &'a str,
    },
    Partial {
        job_id: &'a str,
        request_id: &'a str,
    },
    RecoveredPartial {
        request_id: &'a str,
    },
}

impl ReviewIdentity<'_> {
    fn write_status(&self, status: &mut Value) {
        match self {
            Self::Committed {
                job_id,
                audio_data_id,
            } => {
                status["recording_job_id"] = json!(job_id);
                status["audio_data_id"] = json!(audio_data_id);
            }
            Self::Partial { job_id, request_id } => {
                status["recording_job_id"] = json!(job_id);
                status["request_id"] = json!(request_id);
            }
            Self::RecoveredPartial { request_id } => status["request_id"] = json!(request_id),
        }
    }

    fn write_descriptor(&self, descriptor: &mut Value) {
        match self {
            Self::Partial { job_id, request_id } => {
                descriptor["recording"] =
                    json!({"kind":"partial","job_id":job_id,"request_id":request_id});
            }
            Self::RecoveredPartial { request_id } => {
                descriptor["recording"] =
                    json!({"kind":"recovered_partial","request_id":request_id});
            }
            Self::Committed { .. } => {}
        }
    }
}

impl ReviewTarget {
    fn identity(&self) -> ReviewIdentity<'_> {
        match self {
            Self::Committed(target) => ReviewIdentity::Committed {
                job_id: &target.job_id,
                audio_data_id: &target.audio_data_id,
            },
            Self::Partial(target) => ReviewIdentity::Partial {
                job_id: &target.job_id,
                request_id: &target.request_id,
            },
            Self::RecoveredPartial(request_id) => ReviewIdentity::RecoveredPartial { request_id },
        }
    }

    fn cancelled(&self) -> Option<&Arc<AtomicBool>> {
        match self {
            Self::Committed(target) => Some(&target.cancelled),
            Self::Partial(target) => Some(&target.cancelled),
            Self::RecoveredPartial(_) => None,
        }
    }

    fn matches(&self, other: &Self) -> bool {
        self.identity() == other.identity()
            && match (self, other) {
                (Self::Committed(left), Self::Committed(right)) => {
                    left.config_id == right.config_id && left.request_id == right.request_id
                }
                (Self::Partial(left), Self::Partial(right)) => {
                    left.config_id == right.config_id
                        && Arc::ptr_eq(&left.proof, &right.proof)
                        && Arc::ptr_eq(&left.cancelled, &right.cancelled)
                }
                (Self::RecoveredPartial(_), Self::RecoveredPartial(_)) => true,
                _ => false,
            }
    }

    fn revoked(&self) -> bool {
        self.cancelled()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    fn open(
        &self,
        database_path: &Path,
        cancelled: impl Fn() -> bool + Clone + Send + 'static,
    ) -> Result<(i64, RecordedReview), AnalysisError> {
        match self {
            Self::Committed(target) => RecordedReview::open(
                database_path,
                &target.request_id,
                &target.audio_data_id,
                target.config_id,
                cancelled,
            )
            .map(|review| (target.config_id, review)),
            Self::Partial(target) => RecordedReview::open_partial(
                database_path,
                target.proof.as_ref(),
                target.config_id,
                cancelled,
            )
            .map(|review| (target.config_id, review)),
            Self::RecoveredPartial(request_id) => {
                let proof = ManifestStore::recover_partial_for_review(
                    database_path,
                    request_id,
                    cancelled.clone(),
                )
                .map_err(AnalysisError::Manifest)?
                .ok_or(AnalysisError::Unavailable("未找到可复核的早停录音"))?;
                let config_id = proof.manifest().config_snapshot["config_id"]
                    .as_i64()
                    .filter(|&id| id > 0)
                    .ok_or(AnalysisError::Unavailable("早停录音的冻结配置无效"))?;
                let review =
                    RecordedReview::open_partial(database_path, &proof, config_id, cancelled)?;
                Ok((config_id, review))
            }
        }
    }
}

pub(crate) enum Pending {
    Open(PreparedOpen),
    Start {
        token: String,
        analysis_id: String,
        request: ImportRequest,
        run_ai: bool,
        witness: SelectionWitness,
    },
    Acknowledge {
        token: String,
        analysis_id: String,
        witness: SelectionWitness,
    },
    Status {
        token: String,
        witness: SelectionWitness,
        response: Value,
    },
    SpectrumCsv {
        token: String,
        witness: SelectionWitness,
        response: Value,
    },
}

struct PinnedInput {
    wav: Mutex<PinnedWav>,
    info: WavInfo,
    config: Value,
    calibration: Value,
    frozen_output: Option<FrozenOutput>,
    recorded: Option<RecordedPin>,
}

struct PinnedWav {
    source: ImportedSource,
    calibration_scan: Result<Option<WavCalibrationMetadata>, WavCalibrationError>,
}

struct RecordedPin {
    descriptor: Value,
    assignments: Vec<ChannelAssignment>,
    parent_cancelled: Option<Arc<AtomicBool>>,
    ai_rerun_supported: bool,
}

struct RecordedInput {
    target: ReviewTarget,
    database_path: PathBuf,
    token: String,
    prepared: OnceLock<Arc<PinnedInput>>,
}

#[derive(Clone)]
enum SelectionInput {
    Imported(Arc<PinnedInput>),
    Recorded(Arc<RecordedInput>),
}

impl SelectionInput {
    fn ready(&self) -> Result<&Arc<PinnedInput>, Error> {
        match self {
            Self::Imported(input) => Ok(input),
            Self::Recorded(input) => input.prepared.get().ok_or_else(not_ready),
        }
    }

    fn recorded(&self) -> Option<&Arc<RecordedInput>> {
        match self {
            Self::Recorded(input) => Some(input),
            Self::Imported(_) => None,
        }
    }

    fn same_source(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Imported(left), Self::Imported(right)) => Arc::ptr_eq(left, right),
            (Self::Recorded(left), Self::Recorded(right)) => Arc::ptr_eq(left, right),
            _ => false,
        }
    }

    fn revoked(&self) -> bool {
        self.recorded().is_some_and(|input| input.target.revoked())
    }
}

/// A clip is tied to the completed analysis that authorized its WAV column.
/// The held input remains available until the playback supervisor exits.
pub(crate) struct ImportedClip {
    input: Arc<PinnedInput>,
    job: Arc<Job>,
    wav_channel: u16,
    range: Range<u64>,
    gain_db: f64,
}

impl ImportedClip {
    pub(crate) fn revoked(&self) -> bool {
        if self
            .input
            .recorded
            .as_ref()
            .and_then(|recorded| recorded.parent_cancelled.as_ref())
            .is_some_and(|flag| flag.load(Ordering::Acquire))
        {
            self.job.cancelled.store(true, Ordering::Release);
        }
        self.job.cancelled.load(Ordering::Acquire)
    }

    pub(crate) fn start_playback(&self, stop: Arc<AtomicBool>) -> Result<PlaybackHandle, String> {
        if self.revoked() {
            return Err("所选 WAV 片段已失效".into());
        }
        let wav = self
            .input
            .wav
            .try_lock()
            .map_err(|_| "无法读取所选 WAV 片段".to_string())?;
        PlaybackHandle::start_import_clip(
            &wav.source,
            self.wav_channel,
            self.range.clone(),
            self.gain_db,
            self.input.output_route(),
            stop,
            Arc::clone(&self.job.cancelled),
        )
    }
}

struct Selection {
    epoch: u64,
    token: String,
    input: SelectionInput,
    job: Option<Arc<Job>>,
    superseded_analysis_ids: HashSet<String>,
}

impl Selection {
    fn analysis_id(&self) -> Option<&str> {
        self.job.as_ref().map(|job| job.id.as_str())
    }

    fn job_with_id(&self, analysis_id: &str) -> Result<&Arc<Job>, Error> {
        self.job
            .as_ref()
            .filter(|job| job.id == analysis_id)
            .ok_or_else(stale_job)
    }

    fn replace_job(&mut self, job: Arc<Job>) -> Option<Arc<Job>> {
        if let Some(former) = &self.job {
            former.invalidate();
            // Keep a late retry from replacing a newer analysis of this source.
            self.superseded_analysis_ids.insert(former.id.clone());
        }
        self.job.replace(job)
    }

    fn witness(&self) -> SelectionWitness {
        SelectionWitness {
            input: self.input.clone(),
            job: self.job.clone(),
        }
    }
}

pub(crate) struct SelectionWitness {
    input: SelectionInput,
    job: Option<Arc<Job>>,
}

impl SelectionWitness {
    fn check(&self, current: &Selection) -> Result<(), Error> {
        if !self.input.same_source(&current.input) {
            return Err(stale_source());
        }
        match (&self.job, &current.job) {
            (None, None) => Ok(()),
            (Some(expected), Some(active)) if Arc::ptr_eq(expected, active) => Ok(()),
            _ => Err(stale_job()),
        }
    }
}

impl EditorState {
    fn enqueue(&mut self, task: Task) -> Result<(), Error> {
        if self.worker.is_none() {
            self.worker = Some(
                Worker::start()
                    .map_err(|error| ("BACKEND_ERROR", format!("无法启动 WAV 分析：{error}")))?,
            );
        }
        match self
            .worker
            .as_ref()
            .expect("worker was initialized")
            .sender
            .try_send(task)
        {
            Ok(()) => Ok(()),
            Err(mpsc::TrySendError::Full(_)) => {
                Err(("BACKEND_BUSY", "WAV 分析队列正忙，请稍后重试".into()))
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                Err(("BACKEND_ERROR", "WAV 分析线程不可用".into()))
            }
        }
    }

    fn take_source(&mut self) -> Option<Selection> {
        if let Some(job) = self.source.as_ref().and_then(|source| source.job.as_ref()) {
            // Publish revocation before removing the scope the worker acts for.
            job.invalidate();
        }
        self.source.take()
    }

    fn replace_source(&mut self, source: Selection) -> Option<Selection> {
        let former = self.take_source();
        self.source = Some(source);
        former
    }

    fn take_recorded(&mut self) -> Option<Selection> {
        if self
            .source
            .as_ref()
            .is_some_and(|source| source.input.recorded().is_some())
        {
            return self.take_source();
        }
        None
    }
}

impl ImportAudioEditor {
    fn observe(&self) -> MutexGuard<'_, EditorState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn lock(&self) -> MutexGuard<'_, EditorState> {
        let mut state = self.observe();
        // Every operation, including a delayed status/clip, observes parent
        // revocation before it can use or expose the pinned recording again.
        if state
            .source
            .as_ref()
            .is_some_and(|source| source.input.revoked())
        {
            cancel_selection(state.take_source());
        }
        state
    }

    fn cancel_recorded_if_capturing(&self, resources: &RuntimeResources) {
        if resources.capture_active() {
            let former = self.lock().take_recorded();
            cancel_selection(former);
        }
    }

    pub(crate) fn start_recorded(
        &self,
        epoch: u64,
        database_path: PathBuf,
        target: RecordedReviewTarget,
        analysis_id: &str,
        resources: &Arc<RuntimeResources>,
    ) -> Result<Value, Error> {
        self.start_review(
            epoch,
            database_path,
            ReviewTarget::Committed(target),
            analysis_id,
            resources,
        )
    }

    pub(crate) fn start_partial(
        &self,
        epoch: u64,
        database_path: PathBuf,
        target: PartialReviewTarget,
        analysis_id: &str,
        resources: &Arc<RuntimeResources>,
    ) -> Result<Value, Error> {
        self.start_review(
            epoch,
            database_path,
            ReviewTarget::Partial(target),
            analysis_id,
            resources,
        )
    }

    pub(crate) fn start_recovered_partial(
        &self,
        epoch: u64,
        database_path: PathBuf,
        request_id: &str,
        analysis_id: &str,
        resources: &Arc<RuntimeResources>,
    ) -> Result<Value, Error> {
        if request_id.is_empty()
            || request_id.len() > 128
            || !request_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err(invalid("预留请求 ID 无效"));
        }
        self.start_review(
            epoch,
            database_path,
            ReviewTarget::RecoveredPartial(request_id.to_owned()),
            analysis_id,
            resources,
        )
    }

    fn start_review(
        &self,
        epoch: u64,
        database_path: PathBuf,
        target: ReviewTarget,
        analysis_id: &str,
        resources: &Arc<RuntimeResources>,
    ) -> Result<Value, Error> {
        if !valid_identifier(analysis_id) {
            return Err(invalid("分析任务无效"));
        }
        self.cancel_recorded_if_capturing(resources);
        ensure_idle(resources)?;
        let (accepted, former) = {
            let mut state = self.lock();
            if state.closed {
                return Err(shutting_down());
            }
            if target.revoked() {
                return Err(stale_source());
            }
            if let Some(current) = state
                .source
                .as_ref()
                .filter(|source| source.token == analysis_id)
            {
                let open = current
                    .input
                    .recorded()
                    .filter(|_| current.epoch == epoch)
                    .ok_or_else(stale_source)?;
                if !open.target.matches(&target) {
                    return Err(stale_job());
                }
                return Ok(started_reply(&open.token, analysis_id));
            }
            let capture_generation = resources.capture_generation();
            ensure_idle(resources)?;
            // The caller can release this exact open even if the reply is lost.
            let token = analysis_id.to_owned();
            let input = Arc::new(RecordedInput {
                target,
                database_path,
                token: token.clone(),
                prepared: OnceLock::new(),
            });
            let job = Arc::new(Job::new(analysis_id.to_owned()));
            state.enqueue(Task {
                source: TaskSource::OpenRecorded {
                    input: Arc::clone(&input),
                },
                resources: Arc::clone(resources),
                capture_generation,
                job: Arc::clone(&job),
                review_ai: None,
            })?;
            let accepted = started_reply(&token, analysis_id);
            let former = state.replace_source(Selection {
                epoch,
                token,
                input: SelectionInput::Recorded(input),
                job: Some(job),
                superseded_analysis_ids: HashSet::new(),
            });
            (accepted, former)
        };
        cancel_selection(former);
        Ok(accepted)
    }

    pub(crate) fn prepare(
        &self,
        epoch: u64,
        method: &str,
        mut params: Value,
        db_path: &Path,
        resources: &Arc<RuntimeResources>,
    ) -> Result<Pending, Error> {
        if method == "test.import_audio_spectrum_csv" {
            return self.prepare_spectrum_csv(epoch, &params, resources);
        }
        self.cancel_recorded_if_capturing(resources);
        match method {
            "test.import_audio_open_source" => self
                .prepare_open(&params, db_path, resources)
                .map(Pending::Open),
            "test.import_audio_analyze" => {
                let token = source_token(&params)?.to_owned();
                let analysis_id = identifier(&params["analysis_id"], "分析任务无效")?.to_owned();
                let run_ai = match params
                    .as_object_mut()
                    .and_then(|fields| fields.remove("run_ai"))
                {
                    None => false,
                    Some(Value::Bool(enabled)) => enabled,
                    Some(_) => return Err(invalid("AI 重跑开关无效")),
                };
                let (input, witness) = {
                    let state = self.lock();
                    let current = selection(&state, epoch, &token)?;
                    if current.superseded_analysis_ids.contains(&analysis_id) {
                        return Err(stale_job());
                    }
                    let witness = current.witness();
                    if let Some(job) = current.job.as_ref().filter(|job| job.id == analysis_id) {
                        match (&job.review_ai, run_ai) {
                            (Some(review), true) => {
                                let frames = parse_recorded_frame_range(&mut params)?;
                                if review.frames != (frames.start_frame..frames.end_frame) {
                                    return Err(stale_job());
                                }
                            }
                            (None, false) => {}
                            _ => return Err(stale_job()),
                        }
                        return Ok(Pending::Acknowledge {
                            token,
                            analysis_id,
                            witness,
                        });
                    }
                    (Arc::clone(current.input.ready()?), witness)
                };
                ensure_idle(resources)?;
                let request = input.request(params)?;
                Ok(Pending::Start {
                    token,
                    analysis_id,
                    request,
                    run_ai,
                    witness,
                })
            }
            "test.import_audio_status" => self.prepare_status(epoch, &params),
            _ => Err(("METHOD_NOT_FOUND", "未知的 WAV 导入操作".into())),
        }
    }

    /// Resolve a file and take a frozen configuration snapshot off the login
    /// gate. The caller must recheck the ticket's epoch before `finish_open`.
    fn prepare_open(
        &self,
        params: &Value,
        db_path: &Path,
        resources: &Arc<RuntimeResources>,
    ) -> Result<PreparedOpen, Error> {
        ensure_idle(resources)?;
        let id = params["config_id"]
            .as_str()
            .ok_or_else(|| invalid("配置 ID 无效"))?;
        let config_id = id
            .parse::<i64>()
            .ok()
            .filter(|&parsed| parsed > 0 && parsed.to_string() == id)
            .ok_or_else(|| invalid("配置 ID 无效"))?;
        let path = params["source_path"]
            .as_str()
            .map(Path::new)
            .filter(|path| path.is_absolute())
            .ok_or_else(|| invalid("请选择有效的 WAV 文件"))?;
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| invalid("WAV 文件名无效"))?;
        let source =
            ImportedSource::open(path).map_err(|error| ("WAV_ERROR", error.to_string()))?;
        ensure_idle(resources)?;
        let (mut snapshot, frozen_output) = {
            let _lease = resources.begin(Work::DatabaseRead)?;
            let db = database::open_config_check(db_path).map_err(database_error)?;
            let lookup = |conn: &rusqlite::Connection, _| {
                Ok::<_, String>(
                    config_output::read_frozen_output(conn, config_id)
                        .unwrap_or(Some(FrozenOutput::RebindRequired)),
                )
            };
            get_consistent_config_with(&db, config_id, lookup).map_err(database_error)?
        };
        ensure_idle(resources)?;
        jingchen_backend::config_read::materialize_steady_segments(&mut snapshot["normalized"])
            .map_err(database_error)?;
        PreparedOpen::new(source, file_name, config_id, snapshot, frozen_output)
    }

    /// Publish a prepared selection under the caller's verified login epoch.
    fn finish_open(
        &self,
        epoch: u64,
        prepared: PreparedOpen,
        resources: &RuntimeResources,
    ) -> Result<Value, Error> {
        ensure_idle(resources)?;
        let PreparedOpen {
            mut response,
            input,
        } = prepared;
        let token = random_id()?;
        response["source_token"] = json!(token);
        let former = {
            let mut state = self.lock();
            if state.closed {
                return Err(shutting_down());
            }
            state.replace_source(Selection {
                epoch,
                token,
                input: SelectionInput::Imported(Arc::new(input)),
                job: None,
                superseded_analysis_ids: HashSet::new(),
            })
        };
        cancel_selection(former);
        Ok(response)
    }

    fn start(
        &self,
        epoch: u64,
        token: &str,
        analysis_id: &str,
        request: ImportRequest,
        run_ai: bool,
        witness: &SelectionWitness,
        resources: &Arc<RuntimeResources>,
    ) -> Result<Value, Error> {
        let former_job = {
            let mut state = self.lock();
            if state.closed {
                return Err(shutting_down());
            }
            let current = selection(&state, epoch, token)?;
            witness.check(current)?;
            let capture_generation = resources.capture_generation();
            ensure_idle(resources)?;
            let input = Arc::clone(current.input.ready()?);
            let mut job = Job::new(analysis_id.to_owned());
            let review_ai = if run_ai {
                let recorded = current.input.recorded().ok_or_else(ai_review_unavailable)?;
                Some(recorded.prepare_ai(&input, request.frame_range, &mut job)?)
            } else {
                None
            };
            let job = Arc::new(job);
            state.enqueue(Task {
                source: TaskSource::Analyze { input, request },
                resources: Arc::clone(resources),
                capture_generation,
                job: Arc::clone(&job),
                review_ai,
            })?;
            state
                .source
                .as_mut()
                .expect("selection was validated")
                .replace_job(job)
        };
        if let Some(former_job) = former_job {
            former_job.revoke();
        }
        Ok(started_reply(token, analysis_id))
    }

    /// Run on a snapshot worker: serializing a complete result must not hold
    /// the editor state lock or dispatch thread.
    fn prepare_status(&self, epoch: u64, params: &Value) -> Result<Pending, Error> {
        let token = source_token(params)?;
        let expected_job = params
            .get("analysis_id")
            .map(|value| identifier(value, "分析任务无效"))
            .transpose()?;
        let witness = {
            let state = self.lock();
            let current = selection(&state, epoch, token)?;
            if expected_job.is_some_and(|id| current.analysis_id() != Some(id)) {
                return Err(stale_job());
            }
            current.witness()
        };
        let mut response = match witness.job.as_ref() {
            Some(job) => job.snapshot(token)?,
            None => json!({"source_token":token,"analysis_id":null,"phase":"idle"}),
        };
        if let Some(recorded) = witness.input.recorded() {
            recorded.target.identity().write_status(&mut response);
            if response["phase"] != "cancelled" {
                if let Some(pin) = recorded
                    .prepared
                    .get()
                    .and_then(|input| input.recorded.as_ref())
                {
                    response["source"] = pin.descriptor.clone();
                    if pin.ai_rerun_supported {
                        let production_settled = recorded
                            .ai_context()
                            .is_some_and(|ai| ai.production.settled());
                        let active_ai = matches!(
                            response["review_ai"]["module_status"].as_str(),
                            Some("queued" | "running")
                        );
                        response["ai_rerun_ready"] = json!(
                            production_settled && !active_ai && response["phase"] != "running"
                        );
                    }
                    if matches!(recorded.target, ReviewTarget::RecoveredPartial(_)) {
                        response["config_id"] = pin.descriptor["config_id"].clone();
                    }
                }
            }
        }
        Ok(Pending::Status {
            token: token.to_owned(),
            witness,
            response,
        })
    }

    fn prepare_spectrum_csv(
        &self,
        epoch: u64,
        params: &Value,
        resources: &RuntimeResources,
    ) -> Result<Pending, Error> {
        let token = source_token(params)?.to_owned();
        let analysis_id = identifier(&params["analysis_id"], "分析任务无效")?;
        let request = SpectrumCsvRequest::parse(params)?;
        ensure_idle(resources)?;
        let (witness, analysis) = {
            let state = self.observe();
            let current = selection(&state, epoch, &token)?;
            if current.input.revoked() {
                return Err(stale_source());
            }
            let analysis = current.job_with_id(analysis_id)?.completed()?;
            current.input.ready()?;
            (current.witness(), analysis)
        };
        // The snapshot worker formats the retained analytical result. The
        // source and its current analysis stay pinned through publication.
        let cancelled = || {
            resources.capture_active()
                || witness.input.revoked()
                || witness
                    .job
                    .as_ref()
                    .is_none_or(|job| job.cancelled.load(Ordering::Acquire))
        };
        let response = request.render(&analysis.channels, &cancelled)?;
        Ok(Pending::SpectrumCsv {
            token,
            witness,
            response,
        })
    }

    pub(crate) fn check_clip_context(
        &self,
        epoch: u64,
        token: &str,
        analysis_id: &str,
    ) -> Result<(), Error> {
        self.completed_review(epoch, token, analysis_id).map(|_| ())
    }

    pub(crate) fn prepare_clip(
        &self,
        epoch: u64,
        token: &str,
        analysis_id: &str,
        wav_channel: u16,
        range: Range<u64>,
    ) -> Result<ImportedClip, Error> {
        let (input, job, analysis) = self.completed_review(epoch, token, analysis_id)?;
        if wav_channel >= input.info.channels
            || !analysis.assignments.iter().any(|assignment| {
                !matches!(assignment, ChannelAssignment::Ignore { .. })
                    && assignment.wav_channel() == wav_channel
            })
        {
            return Err(invalid("请选择已分析的 WAV 通道"));
        }
        if range.is_empty() || range.end > input.info.frames {
            return Err(invalid("所选片段超出 WAV 范围"));
        }
        let gain_db = input.config["monitor_gain_db"].as_f64().unwrap_or(0.0);
        if !(-60.0..=35.0).contains(&gain_db) {
            return Err(invalid("配置中的监听增益无效"));
        }
        Ok(ImportedClip {
            input,
            job,
            wav_channel,
            range,
            gain_db,
        })
    }

    fn completed_review(
        &self,
        epoch: u64,
        token: &str,
        analysis_id: &str,
    ) -> Result<(Arc<PinnedInput>, Arc<Job>, Arc<ImportAnalysis>), Error> {
        let state = self.lock();
        let selection = selection(&state, epoch, token)?;
        let job = selection.job_with_id(analysis_id)?;
        let analysis = job.completed()?;
        Ok((
            Arc::clone(selection.input.ready()?),
            Arc::clone(job),
            analysis,
        ))
    }

    pub(crate) fn release(&self, epoch: u64, token: &str) -> Value {
        self.release_matching(epoch, token, |input| input.recorded().is_none())
    }

    pub(crate) fn release_recorded(
        &self,
        epoch: u64,
        token: &str,
        job_id: &str,
        audio_data_id: &str,
    ) -> Value {
        self.release_review(
            epoch,
            token,
            ReviewIdentity::Committed {
                job_id,
                audio_data_id,
            },
        )
    }

    pub(crate) fn release_partial(
        &self,
        epoch: u64,
        token: &str,
        job_id: &str,
        request_id: &str,
    ) -> Value {
        self.release_review(epoch, token, ReviewIdentity::Partial { job_id, request_id })
    }

    pub(crate) fn release_recovered_partial(
        &self,
        epoch: u64,
        token: &str,
        request_id: &str,
    ) -> Value {
        self.release_review(
            epoch,
            token,
            ReviewIdentity::RecoveredPartial { request_id },
        )
    }

    fn release_review(&self, epoch: u64, token: &str, identity: ReviewIdentity<'_>) -> Value {
        self.release_matching(epoch, token, |input| {
            input
                .recorded()
                .is_some_and(|recorded| recorded.target.identity() == identity)
        })
    }

    fn release_matching(
        &self,
        epoch: u64,
        token: &str,
        matches_origin: impl FnOnce(&SelectionInput) -> bool,
    ) -> Value {
        let removed = {
            let mut state = self.lock();
            if state.source.as_ref().is_some_and(|source| {
                source.epoch == epoch && source.token == token && matches_origin(&source.input)
            }) {
                state.take_source()
            } else {
                None
            }
        };
        let released = removed.is_some();
        cancel_selection(removed);
        json!({"released":released})
    }

    pub(crate) fn clear(&self) {
        let former = self.lock().take_source();
        cancel_selection(former);
    }

    pub(crate) fn cancel_active(&self) {
        let (recorded, job) = {
            let mut state = self.lock();
            let recorded = state.take_recorded();
            let job = state.source.as_ref().and_then(|source| source.job.clone());
            (recorded, job)
        };
        cancel_selection(recorded);
        if let Some(job) = job {
            job.cancel();
        }
    }

    pub(crate) fn shutdown(&self) {
        let (former, worker) = {
            let mut state = self.lock();
            state.closed = true;
            (state.take_source(), state.worker.take())
        };
        cancel_selection(former);
        if let Some(Worker { sender, thread }) = worker {
            drop(sender);
            let _ = thread.join();
        }
    }
}

impl Pending {
    pub(crate) fn finish(
        self,
        editor: &ImportAudioEditor,
        epoch: u64,
        resources: &Arc<RuntimeResources>,
    ) -> Result<Value, Error> {
        if !matches!(&self, Self::SpectrumCsv { .. }) {
            editor.cancel_recorded_if_capturing(resources);
        }
        match self {
            Self::Open(prepared) => editor.finish_open(epoch, prepared, resources),
            Self::Start {
                token,
                analysis_id,
                request,
                run_ai,
                witness,
            } => editor.start(
                epoch,
                &token,
                &analysis_id,
                request,
                run_ai,
                &witness,
                resources,
            ),
            Self::Acknowledge {
                token,
                analysis_id,
                witness,
            } => {
                let state = editor.lock();
                witness.check(selection(&state, epoch, &token)?)?;
                Ok(started_reply(&token, &analysis_id))
            }
            Self::Status {
                token,
                witness,
                response,
            } => {
                // Both authorization and the selection can change while the
                // result is formatted. The caller holds the live login gate.
                let state = editor.lock();
                witness.check(selection(&state, epoch, &token)?)?;
                Ok(response)
            }
            Self::SpectrumCsv {
                token,
                witness,
                response,
            } => {
                // Observe revocation here. Capture and login owners retain
                // authority over retiring their own selections.
                ensure_idle(resources)?;
                let state = editor.observe();
                witness.check(selection(&state, epoch, &token)?)?;
                if witness.input.revoked() {
                    return Err(stale_source());
                }
                if witness
                    .job
                    .as_ref()
                    .is_none_or(|job| job.cancelled.load(Ordering::Acquire))
                {
                    return Err(not_ready());
                }
                Ok(response)
            }
        }
    }
}

impl PreparedOpen {
    fn new(
        mut source: ImportedSource,
        file_name: &str,
        config_id: i64,
        mut snapshot: Value,
        frozen_output: Option<FrozenOutput>,
    ) -> Result<Self, Error> {
        let frozen_output = if snapshot["raw"]["config"]
            .as_object()
            .is_some_and(|config| !legacy_output_fields_usable(config))
        {
            Some(FrozenOutput::RebindRequired)
        } else {
            frozen_output
        };
        let info = source.info();
        let config = snapshot
            .get_mut("normalized")
            .map(Value::take)
            .ok_or_else(|| invalid("分析配置无效"))?;
        let response =
            describe_source(info, &config, config_id, file_name, default_window(&config))
                .map_err(invalid)?;
        let calibration = calibration_snapshot(&snapshot["hardware"]["row"]["mic_cal"]);
        let wav_calibration = source
            .with_original_wav(|_path, reader| wav_calibration_metadata::read_from_reader(reader))
            .map_err(|error| ("WAV_ERROR", error.to_string()))?;
        Ok(Self {
            response,
            input: PinnedInput {
                wav: Mutex::new(PinnedWav {
                    source,
                    calibration_scan: wav_calibration,
                }),
                info,
                config,
                calibration,
                frozen_output,
                recorded: None,
            },
        })
    }
}

fn describe_source(
    info: WavInfo,
    config: &Value,
    config_id: i64,
    file_name: &str,
    (default_start_seconds, default_duration_seconds): (f64, f64),
) -> Result<Value, &'static str> {
    let config_name = config["config_name"]
        .as_str()
        .filter(|name| !name.trim().is_empty())
        .ok_or("配置名称无效")?;
    Ok(json!({
        "config_id":config_id.to_string(),"config_name":config_name,"file_name":file_name,
        "sample_rate":info.sample_rate,"wav_channels":info.channels,"frames":info.frames.to_string(),
        "selected_channels":selected_channels(config),
        "dashboard_layout":jingchen_backend::dashboard_layout::layout_for_presentation(&config["result_dashboard_layout"]),
        "default_start_seconds":default_start_seconds,"default_duration_seconds":default_duration_seconds,
    }))
}

impl RecordedInput {
    fn ai_context(&self) -> Option<&RecordedAiContext> {
        match &self.target {
            ReviewTarget::Committed(target) => target.ai.as_ref(),
            _ => None,
        }
    }

    fn prepare_ai(
        &self,
        input: &PinnedInput,
        frames: Option<ImportFrameRange>,
        job: &mut Job,
    ) -> Result<ReviewAiSubmission, Error> {
        let ReviewTarget::Committed(target) = &self.target else {
            return Err(ai_review_unavailable());
        };
        let owner = target
            .ai
            .as_ref()
            .filter(|_| {
                input
                    .recorded
                    .as_ref()
                    .is_some_and(|pin| pin.ai_rerun_supported)
            })
            .ok_or_else(ai_review_unavailable)?;
        if !owner.production.settled() {
            return Err((
                "AI_REVIEW_NOT_READY",
                "请等待原录音分析结束后再重跑 AI".into(),
            ));
        }
        let frames = frames.ok_or_else(|| invalid("复核 AI 需要精确的起始帧和结束帧"))?;
        let frames = frames.start_frame..frames.end_frame;
        let progress = Arc::new(ReviewAiProgress::new());
        job.review_ai = Some(ReviewAiJob {
            frames: frames.clone(),
            progress: Arc::clone(&progress),
        });
        Ok(ReviewAiSubmission {
            submitter: owner.submitter.clone(),
            task: ReviewAiTask {
                database_path: self.database_path.clone(),
                recording_request: target.request_id.clone(),
                audio_data_id: target.audio_data_id.clone(),
                config_id: target.config_id,
                frames,
                cancelled: Arc::clone(&job.cancelled),
                parent_cancelled: Arc::clone(&target.cancelled),
                progress,
            },
        })
    }

    fn prepare(
        &self,
        config_id: i64,
        parts: RecordedReviewParts,
    ) -> Result<(Arc<PinnedInput>, ImportRequest), AnalysisError> {
        let RecordedReviewParts {
            source,
            file_name,
            config,
            calibration,
            frozen_output,
            default_range,
            assignments,
            ai_rerun_supported,
        } = parts;
        let info = source.info();
        let request = recorded_request(
            info,
            ImportFrameRange {
                start_frame: default_range.start,
                end_frame: default_range.end,
            },
            &assignments,
        )
        .map_err(AnalysisError::Unavailable)?;
        let mut descriptor = describe_source(
            info,
            &config,
            config_id,
            &file_name,
            (request.start_seconds, request.duration_seconds),
        )
        .map_err(AnalysisError::Unavailable)?;
        descriptor["source_token"] = json!(self.token);
        descriptor["default_start_frame"] = json!(default_range.start.to_string());
        descriptor["default_end_frame"] = json!(default_range.end.to_string());
        self.target.identity().write_descriptor(&mut descriptor);
        let ai_rerun_supported = ai_rerun_supported && self.ai_context().is_some();
        if ai_rerun_supported {
            descriptor["ai_rerun_supported"] = json!(true);
        }
        let input = Arc::new(PinnedInput {
            wav: Mutex::new(PinnedWav {
                source,
                calibration_scan: Ok(None),
            }),
            info,
            config,
            calibration,
            frozen_output,
            recorded: Some(RecordedPin {
                descriptor,
                assignments,
                parent_cancelled: self.target.cancelled().cloned(),
                ai_rerun_supported,
            }),
        });
        Ok((input, request))
    }

    fn bind_verified(
        &self,
        config_id: i64,
        parts: RecordedReviewParts,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(Arc<PinnedInput>, ImportRequest), AnalysisError> {
        let (pin, request) = self.prepare(config_id, parts)?;
        if cancelled() {
            return Err(AnalysisError::Cancelled);
        }
        // A valid source can outlive an oversized initial window. Bind only
        // after opening and verifying the original recording, before DSP.
        self.prepared
            .set(Arc::clone(&pin))
            .map_err(|_| AnalysisError::Unavailable("录音复核源已绑定"))?;
        Ok((pin, request))
    }
}

impl PinnedInput {
    fn output_route(&self) -> OutputRoute {
        let fingerprint = matches!(&self.frozen_output, Some(FrozenOutput::Bound { .. }))
            .then(|| auth::device_binding_fingerprint().ok())
            .flatten();
        OutputRoute::from_snapshot(
            self.frozen_output.as_ref(),
            &self.config,
            fingerprint.as_deref(),
        )
    }

    fn request(&self, mut params: Value) -> Result<ImportRequest, Error> {
        let Some(recorded) = self.recorded.as_ref() else {
            return parse_request(params);
        };
        let range = parse_recorded_frame_range(&mut params)?;
        recorded_request(self.info, range, &recorded.assignments).map_err(invalid)
    }

    fn analyze(
        &self,
        request: &ImportRequest,
        golden_root: &Path,
        cancelled: impl Fn() -> bool,
    ) -> Result<ImportAnalysis, AnalysisError> {
        let mut wav = self
            .wav
            .lock()
            .map_err(|_| AnalysisError::Unavailable("WAV 无法继续读取，请重新选择文件"))?;
        let effective_calibration;
        let calibration = if self.recorded.is_none() {
            let mapping: Vec<_> = request
                .assignments
                .iter()
                .filter_map(|assignment| {
                    assignment
                        .config_channel()
                        .map(|index| (assignment.wav_channel(), index))
                })
                .collect();
            effective_calibration = resolve_imported_wav_calibration(
                &wav.calibration_scan,
                &mapping,
                request.use_calibration,
                |index| {
                    let key = format!("In{}", u32::from(index) + 1);
                    Ok::<_, Infallible>(self.calibration.get(key).cloned())
                },
            )
            .expect("frozen DB calibration lookup is infallible")
            .calibration;
            &effective_calibration
        } else {
            &self.calibration
        };
        wav.source
            .analyze(&self.config, calibration, request, Some(golden_root), cancelled)
    }
}

fn parse_recorded_frame_range(params: &mut Value) -> Result<ImportFrameRange, Error> {
    serde_json::from_value(params["frame_range"].take())
        .map_err(|_| invalid("录音复核需要精确的起始帧和结束帧"))
}

fn recorded_request(
    info: WavInfo,
    range: ImportFrameRange,
    assignments: &[ChannelAssignment],
) -> Result<ImportRequest, &'static str> {
    if range.start_frame >= range.end_frame || range.end_frame > info.frames {
        return Err("所选录音分析区间超出 WAV 范围");
    }
    let rate = f64::from(info.sample_rate);
    Ok(ImportRequest {
        start_seconds: range.start_frame as f64 / rate,
        duration_seconds: (range.end_frame - range.start_frame) as f64 / rate,
        frame_range: Some(range),
        use_calibration: true,
        assignments: assignments.to_vec(),
    })
}

fn calibration_snapshot(raw: &Value) -> Value {
    let parsed = match raw {
        Value::String(text) => serde_json::from_str(text).ok(),
        Value::Object(value) if value.len() == 1 => value
            .get("$sqlite_blob_base64")
            .and_then(Value::as_str)
            .and_then(|text| STANDARD.decode(text).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok()),
        _ => None,
    };
    Value::Object(parsed.unwrap_or_else(Map::new))
}

fn parse_request(mut request: Value) -> Result<ImportRequest, Error> {
    let fields = request
        .as_object_mut()
        .ok_or_else(|| invalid("导入分析参数无效"))?;
    fields.remove("source_token");
    fields.remove("analysis_id");
    serde_json::from_value(request).map_err(|error| invalid(format!("导入分析参数无效：{error}")))
}

fn ai_review_unavailable() -> Error {
    (
        "AI_REVIEW_UNAVAILABLE",
        "请选择已完整入库且冻结了 AI 工具链的录音".into(),
    )
}

fn started_reply(token: &str, analysis_id: &str) -> Value {
    json!({"source_token":token,"analysis_id":analysis_id})
}

fn selection<'a>(state: &'a EditorState, epoch: u64, token: &str) -> Result<&'a Selection, Error> {
    state
        .source
        .as_ref()
        .filter(|source| source.epoch == epoch && source.token == token)
        .ok_or_else(stale_source)
}

fn cancel_selection(selection: Option<Selection>) {
    if let Some(job) = selection.and_then(|source| source.job) {
        job.revoke();
    }
}

fn source_token(params: &Value) -> Result<&str, Error> {
    identifier(&params["source_token"], "WAV 选择无效")
}

pub(crate) fn identifier<'a>(value: &'a Value, message: &'static str) -> Result<&'a str, Error> {
    value
        .as_str()
        .filter(|value| valid_identifier(value))
        .ok_or_else(|| invalid(message))
}

fn valid_identifier(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn random_id() -> Result<String, Error> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|error| ("BACKEND_ERROR", format!("无法生成分析标识：{error}")))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn ensure_idle(resources: &RuntimeResources) -> Result<(), Error> {
    if resources.capture_active() {
        return Err((
            "CAPTURE_BUSY",
            "录音正在占用设备和存储，请在录音保存后重试".into(),
        ));
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> Error {
    ("INVALID_ARGUMENT", message.into())
}

fn database_error(message: String) -> Error {
    ("DATABASE_ERROR", message)
}

fn stale_job() -> Error {
    ("STALE_IMPORT_ANALYSIS", "WAV 分析任务已被替换".into())
}

fn stale_source() -> Error {
    (
        "STALE_IMPORT_SOURCE",
        "WAV 选择已失效，请重新选择文件".into(),
    )
}

fn not_ready() -> Error {
    ("IMPORT_ANALYSIS_NOT_READY", "请先完成所选 WAV 分析".into())
}

fn shutting_down() -> Error {
    ("SHUTTING_DOWN", "应用正在关闭".into())
}

#[derive(Clone)]
enum Phase {
    Running,
    Complete(Arc<ImportAnalysis>),
    Failed(String),
    Cancelled,
}

struct Job {
    id: String,
    phase: Mutex<Phase>,
    cancelled: Arc<AtomicBool>,
    review_ai: Option<ReviewAiJob>,
}

struct ReviewAiJob {
    frames: Range<u64>,
    progress: Arc<ReviewAiProgress>,
}

impl Job {
    fn new(id: String) -> Self {
        Self {
            id,
            phase: Mutex::new(Phase::Running),
            cancelled: Arc::default(),
            review_ai: None,
        }
    }

    fn cancel(&self) {
        let mut phase = self.phase.lock().unwrap_or_else(|error| error.into_inner());
        if matches!(*phase, Phase::Running) {
            self.cancelled.store(true, Ordering::Release);
            *phase = Phase::Cancelled;
        }
    }

    fn revoke(&self) {
        self.invalidate();
        self.cancel();
    }

    fn invalidate(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    fn publish(&self, final_phase: Phase, cancelled: impl FnOnce() -> bool) -> bool {
        let mut phase = self.phase.lock().unwrap_or_else(|error| error.into_inner());
        if !matches!(*phase, Phase::Running) {
            return false;
        }
        if cancelled() {
            self.cancelled.store(true, Ordering::Release);
            *phase = Phase::Cancelled;
            return false;
        }
        *phase = final_phase;
        true
    }

    fn completed(&self) -> Result<Arc<ImportAnalysis>, Error> {
        let phase = self.phase.lock().unwrap_or_else(|error| error.into_inner());
        match &*phase {
            Phase::Complete(analysis) if !self.cancelled.load(Ordering::Acquire) => {
                Ok(Arc::clone(analysis))
            }
            _ => Err(not_ready()),
        }
    }

    fn snapshot(&self, token: &str) -> Result<Value, Error> {
        let phase = self
            .phase
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let mut status = json!({"source_token":token,"analysis_id":self.id});
        let review = self
            .review_ai
            .as_ref()
            .map(|job| (&job.frames, job.progress.snapshot()));
        match phase {
            Phase::Running => status["phase"] = json!("running"),
            Phase::Cancelled => status["phase"] = json!("cancelled"),
            Phase::Complete(result) => {
                status["phase"] = json!("complete");
                status["result"] = serde_json::to_value(result.as_ref())
                    .map_err(|error| ("BACKEND_ERROR", format!("无法读取分析结果：{error}")))?;
                if let Some((_, ai)) = review.as_ref().filter(|(_, ai)| ai.persisted) {
                    status["result"]["judgment"] = json!(result
                        .judgment
                        .review_with_ai(ai.check, ai.review.detail.clone()));
                    status["result"]["ai_run"] = json!(true);
                }
            }
            Phase::Failed(detail) => {
                status["phase"] = json!("failed");
                status["detail"] = json!(detail);
            }
        }
        if let Some((frames, ai)) = review.filter(|_| status["phase"] != "cancelled") {
            let mut observed = json!(ai.review);
            observed["start_frame"] = json!(frames.start.to_string());
            observed["end_frame"] = json!(frames.end.to_string());
            observed["saved"] = json!(ai.persisted);
            status["review_ai"] = observed;
        }
        Ok(status)
    }
}

struct Task {
    source: TaskSource,
    resources: Arc<RuntimeResources>,
    capture_generation: u64,
    job: Arc<Job>,
    review_ai: Option<ReviewAiSubmission>,
}

struct ReviewAiSubmission {
    submitter: ReviewAiSubmitter,
    task: ReviewAiTask,
}

enum TaskSource {
    Analyze {
        input: Arc<PinnedInput>,
        request: ImportRequest,
    },
    OpenRecorded {
        input: Arc<RecordedInput>,
    },
}

impl TaskSource {
    fn parent_cancelled(&self) -> Option<Arc<AtomicBool>> {
        match self {
            Self::Analyze { input, .. } => input
                .recorded
                .as_ref()
                .and_then(|pin| pin.parent_cancelled.clone()),
            Self::OpenRecorded { input, .. } => input.target.cancelled().cloned(),
        }
    }

    fn analyze(
        &self,
        golden_root: &Path,
        cancelled: impl Fn() -> bool + Clone + Send + 'static,
    ) -> Result<ImportAnalysis, AnalysisError> {
        match self {
            Self::Analyze { input, request } => input.analyze(request, golden_root, cancelled),
            Self::OpenRecorded { input } => {
                let (config_id, review) =
                    input.target.open(&input.database_path, cancelled.clone())?;
                let (pin, request) =
                    input.bind_verified(config_id, review.into_parts(), &cancelled)?;
                pin.analyze(&request, golden_root, cancelled)
            }
        }
    }
}

struct Worker {
    sender: mpsc::SyncSender<Task>,
    thread: JoinHandle<()>,
}

impl Worker {
    fn start() -> io::Result<Self> {
        let golden_root = database::configured_base_directory()
            .join("data")
            .join("golden_samples");
        let (sender, tasks) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("imported-audio-analysis".into())
            .spawn(move || {
                use windows_sys::Win32::System::Threading::{
                    GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
                    THREAD_PRIORITY_BELOW_NORMAL,
                };
                // The pseudo-handle refers to this thread for both CPU and I/O priority.
                unsafe {
                    let thread = GetCurrentThread();
                    if SetThreadPriority(thread, THREAD_MODE_BACKGROUND_BEGIN) == 0 {
                        let _ = SetThreadPriority(thread, THREAD_PRIORITY_BELOW_NORMAL);
                    }
                }
                for task in tasks {
                    run(task, &golden_root);
                }
            })?;
        Ok(Self { sender, thread })
    }
}

fn run(task: Task, golden_root: &Path) {
    let job_cancelled = Arc::clone(&task.job.cancelled);
    let parent_cancelled = task.source.parent_cancelled();
    let resources = Arc::clone(&task.resources);
    let capture_generation = task.capture_generation;
    let cancelled = move || {
        job_cancelled.load(Ordering::Acquire)
            || parent_cancelled
                .as_ref()
                .is_some_and(|parent| parent.load(Ordering::Acquire))
            || capture_generation & 1 == 1
            || resources.capture_generation() != capture_generation
    };
    if cancelled() {
        task.job.cancel();
        return;
    }
    let result = std::panic::catch_unwind(|| task.source.analyze(golden_root, cancelled.clone()));
    if cancelled() || matches!(&result, Ok(Err(AnalysisError::Cancelled))) {
        task.job.cancel();
        return;
    }
    let phase = match result {
        Ok(Ok(result)) => match serde_json::to_writer(ResultSize::default(), &result) {
            Ok(()) => Phase::Complete(Arc::new(result)),
            Err(_) => Phase::Failed("分析结果过大，请缩小区间或减少分析通道".into()),
        },
        Ok(Err(error)) => Phase::Failed(error.to_string()),
        Err(_) => Phase::Failed("WAV 分析异常终止，请重新选择文件".into()),
    };
    if cancelled() {
        task.job.cancel();
        return;
    }
    let analyzed = match &phase {
        Phase::Complete(result) => Some(result.start_frame..result.end_frame),
        _ => None,
    };
    if !task.job.publish(phase, cancelled) {
        return;
    }
    if let Some(ReviewAiSubmission { submitter, task }) = task.review_ai {
        let progress = Arc::clone(&task.progress);
        if Some(&task.frames) != analyzed.as_ref() {
            progress.fail("声学分析未确认完整选区，请重新分析后再重跑 AI");
        } else if let Err((_, detail)) = submitter.submit(task) {
            progress.fail(detail);
        }
    }
}

#[derive(Default)]
struct ResultSize(usize);

impl Write for ResultSize {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_add(buffer.len())
            .filter(|&size| size <= MAX_RESULT_BYTES)
            .ok_or_else(|| io::Error::other("temporary analysis result too large"))?;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs;
    use std::time::{Duration, Instant};

    fn fixture_wav() -> Vec<u8> {
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&(36u32 + 16000).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&8000u32.to_le_bytes());
        bytes.extend_from_slice(&16000u32.to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&16000u32.to_le_bytes());
        bytes.resize(bytes.len() + 16000, 0);
        bytes
    }

    // Build raw ICMT comments so malformed and Python-style payloads do not
    // have to pass the Rust writer's schema checks.
    pub(crate) fn append_calibration_comment(wav: &mut Vec<u8>, body: &str) {
        use wav_calibration_metadata::{riff_size_for_total_file, MIC_CALIBRATION_PREFIX};

        let payload = format!("{MIC_CALIBRATION_PREFIX}{body}\0");
        let size = payload.len() as u32;
        wav.extend(b"LIST");
        wav.extend((12 + size + size % 2).to_le_bytes());
        wav.extend(b"INFOICMT");
        wav.extend(size.to_le_bytes());
        wav.extend(payload.bytes());
        if size % 2 != 0 {
            wav.push(0);
        }
        let riff_size = riff_size_for_total_file(wav.len() as u64).unwrap();
        wav[4..8].copy_from_slice(&riff_size.to_le_bytes());
    }

    fn calibration_fixture_wav() -> Vec<u8> {
        let mut wav = fixture_wav();
        // A 1 kHz square wave with an exact RMS of 0.25 at PCM16 scale.
        for (i, sample) in wav[44..].chunks_exact_mut(2).enumerate() {
            let level = if i % 8 < 4 { 8192_i16 } else { -8192 };
            sample.copy_from_slice(&level.to_le_bytes());
        }
        wav
    }

    const WAV_GAIN: &str = r#"{"recorded_channels":[{"wav_channel_index":0,"calibrated":true,"v2pa_factor":4.0,"standard_spl":null}]}"#;

    fn prepared(path: &Path) -> PreparedOpen {
        let source = ImportedSource::open(path).unwrap();
        PreparedOpen::new(
            source,
            path.file_name().unwrap().to_str().unwrap(),
            17,
            json!({
                "normalized":{
                    "config_name":"fixture", "selected_channels":[0],
                    "channels":[{"channel_index":0,"spl_weighting":"Z"}],
                    "analysis_duration":0.5, "analysis_window_offset_ms":250,
                    "input_device_samplerate":8000, "monitor_gain_db":-6.0,
                },
                "hardware":{"row":{"mic_cal":"{\"In1\":{\"deviation_value\":1}}"}},
            }),
            None,
        )
        .unwrap()
    }

    fn calibrated_review_request() -> ImportRequest {
        ImportRequest {
            start_seconds: 0.0,
            duration_seconds: 0.5,
            frame_range: None,
            use_calibration: true,
            assignments: vec![ChannelAssignment::Config {
                wav_channel: 0,
                config_channel: 0,
            }],
        }
    }

    #[test]
    fn external_review_uses_the_wav_factor_for_metrics_and_overview_only_when_enabled() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("input.wav");
        let mut wav = calibration_fixture_wav();
        append_calibration_comment(&mut wav, WAV_GAIN);
        fs::write(&path, wav).unwrap();
        let input = prepared(&path).input;
        let mut request = calibrated_review_request();
        let enabled = input.analyze(&request, directory.path(), || false).unwrap();
        let expected = 20.0 * (1.0_f64 / 20e-6).log10();
        let actual = enabled.channels[0].spl_leq_db.unwrap();
        assert!((actual - expected).abs() < 1e-6, "{actual} != {expected}");

        request.use_calibration = false;
        let disabled = input.analyze(&request, directory.path(), || false).unwrap();
        assert!(disabled.channels[0].spl_leq_db.is_none());
        assert!(disabled
            .warnings
            .iter()
            .any(|warning| warning.code == "calibration_disabled"));
        let peak_overview = |analysis: &ImportAnalysis| {
            analysis.overview[0]
                .stft
                .levels_db
                .iter()
                .flatten()
                .flatten()
                .copied()
                .reduce(f64::max)
                .unwrap()
        };
        let shift = peak_overview(&enabled) - peak_overview(&disabled);
        assert!((shift - 20.0 * 4.0_f64.log10()).abs() < 1e-6, "{shift}");
    }

    #[test]
    fn external_review_falls_back_on_bad_metadata_but_not_on_explicit_opt_out() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("input.wav");
        let request = calibrated_review_request();
        let opt_out = r#"{"recorded_channels":[{"wav_channel_index":0,"calibrated":false,"v2pa_factor":null,"standard_spl":null}]}"#;
        for (body, calibrated) in [("{", true), (opt_out, false)] {
            let mut wav = calibration_fixture_wav();
            append_calibration_comment(&mut wav, body);
            fs::write(&path, wav).unwrap();
            let result = prepared(&path)
                .input
                .analyze(&request, directory.path(), || false)
                .unwrap();
            assert_eq!(result.channels[0].calibrated, calibrated, "{body}");
            if calibrated {
                let expected = 20.0 * (0.25_f64 / 20e-6).log10();
                assert!((result.channels[0].spl_leq_db.unwrap() - expected).abs() < 1e-6);
            } else {
                assert!(result.channels[0].spl_leq_db.is_none());
            }
        }
    }

    fn call(
        editor: &ImportAudioEditor,
        epoch: u64,
        method: &str,
        params: Value,
        resources: &Arc<RuntimeResources>,
    ) -> Result<Value, Error> {
        editor
            .prepare(epoch, method, params, Path::new("unused.db"), resources)?
            .finish(editor, epoch, resources)
    }

    fn queued_editor() -> (ImportAudioEditor, mpsc::Receiver<Task>) {
        let editor = ImportAudioEditor::default();
        let (sender, queue) = mpsc::sync_channel(1);
        editor.lock().worker = Some(Worker {
            sender,
            thread: thread::spawn(|| {}),
        });
        (editor, queue)
    }

    fn recorded_target(cancelled: &Arc<AtomicBool>) -> RecordedReviewTarget {
        RecordedReviewTarget {
            job_id: "record-7".into(),
            audio_data_id: "audio-7".into(),
            request_id: "request-7".into(),
            config_id: 17,
            cancelled: Arc::clone(cancelled),
            ai: None,
        }
    }

    #[test]
    fn recorded_open_ack_is_short_retryable_and_scoped_to_parent_session() {
        let resources = Arc::new(RuntimeResources::default());
        let parent = Arc::new(AtomicBool::new(false));
        let (editor, queue) = queued_editor();
        let db = PathBuf::from("unopened-by-dispatch.db");
        let id = "a".repeat(32);
        let start =
            || editor.start_recorded(2, db.clone(), recorded_target(&parent), &id, &resources);
        let first = start().unwrap();
        let token = first["source_token"].as_str().unwrap();
        assert_eq!(token, id);
        assert_eq!(start().unwrap(), first);
        let mut different = recorded_target(&parent);
        different.audio_data_id = "another-audio".into();
        assert!(matches!(
            editor.start_recorded(2, db.clone(), different, &id, &resources),
            Err(("STALE_IMPORT_ANALYSIS", _))
        ));
        let task = queue.try_recv().unwrap();
        let TaskSource::OpenRecorded { input } = &task.source else {
            panic!("record not queued")
        };
        assert_eq!(input.database_path, db);
        assert!(input.prepared.get().is_none());
        assert!(matches!(queue.try_recv(), Err(mpsc::TryRecvError::Empty)));

        let status = |epoch| {
            call(
                &editor,
                epoch,
                "test.import_audio_status",
                json!({"source_token":token,"analysis_id":id}),
                &resources,
            )
        };
        let running = status(2).unwrap();
        assert_eq!(running["phase"], "running");
        assert_eq!(running["recording_job_id"], "record-7");
        assert_eq!(running["audio_data_id"], "audio-7");
        assert!(running.get("source").is_none());
        assert!(matches!(status(3), Err(("STALE_IMPORT_SOURCE", _))));

        parent.store(true, Ordering::Release);
        assert!(matches!(status(2), Err(("STALE_IMPORT_SOURCE", _))));
        assert!(task.job.cancelled.load(Ordering::Acquire));
        run(task, Path::new("unused-golden-dir"));
        assert!(matches!(start(), Err(("STALE_IMPORT_SOURCE", _))));
        editor.shutdown();
    }

    #[test]
    fn provisional_token_is_releasable_only_for_the_exact_recorded_scope() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("import.wav");
        fs::write(&path, fixture_wav()).unwrap();
        let resources = Arc::new(RuntimeResources::default());
        let parent = Arc::new(AtomicBool::new(false));
        let (editor, queue) = queued_editor();
        let import = editor.finish_open(2, prepared(&path), &resources).unwrap();
        let import_token = import["source_token"].as_str().unwrap();
        let start = |analysis_id: &str| {
            editor.start_recorded(
                2,
                PathBuf::from("unused.db"),
                recorded_target(&parent),
                analysis_id,
                &resources,
            )
        };
        assert!(matches!(
            start(import_token),
            Err(("STALE_IMPORT_SOURCE", _))
        ));
        assert!(matches!(queue.try_recv(), Err(mpsc::TryRecvError::Empty)));
        assert_eq!(
            editor.release_recorded(2, import_token, "record-7", "audio-7"),
            json!({"released":false})
        );
        assert_eq!(
            editor.release_partial(2, import_token, "record-7", "request-7"),
            json!({"released":false})
        );
        assert_eq!(editor.release(2, import_token), json!({"released":true}));

        let provisional = "d".repeat(32);
        start(&provisional).unwrap();
        assert_eq!(editor.release(2, &provisional), json!({"released":false}));
        assert_eq!(
            editor.release_recorded(3, &provisional, "record-7", "audio-7"),
            json!({"released":false})
        );
        assert_eq!(
            editor.release_recorded(2, &provisional, "record-7", "other"),
            json!({"released":false})
        );
        assert_eq!(
            editor.release_partial(2, &provisional, "record-7", "audio-7"),
            json!({"released":false})
        );
        // The caller knows its ID while opening remains queued and can
        // release without observing the acknowledgment.
        assert_eq!(
            editor.release_recorded(2, &provisional, "record-7", "audio-7"),
            json!({"released":true})
        );
        let queued = queue.try_recv().unwrap();
        assert!(queued.job.cancelled.load(Ordering::Acquire));
        run(queued, directory.path());
        assert!(matches!(
            editor.prepare_status(2, &json!({"source_token":provisional})),
            Err(("STALE_IMPORT_SOURCE", _))
        ));
        assert!(!parent.load(Ordering::Acquire));
        editor.shutdown();
    }

    #[test]
    fn partial_review_identity_exposes_a_request_without_committed_audio_authority() {
        let partial = ReviewIdentity::Partial {
            job_id: "record-7",
            request_id: "request-7",
        };
        assert!(
            partial
                != ReviewIdentity::Committed {
                    job_id: "record-7",
                    audio_data_id: "request-7"
                }
        );
        assert!(
            partial
                != ReviewIdentity::Partial {
                    job_id: "record-8",
                    request_id: "request-7"
                }
        );
        assert!(
            partial
                != ReviewIdentity::Partial {
                    job_id: "record-7",
                    request_id: "request-8"
                }
        );
        let mut status = json!({"phase":"running"});
        partial.write_status(&mut status);
        assert_eq!(
            status,
            json!({"phase":"running","recording_job_id":"record-7","request_id":"request-7"})
        );
        let mut descriptor = json!({"frames":"14400"});
        partial.write_descriptor(&mut descriptor);
        assert_eq!(
            descriptor,
            json!({"frames":"14400","recording":{"kind":"partial","job_id":"record-7","request_id":"request-7"}})
        );
    }

    #[test]
    fn recovered_review_requires_only_its_own_request_and_revokes_the_clip() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("retained.wav");
        fs::write(&path, fixture_wav()).unwrap();
        let resources = Arc::new(RuntimeResources::default());
        let (editor, queue) = queued_editor();
        let id = "e".repeat(32);
        let start = |epoch, request_id| {
            editor.start_recovered_partial(
                epoch,
                PathBuf::from("unused.db"),
                request_id,
                &id,
                &resources,
            )
        };
        assert!(matches!(start(2, "bad/id"), Err(("INVALID_ARGUMENT", _))));
        let ack = start(2, "request-original").unwrap();
        assert_eq!(ack, json!({"source_token":id,"analysis_id":id}));
        assert_eq!(start(2, "request-original").unwrap(), ack);
        assert!(matches!(
            start(2, "request-later"),
            Err(("STALE_IMPORT_ANALYSIS", _))
        ));
        assert!(matches!(
            start(3, "request-original"),
            Err(("STALE_IMPORT_SOURCE", _))
        ));
        let task = queue.try_recv().unwrap();
        assert!(matches!(queue.try_recv(), Err(mpsc::TryRecvError::Empty)));
        let status = || {
            call(
                &editor,
                2,
                "test.import_audio_status",
                json!({"source_token":id,"analysis_id":id}),
                &resources,
            )
        };
        let waiting = status().unwrap();
        assert_eq!(waiting["request_id"], "request-original");
        for absent in ["source", "audio_data_id", "recording_job_id", "config_id"] {
            assert!(waiting.get(absent).is_none(), "{absent}");
        }
        let TaskSource::OpenRecorded { input, .. } = &task.source else {
            panic!("expected recovery worker")
        };
        // Simulate the verified input returned by the ManifestStore path. The
        // library tests cover the proof and PCM validation independently.
        let (pin, request) = input
            .bind_verified(
                9_007_199_254_740_993,
                RecordedReviewParts {
                    source: ImportedSource::open(&path).unwrap(),
                    file_name: "retained.wav".into(),
                    config: json!({"config_name":"frozen", "selected_channels":[0]}),
                    calibration: json!({}),
                    frozen_output: None,
                    default_range: 2003..5601,
                    ai_rerun_supported: false,
                    assignments: vec![ChannelAssignment::Config {
                        wav_channel: 0,
                        config_channel: 0,
                    }],
                },
                &|| false,
            )
            .unwrap();
        task.job.publish(
            Phase::Complete(Arc::new(
                pin.analyze(&request, directory.path(), || false).unwrap(),
            )),
            || false,
        );
        let complete = status().unwrap();
        assert_eq!(complete["phase"], "complete");
        assert_eq!(complete["config_id"], "9007199254740993");
        assert_eq!(complete["source"]["default_start_frame"], "2003");
        assert_eq!(
            complete["source"]["recording"],
            json!({"kind":"recovered_partial","request_id":"request-original"})
        );
        assert!(complete["result"].get("audio_data_id").is_none());
        assert!(matches!(
            call(
                &editor,
                2,
                "test.import_audio_analyze",
                json!({
                    "source_token":id, "analysis_id":"f".repeat(32), "run_ai":true,
                    "frame_range":{"start_frame":"2003","end_frame":"5601"},
                }),
                &resources
            ),
            Err(("AI_REVIEW_UNAVAILABLE", _))
        ));
        assert!(matches!(queue.try_recv(), Err(mpsc::TryRecvError::Empty)));
        let clip = editor.prepare_clip(2, &id, &id, 0, 7900..8000).unwrap();
        assert!(!clip.revoked());
        assert_eq!(editor.release(2, &id), json!({"released":false}));
        assert_eq!(
            editor.release_partial(2, &id, "record-7", "request-original"),
            json!({"released":false})
        );
        assert_eq!(
            editor.release_recovered_partial(3, &id, "request-original"),
            json!({"released":false})
        );
        assert_eq!(
            editor.release_recovered_partial(2, &id, "request-later"),
            json!({"released":false})
        );
        let stale = editor
            .prepare_status(2, &json!({"source_token":id,"analysis_id":id}))
            .unwrap();
        assert_eq!(
            editor.release_recovered_partial(2, &id, "request-original"),
            json!({"released":true})
        );
        assert!(clip.revoked());
        start(2, "request-later").unwrap();
        assert!(matches!(
            stale.finish(&editor, 2, &resources),
            Err(("STALE_IMPORT_SOURCE", _))
        ));
        assert_eq!(status().unwrap()["request_id"], "request-later");
        editor.shutdown();
    }

    #[test]
    fn prepared_review_cannot_follow_reused_token_and_analysis_id() {
        let resources = Arc::new(RuntimeResources::default());
        let parent = Arc::new(AtomicBool::new(false));
        let (editor, queue) = queued_editor();
        let id = "f".repeat(32);
        let start =
            |target| editor.start_recorded(2, PathBuf::from("unused.db"), target, &id, &resources);
        start(recorded_target(&parent)).unwrap();
        let first = queue.try_recv().unwrap();
        let params = || json!({"source_token":id,"analysis_id":id});
        let stale_status = editor.prepare_status(2, &params()).unwrap();
        let stale_ack = editor
            .prepare(
                2,
                "test.import_audio_analyze",
                params(),
                Path::new("unused.db"),
                &resources,
            )
            .unwrap();
        assert_eq!(
            editor.release_recorded(2, &id, "record-7", "audio-7"),
            json!({"released":true})
        );
        assert!(first.job.cancelled.load(Ordering::Acquire));

        let mut replacement = recorded_target(&parent);
        replacement.audio_data_id = "audio-8".into();
        replacement.request_id = "request-8".into();
        start(replacement).unwrap();
        assert!(matches!(
            stale_status.finish(&editor, 2, &resources),
            Err(("STALE_IMPORT_SOURCE", _))
        ));
        assert!(matches!(
            stale_ack.finish(&editor, 2, &resources),
            Err(("STALE_IMPORT_SOURCE", _))
        ));
        let status = editor
            .prepare_status(2, &params())
            .unwrap()
            .finish(&editor, 2, &resources)
            .unwrap();
        assert_eq!(status["audio_data_id"], "audio-8");
        editor.shutdown();
    }

    #[test]
    fn review_ai_retry_requires_the_accepted_frames_and_opt_in() {
        let resources = Arc::new(RuntimeResources::default());
        let parent = Arc::new(AtomicBool::new(false));
        let (editor, queue) = queued_editor();
        let token = "a".repeat(32);
        let id = "b".repeat(32);
        editor
            .start_recorded(
                2,
                PathBuf::from("unused.db"),
                recorded_target(&parent),
                &token,
                &resources,
            )
            .unwrap();
        let open = queue.try_recv().unwrap();
        let mut job = Job::new(id.clone());
        job.review_ai = Some(ReviewAiJob {
            frames: 101..506,
            progress: Arc::new(ReviewAiProgress::new()),
        });
        let job = Arc::new(job);
        let former = editor
            .lock()
            .source
            .as_mut()
            .unwrap()
            .replace_job(Arc::clone(&job));
        assert!(open.job.cancelled.load(Ordering::Acquire));
        former.unwrap().revoke();

        let analyze = |run_ai, end_frame: &str| {
            call(
                &editor,
                2,
                "test.import_audio_analyze",
                json!({
                    "source_token":token, "analysis_id":id, "run_ai":run_ai,
                    "frame_range":{"start_frame":"101", "end_frame":end_frame},
                }),
                &resources,
            )
        };
        assert_eq!(analyze(true, "506").unwrap(), started_reply(&token, &id));
        assert!(matches!(
            analyze(true, "507"),
            Err(("STALE_IMPORT_ANALYSIS", _))
        ));
        assert!(matches!(
            analyze(false, "506"),
            Err(("STALE_IMPORT_ANALYSIS", _))
        ));
        assert!(matches!(queue.try_recv(), Err(mpsc::TryRecvError::Empty)));

        let removed = editor.lock().take_source();
        assert!(job.cancelled.load(Ordering::Acquire));
        cancel_selection(removed);
        editor.shutdown();
    }

    #[test]
    fn verified_source_survives_oversized_default_and_accepts_shorter_exact_review() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("complete.wav");
        let frames = 28_800_001_u32;
        let mut header = fixture_wav();
        header.truncate(44);
        header[4..8].copy_from_slice(&(36 + frames * 2).to_le_bytes());
        header[40..44].copy_from_slice(&(frames * 2).to_le_bytes());
        let mut file = fs::File::create(&path).unwrap();
        file.write_all(&header).unwrap();
        file.set_len(u64::from(44 + frames * 2)).unwrap();
        drop(file);

        let resources = Arc::new(RuntimeResources::default());
        let parent = Arc::new(AtomicBool::new(false));
        let (editor, queue) = queued_editor();
        let first = "e".repeat(32);
        editor
            .start_recorded(
                2,
                PathBuf::from("unused.db"),
                recorded_target(&parent),
                &first,
                &resources,
            )
            .unwrap();
        let task = queue.try_recv().unwrap();
        let TaskSource::OpenRecorded { input, .. } = &task.source else {
            panic!("record not queued")
        };
        let (pin, request) = input
            .bind_verified(
                17,
                RecordedReviewParts {
                    source: ImportedSource::open(&path).unwrap(),
                    file_name: "complete.wav".into(),
                    config: json!({"config_name":"frozen","selected_channels":[0]}),
                    calibration: json!({}),
                    frozen_output: None,
                    default_range: 0..u64::from(frames),
                    ai_rerun_supported: false,
                    assignments: vec![ChannelAssignment::Config {
                        wav_channel: 0,
                        config_channel: 0,
                    }],
                },
                &|| false,
            )
            .unwrap();
        let status = |id: &str| {
            call(
                &editor,
                2,
                "test.import_audio_status",
                json!({
                    "source_token":first,"analysis_id":id,
                }),
                &resources,
            )
            .unwrap()
        };
        let running = status(&first);
        assert_eq!(running["phase"], "running");
        assert_eq!(running["source"]["default_start_frame"], "0");
        assert_eq!(running["source"]["default_end_frame"], frames.to_string());
        let error = pin
            .analyze(&request, directory.path(), || false)
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("超出扫描容量"), "{error}");
        task.job.publish(Phase::Failed(error), || false);
        let failed = status(&first);
        assert_eq!(failed["phase"], "failed");
        assert_eq!(failed["source"], running["source"]);
        assert!(failed.get("result").is_none());
        assert!(matches!(
            editor.check_clip_context(2, &first, &first),
            Err(("IMPORT_ANALYSIS_NOT_READY", _))
        ));

        let second = "f".repeat(32);
        call(
            &editor,
            2,
            "test.import_audio_analyze",
            json!({
                "source_token":first,"analysis_id":second,
                "frame_range":{"start_frame":"11","end_frame":"263"},
            }),
            &resources,
        )
        .unwrap();
        run(queue.try_recv().unwrap(), directory.path());
        let complete = status(&second);
        assert_eq!(complete["phase"], "complete", "{complete}");
        assert_eq!(complete["result"]["start_frame"], 11);
        assert_eq!(complete["result"]["end_frame"], 263);
        assert_eq!(complete["source"], failed["source"]);
        editor.shutdown();
    }

    #[test]
    fn recorded_review_uses_frozen_payload_and_revokes_complete_clip_on_capture() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("fixture.wav");
        let mut bytes = calibration_fixture_wav();
        append_calibration_comment(&mut bytes, WAV_GAIN);
        fs::write(&path, &bytes).unwrap();
        let resources = Arc::new(RuntimeResources::default());
        let parent = Arc::new(AtomicBool::new(false));
        let (editor, queue) = queued_editor();
        let id = "b".repeat(32);
        let opened = editor
            .start_recorded(
                2,
                PathBuf::from("unused.db"),
                recorded_target(&parent),
                &id,
                &resources,
            )
            .unwrap();
        let token = opened["source_token"].as_str().unwrap();
        let open = queue.try_recv().unwrap();
        let TaskSource::OpenRecorded {
            input: recorded, ..
        } = &open.source
        else {
            panic!("record not queued")
        };
        let assignments = vec![ChannelAssignment::Config {
            wav_channel: 0,
            config_channel: 5,
        }];
        // Supply the same metadata shape as the dedicated verified-open
        // fixtures in the analysis library, without reserving a device.
        let (pin, initial) = recorded.bind_verified(17, RecordedReviewParts {
            source: ImportedSource::open(&path).unwrap(), file_name: "fixture.wav".into(),
            config: json!({"config_name":"frozen","selected_channels":[5],"monitor_gain_db":-9.0,
                "channels":[{"channel_index":5,"spl_weighting":"Z"}]}),
            calibration: json!({"In6":{"deviation_value":1.0}}),
            frozen_output: None,
            default_range: 2003..5601,
            ai_rerun_supported: false,
            assignments: assignments.clone(),
        }, &|| false).unwrap();
        let bounds = |request: &ImportRequest| {
            let range = request.frame_range.unwrap();
            range.start_frame..range.end_frame
        };
        assert_eq!(bounds(&initial), 2003..5601);
        assert_eq!(initial.assignments, assignments);
        let analysis = pin.analyze(&initial, directory.path(), || false).unwrap();
        let expected = 20.0 * (0.25_f64 / 20e-6).log10();
        let actual = analysis.channels[0].spl_leq_db.unwrap();
        assert!((actual - expected).abs() < 1e-6, "recorded SPL: {actual} != {expected}");
        open.job.publish(Phase::Complete(Arc::new(analysis)), || false);

        let status = || {
            call(
                &editor,
                2,
                "test.import_audio_status",
                json!({"source_token":token,"analysis_id":id}),
                &resources,
            )
        };
        let complete = status().unwrap();
        assert_eq!(complete["source"]["source_token"], token);
        assert_eq!(complete["source"]["config_id"], "17");
        assert_eq!(complete["source"]["selected_channels"], json!([5]));
        assert_eq!(complete["source"]["default_start_seconds"], 2003.0 / 8000.0);
        assert!(complete["source"].get("source_path").is_none());
        let spectrum = |source_channel| {
            call(
                &editor,
                2,
                "test.import_audio_spectrum_csv",
                json!({
                    "source_token":token, "analysis_id":id, "source_channel":source_channel,
                    "metric":"fft",
                }),
                &resources,
            )
        };
        assert!(spectrum(0).unwrap()["csv"]
            .as_str()
            .unwrap()
            .starts_with("frequency_hz,"));
        assert!(matches!(spectrum(5), Err(("ANALYSIS_NOT_FOUND", _))));
        let clip = editor.prepare_clip(2, token, &id, 0, 7900..8000).unwrap();
        assert_eq!(clip.gain_db, -9.0);
        assert!(!clip.revoked());

        let pending_status = editor
            .prepare_status(2, &json!({"source_token":token,"analysis_id":id}))
            .unwrap();
        let follow = "c".repeat(32);
        let reanalyze = |range| {
            call(
                &editor,
                2,
                "test.import_audio_analyze",
                json!({
                    "source_token":token,"analysis_id":follow,"frame_range":range,
                    "use_calibration":false,"assignments":[{"kind":"ignore","wav_channel":0}],
                    "source_path":"arbitrary-other.wav","start_seconds":0.0,"duration_seconds":0.01,
                }),
                &resources,
            )
        };
        for invalid in [
            Value::Null,
            json!({"start_frame":"7900","end_frame":"8001"}),
            json!({"start_frame":"8000","end_frame":"8000"}),
        ] {
            assert!(matches!(reanalyze(invalid), Err(("INVALID_ARGUMENT", _))));
        }
        let exact = json!({"start_frame":"7900","end_frame":"8000"});
        assert_eq!(reanalyze(exact).unwrap()["analysis_id"], follow);
        let task = queue.try_recv().unwrap();
        let TaskSource::Analyze { input, request } = &task.source else {
            panic!("range not queued")
        };
        assert_eq!(bounds(request), 7900..8000);
        assert!(request.use_calibration);
        assert_eq!(request.assignments, assignments);
        assert!(clip.revoked());
        assert!(matches!(
            pending_status.finish(&editor, 2, &resources),
            Err(("STALE_IMPORT_ANALYSIS", _))
        ));

        let analysis = input.analyze(request, directory.path(), || false).unwrap();
        task.job.publish(Phase::Complete(Arc::new(analysis)), || false);
        let later_clip = editor
            .prepare_clip(2, token, &follow, 0, 7900..8000)
            .unwrap();
        let capture = resources.begin(Work::Capture).unwrap();
        assert!(matches!(spectrum(0), Err(("CAPTURE_BUSY", _))));
        assert!(editor.observe().source.is_some());
        editor.cancel_active();
        assert!(later_clip.revoked());
        assert!(!parent.load(Ordering::Acquire));
        assert!(matches!(status(), Err(("STALE_IMPORT_SOURCE", _))));
        drop(capture);
        assert_eq!(fs::read(&path).unwrap(), bytes);
        editor.shutdown();
    }

    #[test]
    fn opening_and_starting_prioritize_an_active_recording() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("input.wav");
        fs::write(&path, fixture_wav()).unwrap();
        let resources = Arc::new(RuntimeResources::default());
        let editor = ImportAudioEditor::default();
        let opened = editor.finish_open(8, prepared(&path), &resources).unwrap();
        let _capture = resources.begin(Work::Capture).unwrap();
        assert!(matches!(
            call(
                &editor,
                8,
                "test.import_audio_open_source",
                json!({}),
                &resources
            ),
            Err(("CAPTURE_BUSY", _))
        ));
        assert!(matches!(
            call(
                &editor,
                8,
                "test.import_audio_analyze",
                json!({
                    "source_token":opened["source_token"], "analysis_id":"1".repeat(32),
                }),
                &resources
            ),
            Err(("CAPTURE_BUSY", _))
        ));
    }

    #[test]
    fn prepared_status_cannot_escape_an_epoch_or_a_replaced_selection() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("input.wav");
        fs::write(&path, fixture_wav()).unwrap();
        let resources = Arc::new(RuntimeResources::default());
        let editor = ImportAudioEditor::default();
        let opened = editor.finish_open(2, prepared(&path), &resources).unwrap();
        let token = opened["source_token"].as_str().unwrap();
        assert_eq!(opened["wav_channels"], 1);
        assert_eq!(opened["frames"], "8000");
        assert_eq!(opened["default_start_seconds"], 0.25);
        assert!(opened.get("source_path").is_none());
        assert!(matches!(
            call(
                &editor,
                2,
                "test.import_audio_analyze",
                json!({
                    "source_token":token, "analysis_id":"b".repeat(32), "run_ai":true,
                    "start_seconds":0.25,"duration_seconds":0.1,"use_calibration":true,
                    "assignments":[{"kind":"chart","wav_channel":0}],
                }),
                &resources
            ),
            Err(("AI_REVIEW_UNAVAILABLE", _))
        ));
        let status = |epoch| editor.prepare_status(epoch, &json!({"source_token":token}));
        assert!(matches!(status(3), Err(("STALE_IMPORT_SOURCE", _))));
        assert_eq!(editor.release(3, token), json!({"released":false}));
        let pending = status(2).unwrap();
        editor.finish_open(2, prepared(&path), &resources).unwrap();
        assert!(matches!(
            pending.finish(&editor, 2, &resources),
            Err(("STALE_IMPORT_SOURCE", _))
        ));
        editor.clear();
        assert!(matches!(status(2), Err(("STALE_IMPORT_SOURCE", _))));
    }

    #[test]
    fn a_capture_that_starts_and_stops_revokes_queued_import_work() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("input.wav");
        fs::write(&path, fixture_wav()).unwrap();
        let resources = Arc::new(RuntimeResources::default());
        let (editor, queue) = queued_editor();
        let opened = editor.finish_open(1, prepared(&path), &resources).unwrap();
        let token = opened["source_token"].as_str().unwrap();
        let submit = |id: &str| {
            call(
                &editor,
                1,
                "test.import_audio_analyze",
                json!({
                    "source_token":token, "analysis_id":id,
                    "start_seconds":0.25, "duration_seconds":0.1, "use_calibration":false,
                    "assignments":[{"kind":"chart","wav_channel":0}],
                }),
                &resources,
            )
            .unwrap();
            queue.try_recv().unwrap()
        };

        let obsolete = submit(&"1".repeat(32));
        let old_job = Arc::clone(&obsolete.job);
        drop(resources.begin(Work::Capture).unwrap());
        run(obsolete, directory.path());
        assert_eq!(old_job.snapshot(token).unwrap()["phase"], "cancelled");

        let fresh = submit(&"2".repeat(32));
        let new_job = Arc::clone(&fresh.job);
        run(fresh, directory.path());
        assert_eq!(new_job.snapshot(token).unwrap()["phase"], "complete");
    }

    #[test]
    fn cancelling_a_started_job_blocks_late_publication() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("input.wav");
        fs::write(&path, fixture_wav()).unwrap();
        let resources = Arc::new(RuntimeResources::default());
        let editor = ImportAudioEditor::default();
        let opened = editor.finish_open(1, prepared(&path), &resources).unwrap();
        let token = opened["source_token"].as_str().unwrap();
        let job = Arc::new(Job::new(random_id().unwrap()));
        editor.lock().source.as_mut().unwrap().job = Some(Arc::clone(&job));
        editor.cancel_active();
        job.publish(Phase::Failed("late".into()), || false);
        let status = call(
            &editor,
            1,
            "test.import_audio_status",
            json!({
                "source_token":token,"analysis_id":job.id,
            }),
            &resources,
        )
        .unwrap();
        assert_eq!(status["phase"], "cancelled");
        assert!(status.get("detail").is_none());
    }

    #[test]
    fn spectrum_csv_uses_current_completed_native_bins_and_rechecks_its_witness() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("input.wav");
        let mut wav = fixture_wav();
        let tone = [0i16, 4900, 6900, 4900, 0, -4900, -6900, -4900];
        for (index, sample) in wav[44..].chunks_exact_mut(2).enumerate() {
            sample.copy_from_slice(&tone[index % tone.len()].to_le_bytes());
        }
        fs::write(&path, wav).unwrap();
        let resources = Arc::new(RuntimeResources::default());
        let (editor, queue) = queued_editor();
        let opened = editor.finish_open(1, prepared(&path), &resources).unwrap();
        let token = opened["source_token"].as_str().unwrap();
        let analysis_id = "1".repeat(32);
        let export_params = || {
            json!({
                "source_token":token,"analysis_id":analysis_id,"source_channel":0,"metric":"fft",
            })
        };
        let export = |params| {
            call(
                &editor,
                1,
                "test.import_audio_spectrum_csv",
                params,
                &resources,
            )
        };
        let prepare_export = || {
            editor.prepare(
                1,
                "test.import_audio_spectrum_csv",
                export_params(),
                Path::new("unused.db"),
                &resources,
            )
        };
        let analyze = |id: &str| {
            call(
                &editor,
                1,
                "test.import_audio_analyze",
                json!({
                    "source_token":token,"analysis_id":id,"start_seconds":0.0,
                    "duration_seconds":0.5,"use_calibration":true,
                    "assignments":[{"kind":"config","wav_channel":0,"config_channel":0}],
                }),
                &resources,
            )
            .unwrap();
        };
        let mut unidentified = export_params();
        unidentified.as_object_mut().unwrap().remove("analysis_id");
        assert!(matches!(export(unidentified), Err(("INVALID_ARGUMENT", _))));
        analyze(&analysis_id);
        assert!(matches!(
            export(export_params()),
            Err(("IMPORT_ANALYSIS_NOT_READY", _))
        ));
        run(queue.try_recv().unwrap(), directory.path());

        let complete = call(
            &editor,
            1,
            "test.import_audio_status",
            json!({"source_token":token,"analysis_id":analysis_id}),
            &resources,
        )
        .unwrap();
        assert_eq!(complete["phase"], "complete");
        let plotted = complete["result"]["channels"][0]["fft"]["frequencies_hz"]
            .as_array()
            .unwrap()
            .len();
        let response = export(export_params()).unwrap();
        let full = response["csv"].as_str().unwrap();
        assert!(full.starts_with("frequency_hz,"));
        assert!(full.lines().skip(1).count() > plotted);
        let mut viewport = export_params();
        viewport["visible_hz"] = json!([900.0, 1100.0]);
        let response = export(viewport).unwrap();
        let visible = response["csv"].as_str().unwrap();
        let expected: Vec<_> = full
            .lines()
            .skip(1)
            .filter(|row| {
                let hz = row.split(',').next().unwrap().parse::<f64>().unwrap();
                (900.0..=1100.0).contains(&hz)
            })
            .collect();
        assert!(!expected.is_empty());
        assert_eq!(visible.lines().skip(1).collect::<Vec<_>>(), expected);

        let during_capture = prepare_export().unwrap();
        let capture = resources.begin(Work::Capture).unwrap();
        assert!(matches!(export(export_params()), Err(("CAPTURE_BUSY", _))));
        assert!(matches!(
            during_capture.finish(&editor, 1, &resources),
            Err(("CAPTURE_BUSY", _))
        ));
        drop(capture);
        let stale_epoch = prepare_export().unwrap();
        assert!(matches!(
            stale_epoch.finish(&editor, 2, &resources),
            Err(("STALE_IMPORT_SOURCE", _))
        ));
        let retired_job = prepare_export().unwrap();
        let retired_source = prepare_export().unwrap();
        analyze(&"2".repeat(32));
        assert!(matches!(
            retired_job.finish(&editor, 1, &resources),
            Err(("STALE_IMPORT_ANALYSIS", _))
        ));
        assert!(matches!(
            export(export_params()),
            Err(("STALE_IMPORT_ANALYSIS", _))
        ));
        editor.finish_open(1, prepared(&path), &resources).unwrap();
        assert!(matches!(
            retired_source.finish(&editor, 1, &resources),
            Err(("STALE_IMPORT_SOURCE", _))
        ));
        editor.shutdown();
    }

    #[test]
    fn completed_analysis_is_temporary_and_replay_invalidates_the_previous_job() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("input.wav");
        let original = fixture_wav();
        fs::write(&path, &original).unwrap();
        let resources = Arc::new(RuntimeResources::default());
        let editor = ImportAudioEditor::default();
        let opened = editor.finish_open(1, prepared(&path), &resources).unwrap();
        let token = opened["source_token"].as_str().unwrap();
        let analyze = |start, analysis_id: &str| {
            call(
                &editor,
                1,
                "test.import_audio_analyze",
                json!({
                    "source_token":token, "analysis_id":analysis_id,
                    "start_seconds":start, "duration_seconds":0.25,
                    "use_calibration":true, "assignments":[{"wav_channel":0,"kind":"config","config_channel":0}],
                }),
                &resources,
            )
        };
        let status = |id| {
            call(
                &editor,
                1,
                "test.import_audio_status",
                json!({
                    "source_token":token, "analysis_id":id,
                }),
                &resources,
            )
        };
        let first_id = "1".repeat(32);
        let first = analyze(0.0, &first_id).unwrap();
        assert_eq!(first["analysis_id"], first_id);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let reply = status(first_id.as_str()).unwrap();
            if reply["phase"] != "running" {
                assert_eq!(reply["phase"], "complete", "{reply}");
                assert!(reply["result"].is_object());
                assert!(reply["result"].get("audio_data_id").is_none());
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for offline analysis"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(matches!(
            editor.check_clip_context(2, token, &first_id),
            Err(("STALE_IMPORT_SOURCE", _))
        ));
        assert!(matches!(
            editor.check_clip_context(1, token, &"0".repeat(32)),
            Err(("STALE_IMPORT_ANALYSIS", _))
        ));
        assert!(matches!(
            editor.prepare_clip(1, token, &first_id, 1, 5000..8000),
            Err(("INVALID_ARGUMENT", _))
        ));
        assert!(matches!(
            editor.prepare_clip(1, token, &first_id, 0, 8000..8001),
            Err(("INVALID_ARGUMENT", _))
        ));
        let clip = editor
            .prepare_clip(1, token, &first_id, 0, 5000..8000)
            .unwrap();
        assert_eq!(clip.gain_db, -6.0);
        assert!(!clip.revoked());
        let original_job = Arc::clone(editor.lock().source.as_ref().unwrap().job.as_ref().unwrap());
        let capture = resources.begin(Work::Capture).unwrap();
        let duplicate = analyze(0.75, &first_id).unwrap();
        assert_eq!(duplicate, first);
        assert!(Arc::ptr_eq(
            &original_job,
            editor.lock().source.as_ref().unwrap().job.as_ref().unwrap()
        ));
        assert_eq!(status(first_id.as_str()).unwrap()["phase"], "complete");
        drop(capture);

        let old_status = editor
            .prepare_status(1, &json!({"source_token":token,"analysis_id":first_id}))
            .unwrap();
        let replay_id = "2".repeat(32);
        let replay = analyze(0.25, &replay_id).unwrap();
        assert_eq!(replay["analysis_id"], replay_id);
        assert!(clip.revoked());
        assert!(matches!(
            analyze(0.0, &first_id),
            Err(("STALE_IMPORT_ANALYSIS", _))
        ));
        assert_eq!(
            status(replay_id.as_str()).unwrap()["analysis_id"],
            replay_id
        );
        assert!(matches!(
            status(first_id.as_str()),
            Err(("STALE_IMPORT_ANALYSIS", _))
        ));
        assert!(matches!(
            old_status.finish(&editor, 1, &resources),
            Err(("STALE_IMPORT_ANALYSIS", _))
        ));
        assert_eq!(editor.release(1, token), json!({"released":true}));
        editor.shutdown();
        assert_eq!(fs::read(path).unwrap(), original);
    }
}
