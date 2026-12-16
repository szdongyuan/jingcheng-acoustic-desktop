//! A source thread owns CPAL, history, and the windows on one endpoint. It
//! hands bounded, ordered PCM to independent storage workers.

use crate::develop_live_monitor::WindowMonitor;
use crate::develop_stream_generation;
use crossbeam_queue::ArrayQueue;
use jingchen_backend::audio::{CaptureFilterPolicy, DevelopCursorWindow, RetainedBlock};
use jingchen_backend::audio_generation::ActiveAudioGeneration;
use jingchen_backend::audio_process_lease::WasapiMonitorPermit;
use jingchen_backend::cpal_input::InputConfig;
use jingchen_backend::develop_capture_source::{ProjectedBlock, SourceOutcome};
use jingchen_backend::develop_resident_input::{
    AcceptedResidentTicket, DevelopResidentInput, HistoryLimits, ResidentCursorObserver,
    ResidentMemory, ResidentTicketAdmission, ResidentTicketError, ResidentTriggerTicket,
    ResidentUnprocessedTail,
};
use jingchen_backend::dsp::CaptureHighPassFilter;
use jingchen_backend::pretrigger_ring::{PinId, PretriggerRing, TransferAcknowledgement};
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
const RESIDENT_BYTES: usize = 384 * 1024 * 1024;
const QUEUE_BLOCKS: usize = 256;
const QUEUE_BYTES: usize = 16 * 1024 * 1024;
const RETAIN_IDLE: Duration = Duration::from_secs(20);
// Cover dyblue's 8.8s wire budget plus 1.2s for publishing the first packet.
const INPUT_START_TIMEOUT: Duration = Duration::from_secs(10);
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
    commands: SyncSender<SourceCommand>,
}

enum SourceCommand {
    Admit(Admission),
    ShareMonitor(SyncSender<Result<WasapiMonitorPermit>>),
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

    fn retire_if_unused(&self) -> bool {
        let mut lifetime = self
            .lifetime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if lifetime.users != 0 {
            return false;
        }
        self.retire_under_lock(&mut lifetime);
        true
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
    filter_policy: CaptureFilterPolicy,
    feed: Arc<Feed>,
    monitor: Option<WindowMonitor>,
    reply: SyncSender<Result<u64>>,
}

struct CustomMonitorFilter {
    filter: CaptureHighPassFilter,
    source_channel: usize,
    scratch: Vec<f32>,
}

struct CustomWindowFilter {
    columns: Vec<Option<CaptureHighPassFilter>>,
    monitor: Option<CustomMonitorFilter>,
}

impl CustomWindowFilter {
    fn build(
        input: &InputConfig,
        columns: &[u16],
        policy: CaptureFilterPolicy,
        monitor: Option<&WindowMonitor>,
    ) -> std::result::Result<Option<Self>, String> {
        if !policy.uses_custom_cutoff() {
            return Ok(None);
        }
        let cutoff_hz = policy.cutoff_hz();
        let rate = f64::from(input.sample_rate);
        let mut col_filters = Vec::with_capacity(columns.len());
        for &col in columns {
            if policy.filters_channel(col) {
                let filter = CaptureHighPassFilter::new(cutoff_hz, rate)
                    .map_err(|error| format!("无法创建窗口高通滤波器 ({error:?})"))?;
                col_filters.push(Some(filter));
            } else {
                col_filters.push(None);
            }
        }
        let mon_filter = match monitor {
            Some(mon) if policy.filters_channel(mon.source_channel) => {
                let filter = CaptureHighPassFilter::new(cutoff_hz, rate)
                    .map_err(|error| format!("无法创建监听高通滤波器 ({error:?})"))?;
                let cap = input
                    .max_callback_frames
                    .saturating_mul(usize::from(input.channels));
                let mut scratch = Vec::new();
                scratch
                    .try_reserve_exact(cap)
                    .map_err(|error| error.to_string())?;
                scratch.resize(cap, 0.0);
                Some(CustomMonitorFilter {
                    filter,
                    source_channel: usize::from(mon.source_channel),
                    scratch,
                })
            }
            _ => None,
        };
        Ok(Some(Self {
            columns: col_filters,
            monitor: mon_filter,
        }))
    }

    fn warm_columns(
        &mut self,
        ring: &PretriggerRing,
        columns: &[u16],
        until_frame: u64,
        max_warmup_frames: u64,
    ) {
        for (&col, filter) in columns.iter().zip(self.columns.iter_mut()) {
            if let Some(filter) = filter {
                ring.warm_channel_filter(usize::from(col), until_frame, max_warmup_frames, filter);
            }
        }
    }

    fn warm_monitor(&mut self, ring: &PretriggerRing, until_frame: u64, max_warmup_frames: u64) {
        if let Some(mon) = self.monitor.as_mut() {
            ring.warm_channel_filter(
                mon.source_channel,
                until_frame,
                max_warmup_frames,
                &mut mon.filter,
            );
        }
    }

