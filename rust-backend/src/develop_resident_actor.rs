//! A source thread owns CPAL, history, and the windows on one endpoint. It
//! hands bounded, ordered PCM to independent storage workers.

use crate::develop_stream_generation;
use crossbeam_queue::ArrayQueue;
use jingchen_backend::audio::{DevelopCursorWindow, RetainedBlock};
use jingchen_backend::audio_generation::ActiveAudioGeneration;
use jingchen_backend::cpal_input::InputConfig;
use jingchen_backend::develop_capture_source::{ProjectedBlock, SourceOutcome};
use jingchen_backend::develop_resident_input::{
    AcceptedResidentTicket, DevelopResidentInput, HistoryLimits, ResidentCursorObserver,
    ResidentMemory, ResidentTicketAdmission, ResidentTicketError, ResidentTriggerTicket,
    ResidentUnprocessedTail,
};
use jingchen_backend::pretrigger_ring::{PinId, TransferAcknowledgement};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError},
    Arc, Condvar, Mutex, OnceLock,
};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};
use std::{
    num::NonZeroU64,
    path::{Path, PathBuf},
};

type Result<T> = std::result::Result<T, (&'static str, String)>;
pub(crate) const MAX_RECORDINGS: usize = 6;
const RESIDENT_BYTES: usize = 256 * 1024 * 1024;
const QUEUE_BLOCKS: usize = 128;
const QUEUE_BYTES: usize = 8 * 1024 * 1024;
const RETAIN_IDLE: Duration = Duration::from_secs(20);
const INPUT_START_TIMEOUT: Duration = Duration::from_secs(5);
const TICK: Duration = Duration::from_millis(1);

pub(crate) struct ResidentFleet {
    sources: Mutex<Vec<SourceEntry>>,
    memory: Arc<ResidentMemory>,
}

struct SourceEntry {
    config: InputConfig,
    sample_formats: Vec<String>,
    handle: SourceHandle,
    thread: JoinHandle<()>,
}

#[derive(Clone)]
struct SourceHandle {
    state: Arc<SourceState>,
    commands: SyncSender<Admission>,
}

pub(crate) struct ResidentSource {
    handle: SourceHandle,
}

struct SourceState {
    ready: Mutex<Option<Result<(u64, f32)>>>,
    changed: Condvar,
    stopping: AtomicBool,
    generation: Arc<ActiveAudioGeneration>,
    observer: OnceLock<ResidentCursorObserver>,
    live_certificate: AtomicBool,
    lifetime: Mutex<SourceLifetime>,
}

struct SourceLifetime {
    users: usize,
    idle_until: Instant,
    live_generation: Option<NonZeroU64>,
}

impl Default for SourceState {
    fn default() -> Self {
        Self {
            ready: Mutex::default(),
            changed: Condvar::new(),
            stopping: AtomicBool::new(false),
            generation: Arc::new(ActiveAudioGeneration::new(0)),
            observer: OnceLock::new(),
            live_certificate: AtomicBool::new(false),
            lifetime: Mutex::new(SourceLifetime {
                users: 0,
                idle_until: Instant::now() + RETAIN_IDLE,
                live_generation: None,
            }),
        }
    }
}

impl SourceState {
    fn publish(&self, generation: u64) -> Result<()> {
        let mut lifetime = self.lifetime.lock().map_err(worker_error)?;
        if self.stopping.load(Ordering::Acquire) {
            return Err(source_stopped());
        }
        let generation =
            NonZeroU64::new(generation).ok_or_else(|| worker_error("无效的驻留源代数"))?;
        self.generation.publish(generation).map_err(worker_error)?;
        lifetime.live_generation = Some(generation);
        Ok(())
    }

    fn retire(&self) {
        let mut lifetime = self
            .lifetime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.retire_under_lock(&mut lifetime);
    }

    fn expire(&self) -> bool {
        let mut lifetime = self
            .lifetime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if lifetime.users != 0 || Instant::now() < lifetime.idle_until {
            return false;
        }
        self.retire_under_lock(&mut lifetime);
        true
    }

    fn retire_under_lock(&self, lifetime: &mut SourceLifetime) {
        if let Some(generation) = lifetime.live_generation.take() {
            // A PLC read concurrent with retirement loses its generation
            // binding before native teardown begins.
            let _ = self.generation.revoke(generation);
        }
        self.stopping.store(true, Ordering::Release);
        self.changed.notify_all();
    }
}

struct Admission {
    ticket: ResidentTriggerTicket,
    columns: Vec<u16>,
    frames: u64,
    feed: Arc<Feed>,
    reply: SyncSender<Result<u64>>,
}

struct LiveWindow {
    bounds: DevelopCursorWindow,
    columns: Vec<u16>,
    feed: Arc<Feed>,
    stop: Option<WindowStop>,
    history: Option<AcceptedResidentTicket>,
}

struct WindowStop {
    through: Option<u64>,
    writer_failed: bool,
}

impl LiveWindow {
    fn seal_prefix(&mut self, retiring: bool, published: impl FnOnce() -> Option<u64>) {
        let writer_failed = self.feed.writer_failed.load(Ordering::Acquire);
        if self.stop.is_none()
            && (writer_failed
                || retiring
                || self.feed.canceled.load(Ordering::Acquire)
                || self.feed.abandoned.load(Ordering::Acquire))
        {
            self.stop = Some(WindowStop {
                through: None,
                writer_failed,
            });
        }
        if let Some(stop) = &mut self.stop {
            if stop.through.is_none() {
                stop.through = published()
                    .map(|end| end.clamp(self.bounds.source_start, self.bounds.source_end));
            }
        }
    }

    fn end_frame(&self) -> u64 {
        self.stop
            .as_ref()
            .and_then(|stop| stop.through)
            .unwrap_or(self.bounds.source_end)
    }
}

struct Feed {
    blocks: ArrayQueue<ProjectedBlock>,
    bytes: AtomicUsize,
    durable_frames: AtomicU64,
    confirmed_frames: AtomicU64,
    ended: OnceLock<ResidentEnd>,
    reader: Thread,
    canceled: Arc<AtomicBool>,
    writer_failed: Arc<AtomicBool>,
    abandoned: AtomicBool,
}

pub(crate) struct ResidentWindow {
    pub(crate) source_start: u64,
    feed: Arc<Feed>,
}

#[derive(Clone)]
pub(crate) struct ResidentEnd {
    pub(crate) outcome: SourceOutcome,
    pub(crate) accepted_frames: u64,
    pub(crate) raw_tail: Option<Arc<ResidentUnprocessedTail>>,
    pub(crate) history: Option<ProjectedBlock>,
}

impl Default for ResidentFleet {
    fn default() -> Self {
        Self {
            sources: Mutex::new(Vec::new()),
            memory: ResidentMemory::new(RESIDENT_BYTES),
        }
    }
}

impl ResidentFleet {
    pub(crate) fn source(
        &self,
        data: &Path,
        config: &InputConfig,
        sample_formats: &[String],
        request_id: &str,
        canceled: &AtomicBool,
    ) -> Result<ResidentSource> {
        let mut sources = self.sources.lock().map_err(worker_error)?;
        if canceled.load(Ordering::Acquire) {
            return Err(source_stopped());
        }
        sources.retain(|entry| !entry.thread.is_finished());
        if let Some(entry) = sources.iter().find(|entry| {
            config.host == entry.config.host && config.device_id == entry.config.device_id
        }) {
            if config.sample_rate != entry.config.sample_rate
                || config.channels != entry.config.channels
                || sample_formats != entry.sample_formats
            {
                return Err((
                    "CAPTURE_SOURCE_FORMAT",
                    "同一 CPAL 端点的驻留采样格式已改变".into(),
                ));
            }
            return ResidentSource::retain(&entry.handle);
        }
        if sources.len() == MAX_RECORDINGS {
            return Err(("CAPTURE_SOURCE_LIMIT", "已达到驻留声卡数量上限".into()));
        }
        let config = config.clone();
        let input = config.clone();
        let sample_formats = sample_formats.to_vec();
        let expected_formats = sample_formats.clone();
        let data = data.to_path_buf();
        let request_id = request_id.to_owned();
        let state = Arc::new(SourceState::default());
        let (commands, receiver) = mpsc::sync_channel(MAX_RECORDINGS);
        let handle = SourceHandle {
            state: Arc::clone(&state),
            commands,
        };
        let source = ResidentSource::retain(&handle)?;
        let memory = Arc::clone(&self.memory);
        let thread = thread::Builder::new()
            .name("develop-resident-input".into())
            .spawn(move || {
                source_thread(
                    data,
                    input,
                    expected_formats,
                    request_id,
                    memory,
                    &state,
                    receiver,
                )
            })
            .map_err(worker_error)?;
        sources.push(SourceEntry {
            config,
            sample_formats,
            handle,
            thread,
        });
        Ok(source)
    }

    pub(crate) fn retire(&self) {
        for entry in self
            .sources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
        {
            entry.handle.state.retire();
        }
    }

    pub(crate) fn finished(&self) -> bool {
        self.sources.lock().map_or(false, |sources| {
            sources.iter().all(|entry| entry.thread.is_finished())
        })
    }

    pub(crate) fn retire_idle(&self) -> Result<()> {
        self.retire();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !self.finished() {
            if Instant::now() >= deadline {
                return Err((
                    "CAPTURE_SOURCE_RETIRING",
                    "驻留声卡仍在关闭，请稍后重试设备操作".into(),
                ));
            }
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }

    pub(crate) fn join(&self) {
        self.retire();
        // Joining may wait on native disposal. No source thread takes this lock.
        let entries = std::mem::take(
            &mut *self
                .sources
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for entry in entries {
            let _ = entry.thread.join();
        }
    }
}

impl ResidentSource {
    fn retain(handle: &SourceHandle) -> Result<Self> {
        let mut lifetime = handle.state.lifetime.lock().map_err(worker_error)?;
        if handle.state.stopping.load(Ordering::Acquire) {
            return Err((
                "CAPTURE_SOURCE_RETIRING",
                "驻留声卡正在关闭，请稍后再试".into(),
            ));
        }
        lifetime.users += 1;
        Ok(Self {
            handle: handle.clone(),
        })
    }

    pub(crate) fn active_generation(&self) -> Arc<ActiveAudioGeneration> {
        Arc::clone(&self.handle.state.generation)
    }

    pub(crate) fn cursor_observer(&self) -> Result<ResidentCursorObserver> {
        self.handle
            .state
            .observer
            .get()
            .cloned()
            .ok_or_else(source_stopped)
    }

    pub(crate) fn supports_live_certificate(&self) -> bool {
        self.handle.state.live_certificate.load(Ordering::Acquire)
    }

    pub(crate) fn wait_ready(&self, canceled: &AtomicBool) -> Result<u64> {
        self.wait_ready_with_full_scale(canceled)
            .map(|(generation, _)| generation)
    }

    pub(crate) fn wait_ready_with_full_scale(&self, canceled: &AtomicBool) -> Result<(u64, f32)> {
        let until = Instant::now() + INPUT_START_TIMEOUT;
        let state = &self.handle.state;
        let mut ready = state.ready.lock().map_err(worker_error)?;
        loop {
            if canceled.load(Ordering::Acquire) {
                return Err(("CAPTURE_SOURCE_STOPPED", "驻留输入已停止准备".into()));
            }
            if let Some(ready) = ready.as_ref() {
                if ready.is_ok() && state.stopping.load(Ordering::Acquire) {
                    return Err(source_stopped());
                }
                return ready.clone();
            }
            if Instant::now() >= until {
                return Err(("CAPTURE_SOURCE_TIMEOUT", "等待驻留声卡首包超时".into()));
            }
            ready = state
                .changed
                .wait_timeout(ready, Duration::from_millis(25))
                .map_err(worker_error)?
                .0;
        }
    }

    pub(crate) fn attach(
        &self,
        ticket: ResidentTriggerTicket,
        columns: Vec<u16>,
        frames: u64,
        canceled: Arc<AtomicBool>,
        writer_failed: Arc<AtomicBool>,
    ) -> Result<ResidentWindow> {
        let feed = Arc::new(Feed {
            blocks: ArrayQueue::new(QUEUE_BLOCKS),
            bytes: AtomicUsize::new(0),
            durable_frames: AtomicU64::new(0),
            confirmed_frames: AtomicU64::new(0),
            ended: OnceLock::new(),
            reader: thread::current(),
            canceled,
            writer_failed,
            abandoned: AtomicBool::new(false),
        });
        let (reply, received) = mpsc::sync_channel(1);
        self.handle
            .commands
            .try_send(Admission {
                ticket,
                columns,
                frames,
                feed: Arc::clone(&feed),
                reply,
            })
            .map_err(|error| match error {
                TrySendError::Full(_) => ("CAPTURE_BUSY", "驻留录音指令队列已满".into()),
                TrySendError::Disconnected(_) => source_stopped(),
            })?;
        // Once dispatched, this request must return its exact admission, even
        // when stop races with it. Never dispatch a second window on timeout.
        let source_start = received.recv().map_err(|_| source_stopped())??;
        Ok(ResidentWindow { source_start, feed })
    }
}

impl Drop for ResidentSource {
    fn drop(&mut self) {
        let mut lifetime = self
            .handle
            .state
            .lifetime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        lifetime.users -= 1;
        if lifetime.users == 0 {
            lifetime.idle_until = Instant::now() + RETAIN_IDLE;
        }
    }
}

impl ResidentWindow {
    pub(crate) fn mark_durable(&self, frames: u64) {
        self.feed
            .durable_frames
            .fetch_max(frames, Ordering::Release);
    }

    pub(crate) fn confirmed_prefix(&self) -> u64 {
        self.feed.confirmed_frames.load(Ordering::Acquire)
    }
    pub(crate) fn receive(
        &self,
        wait: Option<Duration>,
    ) -> std::result::Result<ProjectedBlock, RecvTimeoutError> {
        let deadline = wait.map(|delay| Instant::now() + delay);
        loop {
            let ended = self.feed.ended.get().is_some();
            if let Some(block) = self.feed.blocks.pop() {
                self.feed
                    .bytes
                    .fetch_sub(sample_bytes(block.samples.len()), Ordering::AcqRel);
                return Ok(block);
            }
            if ended {
                return Err(RecvTimeoutError::Disconnected);
            }
            if let Some(deadline) = deadline {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(RecvTimeoutError::Timeout);
                }
                thread::park_timeout(remaining);
            } else {
                thread::park();
            }
        }
    }

    pub(crate) fn result(&self) -> Option<ResidentEnd> {
        self.feed.ended.get().cloned()
    }
}

impl Drop for ResidentWindow {
    fn drop(&mut self) {
        self.feed.abandoned.store(true, Ordering::Release);
    }
}

fn source_thread(
    data: PathBuf,
    input: InputConfig,
    expected_formats: Vec<String>,
    request_id: String,
    memory: Arc<ResidentMemory>,
    state: &SourceState,
    commands: Receiver<Admission>,
) {
    let mut windows = Vec::with_capacity(MAX_RECORDINGS);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let generation = develop_stream_generation::reserve(&data, &request_id)?;
        if state.stopping.load(Ordering::Acquire) {
            return Err(source_stopped());
        }
        let mut source = DevelopResidentInput::open_checked(
            &input,
            generation,
            HistoryLimits {
                retained_packets: 32768,
                concurrent_windows: MAX_RECORDINGS,
            },
            &memory,
            expected_formats,
        )
        .map_err(|error| ("DEVICE_ERROR", error))?;
        let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_source(&input, &mut source, state, &commands, &mut windows)
        }))
        .unwrap_or_else(|_| Err(worker_error("驻留源循环异常结束")));
        state.retire();
        let report = loop {
            let report = source.stop(Duration::from_millis(250));
            if source.can_drain_tail() {
                break report;
            }
            thread::sleep(TICK);
        };
        let raw_tail = if !windows.is_empty() && (!report.clean() || ended.is_err()) {
            source
                .take_sealed_tail()
                .filter(|tail| !tail.is_empty())
                .map(Arc::new)
        } else {
            None
        };
        while let Some(window) = windows.pop() {
            let outcome = if let Err((_, reason)) = &ended {
                SourceOutcome::Failed(reason.clone())
            } else if window.feed.writer_failed.load(Ordering::Acquire) {
                SourceOutcome::Failed("录音写入端已停止写入".into())
            } else if window.feed.canceled.load(Ordering::Acquire)
                || window.feed.abandoned.load(Ordering::Acquire)
            {
                SourceOutcome::Canceled
            } else if report.clean() && window_complete(&mut source, &window).unwrap_or(false) {
                // ASIO has no live clean-prefix fence. Require confirmed
                // retirement before accepting complete PCM from that driver.
                SourceOutcome::Complete
            } else {
                SourceOutcome::Failed(format!(
                    "驻留采集结束时无法核对完整窗口 ({:?}, {})",
                    report.fault, report.backend_faults
                ))
            };
            end_window(window, outcome, cursor(&mut source), raw_tail.clone());
        }
        ended
    }))
    .unwrap_or_else(|_| Err(worker_error("驻留源线程异常结束")));
    state.retire();
    if let Err(error) = &result {
        let mut ready = state
            .ready
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *ready = Some(Err(error.clone()));
    }
    state.changed.notify_all();
    for window in windows {
        end_window(
            window,
            SourceOutcome::Failed("驻留源异常结束".into()),
            0,
            None,
        );
    }
    while let Ok(command) = commands.try_recv() {
        let _ = command.reply.send(Err(result
            .as_ref()
            .err()
            .cloned()
            .unwrap_or_else(source_stopped)));
    }
}

