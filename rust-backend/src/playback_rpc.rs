use std::fs::{File, OpenOptions};
use std::io::Seek;
use std::os::windows::{
    fs::{MetadataExt, OpenOptionsExt},
    io::AsRawHandle,
};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use jingchen_backend::anchored_wav::{is_canonical_volume_path, AnchoredDirectory};
use jingchen_backend::audio_output::{OutputHost, OutputRoute};
use jingchen_backend::audio_process_lease::AudioProcessLease;
use jingchen_backend::playback_output::{
    PlaybackHandle, PlaybackPhase, PlaybackSnapshot, WasapiPlaybackDiagnostics,
};
use jingchen_backend::playback_wav::WavStream;
use rusqlite::Connection;
use serde_json::{json, Value};
use windows_sys::Win32::Storage::FileSystem::{
    GetFileType, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
    FILE_TYPE_DISK,
};

use crate::ai_dataset_eval_rpc::DatasetPlayback;
use crate::develop_playback_input::{self, RunPlaybackRequest};
use crate::import_audio_rpc::{identifier, ImportAudioEditor, ImportedClip};
use crate::runtime_resources::{Lease, OwnedPlaybackRunLease, RuntimeResources, Work};
use crate::{database, send_response, SharedOutput};

type RpcError = (&'static str, String);

#[derive(Default)]
pub(crate) struct PlaybackJobs {
    sequence: u64,
    record: Option<Arc<Job>>,
    clip: Option<Arc<Job>>,
    develop: Option<Arc<Job>>,
    dataset: Option<Arc<Job>>,
    worker: Option<PlaybackWorker>,
}

struct PlaybackWorker {
    job: Arc<Job>,
    thread: JoinHandle<()>,
}

struct Job {
    id: String,
    source: Source,
    stop: Arc<AtomicBool>,
    status: Mutex<Status>,
}

enum Source {
    Record(String),
    Develop {
        epoch: u64,
        run_id: String,
        audio_id: String,
    },
    DatasetSample {
        epoch: u64,
        job_id: String,
        sample_id: usize,
        channel_index: usize,
    },
    Clip {
        source_token: String,
        analysis_id: String,
    },
}

impl Source {
    fn matches_clip(&self, token: &str, analysis: &str) -> bool {
        matches!(self, Self::Clip { source_token, analysis_id }
            if source_token == token && analysis_id == analysis)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Starting,
    Playing,
    Completed,
    Stopped,
    Failed,
}

impl Phase {
    fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Playing => "playing",
            Self::Completed => "completed",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
        }
    }

    fn active(self) -> bool {
        matches!(self, Self::Starting | Self::Playing)
    }
}

struct Status {
    phase: Phase,
    message: Option<String>,
    events_enabled: bool,
    clip_timing: Option<ClipTiming>,
    diagnostics: Option<WasapiPlaybackDiagnostics>,
}

struct ClipTiming {
    source_sample_rate: u32,
    device_sample_rate: u32,
    source_frames: u64,
    device_frames: u64,
    copied_device_frames: u64,
}

impl ClipTiming {
    fn from_playback(state: &PlaybackSnapshot) -> Option<Self> {
        if state.source_sample_rate == 0
            || state.device_sample_rate == 0
            || state.source_frames == 0
            || state.device_frames == 0
            || state.copied_device_frames > state.device_frames
        {
            return None;
        }
        Some(Self {
            source_sample_rate: state.source_sample_rate,
            device_sample_rate: state.device_sample_rate,
            source_frames: state.source_frames,
            device_frames: state.device_frames,
            copied_device_frames: state.copied_device_frames,
        })
    }

    fn json(&self) -> Value {
        json!({
            "source_sample_rate": self.source_sample_rate,
            "device_sample_rate": self.device_sample_rate,
            "source_frames": self.source_frames.to_string(),
            "device_frames": self.device_frames.to_string(),
            "copied_device_frames": self.copied_device_frames.to_string(),
        })
    }
}

impl Job {
    fn acknowledgment(&self) -> Value {
        let mut data = json!({"playback_id": self.id});
        match &self.source {
            Source::Clip {
                source_token,
                analysis_id,
            } => {
                data["source_token"] = json!(source_token);
                data["analysis_id"] = json!(analysis_id);
            }
            Source::Develop {
                run_id, audio_id, ..
            } => {
                data["run_id"] = json!(run_id);
                data["audio_id"] = json!(audio_id);
            }
            Source::DatasetSample {
                job_id,
                sample_id,
                channel_index,
                ..
            } => {
                data["job_id"] = json!(job_id);
                data["sample_id"] = json!(sample_id);
                data["channel_index"] = json!(channel_index);
            }
            Source::Record(_) => {}
        }
        data
    }

    fn status(&self) -> Value {
        let state = self
            .status
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.json(&state)
    }

    fn json(&self, state: &Status) -> Value {
        let mut data = self.acknowledgment();
        let mut phase = state.phase.as_str();
        match &self.source {
            Source::Record(record_id) => data["audio_data_id"] = json!(record_id),
            _ if state.phase.active() && self.stop_requested() => phase = "stopping",
            _ => {}
        }
        data["phase"] = json!(phase);
        let dataset = matches!(&self.source, Source::DatasetSample { .. });
        if dataset || state.message.is_some() {
            data["message"] = json!(state.message);
        }
        if dataset || state.clip_timing.is_some() {
            data["timing"] = state.clip_timing.as_ref().map_or(Value::Null, ClipTiming::json);
        }
        if let Some(diagnostics) = &state.diagnostics {
            data["diagnostics"] = json!(diagnostics);
        }
        data
    }