    fn process_projected(&mut self, samples: &mut [f32]) {
        let width = self.columns.len();
        if width == 0 {
            return;
        }
        for frame in samples.chunks_exact_mut(width) {
            for (sample, filter) in frame.iter_mut().zip(self.columns.iter_mut()) {
                if let Some(filter) = filter {
                    *sample = filter.process_sample(*sample);
                }
            }
        }
    }
}

struct LiveWindow {
    bounds: DevelopCursorWindow,
    columns: Vec<u16>,
    filter_policy: CaptureFilterPolicy,
    custom_filter: Option<CustomWindowFilter>,
    feed: Arc<Feed>,
    monitor: Option<WindowMonitor>,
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
        for _ in 0..4 {
            let mut sources = self.sources.lock().map_err(worker_error)?;
            if canceled.load(Ordering::Acquire) {
                return Err(source_stopped());
            }
            let retired_indices: Vec<usize> = sources
                .iter()
                .enumerate()
                .filter_map(|(idx, entry)| entry.thread.is_finished().then_some(idx))
                .collect();
            for idx in retired_indices.into_iter().rev() {
                let entry = sources.remove(idx);
                let _ = entry.thread.join();
            }
            if let Some(pos) = sources.iter().position(|entry| {
                config.host == entry.config.host && config.device_id == entry.config.device_id
            }) {
                let format_matches = {
                    let entry = &sources[pos];
                    config.sample_rate == entry.config.sample_rate
                        && config.channels == entry.config.channels
                        && config.channel_scales_v == entry.config.channel_scales_v
                        && match (&config.dyblue, &entry.config.dyblue) {
                            (Some(new), Some(old)) => {
                                new.channel_ranges_v == old.channel_ranges_v
                                    && new.channel_input_types == old.channel_input_types
                                    && new.endpoints == old.endpoints
                            }
                            (None, None) => true,
                            _ => false,
                        }
                        && sample_formats == entry.sample_formats
                };
                if !format_matches {
                    let in_use = sources[pos]
                        .handle
                        .state
                        .lifetime
                        .lock()
                        .map_or(true, |lifetime| lifetime.users > 0);
                    if in_use {
                        return Err((
                            "CAPTURE_SOURCE_FORMAT",
                            if config.dyblue.is_some() {
                                "同一网口设备的驻留采样格式、量程、输入模式或地址已改变".into()
                            } else {
                                "同一输入设备的驻留采样格式或量程已改变".into()
                            },
                        ));
                    }
                    sources[pos].handle.state.retire();
                    let retired = sources.remove(pos);
                    drop(sources);
                    let _ = retired.thread.join();
                    continue;
                }
                match ResidentSource::retain(&sources[pos].handle) {
                    Ok(source) => return Ok(source),
                    Err(("CAPTURE_SOURCE_RETIRING", _)) => {
                        let retired = sources.remove(pos);
                        drop(sources);
                        let _ = retired.thread.join();
                        continue;
                    }
                    Err(error) => return Err(error),
                }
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
            let (commands, receiver) = mpsc::sync_channel(MAX_RECORDINGS * 2);
            let handle = SourceHandle {
                state: Arc::clone(&state),
                commands,
            };
            let source = ResidentSource::retain(&handle)?;
            let memory = Arc::clone(&self.memory);
            let thread = thread::Builder::new()
                .name("develop-resident-input".into())
                .spawn(move || {
                    jingchen_backend::audio_output::elevate_audio_worker_thread();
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
            return Ok(source);
        }
        Err((
            "CAPTURE_SOURCE_RETIRING",
            "驻留声卡正在关闭，请稍后再试".into(),
        ))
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
        Self::wait_for_retirement(|| self.finished())
    }

    pub(crate) fn retire_unused_bounded(&self) -> Result<()> {
        let retiring: Vec<_> = self
            .sources
            .lock()
            .map_err(worker_error)?
            .iter()
            .map(|entry| &entry.handle.state)
            .filter(|state| state.retire_if_unused())
            .cloned()
            .collect();

        // Only wait for the sources selected above. Keep their entries tracked
        // on timeout; a concurrent caller removing one owns its join.
        Self::wait_for_retirement(|| {
            self.sources.lock().map_or(false, |sources| {
                sources.iter().all(|entry| {
                    entry.thread.is_finished()
                        || !retiring.iter().any(|state| Arc::ptr_eq(state, &entry.handle.state))
                })
            })
        })
    }

    fn wait_for_retirement(finished: impl Fn() -> bool) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !finished() {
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

    pub(crate) fn retire_unused(&self) {
        let mut to_join = Vec::new();
        {
            let mut sources = self
                .sources
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut idx = 0;
            while idx < sources.len() {
                if sources[idx].handle.state.retire_if_unused() {
                    to_join.push(sources.swap_remove(idx));
                } else {
                    idx += 1;
                }
            }
        }
        for entry in to_join {
            let _ = entry.thread.join();
        }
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

    pub(crate) fn try_share_wasapi_monitor(&self) -> Result<WasapiMonitorPermit> {
        let (reply, received) = mpsc::sync_channel(1);
        self.handle
            .commands
            .try_send(SourceCommand::ShareMonitor(reply))
            .map_err(|error| match error {
                TrySendError::Full(_) => ("MONITOR_BUSY", "驻留声卡指令队列繁忙".into()),
                TrySendError::Disconnected(_) => source_stopped(),
            })?;
        received
            .recv_timeout(Duration::from_millis(500))
            .map_err(|_| source_stopped())?
    }

    pub(crate) fn attach(
        &self,
        ticket: ResidentTriggerTicket,
        columns: Vec<u16>,
        frames: u64,
        filter_policy: CaptureFilterPolicy,
        canceled: Arc<AtomicBool>,
        writer_failed: Arc<AtomicBool>,
    ) -> Result<ResidentWindow> {
        self.attach_with_monitor(ticket, columns, frames, filter_policy, canceled, writer_failed, None)
    }

    pub(crate) fn attach_with_monitor(
        &self,
        ticket: ResidentTriggerTicket,
        columns: Vec<u16>,
        frames: u64,
        filter_policy: CaptureFilterPolicy,
        canceled: Arc<AtomicBool>,
        writer_failed: Arc<AtomicBool>,
        monitor: Option<WindowMonitor>,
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
            .try_send(SourceCommand::Admit(Admission {
                ticket,
                columns,
                frames,
                filter_policy,
                feed: Arc::clone(&feed),
                monitor,
                reply,
            }))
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
    commands: Receiver<SourceCommand>,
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
        let error = result
            .as_ref()
            .err()
            .cloned()
            .unwrap_or_else(source_stopped);
        match command {
            SourceCommand::Admit(admission) => {
                let _ = admission.reply.send(Err(error));
            }
            SourceCommand::ShareMonitor(reply) => {
                let _ = reply.send(Err(error));
            }
        }
    }
}

fn run_source(
    input: &InputConfig,
    source: &mut DevelopResidentInput,
    state: &SourceState,
    commands: &Receiver<SourceCommand>,
    windows: &mut Vec<LiveWindow>,
) -> Result<()> {
    use std::collections::VecDeque;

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
    let mut pending_admits: VecDeque<Admission> = VecDeque::new();
    loop {
        let retiring = state.stopping.load(Ordering::Acquire);
        if retiring {
            while let Some(admission) = pending_admits.pop_front() {
                let _ = admission.reply.send(Err(source_stopped()));
            }
            if windows.is_empty() {
                return Ok(());
            }
        } else {
            loop {
                match commands.try_recv() {
                    Ok(SourceCommand::ShareMonitor(reply)) => {
                        let _ = reply.send(
                            source
                                .try_share_wasapi_monitor()
                                .map_err(|detail| ("MONITOR_UNAVAILABLE", detail)),
                        );
                    }
                    Ok(SourceCommand::Admit(admission)) => {
                        pending_admits.push_back(admission);
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        while let Some(admission) = pending_admits.pop_front() {
                            let _ = admission.reply.send(Err(source_stopped()));
                        }
                        return Ok(());
                    }
                }
            }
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
                let Some(command) = pending_admits.pop_front() else {
                    break;
                };
                match admit(input, source, windows, command)? {
                    AdmissionResult::Attached => used = true,
                    AdmissionResult::Refused => {}
                    AdmissionResult::AwaitPublication(command) => {
                        pending_admits.push_front(command);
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
        if !can_certify_live && used && pending_admits.is_empty() {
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
        || command.monitor.as_ref().is_some_and(|monitor| monitor.source_channel >= input.channels)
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
    let mut custom_filter = match CustomWindowFilter::build(
        input,
        &command.columns,
        command.filter_policy,
        command.monitor.as_ref(),
    ) {
        Ok(filter) => filter,
        Err(detail) => {
            let _ = command
                .reply
                .send(Err(("CAPTURE_WINDOW_REFUSED", detail)));
            return Ok(AdmissionResult::Refused);
        }
    };
    let max_warm = u64::from(input.sample_rate);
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
        if let Some(cf) = custom_filter.as_mut() {
            cf.warm_columns(source.history(), &command.columns, range.start, max_warm);
            cf.warm_monitor(source.history(), range.end, max_warm);
        }
        let accepted = match stage_seed(
            source,
            &command,
            pin,
            channels.clone(),
            seed,
            custom_filter.as_mut(),
        ) {
            Ok(accepted) => accepted,
            Err((detail, mut samples)) => {
                // The source still owns the pin if the queue or native
                // integrity check refused admission after pinning.
                let preserved = Arc::get_mut(&mut samples)
                    .and_then(|data| {
                        source
                            .history()
                            .copy_projected_for_recovery_with_policy(pin, &channels, command.filter_policy, data)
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
        let window = match source.prepare_observed(&command.ticket, command.frames, None) {
            Ok(ResidentTicketAdmission::Live { window, .. }) => window,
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
        };
        if let Some(cf) = custom_filter.as_mut() {
            cf.warm_columns(
                source.history(),
                &command.columns,
                window.source_start,
                max_warm,
            );
            cf.warm_monitor(source.history(), window.source_start, max_warm);
        }
        (window, None)
    };
    if command.reply.send(Ok(bounds.source_start)).is_err() {
        command.feed.abandoned.store(true, Ordering::Release);
    }
    windows.push(LiveWindow {
        bounds,
        columns: command.columns,
        filter_policy: command.filter_policy,
        custom_filter,
        feed: command.feed,
        monitor: command.monitor,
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
    custom_filter: Option<&mut CustomWindowFilter>,
) -> std::result::Result<AcceptedResidentTicket, (String, Arc<[f32]>)> {
    let handoff = match source.prepare_observed(&command.ticket, command.frames, Some(pin)) {
        Ok(ResidentTicketAdmission::History(handoff)) => handoff,
        Ok(ResidentTicketAdmission::Live { .. }) => {
            return Err(("历史录音缺少固定前缀".into(), samples))
        }
        Err(error) => return Err((format!("历史录音窗口未接纳 ({error:?})"), samples)),
    };
    let seed_policy = if custom_filter.is_some() {
        CaptureFilterPolicy::disabled()
    } else {
        command.filter_policy
    };
    let mut ready = handoff
        .prepare_seed_with_policy(channels, seed_policy, samples)
        .map_err(|(_, _, samples, error)| (format!("历史录音复制失败 ({error:?})"), samples))?;
    if let Some(cf) = custom_filter {
        if !ready.filter_unique_samples(|buf| cf.process_projected(buf)) {
            return Err(("历史录音缓冲非独占".into(), Arc::clone(ready.samples())));
        }
    }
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
    windows: &mut [LiveWindow],
) -> std::result::Result<bool, String> {
    // Each queue has one producer. Once every route has space, readers can
    // only make more space. Allocate and fill all projections before publishing.
    let mut staged = Vec::new();
    staged
        .try_reserve_exact(blocks.len())
        .map_err(|error| error.to_string())?;
    for block in blocks {
        let Some((window_idx, window)) = windows
            .iter()
            .enumerate()
            .find(|(_, w)| w.bounds.capture_id == block.capture_id)
        else {
            return Err("窗口缺少写入路由".into());
        };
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
        let raw_len = frame_count * input_channels;
        let monitor_samples = if window.custom_filter.is_some() {
            for raw in block.data[..raw_len].chunks_exact(input_channels) {
                samples.extend(window.columns.iter().map(|&col| raw[usize::from(col)]));
            }
            window.monitor.as_ref().map(|_| &block.data[..raw_len])
        } else {
            let filtered = if window.filter_policy.highpass_20hz_enabled {
                block.filtered.ok_or("窗口缺少高通采样")?
            } else {
                block.data
            };
            for (raw, filtered) in block.data[..raw_len]
                .chunks_exact(input_channels)
                .zip(filtered.chunks_exact(input_channels))
            {
                samples.extend(window.columns.iter().map(|&col| {
                    let frame = if window.filter_policy.filters_channel(col) {
                        filtered
                    } else {
                        raw
                    };
                    frame[usize::from(col)]
                }));
            }
            window.monitor.as_ref().map(|monitor| {
                let source = if window.filter_policy.filters_channel(monitor.source_channel) {
                    filtered
                } else {
                    block.data
                };
                &source[..raw_len]
            })
        };
        staged.push((
            window_idx,
            input_channels,
            monitor_samples,
            block_start,
            frames,
            samples,
        ));
    }
    let observed_at = Instant::now();
    for (window_idx, input_channels, monitor_samples, start_frame, frames, mut samples) in staged {
        let LiveWindow {
            feed,
            monitor,
            custom_filter,
            ..
        } = &mut windows[window_idx];
        if let Some(cf) = custom_filter.as_mut() {
            cf.process_projected(&mut samples);
        }
        push_projected(
            feed,
            ProjectedBlock {
                start_frame,
                frames,
                samples: Arc::from(samples),
            },
        )?;
        if let Some((monitor, raw_or_filtered)) = monitor.as_mut().zip(monitor_samples) {
            if let Some(mon_filter) = custom_filter.as_mut().and_then(|cf| cf.monitor.as_mut()) {
                if mon_filter.scratch.len() < raw_or_filtered.len() {
                    mon_filter.scratch.resize(raw_or_filtered.len(), 0.0);
                }
                let ch = mon_filter.source_channel;
                for (dst_frame, src_frame) in mon_filter.scratch[..raw_or_filtered.len()]
                    .chunks_exact_mut(input_channels)
                    .zip(raw_or_filtered.chunks_exact(input_channels))
                {
                    dst_frame[ch] = mon_filter.filter.process_sample(src_frame[ch]);
                }
                monitor.sender.publish(
                    start_frame,
                    observed_at,
                    &mon_filter.scratch[..raw_or_filtered.len()],
                );
            } else {
                monitor
                    .sender
                    .publish(start_frame, observed_at, raw_or_filtered);
            }
        }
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
        if let Some(monitor) = window.monitor {
            monitor.sender.finish_gracefully();
        }
        window
            .feed
            .confirmed_frames
            .fetch_max(accepted_frames, Ordering::Release);
    } else {
        drop(window.monitor);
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
    use jingchen_backend::dyblue_protocol::{
        DyblueInputType, DYBLUE_DEFAULT_INPUT_TYPE, DYBLUE_OPEN_RESOLVE_BUDGET,
        DYBLUE_SETUP_TIMEOUT, DYBLUE_START_TIMEOUT, DYBLUE_STREAM_STALL_TIMEOUT,
    };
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
                    dyblue: None,
                    host: HostKind::Wasapi,
                    device_id: device.id,
                    sample_rate: 48_000,
                    channels,
                    channel_scales_v: vec![1.0; usize::from(channels)],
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
            .attach(ticket, vec![0], target, CaptureFilterPolicy::disabled(), canceled, Arc::default())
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

    fn single_slot_feed() -> Arc<Feed> {
        Arc::new(Feed {
            blocks: ArrayQueue::new(1),
            bytes: AtomicUsize::new(0),
            durable_frames: AtomicU64::new(0),
            confirmed_frames: AtomicU64::new(0),
            ended: OnceLock::new(),
            reader: thread::current(),
            canceled: Arc::default(),
            writer_failed: Arc::default(),
            abandoned: AtomicBool::new(false),
        })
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
            filter_policy: CaptureFilterPolicy::disabled(),
            custom_filter: None,
            feed: single_slot_feed(),
            monitor: None,
            stop: None,
            history: None,
        }
    }

    fn resident_fixture_input(
        listener: &std::net::TcpListener,
        rate: u32,
        block: usize,
        channels: u16,
    ) -> InputConfig {
        use jingchen_backend::{
            cpal_input::{DyblueOpenConfig, HostKind},
            dyblue_protocol::DyblueEndpoint,
        };

        InputConfig {
            host: HostKind::Dyblue,
            device_id: "dyblue:actor-hpf".into(),
            sample_rate: rate,
            channels,
            channel_scales_v: vec![1.0; usize::from(channels)],
            max_callback_frames: block,
            queue_capacity: 8,
            dyblue: Some(DyblueOpenConfig {
                channels,
                sample_rate: rate,
                channel_ranges_v: vec![1.0; usize::from(channels)],
                channel_input_types: vec![DYBLUE_DEFAULT_INPUT_TYPE; usize::from(channels)],
                endpoints: vec![DyblueEndpoint {
                    ip: "127.0.0.1".into(),
                    port: listener.local_addr().unwrap().port(),
                }],
            }),
        }
    }

    // Fake only the device boundary: the real source still opens, decodes,
    // filters, publishes its cursor, and writes both resident history planes.
    fn serve_resident_fixture(
        listener: &std::net::TcpListener,
        packets: &Receiver<Vec<u8>>,
        rate: u32,
        modes: &[&str],
    ) -> std::io::Result<()> {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpStream;

        fn command(socket: &mut BufReader<TcpStream>) -> std::io::Result<String> {
            let mut line = String::new();
            socket.read_line(&mut line)?;
            Ok(line.trim_end().into())
        }
        fn attribute(socket: &mut BufReader<TcpStream>, value: &str) -> std::io::Result<()> {
            write!(socket.get_mut(), "{}\n{value}\n", value.len())
        }
        let write_setting = |socket: &mut BufReader<TcpStream>, name: &str, value: &str| {
            let count = value.len();
            assert_eq!(command(socket)?, format!("WRITE iio:device0 {name} {count}"));
            let mut payload = vec![0; count];
            socket.read_exact(&mut payload)?;
            assert_eq!(payload, value.as_bytes());
            writeln!(socket.get_mut(), "{count}")
        };
        let read_setting = |socket: &mut BufReader<TcpStream>, name: &str, value: &str| {
            assert_eq!(command(socket)?, format!("READ iio:device0 {name}"));
            attribute(socket, value)
        };
        let accept = || -> std::io::Result<_> {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match listener.accept() {
                    Ok((socket, _)) => {
                        socket.set_nonblocking(false)?;
                        socket.set_nodelay(true)?;
                        socket.set_read_timeout(Some(Duration::from_secs(5)))?;
                        socket.set_write_timeout(Some(Duration::from_secs(5)))?;
                        return Ok(BufReader::new(socket));
                    }
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline => thread::sleep(TICK),
                    Err(error) => return Err(error),
                }
            }
        };
        listener.set_nonblocking(true)?;
        let mut probe = accept()?;
        for (name, value) in [
            ("MachineId", "actor-hpf"),
            ("Model", "VE3668N"),
            ("DeviceStatus", "Available"),
        ] {
            assert_eq!(command(&mut probe)?, format!("READ iio:device0 {name}"));
            attribute(&mut probe, value)?;
        }
        for index in 0..modes.len() {
            read_setting(&mut probe, &format!("INPUT voltage{index} InputRange"), "1.0")?;
        }
        assert_eq!(
            command(&mut probe)?,
            format!("READ iio:device0 INPUT voltage{} InputRange", modes.len())
        );
        writeln!(probe.get_mut(), "-2")?;

        let mut control = accept()?;
        let rate = rate.to_string();
        for (name, value) in [
            ("DeviceMode", "Master"),
            ("TransferMode", "Online"),
            ("TriggerMode", "Default"),
            ("SamplingSize", "4294967295"),
            ("SamplingFrequency", &rate),
        ] {
            write_setting(&mut control, name, value)?;
        }
        for (index, &mode) in modes.iter().enumerate() {
            let name = |attr| format!("INPUT voltage{index} {attr}");
            write_setting(&mut control, &name("InputType"), mode)?;
            read_setting(&mut control, &name("InputType"), mode)?;
            if mode == "IEPE" {
                write_setting(&mut control, &name("AccelSensitivity"), "1.0")?;
            }
            write_setting(&mut control, &name("InputRange"), "1")?;
            read_setting(&mut control, &name("InputRange"), "1.0")?;
            if mode == "IEPE" {
                read_setting(&mut control, &name("AccelSensitivity"), "1.0")?;
            }
            read_setting(&mut control, &name("ScaleMultiplier"), "1.0")?;
            read_setting(&mut control, &name("ScaleDivisor"), "1024")?;
        }
        let mut data = accept()?;
        let mask = ((1_u32 << modes.len()) - 1) | 0x0200;
        assert_eq!(command(&mut data)?, format!("OPEN2 iio:device0 1 {mask:08x} CYCLIC"));
        writeln!(data.get_mut(), "0")?;
        read_setting(&mut control, "SamplingFrequency", &rate)?;
        loop {
            let line = command(&mut data)?;
            if line == "CLOSE iio:device0" {
                return writeln!(data.get_mut(), "0");
            }
            let requested: usize = line
                .strip_prefix("READBUF2 iio:device0 ")
                .unwrap()
                .parse()
                .unwrap();
            match packets.recv_timeout(Duration::from_millis(10)) {
                Ok(packet) => {
                    assert!(packet.len() <= requested);
                    write!(data.get_mut(), "{}\n{mask:08x}\n", packet.len())?;
                    data.get_mut().write_all(&packet)?;
                }
                Err(RecvTimeoutError::Timeout) => writeln!(data.get_mut(), "0")?,
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
        }
    }

    #[test]
    fn dyblue_input_type_change_rejects_active_and_reopens_idle_resident_source() {
        use std::net::TcpListener;

        const RATE: u32 = 8000;
        let data = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let input = resident_fixture_input(&listener, RATE, 32, 2);
        let (send, packets) = mpsc::channel();
        let device = thread::spawn(move || {
            serve_resident_fixture(&listener, &packets, RATE, &["IEPE", "IEPE"])?;
            serve_resident_fixture(&listener, &packets, RATE, &["IEPE", "SingleEnded"])
        });
        let mut changed = input.clone();
        changed.dyblue.as_mut().unwrap().channel_input_types[1] = DyblueInputType::SingleEnded;
        let fleet = ResidentFleet::default();
        let canceled = AtomicBool::new(false);
        let open = |config, request_id| {
            fleet.source(data.path(), config, &["F32".into()], request_id, &canceled)
        };
        let initial = open(&input, "initial").unwrap();
        send.send(vec![0; 32 * 12]).unwrap();
        let initial_generation = initial.wait_ready(&canceled).unwrap();
        let active_error = open(&changed, "active").err();
        drop(initial);

        let replacement = open(&changed, "idle").unwrap();
        send.send(vec![0; 32 * 12]).unwrap();
        let replacement_generation = replacement.wait_ready(&canceled).unwrap();
        drop(replacement);
        fleet.join();
        assert_eq!(
            (active_error, replacement_generation != initial_generation),
            (
                Some((
                    "CAPTURE_SOURCE_FORMAT",
                    "同一网口设备的驻留采样格式、量程、输入模式或地址已改变".into()
                )),
                true
            ),
            "an active user must block a mode change; an idle source must be replaced",
        );
        device.join().unwrap().unwrap(); // both sessions must complete their own OPEN2/CLOSE
    }

    #[test]
    fn actor_admission_joins_filtered_seeds_to_live_pcm_and_recovers_a_refused_seed() {
        check_actor_seed_live_and_refusal(&[0, 1], &[1]);
    }

    #[test]
    fn six_lane_actor_keeps_both_vibration_lanes_raw_across_seed_and_live() {
        check_actor_seed_live_and_refusal(&[5, 3, 0, 2, 1, 4], &[2, 3]);
    }

    fn check_actor_seed_live_and_refusal(columns: &[u16], vibration: &[u16]) {
        use jingchen_backend::develop_resident_input::ResidentTicketStatus;
        use jingchen_backend::dsp::{ChannelHighPassBank, CAPTURE_HIGHPASS_CUTOFF_HZ};
        use jingchen_backend::pretrigger_ring::RingError;
        use std::net::TcpListener;

        const RATE: u32 = 8000;
        const BLOCK: usize = 32;
        const END: usize = 3 * BLOCK - 7;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let width = columns.len();
        let input = resident_fixture_input(&listener, RATE, BLOCK, width as u16);
        let (send_packet, packets) = mpsc::channel();
        let device = thread::spawn(move || {
            serve_resident_fixture(&listener, &packets, RATE, &vec!["IEPE"; width])
        });
        let memory = ResidentMemory::new(4 * 1024 * 1024);
        let mut source = DevelopResidentInput::open(
            &input,
            1,
            HistoryLimits {
                retained_packets: 16,
                concurrent_windows: MAX_RECORDINGS,
            },
            &memory,
        ).unwrap();
        source.start().unwrap();
        let observer = source.cursor_observer();
        let policy = CaptureFilterPolicy::new(true, vibration, 0);
        // The first block evolves the filter before the trigger. Starting a
        // new filter at the seed boundary would disagree with this reference.
        let words: Vec<_> = (0..3 * BLOCK as i32).flat_map(|n| {
            (0..width as i32).map(move |ch| match ch {
                0 => 320 + (37 * n % 400),
                1 => -400 + 5 * n,
                _ => (ch + 1) * (87 - 2 * n),
            })
        }).collect();
        let raw: Vec<_> = words.iter().map(|&word| word as f32 / 1024.0).collect();
        let mut filtered = vec![0.0; raw.len()];
        ChannelHighPassBank::new(width, CAPTURE_HIGHPASS_CUTOFF_HZ, f64::from(RATE)).unwrap()
            .process_interleaved_into(&raw, &mut filtered).unwrap();
        for (raw, filtered) in raw.chunks_exact(width).zip(filtered.chunks_exact_mut(width)) {
            for &channel in vibration {
                filtered[usize::from(channel)] = raw[usize::from(channel)];
            }
        }
        let project = |samples: &[f32]| -> Vec<_> {
            samples.chunks_exact(width).skip(BLOCK).take(END - BLOCK)
                .flat_map(|frame| columns.iter().map(|&col| frame[usize::from(col)])).collect()
        };
        let send = |block: usize| {
            let end = (block + 1) * BLOCK;
            let payload = words[block * BLOCK * width..end * width].chunks_exact(width)
                .flat_map(|frame| frame.iter().copied().chain([0]).flat_map(i32::to_le_bytes))
                .collect();
            send_packet.send(payload).unwrap();
            let deadline = Instant::now() + Duration::from_secs(1);
            while !observer.observe().is_ok_and(|ticket| ticket.observation().source_cursor == end as u64) {
                assert!(Instant::now() < deadline, "fixture packet did not reach the resident source");
                thread::sleep(TICK);
            }
        };
        send(0);
        assert_eq!(source.pump(1), Ok(1));
        let start = BLOCK as u64;
        let make_admission = |filter_policy| {
            let (reply, received) = mpsc::sync_channel(1);
            let feed = single_slot_feed();
            let command = Admission {
                ticket: observer.observe().unwrap(),
                columns: columns.to_vec(),
                frames: END as u64 - start,
                filter_policy,
                feed: Arc::clone(&feed),
                monitor: None,
                reply,
            };
            (command, received, ResidentWindow { source_start: start, feed })
        };
        let accepted = [
            make_admission(policy),
            make_admission(CaptureFilterPolicy::disabled()),
        ];
        let (refusal, refused_reply, refused_window) = make_admission(policy);
        let refused_ticket = refusal.ticket.clone();
        send(1);
        assert_eq!(source.pump(1), Ok(1));

        let mut windows = Vec::new();
        let mut readers = Vec::new();
        for (command, reply, reader) in accepted {
            assert!(matches!(
                admit(&input, &mut source, &mut windows, command).unwrap(),
                AdmissionResult::Attached
            ));
            assert_eq!(reply.try_recv().unwrap(), Ok(start));
            let seed = reader.receive(Some(Duration::ZERO)).unwrap();
            assert_eq!((seed.start_frame, seed.frames), (start, BLOCK as u64));
            readers.push((reader, seed));
        }
        assert_eq!(windows.len(), 2);
        send(2);
        assert_eq!(source.pump_to(1, |blocks| fanout(blocks, &mut windows)), Ok(1));
        for ((window, (reader, seed)), reference) in windows.iter().zip(readers).zip([&filtered, &raw]) {
            let live = reader.receive(Some(Duration::ZERO)).unwrap();
            assert_eq!((live.start_frame, live.frames), (2 * start, END as u64 - 2 * start));
            let joined: Vec<_> = seed.samples.iter().chain(live.samples.iter()).copied().collect();
            assert_eq!(joined, project(reference));
            assert!(window_complete(&mut source, window).unwrap());
            let pin = window.history.as_ref().unwrap().history.pin();
            assert_eq!(source.history().pin_range(pin), Ok(start..2 * start));
            assert_eq!(
                source.history().acknowledge_transfer(pin, TransferAcknowledgement::WriterQueueAccepted),
                Ok(true)
            );
            assert_eq!(source.history().pin_range(pin), Err(RingError::InvalidPin));
        }

        // A full writer queue refuses inside stage_seed's handoff, after the
        // pin's copy is prepared. The actor must recover through that same pin.
        push_projected(&refusal.feed, ProjectedBlock {
            start_frame: 0,
            frames: 1,
            samples: vec![0.0; width].into(),
        }).unwrap();
        let Err((code, detail)) = admit(&input, &mut source, &mut windows, refusal) else {
            panic!("the prepared seed must hit the full queue");
        };
        assert_eq!(code, "CAPTURE_SOURCE_FAULT");
        assert!(detail.contains("已预留的录音队列未接纳采样"), "{detail}");
        assert_eq!(refused_ticket.status(), ResidentTicketStatus::Available);
        assert_eq!(windows.len(), 2);
        assert_eq!(
            refused_reply.try_recv().unwrap(),
            Ok(start),
            "prepared seed must remain recoverable"
        );
        let ended = refused_window.result().expect("actor must publish a recovery outcome");
        assert_eq!(ended.outcome, SourceOutcome::Failed(detail));
        assert_eq!(ended.accepted_frames, END as u64 - start);
        let history = ended.history.expect("prepared pin should provide the full recovery seed");
        assert_eq!((history.start_frame, history.frames), (start, END as u64 - start));
        assert_eq!(history.samples.as_ref(), project(&filtered));

        assert!(source.stop(Duration::from_secs(2)).clean());
        device.join().unwrap().unwrap();
    }

    #[test]
    fn shared_packet_allows_independent_window_policies_and_physical_monitor_channels() {
        use jingchen_backend::capture_worker::live_monitor_channel_with_options;
        let mut windows = [window(1, 0, vec![0, 1]), window(2, 0, vec![0, 1]), window(3, 0, vec![1])];
        let policy = CaptureFilterPolicy::new(true, &[1], 0);
        windows[0].filter_policy = policy;
        windows[2].filter_policy = policy;
        let mut receivers: Vec<_> = windows.iter_mut().zip([1, 0, 0]).map(|(window, ch)| {
            let (sender, receiver, _) = live_monitor_channel_with_options(8000, 2, usize::from(ch), 0.0, 100, 10, 0).unwrap();
            window.monitor = Some(WindowMonitor { sender, source_channel: ch });
            receiver
        }).collect();
        let raw = [0.5, -0.25, 0.625, -0.375].repeat(40);
        let filtered = [0.125, 0.0, 0.25, 0.125].repeat(40);
        let blocks = [1, 2, 3].map(|capture_id| RetainedBlock { capture_id, sample_start: 0, sample_end: 80,
            data: &raw, filtered: Some(&filtered) });
        push_projected(&windows[2].feed, ProjectedBlock { start_frame: 0, frames: 1, samples: Arc::from([0.0]) }).unwrap();
        assert_eq!(fanout(&blocks, &mut windows), Ok(false));
        assert!(windows[..2].iter().all(|window| window.feed.blocks.is_empty()));
        let previously_queued = ResidentWindow { source_start: 0, feed: Arc::clone(&windows[2].feed) };
        assert_eq!(previously_queued.receive(None).unwrap().samples.as_ref(), &[0.0]);
        assert_eq!(fanout(&blocks, &mut windows), Ok(true));
        let expected_blocks = [[0.125, -0.25, 0.25, -0.375].repeat(40), raw, [-0.25, -0.375].repeat(40)];
        for (window, expected) in windows.iter().zip(expected_blocks) {
            assert_eq!(window.feed.blocks.pop().unwrap().samples.as_ref(), expected);
        }
        for (receiver, expected) in receivers.iter_mut().zip([[-0.25, -0.375], [0.5, 0.625], [0.125, 0.25]]) {
            let mut actual = [0.; 2];
            assert_eq!(receiver.fill(&mut actual, 1), 2);
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn shared_packet_supports_custom_cutoff_with_queue_retry_and_monitor_filtering() {
        use jingchen_backend::capture_worker::live_monitor_channel_with_options;
        use jingchen_backend::cpal_input::HostKind;
        use jingchen_backend::dsp::ChannelHighPassBank;
        const RATE: u32 = 8000;
        let input = InputConfig {
            host: HostKind::Wasapi,
            device_id: "synthetic".into(),
            sample_rate: RATE,
            channels: 2,
            channel_scales_v: vec![1.0; 2],
            max_callback_frames: 128,
            queue_capacity: 8,
            dyblue: None,
        };
        let custom_policy = CaptureFilterPolicy::new(true, &[1], 250_000);
        let mut windows = [window(1, 0, vec![0, 1]), window(2, 0, vec![0, 1])];
        windows[0].filter_policy = custom_policy;
        let (sender, mut receiver, _) =
            live_monitor_channel_with_options(RATE, 2, 0, 0.0, 100, 10, 0).unwrap();
        receiver.set_output_rate(RATE);
        windows[0].monitor = Some(WindowMonitor {
            sender,
            source_channel: 0,
        });
        windows[0].custom_filter = CustomWindowFilter::build(
            &input,
            &windows[0].columns,
            custom_policy,
            windows[0].monitor.as_ref(),
        )
        .unwrap();

        let raw: Vec<f32> = (0..80)
            .flat_map(|i| {
                let t = std::f64::consts::TAU * i as f64 / f64::from(RATE);
                let s = (0.4 * (t * 40.0).sin() + 0.3 * (t * 1200.0).sin()) as f32;
                [s, -0.25 + 0.01 * i as f32]
            })
            .collect();
        let mut expected_custom = vec![0.0_f32; raw.len()];
        ChannelHighPassBank::new(2, 250.0, f64::from(RATE))
            .unwrap()
            .process_interleaved_masked_into(&raw, &mut expected_custom, Some(1))
            .unwrap();

        let blocks = [1, 2].map(|capture_id| RetainedBlock {
            capture_id,
            sample_start: 0,
            sample_end: 80,
            data: &raw,
            filtered: Some(&raw),
        });
        // Block window 2 first: fanout must return Ok(false) WITHOUT advancing window 1's filter!
        push_projected(
            &windows[1].feed,
            ProjectedBlock {
                start_frame: 0,
                frames: 1,
                samples: Arc::from([0.0]),
            },
        )
        .unwrap();
        assert_eq!(fanout(&blocks, &mut windows), Ok(false));
        assert!(windows[0].feed.blocks.is_empty());
        let _ = windows[1].feed.blocks.pop().unwrap();

        // Retry now succeeds and must match a fresh single-pass 250 Hz bank bit-for-bit.
        assert_eq!(fanout(&blocks, &mut windows), Ok(true));
        let custom_out = windows[0].feed.blocks.pop().unwrap();
        assert_eq!(custom_out.samples.as_ref(), expected_custom.as_slice());
        let raw_out = windows[1].feed.blocks.pop().unwrap();
        assert_eq!(raw_out.samples.as_ref(), raw.as_slice());

        let mut monitored = [0.0_f32; 64];
        assert_eq!(receiver.fill(&mut monitored, 1), 64);
        let expected_mon: Vec<f32> = expected_custom.chunks_exact(2).take(64).map(|f| f[0]).collect();
        assert_eq!(&monitored[..], expected_mon.as_slice());
    }

    #[test]
    fn source_completion_flushes_monitor_before_the_writer_settles_but_cancellation_stops_it() {
        use jingchen_backend::capture_worker::live_monitor_channel_with_options;
        for outcome in [
            SourceOutcome::Complete,
            SourceOutcome::Canceled,
            SourceOutcome::Failed("source error".into()),
        ] {
            let (mut tx, mut rx, control) =
                live_monitor_channel_with_options(48_000, 1, 0, 0.0, 1500, 120, 0).unwrap();
            tx.publish(0, Instant::now(), &[0.25; 128]);
            let mut window = window(1, 0, vec![0]);
            let writer = Arc::clone(&window.feed);
            window.monitor = Some(WindowMonitor { sender: tx, source_channel: 0 });
            let complete = outcome == SourceOutcome::Complete;
            end_window(window, outcome, 100, None);
            assert!(writer.ended.get().is_some());
            assert_eq!(control.is_sender_finished(), complete);
            assert_eq!(control.is_stopped(), !complete);
            let mut output = [0.0; 240];
            assert_eq!(rx.fill(&mut output, 1), if complete { 128 } else { 0 });
            assert_eq!(control.snapshot().underruns, 0);
        }
    }

    #[test]
    fn resident_input_waits_for_readiness_beyond_dyblue_wire_budget() {
        let (commands, _receiver) = mpsc::sync_channel(1);
        let state = Arc::new(SourceState::default());
        let handle = SourceHandle {
            state: Arc::clone(&state),
            commands,
        };
        let source = ResidentSource::retain(&handle).unwrap();
        let producer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(8900));
            *state.ready.lock().unwrap() = Some(Ok((42, 1.0)));
            state.changed.notify_all();
        });
        let ready = source.wait_ready_with_full_scale(&AtomicBool::new(false));
        producer.join().unwrap();
        assert_eq!(ready.unwrap(), (42, 1.0));
        let wire_budget = DYBLUE_OPEN_RESOLVE_BUDGET
            + DYBLUE_SETUP_TIMEOUT
            + DYBLUE_START_TIMEOUT
            + DYBLUE_STREAM_STALL_TIMEOUT;
        assert!(INPUT_START_TIMEOUT > wire_budget);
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
            filtered: None,
        };
        assert_eq!(fanout(&[initial], &mut windows), Ok(true));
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
                filtered: None,
            },
            RetainedBlock {
                capture_id: 1,
                sample_start: 3,
                sample_end: 7,
                data: &frames,
                filtered: None,
            },
        ];
        assert_eq!(fanout(&blocks, &mut windows), Ok(false));
        assert!(windows[1].feed.blocks.is_empty());
        let failed = ResidentWindow {
            source_start: 100,
            feed: Arc::clone(&windows[0].feed),
        };
        assert_eq!(failed.receive(None).unwrap().samples.as_ref(), &[8.0]);
        assert_eq!(fanout(&blocks, &mut windows), Ok(true));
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

    #[test]
    fn idle_mismatched_format_source_is_retired_and_replaced_without_restart() {
        let fleet = ResidentFleet::default();
        let old_config = InputConfig {
            dyblue: None,
            host: jingchen_backend::cpal_input::HostKind::Wasapi,
            device_id: "device-1".into(),
            sample_rate: 44_100,
            channels: 2,
            channel_scales_v: vec![1.0; 2],
            max_callback_frames: 4096,
            queue_capacity: 32,
        };
        let new_config = InputConfig {
            dyblue: None,
            sample_rate: 48_000,
            channels: 4,
            channel_scales_v: vec![1.0; 4],
            ..old_config.clone()
        };
        let scaled_config = InputConfig { channel_scales_v: vec![2.5, 1.0], ..old_config.clone() };
        let (tx, _rx) = mpsc::sync_channel(1);
        let old_state = Arc::new(SourceState::default());
        let old_handle = SourceHandle {
            state: Arc::clone(&old_state),
            commands: tx,
        };
        let exited = Arc::new(AtomicBool::new(false));
        let thread_exited = Arc::clone(&exited);
        let worker_state = Arc::clone(&old_state);
        let old_thread = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !worker_state.stopping.load(Ordering::Acquire) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            thread_exited.store(true, Ordering::Release);
        });
        {
            let mut sources = fleet.sources.lock().unwrap();
            sources.push(SourceEntry {
                config: old_config.clone(),
                sample_formats: vec!["F32".into()],
                handle: old_handle,
                thread: old_thread,
            });
        }
        // Active user blocks format replacement cleanly.
        let active_hold = {
            let sources = fleet.sources.lock().unwrap();
            ResidentSource::retain(&sources[0].handle).unwrap()
        };
        let canceled = AtomicBool::new(false);
        assert_eq!(
            fleet
                .source(&Path::new("unused"), &new_config, &["F32".into()], "req-1", &canceled)
                .err()
                .unwrap()
                .0,
            "CAPTURE_SOURCE_FORMAT"
        );
        assert_eq!(fleet.source(Path::new("unused"), &scaled_config, &["F32".into()], "scaled", &canceled).err().unwrap().0,
            "CAPTURE_SOURCE_FORMAT");
        assert!(!exited.load(Ordering::Acquire));

        // Dropping the user makes the source idle; requesting new format retires & joins it,
        // then attempts opening the replacement (pre-canceled before hardware open).
        drop(active_hold);
        let (tx2, _rx2) = mpsc::sync_channel(1);
        let idle_state = Arc::new(SourceState::default());
        let idle_exited = Arc::new(AtomicBool::new(false));
        let idle_flag = Arc::clone(&idle_exited);
        let idle_worker_state = Arc::clone(&idle_state);
        let idle_thread = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !idle_worker_state.stopping.load(Ordering::Acquire) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            idle_flag.store(true, Ordering::Release);
        });
        {
            let mut sources = fleet.sources.lock().unwrap();
            let old = std::mem::replace(
                &mut sources[0],
                SourceEntry {
                    config: old_config,
                    sample_formats: vec!["F32".into()],
                    handle: SourceHandle {
                        state: Arc::clone(&idle_state),
                        commands: tx2,
                    },
                    thread: idle_thread,
                },
            );
            old_state.retire();
            drop(sources);
            let _ = old.thread.join();
        }
        // Pre-seed a new replacement entry or verify idle retirement ran when formats mismatched:
        let canceled_after = AtomicBool::new(true);
        // First confirm when not canceled it proceeds past CAPTURE_SOURCE_FORMAT check:
        // Replace old idle source via an active worker that exits on stopping, while passing
        // non-canceled flag? Wait: spawning source_thread in unit tests tries real WASAPI open,
        // which works or fails cleanly, AND either way it must NOT return CAPTURE_SOURCE_FORMAT
        // and MUST have retired & joined idle_thread!
        let err_or_ok = fleet.source(
            Path::new("C:\\nonexistent"),
            &new_config,
            &["F32".into()],
            "req-2",
            &AtomicBool::new(false),
        );
        assert!(idle_exited.load(Ordering::Acquire));
        if let Err((code, _)) = err_or_ok {
            assert_ne!(code, "CAPTURE_SOURCE_FORMAT");
        }
        let _ = canceled_after;
        fleet.join();
    }

    fn resident_entry(device_id: &str) -> (SourceEntry, Arc<SourceState>, Arc<AtomicBool>) {
        let config = InputConfig {
            dyblue: None,
            host: jingchen_backend::cpal_input::HostKind::Wasapi,
            device_id: device_id.into(),
            sample_rate: 48_000,
            channels: 2,
            channel_scales_v: vec![1.0; 2],
            max_callback_frames: 4096,
            queue_capacity: 32,
        };
        let (tx, _rx) = mpsc::sync_channel(1);
        let state = Arc::new(SourceState::default());
        let exited = Arc::new(AtomicBool::new(false));
        let worker_state = Arc::clone(&state);
        let worker_exited = Arc::clone(&exited);
        let thread = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !worker_state.stopping.load(Ordering::Acquire) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            worker_exited.store(true, Ordering::Release);
        });
        let entry = SourceEntry {
            config,
            sample_formats: vec!["F32".into()],
            handle: SourceHandle {
                state: Arc::clone(&state),
                commands: tx,
            },
            thread,
        };
        (entry, state, exited)
    }

    #[test]
    fn develop_playback_preparation_keeps_an_unarmed_resident_capture_attached() {
        use crate::runtime_resources::{RuntimeResources, Work};

        let resources = Arc::new(RuntimeResources::default());
        let fleet = resources.resident_sources();
        let (active, active_state, active_exited) = resident_entry("device-active");
        let (idle, idle_state, idle_exited) = resident_entry("device-idle");
        let _capture = resources.begin(Work::ResidentCapture).unwrap();
        let attached = ResidentSource::retain(&active.handle).unwrap();
        active_state.publish(1).unwrap();
        fleet.sources.lock().unwrap().extend([active, idle]);
        assert!(!resources.is_develop_armed());

        let playback = resources.begin(Work::DevelopPlayback).unwrap();
        playback.prepare_driver().unwrap();

        assert!(idle_state.stopping.load(Ordering::Acquire));
        assert!(idle_exited.load(Ordering::Acquire));
        assert!(!active_state.stopping.load(Ordering::Acquire));
        assert!(!active_exited.load(Ordering::Acquire));
        assert_eq!(active_state.lifetime.lock().unwrap().live_generation, NonZeroU64::new(1));
        assert!(resources.capture_active());
        drop(attached);
        fleet.join();
    }

    #[test]
    fn retire_unused_skips_active_user_and_retires_idle_source() {
        let fleet = ResidentFleet::default();
        let (active_entry, active_state, active_exited) = resident_entry("device-active");
        let (idle_entry, idle_state, idle_exited) = resident_entry("device-idle");
        let active_hold = ResidentSource::retain(&active_entry.handle).unwrap();
        {
            let mut sources = fleet.sources.lock().unwrap();
            sources.push(active_entry);
            sources.push(idle_entry);
        }

        fleet.retire_unused();

        assert!(idle_state.stopping.load(Ordering::Acquire));
        assert!(idle_exited.load(Ordering::Acquire));
        assert!(!active_state.stopping.load(Ordering::Acquire));
        assert!(!active_exited.load(Ordering::Acquire));
        {
            let sources = fleet.sources.lock().unwrap();
            assert_eq!(sources.len(), 1);
            assert_eq!(sources[0].config.device_id, "device-active");
        }

        drop(active_hold);
        fleet.retire_unused();
        assert!(active_state.stopping.load(Ordering::Acquire));
        assert!(active_exited.load(Ordering::Acquire));
        assert!(fleet.sources.lock().unwrap().is_empty());
    }
}