fn run_source(
    input: &InputConfig,
    source: &mut DevelopResidentInput,
    state: &SourceState,
    commands: &Receiver<Admission>,
    windows: &mut Vec<LiveWindow>,
) -> Result<()> {
    if state.stopping.load(Ordering::Acquire) {
        return Ok(());
    }
    source.start().map_err(|detail| ("DEVICE_ERROR", detail))?;
    let generation = source.observe().generation;
    let can_certify_live = source.supports_clean_prefix();
    state
        .live_certificate
        .store(can_certify_live, Ordering::Release);
    let mut used = false;
    let mut deferred = None;
    loop {
        let retiring = state.stopping.load(Ordering::Acquire);
        if retiring && windows.is_empty() {
            return Ok(());
        }
        let observed = source.observe();
        if !retiring && observed.retained_frames.is_some() {
            let mut ready = state.ready.lock().map_err(worker_error)?;
            if ready.is_none() {
                let _ = state.observer.set(source.cursor_observer());
                state.publish(generation)?;
                *ready = Some(Ok((generation, source.positive_full_scale())));
                state.changed.notify_all();
            }
            drop(ready);
            for _ in 0..MAX_RECORDINGS {
                let command = match deferred.take().map_or_else(|| commands.try_recv(), Ok) {
                    Ok(command) => command,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return Ok(()),
                };
                match admit(input, source, windows, command)? {
                    AdmissionResult::Attached => used = true,
                    AdmissionResult::Refused => {}
                    AdmissionResult::AwaitPublication(command) => {
                        deferred = Some(command);
                        break;
                    }
                }
            }
        }
        // Keep a stopped window attached until the native prefix already
        // published at this observation is handed to its writer or recovery.
        // The shared stream and every other window can continue beyond it.
        let processed = cursor(source);
        for window in windows.iter_mut() {
            if let Some(seed) = &window.history {
                if window.feed.durable_frames.load(Ordering::Acquire)
                    >= seed.history.info().history_frames()
                {
                    source
                        .history()
                        .acknowledge_transfer(
                            seed.history.pin(),
                            TransferAcknowledgement::WriterQueueAccepted,
                        )
                        .map_err(worker_error)?;
                    window.history = None;
                }
            }
            window.seal_prefix(retiring, || {
                source
                    .stable_accepted_through()
                    .map(|end| end.max(processed))
            });
        }
        let count = source
            .pump_to(32, |blocks| fanout(blocks, windows))
            .map_err(|detail| ("CAPTURE_SOURCE_FAULT", detail))?;
        let clean = source.observe().native_clean_through;
        if let Some(clean) = clean {
            for window in windows.iter() {
                let frames = clean
                    .min(window.end_frame())
                    .saturating_sub(window.bounds.source_start);
                window
                    .feed
                    .confirmed_frames
                    .fetch_max(frames, Ordering::Release);
            }
        }
        let processed = cursor(source);
        let mut i = 0;
        while i < windows.len() {
            let window = &windows[i];
            let outcome = if let Some(stop) = &window.stop {
                stop.through
                    .filter(|through| processed >= *through)
                    .map(|_| {
                        if stop.writer_failed || window.feed.writer_failed.load(Ordering::Acquire) {
                            SourceOutcome::Failed("录音写入端已停止写入".into())
                        } else {
                            SourceOutcome::Canceled
                        }
                    })
            } else if clean.is_some_and(|end| end >= window.bounds.source_end)
                && window_complete(source, window)?
            {
                Some(SourceOutcome::Complete)
            } else {
                None
            };
            if let Some(outcome) = outcome {
                source
                    .capture_parts()
                    .0
                    .release(window.bounds.capture_id)
                    .map_err(worker_error)?;
                let window = windows.swap_remove(i);
                let recovery_pin = window.history.as_ref().map(|seed| seed.history.pin());
                end_window(window, outcome, processed, None);
                if let Some(pin) = recovery_pin {
                    source
                        .history()
                        .acknowledge_transfer(pin, TransferAcknowledgement::RecoveryCacheAccepted)
                        .map_err(worker_error)?;
                }
            } else {
                i += 1;
            }
        }
        if !can_certify_live && used && deferred.is_none() {
            if windows
                .iter()
                .map(|window| window_complete(source, window))
                .try_fold(true, |all, done| done.map(|done| all && done))?
            {
                return Ok(());
            }
        } else if windows.is_empty() && state.expire() {
            return Ok(());
        }
        if count == 0 {
            thread::sleep(TICK);
        }
    }
}