    fn observe_snapshot(&self, playback: &PlaybackSnapshot) {
        let mut state = self.status.lock().unwrap_or_else(|error| error.into_inner());
        if !matches!(&self.source, Source::Record(_)) {
            if let Some(timing) = ClipTiming::from_playback(playback) {
                state.clip_timing = Some(timing);
            }
        }
        state.diagnostics.clone_from(&playback.diagnostics);
    }

    fn publish(
        &self,
        phase: Phase,
        message: Option<String>,
        output: &SharedOutput,
    ) -> std::io::Result<()> {
        let mut state = self
            .status
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if state.phase == phase {
            return Ok(());
        }
        state.phase = phase;
        state.message = message;
        if state.events_enabled {
            // Serialize notifications with session revocation. An old recording
            // ID must never appear in an event after a new login is acknowledged.
            let event = match &self.source {
                Source::Develop { .. } => "develop.playback_status",
                Source::DatasetSample { .. } => "dataset_eval.playback_status",
                _ => "playback.status",
            };
            send_response(output, &json!({"event":event, "data":self.json(&state)}))?;
        }
        Ok(())
    }

    fn stop_requested(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn request_stop(&self) -> Value {
        let active = self
            .status
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .phase
            .active();
        if active {
            self.stop.store(true, Ordering::Release);
        }
        json!({"stopped":active})
    }
}

impl PlaybackJobs {
    pub(crate) fn call(
        &mut self,
        method: &str,
        role: Option<&str>,
        params: &Value,
        db_path: &Path,
        resources: &Arc<RuntimeResources>,
        output: &SharedOutput,
    ) -> Result<Value, RpcError> {
        authorize(role)?;
        self.reap();
        let record_job = self.record.as_ref();
        match method {
            "records.playback_status" => Ok(record_job.map_or_else(
                || json!({"playback_id":null, "phase":"idle"}),
                |job| job.status(),
            )),
            "records.stop_playback" => {
                let id = params
                    .get("playback_id")
                    .and_then(Value::as_str)
                    .ok_or(("INVALID_ARGUMENT", "播放请求 ID 无效".into()))?;
                let job = record_job
                    .filter(|job| job.id == id)
                    .ok_or_else(playback_not_found)?;
                Ok(job.request_stop())
            }
            "records.play" => self.start_record(params, db_path, resources, output),
            _ => Err(("METHOD_NOT_FOUND", "未知的播放操作".into())),
        }
    }

    /// The caller authorizes the test role and supplies the active login epoch.
    pub(crate) fn call_develop(
        &mut self,
        method: &str,
        epoch: u64,
        params: &Value,
        run_db_path: &Path,
        resources: &Arc<RuntimeResources>,
        output: &SharedOutput,
    ) -> Result<Value, RpcError> {
        self.reap();
        let visible = self.develop.as_ref().filter(
            |job| matches!(&job.source, Source::Develop { epoch: owner, .. } if *owner == epoch),
        );
        match method {
            "develop.playback_status" => match params.get("playback_id") {
                Some(expected) => {
                    let id = expected
                        .as_str()
                        .ok_or(("INVALID_ARGUMENT", "播放请求 ID 无效".into()))?;
                    visible
                        .filter(|job| job.id == id)
                        .map(|job| job.status())
                        .ok_or_else(playback_not_found)
                }
                None => Ok(visible.map_or_else(
                    || json!({"playback_id":null,"phase":"idle"}),
                    |job| job.status(),
                )),
            },
            "develop.playback_stop" => {
                let id = params["playback_id"]
                    .as_str()
                    .ok_or(("INVALID_ARGUMENT", "播放请求 ID 无效".into()))?;
                let job = visible
                    .filter(|job| job.id == id)
                    .ok_or_else(playback_not_found)?;
                Ok(job.request_stop())
            }
            "develop.playback_start" => {
                let request = RunPlaybackRequest::read(params)?;
                let run_guard = resources.lock_run_for_playback(&request.run_id)?;
                let lease = self.admit_develop(resources)?;
                let id = self.next_id()?;
                let run_db_path = run_db_path.to_owned();
                let source = Source::Develop {
                    epoch,
                    run_id: request.run_id.clone(),
                    audio_id: request.audio_id.clone(),
                };
                let resources = Arc::clone(resources);
                self.launch(id, source, lease, Some(run_guard), output, move |job, output| {
                    play_develop(job, &run_db_path, &request, &resources, output)
                })
            }
            _ => Err(("METHOD_NOT_FOUND", "未知的运行录音播放操作".into())),
        }
    }

    /// The dispatcher authorizes the role; only the session's evaluation
    /// manager may resolve the WAV and column for a new playback request.
    pub(crate) fn call_dataset_sample(
        &mut self,
        method: &str,
        epoch: u64,
        params: &Value,
        source: Option<DatasetPlayback>,
        resources: &Arc<RuntimeResources>,
        output: &SharedOutput,
    ) -> Result<Value, RpcError> {
        self.reap();
        let visible = self.dataset.as_ref().filter(|job|
            matches!(&job.source, Source::DatasetSample { epoch: owner, .. } if *owner == epoch));
        match method {
            "ai.dataset_eval_play_sample" => {
                let sample = source.expect("dataset playback authorized by the evaluation manager");
                let lease = self.admit(resources)?;
                let id = self.next_id()?;
                let source = Source::DatasetSample {
                    epoch,
                    job_id: sample.job_id,
                    sample_id: sample.sample_id,
                    channel_index: sample.channel_index,
                };
                self.launch(id, source, lease, None, output, move |job, output| {
                    play_dataset(job, &sample.path, sample.wav_channel, output)
                })
            }
            "ai.dataset_eval_playback_status" | "ai.dataset_eval_stop_playback" => {
                let job = if let Some(expected) = params.get("playback_id") {
                    let id = expected
                        .as_str()
                        .ok_or(("INVALID_ARGUMENT", "播放请求 ID 无效".into()))?;
                    Some(
                        visible
                            .filter(|job| job.id == id)
                            .ok_or_else(playback_not_found)?,
                    )
                } else {
                    visible
                };
                if method == "ai.dataset_eval_stop_playback" {
                    Ok(job.map_or_else(|| json!({"stopped":false}), |job| job.request_stop()))
                } else {
                    Ok(job.map_or_else(
                        || json!({"phase":"idle","playback_id":null,"job_id":null,"sample_id":null,"channel_index":null,"message":null,"timing":null}),
                        |job| job.status(),
                    ))
                }
            }
            _ => Err(("METHOD_NOT_FOUND", "未知的测试集播放操作".into())),
        }
    }

    /// The caller authorizes the test role and passes the active login epoch.
    pub(crate) fn call_import(
        &mut self,
        method: &str,
        epoch: u64,
        params: &Value,
        editor: &ImportAudioEditor,
        resources: &Arc<RuntimeResources>,
        output: &SharedOutput,
    ) -> Result<Value, RpcError> {
        self.reap();
        let token = identifier(&params["source_token"], "WAV 选择无效")?;
        let analysis = identifier(&params["analysis_id"], "WAV 分析任务无效")?;
        editor.check_clip_context(epoch, token, analysis)?;
        let visible = self
            .clip
            .as_ref()
            .filter(|job| job.source.matches_clip(token, analysis));
        match method {
            "test.import_audio_clip_status" => {
                if let Some(id) = params.get("playback_id") {
                    let expected = clip_playback_id(id)?;
                    let job = visible
                        .filter(|job| job.id == expected)
                        .ok_or_else(playback_not_found)?;
                    return Ok(job.status());
                }
                Ok(visible.map_or_else(
                    || json!({"source_token":token,"analysis_id":analysis,"playback_id":null,"phase":"idle"}),
                    |job| job.status(),
                ))
            }
            "test.import_audio_stop_clip" => {
                let expected = clip_playback_id(&params["playback_id"])?;
                let job = visible
                    .filter(|job| job.id == expected)
                    .ok_or_else(playback_not_found)?;
                Ok(job.request_stop())
            }
            "test.import_audio_play_clip" => {
                let id = clip_playback_id(&params["playback_id"])?;
                if let Some(job) = visible.filter(|job| job.id == id) {
                    return Ok(job.acknowledgment());
                }
                let channel = params["wav_channel"]
                    .as_u64()
                    .and_then(|value| u16::try_from(value).ok())
                    .ok_or(("INVALID_ARGUMENT", "请选择已分析的 WAV 通道".into()))?;
                let range =
                    frame_number(&params["start_frame"])?..frame_number(&params["end_frame"])?;
                let clip = editor.prepare_clip(epoch, token, analysis, channel, range)?;
                let lease = self.admit(resources)?;
                let source = Source::Clip {
                    source_token: token.to_owned(),
                    analysis_id: analysis.to_owned(),
                };
                self.launch(id.to_owned(), source, lease, None, output, move |job, output| {
                    play_clip(job, &clip, output)
                })
            }
            _ => Err(("METHOD_NOT_FOUND", "未知的片段播放操作".into())),
        }
    }