enum AdmissionResult {
    Attached,
    Refused,
    AwaitPublication(Admission),
}

fn admit(
    input: &InputConfig,
    source: &mut DevelopResidentInput,
    windows: &mut Vec<LiveWindow>,
    command: Admission,
) -> Result<AdmissionResult> {
    if command.feed.canceled.load(Ordering::Acquire)
        || command.columns.is_empty()
        || command
            .columns
            .iter()
            .any(|column| *column >= input.channels)
    {
        let _ = command.reply.send(Err((
            "CAPTURE_WINDOW_REFUSED",
            "驻留窗口已取消或通道不匹配".into(),
        )));
        return Ok(AdmissionResult::Refused);
    }
    let plan = match source.plan_observed(&command.ticket, command.frames) {
        Ok(plan) => plan,
        Err(ResidentTicketError::CursorNotPublished) => {
            return Ok(AdmissionResult::AwaitPublication(command))
        }
        Err(error) => {
            let _ = command.reply.send(Err((
                "CAPTURE_WINDOW_REFUSED",
                format!("驻留窗口未接纳 ({error:?})"),
            )));
            return Ok(AdmissionResult::Refused);
        }
    };
    let (bounds, history) = if let Some(range) = plan.history_range {
        let channels: Box<[usize]> = command
            .columns
            .iter()
            .map(|column| usize::from(*column))
            .collect();
        let frame_count = range.end - range.start;
        let count = usize::try_from(frame_count)
            .ok()
            .and_then(|frames| frames.checked_mul(channels.len()));
        let Some(count) = count.filter(|count| *count <= QUEUE_BYTES / std::mem::size_of::<f32>())
        else {
            let _ = command.reply.send(Err((
                "CAPTURE_HISTORY_CAPACITY",
                "历史录音前缀超出写入队列容量".into(),
            )));
            return Ok(AdmissionResult::Refused);
        };
        let mut samples = Vec::new();
        if let Err(error) = samples.try_reserve_exact(count) {
            let _ = command.reply.send(Err(worker_error(error)));
            return Ok(AdmissionResult::Refused);
        }
        samples.resize(count, 0.0);
        let seed = Arc::from(samples);
        let pin = match source
            .history()
            .pin(plan.observation.generation, range.clone())
        {
            Ok(pin) => pin,
            Err(error) => {
                let _ = command.reply.send(Err(worker_error(error)));
                return Ok(AdmissionResult::Refused);
            }
        };
        let accepted = match stage_seed(source, &command, pin, channels.clone(), seed) {
            Ok(accepted) => accepted,
            Err((detail, mut samples)) => {
                // The source still owns the pin if the queue or native
                // integrity check refused admission after pinning.
                let preserved = Arc::get_mut(&mut samples)
                    .and_then(|data| {
                        source
                            .history()
                            .copy_projected_for_recovery(pin, &channels, data)
                            .ok()
                    })
                    .is_some();
                let history = preserved.then_some(ProjectedBlock {
                    start_frame: range.start,
                    frames: frame_count,
                    samples,
                });
                if history.is_some() {
                    let _ = command.feed.ended.set(ResidentEnd {
                        outcome: SourceOutcome::Failed(detail.clone()),
                        accepted_frames: frame_count,
                        raw_tail: None,
                        history,
                    });
                    let _ = command.reply.send(Ok(range.start));
                } else {
                    let _ = command
                        .reply
                        .send(Err(("CAPTURE_SOURCE_FAULT", detail.clone())));
                }
                return Err(("CAPTURE_SOURCE_FAULT", detail));
            }
        };
        (
            DevelopCursorWindow {
                capture_id: accepted.history.capture_id(),
                generation: plan.observation.generation,
                requested_monotonic_seconds: plan.observation.monotonic_seconds,
                source_start: range.start,
                source_end: plan.source_end,
            },
            Some(accepted),
        )
    } else {
        match source.prepare_observed(&command.ticket, command.frames, None) {
            Ok(ResidentTicketAdmission::Live { window, .. }) => (window, None),
            Ok(ResidentTicketAdmission::History(_)) => {
                let _ = command
                    .reply
                    .send(Err(worker_error("驻留窗口历史规划变化")));
                return Ok(AdmissionResult::Refused);
            }
            Err(error) => {
                let _ = command.reply.send(Err(worker_error(error)));
                return Ok(AdmissionResult::Refused);
            }
        }
    };
    if command.reply.send(Ok(bounds.source_start)).is_err() {
        command.feed.abandoned.store(true, Ordering::Release);
    }
    windows.push(LiveWindow {
        bounds,
        columns: command.columns,
        feed: command.feed,
        stop: None,
        history,
    });
    Ok(AdmissionResult::Attached)
}