    fn start_record(
        &mut self,
        params: &Value,
        db_path: &Path,
        resources: &Arc<RuntimeResources>,
        output: &SharedOutput,
    ) -> Result<Value, RpcError> {
        let audio_data_id = params
            .get("audio_data_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.len() <= 4096 && !id.contains('\0'))
            .ok_or(("INVALID_ARGUMENT", "请选择有效的录音记录".into()))?;
        let lease = self.admit(resources)?;
        let id = self.next_id()?;
        let record_id = audio_data_id.to_owned();
        let db_path = db_path.to_owned();
        self.launch(
            id,
            Source::Record(record_id.clone()),
            lease,
            None,
            output,
            move |job, output| play_record(job, &record_id, &db_path, output),
        )
    }

    fn next_id(&mut self) -> Result<String, RpcError> {
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or(("PLAYBACK_ERROR", "播放请求序号已用尽".into()))?;
        Ok(self.sequence.to_string())
    }

    fn admit(&self, resources: &Arc<RuntimeResources>) -> Result<Lease, RpcError> {
        self.admit_work(resources, Work::Playback)
    }

    fn admit_develop(&self, resources: &Arc<RuntimeResources>) -> Result<Lease, RpcError> {
        self.admit_work(resources, Work::DevelopPlayback)
    }

    fn admit_work(&self, resources: &Arc<RuntimeResources>, work: Work) -> Result<Lease, RpcError> {
        if self.worker.is_some() {
            return Err(("PLAYBACK_BUSY", "请先停止当前播放".into()));
        }
        resources.begin(work)
    }

    fn launch(
        &mut self,
        id: String,
        source: Source,
        lease: Lease,
        run_guard: Option<OwnedPlaybackRunLease>,
        output: &SharedOutput,
        play: impl FnOnce(&Job, &SharedOutput) -> Result<Phase, String> + Send + 'static,
    ) -> Result<Value, RpcError> {
        let events_enabled = !matches!(&source, Source::Clip { .. });
        let job = Arc::new(Job {
            id,
            source,
            stop: Arc::default(),
            status: Mutex::new(Status {
                phase: Phase::Starting,
                message: None,
                events_enabled,
                clip_timing: None,
                diagnostics: None,
            }),
        });
        let task = Arc::clone(&job);
        let output = Arc::clone(output);
        let worker = thread::Builder::new()
            .name("playback-supervisor".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    lease.prepare_driver().map_err(|(_, detail)| detail)?;
                    play(&task, &output)
                }));
                // File handles are closed and the native owner has completed
                // teardown or quarantined the driver.
                drop(lease);
                drop(run_guard);
                let (phase, message) = match result {
                    Ok(Ok(phase)) => (phase, None),
                    Ok(Err(message)) => (Phase::Failed, Some(message)),
                    Err(_) => (Phase::Failed, Some("播放任务异常退出".into())),
                };
                let _ = task.publish(phase, message, &output);
            })
            .map_err(|_| ("PLAYBACK_ERROR", "无法启动播放任务".into()))?;
        let response = job.acknowledgment();
        self.worker = Some(PlaybackWorker {
            job: Arc::clone(&job),
            thread: worker,
        });
        match &job.source {
            Source::Record(_) => self.record = Some(job),
            Source::Develop { .. } => self.develop = Some(job),
            Source::DatasetSample { .. } => self.dataset = Some(job),
            Source::Clip { .. } => self.clip = Some(job),
        }
        Ok(response)
    }

    pub(crate) fn revoke_session(&mut self) {
        if let Some(job) = self.clip.take() {
            job.stop.store(true, Ordering::Release);
        }
        for job in [self.record.take(), self.develop.take(), self.dataset.take()]
            .into_iter()
            .flatten()
        {
            job.stop.store(true, Ordering::Release);
            job.status
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .events_enabled = false;
        }
    }

    pub(crate) fn shutdown(&mut self) {
        self.revoke_session();
        if let Some(worker) = self.worker.take() {
            let _ = worker.thread.join();
        }
    }

    pub(crate) fn try_shutdown(&mut self, timeout: Duration) -> bool {
        self.revoke_session();
        self.wait_for_worker(timeout)
    }

    /// Allow capture to take priority over a review clip. A finished
    /// supervisor may have quarantined an unclosed driver.
    pub(crate) fn release_clip_for_capture(&mut self, timeout: Duration) -> Result<(), RpcError> {
        self.reap();
        let Some(worker) = self
            .worker
            .as_ref()
            .filter(|worker| matches!(&worker.job.source, Source::Clip { .. }))
        else {
            return check_capture_driver();
        };
        worker.job.stop.store(true, Ordering::Release);
        if self.wait_for_worker(timeout) {
            return check_capture_driver();
        }
        Err((
            "PLAYBACK_STOPPING",
            "片段播放正在释放音频设备，请稍后开始录音".into(),
        ))
    }

    /// Release only the develop review stream before admitting a resident
    /// recording. A warm resident input is not a competing playback driver.
    pub(crate) fn release_develop_for_capture(
        &mut self,
        timeout: Duration,
    ) -> Result<(), RpcError> {
        self.reap();
        let Some(worker) = self
            .worker
            .as_ref()
            .filter(|worker| matches!(&worker.job.source, Source::Develop { .. }))
        else {
            return Ok(());
        };
        worker.job.stop.store(true, Ordering::Release);
        if self.wait_for_worker(timeout) {
            return Ok(());
        }
        Err((
            "PLAYBACK_STOPPING",
            "运行录音回放正在释放音频设备，请稍后开始录音".into(),
        ))
    }

    pub(crate) fn release_dataset_for_capture(
        &mut self,
        timeout: Duration,
    ) -> Result<(), RpcError> {
        if self.release_dataset_for_auth(timeout) {
            return Ok(());
        }
        Err((
            "PLAYBACK_STOPPING",
            "测试集播放正在释放音频设备，请稍后开始录音".into(),
        ))
    }

    pub(crate) fn release_dataset_for_auth(&mut self, timeout: Duration) -> bool {
        self.reap();
        let Some(worker) = self
            .worker
            .as_ref()
            .filter(|worker| matches!(&worker.job.source, Source::DatasetSample { .. }))
        else {
            return true;
        };
        worker.job.stop.store(true, Ordering::Release);
        self.wait_for_worker(timeout)
    }

    fn wait_for_worker(&mut self, timeout: Duration) -> bool {
        let started = Instant::now();
        loop {
            self.reap();
            if self.worker.is_none() {
                return true;
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return false;
            }
            thread::sleep(remaining.min(Duration::from_millis(2)));
        }
    }

    fn reap(&mut self) {
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| worker.thread.is_finished())
        {
            let _ = self.worker.take().unwrap().thread.join();
        }
    }
}

fn check_capture_driver() -> Result<(), RpcError> {
    AudioProcessLease::check_quarantine()
        .map_err(|error| ("AUDIO_DRIVER_QUARANTINED", error.to_string()))
}

fn clip_playback_id(value: &Value) -> Result<&str, RpcError> {
    value
        .as_str()
        .filter(|text| {
            text.len() == 32
                && text
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
        .ok_or(("INVALID_ARGUMENT", "播放请求 ID 无效".into()))
}

fn frame_number(value: &Value) -> Result<u64, RpcError> {
    value
        .as_str()
        .filter(|text| text.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|text| text.parse().ok())
        .ok_or(("INVALID_ARGUMENT", "WAV 帧号必须为十进制整数字符串".into()))
}

fn playback_not_found() -> RpcError {
    ("PLAYBACK_NOT_FOUND", "当前会话没有该播放任务".into())
}

fn authorize(role: Option<&str>) -> Result<(), RpcError> {
    match role {
        Some("管理员" | "工程师") => Ok(()),
        None => Err(("UNAUTHENTICATED", "请先登录".into())),
        _ => Err(("FORBIDDEN", "当前用户没有访问历史录音的权限".into())),
    }
}

// Used only by the supervisor thread. Even if it unwinds, the resource lease
// remains held until the CPAL owner has returned and closed its stream.
struct RunningPlayback(PlaybackHandle);

impl Drop for RunningPlayback {
    fn drop(&mut self) {
        self.0.request_stop();
        while !self.0.try_join() {
            thread::sleep(Duration::from_millis(15));
        }
    }
}

fn play_record(
    job: &Job,
    record_id: &str,
    db_path: &Path,
    output: &SharedOutput,
) -> Result<Phase, String> {
    if job.stop_requested() {
        return Ok(Phase::Stopped);
    }
    let path = {
        let connection = database::open(db_path).map_err(|_| "无法打开录音数据库".to_string())?;
        recording_path(&connection, record_id)?
    };
    let file = open_recording(&path)?;
    if job.stop_requested() {
        return Ok(Phase::Stopped);
    }
    let playback = PlaybackHandle::start_file_with_stop(file, Arc::clone(&job.stop))?;
    observe_playback(job, playback, output, || false)
}

fn play_develop(
    job: &Job,
    db_path: &Path,
    request: &RunPlaybackRequest,
    resources: &RuntimeResources,
    output: &SharedOutput,
) -> Result<Phase, String> {
    if job.stop_requested() {
        return Ok(Phase::Stopped);
    }
    let prepared = match develop_playback_input::open(db_path, request, Arc::clone(&job.stop)) {
        Ok(prepared) => prepared,
        Err(_) if job.stop_requested() => return Ok(Phase::Stopped),
        Err((_, detail)) => return Err(detail),
    };
    if job.stop_requested() {
        return Ok(Phase::Stopped);
    }
    // The DevelopPlayback lease prevents a new DevelopArm until this worker
    // releases the output, so a disarmed station cannot arm after this check.
    if resources.is_develop_armed() && prepared.route.host() != Some(OutputHost::Wasapi) {
        return Err("PLC 检测连接待命或准备期间仅支持 WASAPI 输出回放，请先断开检测连接后再使用 ASIO 回放".into());
    }
    let playback = PlaybackHandle::start_run_with_stop(
        prepared.reader,
        prepared.columns,
        prepared.range,
        prepared.gain_db,
        prepared.route,
        Arc::clone(&job.stop),
    )?;
    observe_playback(job, playback, output, || false)
}

fn open_dataset_wav(path: &Path, channel: u16) -> Result<(File, u64), String> {
    let parent = AnchoredDirectory::open(path.parent().expect("scanned WAV parent"))
        .map_err(|e| e.to_string())?;
    let path = parent
        .resolved_guid_directory()
        .join(path.file_name().expect("scanned WAV leaf"));
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file()
        || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || unsafe { GetFileType(file.as_raw_handle()) } != FILE_TYPE_DISK
    {
        return Err("测试集录音不是普通 WAV 文件".into());
    }
    let info = WavStream::open(&mut file)
        .map_err(|e| e.to_string())?
        .info();
    if channel >= info.channels {
        return Err("测试集录音通道已变化".into());
    }
    file.rewind().map_err(|e| e.to_string())?;
    Ok((file, info.frames))
}

fn play_dataset(
    job: &Job,
    path: &Path,
    channel: u16,
    output: &SharedOutput,
) -> Result<Phase, String> {
    if job.stop_requested() {
        return Ok(Phase::Stopped);
    }
    let opened = open_dataset_wav(path, channel);
    if job.stop_requested() {
        return Ok(Phase::Stopped);
    }
    let (file, frames) = opened?;
    let handle = PlaybackHandle::start_run_with_stop(
        file,
        vec![channel],
        0..frames,
        0.0,
        OutputRoute::DefaultWasapi,
        Arc::clone(&job.stop),
    )?;
    observe_playback(job, handle, output, || false)
}

fn play_clip(job: &Job, clip: &ImportedClip, output: &SharedOutput) -> Result<Phase, String> {
    if job.stop_requested() || clip.revoked() {
        return Ok(Phase::Stopped);
    }
    let playback = match clip.start_playback(Arc::clone(&job.stop)) {
        Ok(playback) => playback,
        Err(_)
            if (job.stop_requested() || clip.revoked())
                && AudioProcessLease::check_quarantine().is_ok() =>
        {
            return Ok(Phase::Stopped)
        }
        Err(error) => return Err(error),
    };
    observe_playback(job, playback, output, || clip.revoked())
}

fn observe_playback(
    job: &Job,
    handle: PlaybackHandle,
    output: &SharedOutput,
    revoked: impl Fn() -> bool,
) -> Result<Phase, String> {
    let mut playback = RunningPlayback(handle);
    loop {
        if revoked() {
            job.stop.store(true, Ordering::Release);
        }
        let joined = playback.0.try_join();
        let state = playback.0.status();
        job.observe_snapshot(&state);
        if joined {
            return match state.phase {
                PlaybackPhase::Submitted => Ok(Phase::Completed),
                PlaybackPhase::Stopped => Ok(Phase::Stopped),
                _ => Err(state.error.unwrap_or_else(|| "播放未能完成".into())),
            };
        }
        if matches!(
            state.phase,
            PlaybackPhase::Playing | PlaybackPhase::Draining
        ) && job.publish(Phase::Playing, None, output).is_err()
        {
            job.stop.store(true, Ordering::Release);
        }
        thread::sleep(Duration::from_millis(15));
    }
}

fn recording_path(connection: &Connection, id: &str) -> Result<PathBuf, String> {
    let mut statement = connection.prepare(
        "SELECT CASE WHEN typeof(file_path)='text' AND length(CAST(file_path AS BLOB)) BETWEEN 1 AND 32768 THEN file_path END
         FROM main.audio_data_table WHERE audio_data_id = ?1 COLLATE BINARY LIMIT 2",
    ).map_err(|_| "无法读取录音记录".to_string())?;
    let mut rows = statement
        .query([id])
        .map_err(|_| "无法查询录音记录".to_string())?;
    let saved: Option<String> = rows
        .next()
        .map_err(|_| "无法读取录音记录".to_string())?
        .ok_or_else(|| "录音记录不存在，请刷新列表".to_string())?
        .get(0)
        .map_err(|_| "录音路径无效".to_string())?;
    if rows
        .next()
        .map_err(|_| "无法确认录音记录".to_string())?
        .is_some()
    {
        return Err("录音 ID 对应多条记录，无法确定要播放的文件".into());
    }
    let saved = saved.ok_or_else(|| "录音路径无效".to_string())?;
    // A verbatim Windows name may end in a space. Preserve the stored text
    // exactly to avoid reading a different recording at the trimmed name.
    let path = PathBuf::from(&saved);
    let normal_namespace = matches!(path.components().next(), Some(Component::Prefix(prefix))
        if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_) | Prefix::UNC(..) | Prefix::VerbatimUNC(..)));
    if !path.is_absolute()
        || !(normal_namespace || is_canonical_volume_path(&path))
        || saved.contains('\0')
    {
        return Err("录音路径无效或缺少绝对位置".into());
    }
    Ok(path)
}