fn stage_seed(
    source: &mut DevelopResidentInput,
    command: &Admission,
    pin: PinId,
    channels: Box<[usize]>,
    samples: Arc<[f32]>,
) -> std::result::Result<AcceptedResidentTicket, (String, Arc<[f32]>)> {
    let handoff = match source.prepare_observed(&command.ticket, command.frames, Some(pin)) {
        Ok(ResidentTicketAdmission::History(handoff)) => handoff,
        Ok(ResidentTicketAdmission::Live { .. }) => {
            return Err(("历史录音缺少固定前缀".into(), samples))
        }
        Err(error) => return Err((format!("历史录音窗口未接纳 ({error:?})"), samples)),
    };
    let ready = handoff
        .prepare_seed(channels, samples)
        .map_err(|(_, _, samples, error)| (format!("历史录音复制失败 ({error:?})"), samples))?;
    ready
        .try_handoff(|info, _, samples| {
            push_projected(
                &command.feed,
                ProjectedBlock {
                    start_frame: info.history_start,
                    frames: info.history_frames(),
                    samples: Arc::clone(samples),
                },
            )
        })
        .map_err(|(ready, detail)| (detail, Arc::clone(ready.samples())))
}

fn fanout(
    blocks: &[RetainedBlock<'_>],
    windows: &[LiveWindow],
) -> std::result::Result<bool, String> {
    // Each queue has one producer. Once every route has space, readers can
    // only make more space. Allocate and fill all projections before publishing.
    let mut staged = Vec::new();
    staged
        .try_reserve_exact(blocks.len())
        .map_err(|error| error.to_string())?;
    for block in blocks {
        let window = windows
            .iter()
            .find(|w| w.bounds.capture_id == block.capture_id)
            .ok_or("窗口缺少写入路由")?;
        let block_frames = block.sample_end - block.sample_start;
        let block_start = window.bounds.source_start + block.sample_start;
        let frames = block_frames.min(window.end_frame().saturating_sub(block_start));
        if frames == 0 {
            continue;
        }
        let block_frame_count = usize::try_from(block_frames).map_err(|error| error.to_string())?;
        if block.data.len() % block_frame_count != 0 {
            return Err("窗口采样不包含完整帧".into());
        }
        let input_channels = block.data.len() / block_frame_count;
        if window
            .columns
            .iter()
            .any(|col| usize::from(*col) >= input_channels)
        {
            return Err("窗口采样通道与源格式不一致".into());
        }
        let frame_count = usize::try_from(frames).map_err(|error| error.to_string())?;
        let sample_count = frame_count * window.columns.len();
        if window.feed.blocks.is_full()
            || window.feed.bytes.load(Ordering::Acquire) + sample_bytes(sample_count) > QUEUE_BYTES
        {
            return Ok(false);
        }
        let mut samples = Vec::new();
        samples
            .try_reserve_exact(sample_count)
            .map_err(|error| error.to_string())?;
        for frame in block.data.chunks_exact(input_channels).take(frame_count) {
            samples.extend(window.columns.iter().map(|col| frame[usize::from(*col)]));
        }
        staged.push((
            &window.feed,
            ProjectedBlock {
                start_frame: block_start,
                frames,
                samples: Arc::from(samples),
            },
        ));
    }
    for (feed, block) in staged {
        push_projected(feed, block)?;
    }
    Ok(true)
}

fn push_projected(feed: &Feed, block: ProjectedBlock) -> std::result::Result<(), String> {
    let bytes = sample_bytes(block.samples.len());
    feed.bytes.fetch_add(bytes, Ordering::AcqRel);
    // No allocation or capacity change by another producer is possible.
    if feed.blocks.push(block).is_err() {
        feed.bytes.fetch_sub(bytes, Ordering::AcqRel);
        return Err("已预留的录音队列未接纳采样，需核对原始采样".into());
    }
    feed.reader.unpark();
    Ok(())
}

fn cursor(source: &mut DevelopResidentInput) -> u64 {
    source.capture_parts().0.next_sample()
}

fn window_complete(source: &mut DevelopResidentInput, window: &LiveWindow) -> Result<bool> {
    source
        .capture_parts()
        .0
        .snapshot(window.bounds.capture_id)
        .map(|snapshot| snapshot.complete)
        .map_err(worker_error)
}

fn end_window(
    window: LiveWindow,
    outcome: SourceOutcome,
    cursor: u64,
    raw_tail: Option<Arc<ResidentUnprocessedTail>>,
) {
    let accepted_frames = cursor
        .min(window.end_frame())
        .saturating_sub(window.bounds.source_start);
    if outcome == SourceOutcome::Complete {
        window
            .feed
            .confirmed_frames
            .fetch_max(accepted_frames, Ordering::Release);
    }
    let history = window.history.map(|seed| ProjectedBlock {
        start_frame: seed.history.info().history_start,
        frames: seed.history.info().history_frames(),
        samples: Arc::clone(seed.history.samples()),
    });
    let _ = window.feed.ended.set(ResidentEnd {
        outcome,
        accepted_frames,
        raw_tail,
        history,
    });
    window.feed.reader.unpark();
}

fn worker_error(error: impl std::fmt::Debug) -> (&'static str, String) {
    ("CAPTURE_WORKER", format!("驻留录音操作失败：{error:?}"))
}

fn source_stopped() -> (&'static str, String) {
    ("CAPTURE_SOURCE_STOPPED", "驻留输入已关闭".into())
}

fn sample_bytes(samples: usize) -> usize {
    samples * std::mem::size_of::<f32>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use jingchen_backend::qpc_alignment::QpcClock;

    #[test]
    #[ignore = "requires a free Dongyuan WASAPI input"]
    fn dongyuan_delayed_cursor_reads_the_original_prefix_before_live_samples() {
        use jingchen_backend::cpal_input::{enumerate, HostKind};

        let mut devices = enumerate(HostKind::Wasapi)
            .unwrap()
            .into_iter()
            .filter(|device| {
                device.name.to_ascii_lowercase().contains("dongyuan")
                    || device.name.contains("董源")
            });
        let device = devices.next().expect("Dongyuan input");
        assert!(devices.next().is_none());
        let channels = device
            .formats
            .iter()
            .filter(|format| format.min_sample_rate <= 48_000 && format.max_sample_rate >= 48_000)
            .map(|format| format.channels)
            .max()
            .unwrap();
        let mut formats: Vec<_> = device
            .formats
            .into_iter()
            .filter(|format| {
                format.channels == channels
                    && format.min_sample_rate <= 48_000
                    && format.max_sample_rate >= 48_000
                    && matches!(
                        format.sample_format.as_str(),
                        "F32" | "F64" | "I8" | "I16" | "I24" | "I32" | "U8" | "U16" | "U24" | "U32"
                    )
            })
            .map(|format| format.sample_format)
            .collect();
        formats.sort_unstable();
        formats.dedup();
        let data = std::env::temp_dir().join(format!(
            "jingchen-resident-observed-{}",
            crate::develop_capture_rpc::new_uuid().unwrap()
        ));
        std::fs::create_dir(&data).unwrap();
        let fleet = ResidentFleet::default();
        let canceled = Arc::new(AtomicBool::new(false));
        let source = fleet
            .source(
                &data,
                &InputConfig {
                    host: HostKind::Wasapi,
                    device_id: device.id,
                    sample_rate: 48_000,
                    channels,
                    max_callback_frames: 4096,
                    queue_capacity: 32,
                },
                &formats,
                "delayed-cursor-example",
                &canceled,
            )
            .unwrap();
        source.wait_ready(&canceled).unwrap();
        let observer = source.cursor_observer().unwrap();
        let ticket = observer.observe().unwrap();
        let start = ticket.observation().source_cursor;
        thread::sleep(Duration::from_millis(120));
        assert!(observer.observe().unwrap().observation().source_cursor > start);

        let target = 24_000;
        let window = source
            .attach(ticket, vec![0], target, canceled, Arc::default())
            .unwrap();
        assert_eq!(window.source_start, start);
        let mut next = start;
        let mut blocks = 0;
        loop {
            match window.receive(Some(Duration::from_secs(3))) {
                Ok(block) => {
                    assert_eq!(block.start_frame, next);
                    assert_eq!(block.samples.len() as u64, block.frames);
                    next += block.frames;
                    blocks += 1;
                }
                Err(RecvTimeoutError::Disconnected) => break,
                Err(error) => panic!("录音窗口未结束 ({error:?})"),
            }
        }
        let ended = window.result().unwrap();
        assert_eq!(ended.outcome, SourceOutcome::Complete);
        assert_eq!(ended.accepted_frames, target);
        assert_eq!(next, start + target);
        assert!(blocks > 1);
        let seed = ended
            .history
            .expect("delayed request uses a retained prefix");
        assert_eq!(seed.start_frame, start);
        assert!(seed.frames > 0 && seed.frames < target);
        drop(window);
        drop(source);
        fleet.join();
    }

    fn window(capture_id: u64, source_start: u64, columns: Vec<u16>) -> LiveWindow {
        LiveWindow {
            bounds: DevelopCursorWindow {
                capture_id,
                generation: 1,
                requested_monotonic_seconds: 0.0,
                source_start,
                source_end: source_start + 100,
            },
            columns,
            feed: Arc::new(Feed {
                blocks: ArrayQueue::new(1),
                bytes: AtomicUsize::new(0),
                durable_frames: AtomicU64::new(0),
                confirmed_frames: AtomicU64::new(0),
                ended: OnceLock::new(),
                reader: thread::current(),
                canceled: Arc::default(),
                writer_failed: Arc::default(),
                abandoned: AtomicBool::new(false),
            }),
            stop: None,
            history: None,
        }
    }

    #[test]
    fn a_source_hold_prevents_idle_expiry_and_retirement_revokes_the_trigger_generation() {
        let (commands, _receiver) = mpsc::sync_channel(1);
        let state = Arc::new(SourceState::default());
        let handle = SourceHandle {
            state: Arc::clone(&state),
            commands,
        };
        let hold = ResidentSource::retain(&handle).unwrap();
        state.lifetime.lock().unwrap().idle_until = Instant::now();
        assert!(!state.expire());
        state.publish(42).unwrap();
        let marker = hold.active_generation();
        let clock = QpcClock::new().unwrap();
        assert_eq!(
            marker.stamp_plc_level(true, &clock).unwrap().into_parts().1,
            NonZeroU64::new(42)
        );
        drop(hold);
        assert!(!state.expire());
        state.lifetime.lock().unwrap().idle_until = Instant::now();
        assert!(state.expire());
        assert_eq!(
            marker.stamp_plc_level(true, &clock).unwrap().into_parts().1,
            None
        );
        assert!(ResidentSource::retain(&handle).is_err());
    }

    #[test]
    fn stalled_failed_window_keeps_its_published_prefix_and_peer_receives_every_frame() {
        let mut windows = vec![window(1, 100, vec![1]), window(2, 103, vec![0, 1])];
        let initial = RetainedBlock {
            capture_id: 1,
            sample_start: 0,
            sample_end: 1,
            data: &[7.0, 8.0],
        };
        assert_eq!(fanout(&[initial], &windows), Ok(true));
        windows[0].feed.writer_failed.store(true, Ordering::Release);
        windows[0].seal_prefix(false, || None);
        assert!(windows[0]
            .stop
            .as_ref()
            .is_some_and(|stop| stop.through.is_none()));
        windows[0].seal_prefix(false, || Some(105));
        windows[0].seal_prefix(false, || panic!("the frozen stop cannot move"));
        assert_eq!(windows[0].end_frame(), 105);

        let frames = [1.0, 10.0, 2.0, 20.0, 3.0, 30.0, 4.0, 40.0];
        let blocks = [
            RetainedBlock {
                capture_id: 2,
                sample_start: 0,
                sample_end: 4,
                data: &frames,
            },
            RetainedBlock {
                capture_id: 1,
                sample_start: 3,
                sample_end: 7,
                data: &frames,
            },
        ];
        assert_eq!(fanout(&blocks, &windows), Ok(false));
        assert!(windows[1].feed.blocks.is_empty());
        let failed = ResidentWindow {
            source_start: 100,
            feed: Arc::clone(&windows[0].feed),
        };
        assert_eq!(failed.receive(None).unwrap().samples.as_ref(), &[8.0]);
        assert_eq!(fanout(&blocks, &windows), Ok(true));
        let tail = failed.receive(None).unwrap();
        assert_eq!(
            (tail.start_frame, tail.frames, tail.samples.as_ref()),
            (103, 2, &[10.0, 20.0][..])
        );
        let peer = windows[1].feed.blocks.pop().unwrap();
        assert_eq!(
            (peer.start_frame, peer.frames, peer.samples.as_ref()),
            (103, 4, &frames[..])
        );
    }
}