fn open_recording(path: &Path) -> Result<File, String> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)
        .map_err(|_| "录音文件缺失或正在写入".to_string())?;
    if unsafe { GetFileType(file.as_raw_handle()) } != FILE_TYPE_DISK
        || !file.metadata().is_ok_and(|metadata| metadata.is_file())
    {
        return Err("录音路径没有指向普通文件".into());
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dataset_capture_preemption_retains_worker_until_lease_is_released() {
        let resources = Arc::new(RuntimeResources::default());
        let output = crate::shared_output(std::io::sink());
        let mut playback = PlaybackJobs::default();
        let lease = playback.admit(&resources).unwrap();
        let (release, wait) = std::sync::mpsc::channel();
        playback
            .launch(
                "dataset".into(),
                dataset_test_source(),
                lease,
                None,
                &output,
                move |job, _| {
                    wait.recv().unwrap();
                    assert!(job.stop_requested());
                    Ok(Phase::Stopped)
                },
            )
            .unwrap();
        let stopping = playback.release_dataset_for_capture(Duration::ZERO);
        let auth_pending = !playback.release_dataset_for_auth(Duration::ZERO);
        let blocked_capture = resources.begin(Work::Capture).is_err();
        release.send(()).unwrap();
        let released = playback.release_dataset_for_capture(Duration::from_secs(3));
        assert_eq!(stopping.unwrap_err().0, "PLAYBACK_STOPPING");
        assert!(auth_pending);
        assert!(blocked_capture);
        assert!(released.is_ok());
        assert!(resources.begin(Work::Capture).is_ok());
    }

    fn dataset_test_source() -> Source {
        Source::DatasetSample {
            epoch: 7,
            job_id: "evaluation".into(),
            sample_id: 3,
            channel_index: 1,
        }
    }

    #[test]
    fn dataset_status_keeps_timing_with_session_sample_and_channel_until_revocation() {
        let resources = Arc::new(RuntimeResources::default());
        let output = crate::shared_output(std::io::sink());
        let mut playback = PlaybackJobs::default();
        let lease = playback.admit(&resources).unwrap();
        let (started, visible) = std::sync::mpsc::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let ack = playback
            .launch(
                "dataset".into(),
                dataset_test_source(),
                lease,
                None,
                &output,
                move |job, output| {
                    job.observe_snapshot(&PlaybackSnapshot {
                        phase: PlaybackPhase::Playing,
                        error: None,
                        source_sample_rate: 8000,
                        device_sample_rate: 48000,
                        source_frames: 800,
                        device_frames: 4800,
                        copied_device_frames: 400,
                        diagnostics: None,
                    });
                    job.publish(Phase::Playing, None, output).unwrap();
                    started.send(()).unwrap();
                    wait.recv().unwrap();
                    assert!(job.stop_requested());
                    Ok(Phase::Stopped)
                },
            )
            .unwrap();
        visible.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(ack["job_id"], "evaluation");
        assert_eq!(ack["sample_id"], 3);
        assert_eq!(ack["channel_index"], 1);
        let status = |jobs: &mut PlaybackJobs, epoch| {
            jobs.call_dataset_sample(
                "ai.dataset_eval_playback_status",
                epoch,
                &json!({}),
                None,
                &resources,
                &output,
            )
            .unwrap()
        };
        let current = status(&mut playback, 7);
        assert_eq!(current["phase"], "playing");
        assert_eq!(current["timing"]["copied_device_frames"], "400");
        assert_eq!(status(&mut playback, 8)["phase"], "idle");
        let stop = playback
            .call_dataset_sample(
                "ai.dataset_eval_stop_playback",
                7,
                &json!({"playback_id":"dataset"}),
                None,
                &resources,
                &output,
            )
            .unwrap();
        assert_eq!(stop["stopped"], true);
        assert_eq!(status(&mut playback, 7)["phase"], "stopping");
        playback.revoke_session();
        assert!(playback.worker.as_ref().unwrap().job.stop_requested());
        assert_eq!(status(&mut playback, 7)["phase"], "idle");
        release.send(()).unwrap();
        playback.shutdown();
    }

    #[test]
    fn dataset_release_leaves_other_playback_owners_alone() {
        let resources = Arc::new(RuntimeResources::default());
        let output = crate::shared_output(std::io::sink());
        let mut playback = PlaybackJobs::default();
        let lease = playback.admit(&resources).unwrap();
        let (release, wait) = std::sync::mpsc::channel();
        playback
            .launch(
                "record".into(),
                Source::Record("record".into()),
                lease,
                None,
                &output,
                move |job, _| {
                    wait.recv().unwrap();
                    assert!(!job.stop_requested());
                    Ok(Phase::Completed)
                },
            )
            .unwrap();
        assert!(playback.release_dataset_for_auth(Duration::ZERO));
        assert!(playback.release_dataset_for_capture(Duration::ZERO).is_ok());
        assert!(!playback.worker.as_ref().unwrap().job.stop_requested());
        release.send(()).unwrap();
        assert!(playback.wait_for_worker(Duration::from_secs(3)));
        assert_eq!(playback.record.unwrap().status()["phase"], "completed");
    }

    #[test]
    fn clip_timing_keeps_exact_device_frame_counts_after_completion() {
        let output = crate::shared_output(std::io::stdout());
        let job = Job {
            id: "1".repeat(32),
            source: Source::Clip {
                source_token: "2".repeat(32),
                analysis_id: "3".repeat(32),
            },
            stop: Arc::default(),
            status: Mutex::new(Status {
                phase: Phase::Starting,
                message: None,
                events_enabled: false,
                clip_timing: None,
                diagnostics: None,
            }),
        };
        let playing = PlaybackSnapshot {
            phase: PlaybackPhase::Playing,
            error: None,
            source_sample_rate: 48000,
            device_sample_rate: 44100,
            source_frames: 10_000_000_000_000_000,
            device_frames: 9_187_500_000_000_000,
            copied_device_frames: 9_007_199_254_740_993,
            diagnostics: None,
        };
        job.observe_snapshot(&PlaybackSnapshot {
            device_sample_rate: 0,
            ..playing.clone()
        });
        assert!(job.status().get("timing").is_none());
        job.observe_snapshot(&playing);
        assert_eq!(
            job.status()["timing"]["copied_device_frames"],
            "9007199254740993"
        );
        job.observe_snapshot(&PlaybackSnapshot {
            phase: PlaybackPhase::Submitted,
            copied_device_frames: playing.device_frames,
            ..playing.clone()
        });
        job.publish(Phase::Completed, None, &output).unwrap();
        let terminal = job.status();
        assert_eq!(terminal["phase"], "completed");
        assert_eq!(terminal["playback_id"], "1".repeat(32));
        assert_eq!(terminal["source_token"], "2".repeat(32));
        assert_eq!(terminal["analysis_id"], "3".repeat(32));
        assert_eq!(
            terminal["timing"],
            json!({
                "source_sample_rate":48000,
                "device_sample_rate":44100,
                "source_frames":"10000000000000000",
                "device_frames":"9187500000000000",
                "copied_device_frames":"9187500000000000",
            })
        );
        assert!(job.acknowledgment().get("timing").is_none());
    }

    #[test]
    fn develop_status_adds_only_diagnostics_and_keeps_latest_after_completion() {
        let output = crate::shared_output(std::io::sink());
        let job = Job {
            id: "replay".into(),
            source: Source::Develop {
                epoch: 1,
                run_id: "run".into(),
                audio_id: "audio".into(),
            },
            stop: Arc::default(),
            status: Mutex::new(Status {
                phase: Phase::Starting,
                message: None,
                events_enabled: false,
                clip_timing: None,
                diagnostics: None,
            }),
        };
        let ack = json!({"playback_id":"replay", "run_id":"run", "audio_id":"audio"});
        let mut expected = ack.clone();
        expected["phase"] = json!("starting");
        assert_eq!(job.status(), expected);
        let mut diagnostics = WasapiPlaybackDiagnostics {
            granted_buffer_frames: 3840,
            period_frames: 480,
            mix_sample_rate: 48000,
            client_sample_rate: 48000,
            autoconvert_used: false,
            callbacks: 1,
            render_glitches: 0,
            max_frames_requested: 480,
            priority_fallback_warned: true,
        };
        let playing = PlaybackSnapshot {
            phase: PlaybackPhase::Playing,
            error: None,
            source_sample_rate: 51200,
            device_sample_rate: 48000,
            source_frames: 1024,
            device_frames: 960,
            copied_device_frames: 480,
            diagnostics: Some(diagnostics.clone()),
        };
        job.observe_snapshot(&playing);
        job.publish(Phase::Playing, None, &output).unwrap();
        expected["phase"] = json!("playing");
        expected["timing"] = json!({
            "source_sample_rate":51200, "device_sample_rate":48000,
            "source_frames":"1024", "device_frames":"960", "copied_device_frames":"480",
        });
        expected["diagnostics"] = json!({
            "granted_buffer_frames":3840, "period_frames":480,
            "mix_sample_rate":48000, "client_sample_rate":48000, "autoconvert_used":false,
            "callbacks":1, "render_glitches":0, "max_frames_requested":480,
            "priority_fallback_warned":true,
        });
        assert_eq!(job.status(), expected);

        diagnostics.callbacks = 2;
        job.observe_snapshot(&PlaybackSnapshot {
            phase: PlaybackPhase::Submitted,
            copied_device_frames: 960,
            diagnostics: Some(diagnostics),
            ..playing
        });
        job.publish(Phase::Completed, None, &output).unwrap();
        expected["phase"] = json!("completed");
        expected["timing"]["copied_device_frames"] = json!("960");
        expected["diagnostics"]["callbacks"] = json!(2);
        assert_eq!(job.status(), expected);
        assert_eq!(job.acknowledgment(), ack);
    }

    #[test]
    fn revoked_clip_releases_its_worker_lease_before_capture_can_start() {
        let resources = Arc::new(RuntimeResources::default());
        let output = crate::shared_output(std::io::stdout());
        let mut controller = PlaybackJobs::default();
        controller.record = Some(Arc::new(Job {
            id: "prior-playback".into(),
            source: Source::Record("prior-record".into()),
            stop: Arc::default(),
            status: Mutex::new(Status {
                phase: Phase::Completed,
                message: None,
                events_enabled: false,
                clip_timing: None,
                diagnostics: None,
            }),
        }));
        let lease = controller.admit(&resources).unwrap();
        let (release, wait) = std::sync::mpsc::channel();
        let (stopped, observed) = std::sync::mpsc::channel();
        let ack = controller
            .launch(
                "1".repeat(32),
                Source::Clip {
                    source_token: "2".repeat(32),
                    analysis_id: "3".repeat(32),
                },
                lease,
                None,
                &output,
                move |job, _| {
                    wait.recv().unwrap();
                    stopped.send(job.stop_requested()).unwrap();
                    Ok(Phase::Stopped)
                },
            )
            .unwrap();
        assert!(ack.get("audio_data_id").is_none());
        assert_eq!(
            controller
                .call(
                    "records.playback_status",
                    Some("工程师"),
                    &json!({}),
                    Path::new("unused"),
                    &resources,
                    &output
                )
                .unwrap(),
            json!({"audio_data_id":"prior-record", "playback_id":"prior-playback", "phase":"completed"})
        );
        assert!(matches!(
            controller.admit(&resources),
            Err(("PLAYBACK_BUSY", _))
        ));
        assert_eq!(
            controller
                .release_clip_for_capture(Duration::ZERO)
                .unwrap_err()
                .0,
            "PLAYBACK_STOPPING"
        );
        assert_eq!(
            controller.clip.as_ref().unwrap().status()["phase"],
            "stopping"
        );
        assert!(!controller.try_shutdown(Duration::ZERO));
        assert_eq!(
            controller
                .release_clip_for_capture(Duration::ZERO)
                .unwrap_err()
                .0,
            "PLAYBACK_STOPPING"
        );
        assert!(matches!(
            resources.begin(Work::Capture),
            Err(("BACKEND_BUSY", _))
        ));
        release.send(()).unwrap();
        assert!(controller
            .release_clip_for_capture(Duration::from_secs(2))
            .is_ok());
        assert_eq!(observed.try_recv(), Ok(true));
        assert!(resources.begin(Work::Capture).is_ok());
        assert!(controller.try_shutdown(Duration::ZERO));
    }

    #[test]
    fn develop_supervisor_holds_run_lock_until_playback_worker_exits() {
        let resources = Arc::new(RuntimeResources::default());
        let output = crate::shared_output(std::io::sink());
        let mut controller = PlaybackJobs::default();
        let run_ids = ["run-under-review".to_owned()];
        let guard = resources.lock_run_for_playback(&run_ids[0]).unwrap();
        let lease = controller.admit_develop(&resources).unwrap();
        let (opened, playing) = std::sync::mpsc::channel();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        controller
            .launch(
                "1".into(),
                Source::Develop {
                    epoch: 1,
                    run_id: run_ids[0].clone(),
                    audio_id: "audio".into(),
                },
                lease,
                Some(guard),
                &output,
                move |_, _| {
                    opened.send(()).unwrap();
                    let _ = wait.recv_timeout(Duration::from_secs(2));
                    Ok(Phase::Stopped)
                },
            )
            .unwrap();
        playing.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(
            resources.lock_runs_for_delete(&run_ids),
            Err(("PLAYBACK_BUSY", _))
        ));
        assert!(matches!(
            controller.admit_develop(&resources),
            Err(("PLAYBACK_BUSY", _))
        ));
        release.send(()).unwrap();
        assert!(controller.release_develop_for_capture(Duration::from_secs(2)).is_ok());
        assert!(resources.lock_runs_for_delete(&run_ids).is_ok());
        assert!(resources.begin(Work::DevelopPlayback).is_ok());
    }

    #[test]
    fn historical_playback_checks_role_and_selects_the_exact_record_id() {
        assert_eq!(authorize(None).unwrap_err().0, "UNAUTHENTICATED");
        assert_eq!(authorize(Some("操作员")).unwrap_err().0, "FORBIDDEN");
        assert!(authorize(Some("工程师")).is_ok());
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE audio_data_table (audio_data_id TEXT COLLATE NOCASE, file_path TEXT);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO audio_data_table VALUES ('a', ?1), ('A', ?2)",
            [r"C:\audio\lower.wav", r"C:\audio\upper.wav"],
        )
        .unwrap();
        assert_eq!(
            recording_path(&conn, "a").unwrap(),
            Path::new(r"C:\audio\lower.wav")
        );
        assert_eq!(
            recording_path(&conn, "A").unwrap(),
            Path::new(r"C:\audio\upper.wav")
        );
        conn.execute(
            "INSERT INTO audio_data_table VALUES ('a', ?1)",
            [r"C:\audio\other.wav"],
        )
        .unwrap();
        assert!(recording_path(&conn, "a").is_err());
    }

    #[test]
    fn playback_keeps_the_exact_verbatim_leaf() {
        use std::io::Read;

        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().canonicalize().unwrap();
        let plain = directory.join("saved.wav");
        let exact = directory.join("saved.wav ");
        std::fs::write(&plain, b"other").unwrap();
        std::fs::write(&exact, b"selected").unwrap();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE audio_data_table (audio_data_id TEXT, file_path TEXT)")
            .unwrap();
        conn.execute(
            "INSERT INTO audio_data_table VALUES ('saved', ?1)",
            [exact.to_str().unwrap()],
        )
        .unwrap();
        let path = recording_path(&conn, "saved").unwrap();
        assert_eq!(path, exact);
        let mut bytes = Vec::new();
        open_recording(&path)
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        assert_eq!(bytes, b"selected");
        assert_eq!(std::fs::read(&plain).unwrap(), b"other");
    }
}
