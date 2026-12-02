//! Best-effort WASAPI shared-mode output of the live monitor lane.
//!
//! The caller runs this on its monitor worker, with the capture's output
//! permit held through native teardown. The recorder never waits on it.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use cpal::output_diagnostics::{OutputDiagnosticsHandle, OutputDiagnosticsSnapshot};
use cpal::traits::{DeviceTrait, StreamTrait};
use crossbeam_queue::ArrayQueue;

use crate::audio_output::{OutputHost, OutputRoute};
use crate::audio_process_lease::WasapiMonitorPermit;
use crate::capture_worker::{LiveMonitorControl, LiveMonitorReceiver};
use crate::playback_output::{prepare_wasapi_output_for_rate, WASAPI_MONITOR_BUFFER_MS};

const INPUT_WAIT_POLL: Duration = Duration::from_millis(5);
const WORKER_POLL: Duration = Duration::from_millis(10);
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(3);
const NATIVE_PLAYOUT_TAIL: Duration = Duration::from_millis(80);

const SCRATCH_FRAMES: usize = 4096;
const INCOMING_SLOTS: usize = 4;

type ReceiverSlot = (u64, LiveMonitorReceiver);

#[derive(Clone)]
pub struct MonitorSessionHandle(Arc<Session>);

struct Session {
    incoming: ArrayQueue<ReceiverSlot>,
    retired: ArrayQueue<ReceiverSlot>,
    teardown_retired: ArrayQueue<ReceiverSlot>,
    unapplied_return: ArrayQueue<ReceiverSlot>,
    scratch_return: ArrayQueue<Box<[f32]>>,
    applied_id: AtomicU64,
    output_rate: AtomicU32,
    stopped: AtomicBool,
    diagnostics: OnceLock<OutputDiagnosticsHandle>,
}

impl Default for MonitorSessionHandle {
    fn default() -> Self {
        Self(Arc::new(Session {
            incoming: ArrayQueue::new(INCOMING_SLOTS),
            retired: ArrayQueue::new(8),
            teardown_retired: ArrayQueue::new(2),
            unapplied_return: ArrayQueue::new(2),
            scratch_return: ArrayQueue::new(1),
            applied_id: AtomicU64::new(0),
            output_rate: AtomicU32::new(0),
            stopped: AtomicBool::new(false),
            diagnostics: OnceLock::new(),
        }))
    }
}

impl MonitorSessionHandle {
    pub fn applied_id(&self) -> u64 {
        self.0.applied_id.load(Ordering::Acquire)
    }

    pub fn stop(&self) {
        self.0.stopped.store(true, Ordering::Release);
    }

    pub fn is_stopped(&self) -> bool {
        self.0.stopped.load(Ordering::Acquire)
    }

    pub fn try_swap(
        &self,
        id: u64,
        mut receiver: LiveMonitorReceiver,
    ) -> Result<(), LiveMonitorReceiver> {
        if self.is_stopped() || id <= self.applied_id() {
            return Err(receiver);
        }
        let rate = self.0.output_rate.load(Ordering::Acquire);
        if rate != 0 {
            receiver.set_output_rate(rate);
        }
        self.0
            .incoming
            .push((id, receiver))
            .map_err(|(_, receiver)| receiver)
    }

    pub fn diagnostics(&self) -> Option<OutputDiagnosticsSnapshot> {
        self.0
            .diagnostics
            .get()
            .map(OutputDiagnosticsHandle::snapshot)
    }

    /// Called by the control-plane watcher, never by the audio callback.
    pub fn pop_retired(&self) -> Option<ReceiverSlot> {
        self.0.retired.pop()
    }

    /// Drain only after joining the stream owner, when all callback returns are final.
    pub fn returned_after_join(&self) -> impl Iterator<Item = ReceiverSlot> + '_ {
        std::iter::from_fn(|| self.0.incoming.pop())
            .chain(std::iter::from_fn(|| self.0.unapplied_return.pop()))
            .chain(std::iter::from_fn(|| self.0.retired.pop()))
            .chain(std::iter::from_fn(|| self.0.teardown_retired.pop()))
    }
}

pub struct MonitorCallbackSlot {
    session: MonitorSessionHandle,
    active: Option<ReceiverSlot>,
    pending: Option<ReceiverSlot>,
    crossfade: Option<CrossfadeState>,
    scratch: Box<[f32]>,
    rate: u32,
    channels: usize,
}

struct CrossfadeState {
    outgoing: ReceiverSlot,
    pos: usize,
    total: usize,
}

impl MonitorCallbackSlot {
    /// Construct off the callback thread. The worker retains a session handle
    /// through native teardown, and only one callback slot may bind to it.
    pub fn new(
        session: MonitorSessionHandle,
        mut active: ReceiverSlot,
        rate: u32,
        channels: usize,
    ) -> Self {
        assert!(active.0 != 0 && (1..=u16::MAX as usize).contains(&channels));
        active.1.set_output_rate(rate);
        let scratch = vec![0.0; SCRATCH_FRAMES * channels].into_boxed_slice();
        assert!(session
            .0
            .output_rate
            .compare_exchange(0, rate, Ordering::AcqRel, Ordering::Acquire)
            .is_ok());
        session.0.applied_id.store(active.0, Ordering::Release);
        Self {
            session,
            active: Some(active),
            pending: None,
            crossfade: None,
            scratch,
            rate,
            channels,
        }
    }

    pub fn fill(&mut self, output: &mut [f32]) {
        if self.session.is_stopped() || output.is_empty() || output.len() % self.channels != 0 {
            output.fill(0.0);
            return;
        }
        let frames = output.len() / self.channels;
        self.retire_completed_crossfade();
        self.collect_pending(frames);
        let active = &mut self.active.as_mut().expect("callback has an active slot").1;
        for chunk in output.chunks_mut(SCRATCH_FRAMES * self.channels) {
            active.fill_period_chunk(chunk, self.channels, frames);
            if let Some(fade) = self.crossfade.as_mut() {
                let frames = (fade.total - fade.pos).min(chunk.len() / self.channels);
                if frames == 0 {
                    continue;
                }
                let old = &mut self.scratch[..frames * self.channels];
                fade.outgoing.1.fill(old, self.channels);
                // Both fills pad with silence. Keep the same envelope even
                // after either side runs out, rather than jumping to unity.
                for (pos, (dest, source)) in chunk
                    .chunks_exact_mut(self.channels)
                    .zip(old.chunks_exact(self.channels))
                    .enumerate()
                {
                    let t = if fade.total == 1 {
                        1.0
                    } else {
                        (fade.pos + pos) as f32 / (fade.total - 1) as f32
                    };
                    for (new, &old) in dest.iter_mut().zip(source) {
                        *new = (1.0 - t) * old + t * *new;
                    }
                }
                fade.pos += frames;
            }
        }
        if self.session.is_stopped() {
            output.fill(0.0);
        }
        self.retire_completed_crossfade();
    }

    fn collect_pending(&mut self, frames: usize) {
        let session = &self.session;
        for _ in 0..INCOMING_SLOTS {
            // This is the only producer of the runtime retire queue; its
            // consumer can only free more space after this check.
            if session.0.retired.is_full() {
                break;
            }
            let Some(mut next) = session.0.incoming.pop() else {
                break;
            };
            if next.0 <= session.applied_id()
                || self.pending.as_ref().is_some_and(|p| p.0 > next.0)
                || next.1.is_stopped_or_drained()
            {
                return_to(&session.0.retired, next);
                continue;
            }
            next.1.set_output_rate(self.rate); // Also covers swaps submitted before native open.
            if let Some(old) = self.pending.replace(next) {
                return_to(&session.0.retired, old);
            }
        }
        if self.crossfade.is_some() {
            return;
        }
        let Some((_, next)) = self.pending.as_mut() else {
            return;
        };
        let keep_active = self
            .active
            .as_ref()
            .is_some_and(|(_, rx)| !rx.is_stopped_or_drained());
        let ready = !keep_active || next.is_ready_to_play(frames);
        let audible = self.active.as_ref().is_some_and(|(_, rx)| rx.is_playing());
        if next.is_stopped_or_drained() {
            if !session.0.retired.is_full() {
                return_to(
                    &session.0.retired,
                    self.pending.take().expect("pending slot"),
                );
            }
        } else if ready && (audible || !session.0.retired.is_full()) {
            let mut next = self.pending.take().expect("pending slot");
            let id = next.0;
            if audible {
                next.1.begin_crossfade_handoff();
            }
            let old = self.active.replace(next);
            session.0.applied_id.store(id, Ordering::Release);
            if let Some(old) = old {
                if audible {
                    self.crossfade = Some(CrossfadeState {
                        outgoing: old,
                        pos: 0,
                        total: (self.rate as usize * 10 / 1000).max(1),
                    });
                } else {
                    return_to(&session.0.retired, old);
                }
            }
        }
    }

    fn retire_completed_crossfade(&mut self) {
        if self
            .crossfade
            .as_ref()
            .is_some_and(|fade| fade.pos == fade.total)
            && !self.session.0.retired.is_full()
        {
            let fade = self.crossfade.take().expect("completed crossfade");
            return_to(&self.session.0.retired, fade.outgoing);
        }
    }
}

impl Drop for MonitorCallbackSlot {
    fn drop(&mut self) {
        // No runtime retirement uses these slots. Pending is always newer
        // than applied; the two applied slots are active and outgoing.
        let session = &self.session.0;
        if let Some(pending) = self.pending.take() {
            return_to(&session.unapplied_return, pending);
        }
        if let Some(active) = self.active.take() {
            return_to(&session.teardown_retired, active);
        }
        if let Some(fade) = self.crossfade.take() {
            return_to(&session.teardown_retired, fade.outgoing);
        }
        return_to(&session.scratch_return, std::mem::take(&mut self.scratch));
    }
}

fn return_to<T>(queue: &ArrayQueue<T>, value: T) {
    if let Err(value) = queue.push(value) {
        // Queue capacity is guaranteed by the single callback-slot producer.
        // Even an invariant failure must not destroy heap data here.
        std::mem::forget(value);
    }
}

/// Monitor only an explicitly selected WASAPI endpoint. Wait for the first
/// writer-accepted source data before attempting to open the output at the
/// endpoint's native mix rate. Callbacks supply silence when input lags.
///
/// A return from this function means the native stream and callbacks have
/// closed. Graceful EOF waits for queued native audio; cancellation silences
/// the output immediately.
pub fn run_wasapi_monitor(
    route: OutputRoute,
    input_rate: u32,
    receiver: LiveMonitorReceiver,
    control: LiveMonitorControl,
    permit: WasapiMonitorPermit,
) -> Result<(), String> {
    run_wasapi_monitor_with_backend(
        route,
        input_rate,
        receiver,
        control,
        WasapiBackend { permit },
        true,
    )
}

/// Open the explicitly selected WASAPI endpoint while the source starts up,
/// but do not play until the first PCM packet arrives. The permit is held
/// until the stream and callbacks close, even if cancelled before playback.
pub fn run_wasapi_monitor_eager(
    route: OutputRoute,
    input_rate: u32,
    receiver: LiveMonitorReceiver,
    control: LiveMonitorControl,
    permit: WasapiMonitorPermit,
) -> Result<(), String> {
    run_wasapi_monitor_eager_with_backend(
        route,
        input_rate,
        receiver,
        control,
        WasapiBackend { permit },
    )
}

/// Run a develop session whose lifetime is managed independently of any tap.
/// The manager owns `session` through join and drains the retirement queues.
pub fn run_wasapi_monitor_session(
    route: OutputRoute,
    input_rate: u32,
    initial: ReceiverSlot,
    control: LiveMonitorControl,
    permit: WasapiMonitorPermit,
    session: MonitorSessionHandle,
) -> Result<(), String> {
    run_monitor(
        route,
        input_rate,
        initial,
        control,
        WasapiBackend { permit },
        &session,
        StartPolicy::Managed,
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StartPolicy {
    Lazy,
    Eager,
    Managed,
}

trait MonitorBackend {
    type Prepared;
    type Stream: StreamTrait;

    fn prepare(&self, route: &OutputRoute, input_rate: u32) -> Result<Self::Prepared, String>;
    fn format(&self, prepared: &Self::Prepared) -> (u32, usize);
    fn build_output_stream(
        &self,
        prepared: &Self::Prepared,
        slot: MonitorCallbackSlot,
        control: &LiveMonitorControl,
        events: &Arc<OutputEvents>,
    ) -> Result<Self::Stream, String>;
}

struct WasapiBackend {
    permit: WasapiMonitorPermit,
}

impl MonitorBackend for WasapiBackend {
    type Prepared = (cpal::Device, cpal::StreamConfig, u32);
    type Stream = cpal::Stream;

    fn prepare(&self, route: &OutputRoute, _input_rate: u32) -> Result<Self::Prepared, String> {
        prepare_wasapi_output_for_rate(route, None, WASAPI_MONITOR_BUFFER_MS)
    }

    fn format(&self, (_, config, mix_rate): &Self::Prepared) -> (u32, usize) {
        (*mix_rate, usize::from(config.channels))
    }

    fn build_output_stream(
        &self,
        (device, config, _): &Self::Prepared,
        mut slot: MonitorCallbackSlot,
        _control: &LiveMonitorControl,
        events: &Arc<OutputEvents>,
    ) -> Result<Self::Stream, String> {
        let output_events = Arc::clone(events);
        let error_events = Arc::clone(events);
        self.permit.guard_native_setup(
            "WASAPI 打开监听流时异常终止，无法确认设备已释放",
            || {
                device
                    .build_output_stream(
                        *config,
                        move |samples: &mut [f32], _| {
                            if output_events.fault.load(Ordering::Acquire) {
                                samples.fill(0.0);
                            } else if !samples.is_empty() && samples.len() % slot.channels == 0 {
                                slot.fill(samples);
                                output_events.callback.store(true, Ordering::Release);
                            } else {
                                samples.fill(0.0);
                            }
                        },
                        move |error| {
                            error_events.record_fault(&error);
                        },
                        None,
                    )
                    .map_err(|error| format!("无法创建 WASAPI 监听输出流：{error}"))
            },
        )
    }
}

fn run_wasapi_monitor_eager_with_backend(
    route: OutputRoute,
    input_rate: u32,
    receiver: LiveMonitorReceiver,
    control: LiveMonitorControl,
    backend: impl MonitorBackend,
) -> Result<(), String> {
    run_wasapi_monitor_with_backend(route, input_rate, receiver, control, backend, false)
}

fn run_wasapi_monitor_with_backend(
    route: OutputRoute,
    input_rate: u32,
    receiver: LiveMonitorReceiver,
    control: LiveMonitorControl,
    backend: impl MonitorBackend,
    wait_before_open: bool,
) -> Result<(), String> {
    let session = MonitorSessionHandle::default();
    let policy = if wait_before_open {
        StartPolicy::Lazy
    } else {
        StartPolicy::Eager
    };
    run_monitor(
        route,
        input_rate,
        (1, receiver),
        control,
        backend,
        &session,
        policy,
    )
}

fn run_monitor(
    route: OutputRoute,
    input_rate: u32,
    initial: ReceiverSlot,
    control: LiveMonitorControl,
    backend: impl MonitorBackend,
    session: &MonitorSessionHandle,
    policy: StartPolicy,
) -> Result<(), String> {
    let stopped =
        || session.is_stopped() || (policy != StartPolicy::Managed && control.is_stopped());
    if stopped() {
        return Ok(());
    }
    require_explicit_wasapi(&route)?;
    let events = Arc::new(OutputEvents::default());
    if policy == StartPolicy::Lazy && !wait_for_input(&control, &events) {
        return Ok(());
    }

    let prepared = backend.prepare(&route, input_rate);
    if stopped() {
        return Ok(());
    }
    let prepared = prepared?;
    let (rate, channels) = backend.format(&prepared);
    let slot = MonitorCallbackSlot::new(session.clone(), initial, rate, channels);
    let stream = backend.build_output_stream(&prepared, slot, &control, &events)?;
    if let Some(diagnostics) = stream.output_diagnostics_handle() {
        let _ = session.0.diagnostics.set(diagnostics);
    }

    // A managed stream accepts takeovers even before the initial tap has PCM.
    let started = !stopped() && (policy != StartPolicy::Eager || wait_for_input(&control, &events));
    let run = if started {
        let standalone = (policy != StartPolicy::Managed)
            .then(|| (&control, native_playout_tail(session.diagnostics())));
        stream
            .play()
            .map_err(|error| format!("无法启动 WASAPI 监听输出：{error}"))
            .and_then(|()| watch_output(stopped, &events, standalone))
    } else {
        Ok(())
    };
    session.stop();
    if policy != StartPolicy::Managed {
        control.stop();
    }
    let pause = if started { stream.pause() } else { Ok(()) };
    // CPAL WASAPI Drop joins its callback thread. The backend still owns
    // the permit here, including when pause or startup reported an error.
    drop(stream);
    run?;
    events.check_fault()?;
    pause.map_err(|error| format!("无法暂停 WASAPI 监听输出：{error}"))
}

fn require_explicit_wasapi(route: &OutputRoute) -> Result<(), String> {
    match route {
        OutputRoute::Bound(endpoint) if endpoint.host == OutputHost::Wasapi => Ok(()),
        OutputRoute::Legacy {
            host: OutputHost::Wasapi,
            ..
        } => Ok(()),
        OutputRoute::Unavailable(reason) => Err(reason.clone()),
        _ => Err("实时监听需要指定 WASAPI 输出设备".into()),
    }
}

fn wait_for_input(control: &LiveMonitorControl, events: &OutputEvents) -> bool {
    while !control.is_stopped()
        && !control.has_input()
        && !control.is_sender_finished()
        && !events.fault.load(Ordering::Acquire)
    {
        thread::sleep(INPUT_WAIT_POLL);
    }
    !control.is_stopped() && control.has_input() && !events.fault.load(Ordering::Acquire)
}

/// Allow at least one granted native buffer to play after the software tap drains.
pub fn native_playout_tail(diagnostics: Option<OutputDiagnosticsSnapshot>) -> Duration {
    diagnostics.map_or(NATIVE_PLAYOUT_TAIL, |d| {
        NATIVE_PLAYOUT_TAIL.max(Duration::from_secs_f64(
            f64::from(d.granted_buffer_frames) / f64::from(d.client_sample_rate),
        ))
    })
}

fn watch_output(
    stopped: impl Fn() -> bool,
    events: &OutputEvents,
    standalone: Option<(&LiveMonitorControl, Duration)>,
) -> Result<(), String> {
    let mut last_callback = Instant::now();
    let mut native_tail_end = None;
    loop {
        let now = Instant::now();
        if !events.still_running(stopped(), now, &mut last_callback)? {
            return Ok(());
        }
        if let Some((control, tail)) = standalone {
            if control.is_sender_finished()
                && control.is_software_drained()
                && now >= *native_tail_end.get_or_insert(now + tail)
            {
                return Ok(());
            }
        }
        thread::sleep(WORKER_POLL);
    }
}

#[derive(Default)]
struct OutputEvents {
    callback: AtomicBool,
    fault: AtomicBool,
}

impl OutputEvents {
    fn record_fault(&self, error: &cpal::Error) -> bool {
        let kind = error.kind();
        // The vendored WASAPI priority fallback reports a Win32 backend
        // error with this context, then keeps running its audio loop.
        let wasapi_priority_notice = error.message().is_some_and(|message| {
            message.contains("Failed to promote audio thread to real-time priority: ")
        });
        if kind == cpal::ErrorKind::RealtimeDenied || wasapi_priority_notice {
            return false;
        }
        self.fault.store(true, Ordering::Release);
        true
    }

    fn check_fault(&self) -> Result<(), String> {
        if self.fault.load(Ordering::Acquire) {
            return Err("WASAPI 监听输出设备报告流错误".into());
        }
        Ok(())
    }

    fn still_running(
        &self,
        stopped: bool,
        now: Instant,
        last_callback: &mut Instant,
    ) -> Result<bool, String> {
        self.check_fault()?;
        if stopped {
            return Ok(false);
        }
        if self.callback.swap(false, Ordering::AcqRel) {
            *last_callback = now;
        }
        if now.duration_since(*last_callback) >= CALLBACK_TIMEOUT {
            return Err("WASAPI 监听输出设备回调超时".into());
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_output::OutputEndpoint;
    use crate::capture_worker::live_monitor_channel;
    use std::sync::mpsc;

    const TEST_TIMEOUT: Duration = Duration::from_secs(2);

    fn station() -> (
        crate::capture_worker::LiveMonitorSender,
        LiveMonitorReceiver,
        LiveMonitorControl,
    ) {
        crate::capture_worker::live_monitor_channel_with_options(1000, 1, 0, 0.0, 1500, 120, 20)
            .unwrap()
    }

    #[test]
    fn monitor_maps_volts_to_digital_full_scale_after_gain() {
        let (mut sender, receiver, _) = crate::capture_worker::live_monitor_channel_with_options(
            1000, 1, 0, 20.0 * 2.0_f64.log10(), 1500, 120, 0,
        ).unwrap();
        let mut slot = MonitorCallbackSlot::new(MonitorSessionHandle::default(), (1, receiver), 1000, 2);
        // Leave a tail so the test block is not attenuated by the EOF ramp.
        let mut samples = [0.0; 128];
        samples[..6].copy_from_slice(&[0.125, 3.0, -3.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY]);
        sender.publish(0, Instant::now(), &samples);
        sender.finish_gracefully();
        let mut output = [9.0; 12];
        slot.fill(&mut output);
        assert_eq!(output, [0.25, 0.25, 1.0, 1.0, -1.0, -1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn audible_station_keeps_playing_until_ten_ms_crossfade() {
        let (mut a, rx_a, _) = station();
        let (mut b, rx_b, _) = station();
        let session = MonitorSessionHandle::default();
        let mut slot = MonitorCallbackSlot::new(session.clone(), (1, rx_a), 1000, 1);
        let now = Instant::now();
        let mut out = [0.0; 5];
        a.publish(0, now, &[0.25; 145]);
        for _ in 0..5 {
            slot.fill(&mut out);
        }
        assert_eq!(out[4], 0.25);
        assert!(session.try_swap(2, rx_b).is_ok());
        for tick in 0..9 {
            a.publish(145 + tick * 5, now, &[0.25; 5]);
            b.publish(tick * 5, now, &[0.75; 5]);
            slot.fill(&mut out);
            assert_eq!(out, [0.25; 5], "tick {tick}");
            assert_eq!(session.applied_id(), 1);
        }
        a.finish_gracefully();
        for tick in 9..23 {
            b.publish(tick * 5, now, &[0.75; 5]);
            slot.fill(&mut out);
            assert_eq!(out, [0.25; 5], "tick {tick}");
            assert_eq!(session.applied_id(), 1);
        }
        b.publish(115, now, &[0.75; 10]);
        let mut fade = [0.0; 10];
        slot.fill(&mut fade[..5]);
        assert_eq!(session.applied_id(), 2);
        assert!(session.0.retired.is_empty());
        slot.fill(&mut fade[5..]);
        assert_eq!(fade[0], 0.25);
        assert_eq!(fade[9], 0.75);
        assert!(fade
            .windows(2)
            .all(|pair| pair[1] > pair[0] && pair[1] - pair[0] < 0.06));
        assert_eq!(session.0.retired.pop().unwrap().0, 1);
    }

    #[test]
    fn unready_takeover_waits_for_first_callback_eof_to_drain() {
        let (mut a, rx_a, control_a) = station();
        let (_b, rx_b, _) = station();
        let session = MonitorSessionHandle::default();
        let mut slot = MonitorCallbackSlot::new(session.clone(), (1, rx_a), 1000, 1);
        a.publish(0, Instant::now(), &[0.25; 78]); // Shorter than the 120 ms prebuffer.
        a.finish_gracefully();
        assert!(session.try_swap(2, rx_b).is_ok());

        let mut out = [0.0; 80];
        slot.fill(&mut out);
        assert!(
            out.iter().any(|&sample| sample > 0.0),
            "the first callback must play A's finite tail"
        );
        assert_eq!(control_a.snapshot().rendered_frames, 78);
        assert!(control_a.is_software_drained());
        assert_eq!(session.applied_id(), 1, "B was unready until A drained");
        slot.fill(&mut out);
        assert_eq!(session.applied_id(), 2);
        assert_eq!(out, [0.0; 80]);
    }

    #[test]
    fn short_outgoing_eof_keeps_the_full_crossfade_envelope() {
        let station = || {
            crate::capture_worker::live_monitor_channel_with_options(
                48_000, 1, 0, 0.0, 1500, 120, 20,
            )
            .unwrap()
        };
        let (mut a, rx_a, control_a) = station();
        let (mut b, rx_b, _) = station();
        let session = MonitorSessionHandle::default();
        let mut slot = MonitorCallbackSlot::new(session.clone(), (1, rx_a), 48_000, 1);
        let now = Instant::now();
        a.publish(0, now, &[0.25; 3840]);
        a.publish(3840, now, &[0.25; 1920]);
        a.finish_gracefully();
        let mut prefix = [0.0; 5520];
        slot.fill(&mut prefix);
        assert_eq!(prefix[5519], 0.25);
        assert!(!control_a.is_software_drained());
        assert_eq!(control_a.snapshot().rendered_frames, 5520);

        b.publish(0, now, &[0.75; 3840]);
        b.publish(3840, now, &[0.75; 1920]);
        assert!(session.try_swap(2, rx_b).is_ok());
        let mut fade = [0.0; 480];
        slot.fill(&mut fade);
        assert_eq!(session.applied_id(), 2);
        assert!(control_a.is_software_drained());
        assert_eq!(control_a.snapshot().rendered_frames, 5760);
        assert_eq!(fade[0], 0.25);
        assert_eq!(fade[479], 0.75);
        let max_step = fade
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).abs())
            .fold(0.0_f32, f32::max);
        assert!(
            max_step < 0.01,
            "max step {max_step}; EOF boundary {:?}",
            &fade[238..=242]
        );
        assert!(fade[239..].windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn short_incoming_eof_fades_out_the_remaining_outgoing_audio() {
        let (mut a, rx_a, _) = station();
        let (mut b, rx_b, control_b) = station();
        let session = MonitorSessionHandle::default();
        let mut slot = MonitorCallbackSlot::new(session.clone(), (1, rx_a), 1000, 1);
        let now = Instant::now();
        a.publish(0, now, &[0.25; 150]);
        slot.fill(&mut [0.0; 20]);
        b.publish(0, now, &[0.75; 5]);
        b.finish_gracefully();
        assert!(session.try_swap(2, rx_b).is_ok());
        let mut fade = [0.0; 11];
        slot.fill(&mut fade);
        assert!(control_b.is_software_drained());
        assert_eq!(fade[0], 0.25);
        assert_eq!(fade[9..], [0.0; 2]);
        assert!(fade[4..=9]
            .windows(2)
            .all(|pair| pair[0] > pair[1] && pair[0] - pair[1] < 0.03));
    }

    #[test]
    fn fault_returns_unapplied_receiver_before_or_after_dequeue_even_when_retirement_is_full() {
        for dequeued in [false, true] {
            let (mut a, rx_a, control_a) = station();
            let (_b, rx_b, control_b) = station();
            let session = MonitorSessionHandle::default();
            let mut slot = MonitorCallbackSlot::new(session.clone(), (1, rx_a), 1000, 1);
            a.publish(0, Instant::now(), &[0.25; 130]);
            slot.fill(&mut [0.0; 5]);
            assert!(session.try_swap(2, rx_b).is_ok());
            if dequeued {
                slot.fill(&mut [0.0; 5]);
            }
            assert_eq!(session.0.incoming.is_empty(), dequeued);
            assert_eq!(session.applied_id(), 1);
            let mut senders = Vec::new();
            for id in 10..18 {
                let (tx, rx, _) = station();
                senders.push(tx);
                assert!(session.0.retired.push((id, rx)).is_ok());
            }
            drop(slot); // Simulates the native thread destroying the callback.
            assert_eq!(session.0.retired.len(), 8);
            assert!(
                !control_a.is_stopped(),
                "active must not drop on the native thread"
            );
            assert!(
                !control_b.is_stopped(),
                "pending must survive native teardown"
            );
            assert_eq!(session.0.teardown_retired.pop().unwrap().0, 1);
            assert!(control_a.is_stopped());
            let returned = if dequeued {
                &session.0.unapplied_return
            } else {
                &session.0.incoming
            };
            let (id, _rx) = returned.pop().unwrap();
            assert_eq!(id, 2);
            assert!(!control_b.is_stopped());
        }
    }

    #[test]
    fn bounded_swap_and_crossfade_teardown_preserve_every_receiver() {
        let (mut a, rx_a, control_a) = station();
        let (mut b, rx_b, control_b) = station();
        let session = MonitorSessionHandle::default();
        let mut slot = MonitorCallbackSlot::new(session.clone(), (1, rx_a), 1000, 1);
        let now = Instant::now();
        a.publish(0, now, &[0.25; 150]);
        b.publish(0, now, &[0.75; 150]);
        slot.fill(&mut [0.0; 25]);
        assert!(session.try_swap(2, rx_b).is_ok());
        slot.fill(&mut [0.0; 5]); // Half of a 10 ms crossfade.
        assert_eq!(session.applied_id(), 2);
        let (tx_c, rx_c, control_c) = station();
        assert!(session.try_swap(3, rx_c).is_ok());
        slot.fill(&mut [0.0; 1]); // Leave receiver 3 in pending, not applied.
        assert_eq!(session.applied_id(), 2);
        let mut senders = vec![tx_c];
        for id in 4..=7 {
            let (tx, rx, _) = station();
            senders.push(tx);
            assert!(session.try_swap(id, rx).is_ok());
        }
        let (_rejected_tx, rejected_rx, rejected_control) = station();
        let rejected_rx = session
            .try_swap(8, rejected_rx)
            .err()
            .expect("incoming queue full");
        assert!(!rejected_control.is_stopped());
        for id in 20..28 {
            let (tx, rx, _) = station();
            senders.push(tx);
            assert!(session.0.retired.push((id, rx)).is_ok());
        }
        slot.fill(&mut [0.0; 1]);
        assert_eq!(
            session.0.incoming.len(),
            4,
            "no pop while retirement is full"
        );
        drop(slot);
        assert!(!control_a.is_stopped() && !control_b.is_stopped() && !control_c.is_stopped());
        assert_eq!(session.0.teardown_retired.len(), 2);
        assert_eq!(session.0.unapplied_return.pop().unwrap().0, 3);
        assert_eq!(session.0.retired.len(), 8);
        drop(rejected_rx);
        assert!(rejected_control.is_stopped());
    }

    #[test]
    fn large_callbacks_use_bounded_stereo_crossfade_scratch() {
        let make_station = || {
            crate::capture_worker::live_monitor_channel_with_options(
                48_000, 1, 0, 0.0, 1500, 120, 20,
            )
            .unwrap()
        };
        let (mut a, rx_a, _) = make_station();
        let (mut b, rx_b, _) = make_station();
        let session = MonitorSessionHandle::default();
        let mut slot = MonitorCallbackSlot::new(session.clone(), (1, rx_a), 48_000, 2);
        let now = Instant::now();
        for start in [0, 3840, 7680] {
            a.publish(start, now, &[0.25; 3840]);
            b.publish(start, now, &[0.75; 3840]);
        }
        let mut out = vec![0.0; 5000 * 2];
        slot.fill(&mut out);
        assert_eq!(out[4999 * 2..], [0.25, 0.25]);
        assert!(session.try_swap(2, rx_b).is_ok());
        slot.fill(&mut out);
        assert_eq!(out[..2], [0.25, 0.25]);
        assert!(out[479 * 2..].iter().all(|&sample| sample == 0.75));
    }

    #[test]
    fn swaps_bind_the_native_rate_even_if_queued_before_output_opens() {
        let (_a, rx_a, _) = station();
        let session = MonitorSessionHandle::default();
        let station_at_51200 = || {
            crate::capture_worker::live_monitor_channel_with_options(
                51_200, 1, 0, 0.0, 1500, 120, 0,
            )
            .unwrap()
        };
        let prime = |tx: &mut crate::capture_worker::LiveMonitorSender| {
            let now = Instant::now();
            let input: Vec<f32> = (0..7680).map(|frame| frame as f32 / 16_384.0).collect();
            tx.publish(0, now, &input[..3840]);
            tx.publish(3840, now, &input[3840..]);
        };
        let (mut b, rx_b, _) = station_at_51200();
        prime(&mut b);
        assert!(session.try_swap(2, rx_b).is_ok());
        let mut slot = MonitorCallbackSlot::new(session.clone(), (1, rx_a), 48_000, 1);
        let mut out = [0.0; 480];
        slot.fill(&mut out);
        let expected = 160.0 / 16_384.0; // output frame 150 corresponds to source frame 160
        assert!((out[150] - expected).abs() < 1e-6);
        assert_eq!(session.applied_id(), 2);
        let (mut c, rx_c, _) = station_at_51200();
        prime(&mut c);
        b.stop();
        assert!(session.try_swap(3, rx_c).is_ok());
        slot.fill(&mut out);
        assert!((out[150] - expected).abs() < 1e-6);
        assert_eq!(session.applied_id(), 3);
    }

    #[test]
    fn oversized_startup_trims_backlog_only_to_the_full_callback_watermark() {
        let (mut tx, rx, control) = crate::capture_worker::live_monitor_channel_with_options(
            48_000, 1, 0, 0.0, 1500, 120, 0,
        )
        .unwrap();
        let session = MonitorSessionHandle::default();
        let mut slot = MonitorCallbackSlot::new(session.clone(), (1, rx), 48_000, 1);
        let now = Instant::now();
        let old = now - Duration::from_millis(600);
        tx.publish(0, old, &[0.25; 3840]);
        tx.publish(3840, old, &[0.25; 1920]);
        tx.publish(5760, now, &[0.25; 2400]);
        let mut out = vec![9.0; 7680];
        slot.fill(&mut out);
        assert_eq!(control.snapshot().underruns, 0);
        assert!(out.iter().all(|&sample| sample == 0.25));
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Call {
        Prepare,
        Build,
        Play { has_input: bool },
        Pause,
        Drop,
    }

    struct TestBackend {
        calls: mpsc::Sender<Call>,
        prepare: fn(&OutputRoute, u32) -> Result<(), String>,
        permit: Option<WasapiMonitorPermit>,
        rendered: Option<mpsc::Sender<(Instant, Vec<f32>)>>,
    }

    impl MonitorBackend for TestBackend {
        type Prepared = ();
        type Stream = TestStream;

        fn prepare(&self, route: &OutputRoute, input_rate: u32) -> Result<(), String> {
            self.calls.send(Call::Prepare).unwrap();
            (self.prepare)(route, input_rate)
        }

        fn format(&self, _: &()) -> (u32, usize) {
            (48_000, 2)
        }

        fn build_output_stream(
            &self,
            _prepared: &(),
            slot: MonitorCallbackSlot,
            control: &LiveMonitorControl,
            events: &Arc<OutputEvents>,
        ) -> Result<TestStream, String> {
            self.calls.send(Call::Build).unwrap();
            Ok(TestStream {
                calls: self.calls.clone(),
                control: control.clone(),
                slot: std::sync::Mutex::new(slot),
                check_permit: self.permit.is_some(),
                rendered: self.rendered.clone(),
                events: events.clone(),
            })
        }
    }

    struct TestStream {
        calls: mpsc::Sender<Call>,
        control: LiveMonitorControl,
        slot: std::sync::Mutex<MonitorCallbackSlot>,
        check_permit: bool,
        rendered: Option<mpsc::Sender<(Instant, Vec<f32>)>>,
        events: Arc<OutputEvents>,
    }

    impl StreamTrait for TestStream {
        fn play(&self) -> Result<(), cpal::Error> {
            self.calls
                .send(Call::Play {
                    has_input: self.control.has_input(),
                })
                .unwrap();
            if let Some(rendered) = &self.rendered {
                let mut samples = vec![0.0; 480 * 2];
                self.slot.lock().unwrap().fill(&mut samples);
                self.events.callback.store(true, Ordering::Release);
                rendered.send((Instant::now(), samples)).unwrap();
            }
            Ok(())
        }

        fn pause(&self) -> Result<(), cpal::Error> {
            self.calls.send(Call::Pause).unwrap();
            Ok(())
        }

        fn buffer_size(&self) -> Result<u32, cpal::Error> {
            unreachable!("the monitor does not query the stream buffer size")
        }

        fn now(&self) -> cpal::StreamInstant {
            unreachable!("the monitor does not query the stream clock")
        }
    }

    impl Drop for TestStream {
        fn drop(&mut self) {
            if self.check_permit {
                use crate::audio_process_lease::{AudioLeaseError, AudioProcessLease};
                assert!(matches!(
                    AudioProcessLease::try_acquire_wasapi_output(),
                    Err(AudioLeaseError::Busy)
                ));
            }
            let _ = self.calls.send(Call::Drop);
        }
    }

    fn wasapi_route() -> OutputRoute {
        OutputRoute::Legacy {
            host: OutputHost::Wasapi,
            device_name: "Monitor".into(),
            sample_rate: None,
        }
    }

    #[test]
    fn eager_monitor_short_circuits_stop_and_validates_output_before_first_pcm() {
        let run_without_pcm = |route, rate, stopped, wait_before_open, prepare| {
            thread::scope(|scope| {
                let (_sender, receiver, control) = live_monitor_channel(48_000, 1, 0, 0.0).unwrap();
                if stopped {
                    control.stop();
                }
                let (calls, observed) = mpsc::channel();
                let (done, result) = mpsc::channel();
                let worker_control = control.clone();
                scope.spawn(move || {
                    let backend = TestBackend {
                        calls,
                        prepare,
                        permit: None,
                        rendered: None,
                    };
                    let outcome = if wait_before_open {
                        run_wasapi_monitor_with_backend(
                            route,
                            rate,
                            receiver,
                            worker_control,
                            backend,
                            true,
                        )
                    } else {
                        run_wasapi_monitor_eager_with_backend(
                            route,
                            rate,
                            receiver,
                            worker_control,
                            backend,
                        )
                    };
                    done.send(outcome).unwrap();
                });
                let outcome = result.recv_timeout(TEST_TIMEOUT);
                control.stop(); // Release a regressed worker before the scope joins it.
                (
                    outcome.expect("monitor should return without waiting for PCM"),
                    observed.try_iter().collect::<Vec<_>>(),
                )
            })
        };

        let fake_prepare: fn(&OutputRoute, u32) -> Result<(), String> = |_, _| Ok(());
        let unavailable = OutputRoute::Unavailable("需要重新绑定".into());
        assert_eq!(
            run_without_pcm(unavailable.clone(), 48_000, true, false, fake_prepare),
            (Ok(()), vec![])
        );
        let asio = OutputRoute::Legacy {
            host: OutputHost::Asio,
            device_name: "Monitor".into(),
            sample_rate: None,
        };
        for (route, detail) in [
            (
                OutputRoute::DefaultWasapi,
                "实时监听需要指定 WASAPI 输出设备",
            ),
            (asio, "实时监听需要指定 WASAPI 输出设备"),
            (unavailable, "需要重新绑定"),
        ] {
            for wait_before_open in [true, false] {
                assert_eq!(
                    run_without_pcm(route.clone(), 48_000, false, wait_before_open, fake_prepare),
                    (Err(detail.into()), vec![])
                );
            }
        }

        // A bad client rate fails in real output preparation without opening a device.
        let prepare = |route: &OutputRoute, rate| {
            crate::playback_output::prepare_wasapi_output(route, rate).map(drop)
        };
        assert_eq!(
            run_without_pcm(wasapi_route(), 0, false, false, prepare),
            (
                Err("WASAPI 输出采样率超出支持范围".into()),
                vec![Call::Prepare]
            )
        );
    }

    #[test]
    fn eager_monitor_opens_before_pcm_then_plays_pauses_and_drops() {
        assert_eager_monitor_lifecycle(true);
    }

    #[test]
    fn eager_monitor_stop_after_open_without_pcm_only_drops() {
        assert_eager_monitor_lifecycle(false);
    }

    fn assert_eager_monitor_lifecycle(send_pcm: bool) {
        thread::scope(|scope| {
            // The sender stops the tap on assertion failure before the scope joins.
            let (mut sender, receiver, control) = live_monitor_channel(48_000, 1, 0, 0.0).unwrap();
            let (calls, observed) = mpsc::channel();
            let backend = TestBackend {
                calls,
                prepare: |_, _| Ok(()),
                permit: None,
                rendered: None,
            };
            let worker_control = control.clone();
            let worker = scope.spawn(move || {
                run_wasapi_monitor_eager_with_backend(
                    wasapi_route(),
                    48_000,
                    receiver,
                    worker_control,
                    backend,
                )
            });

            assert_eq!(observed.recv_timeout(TEST_TIMEOUT), Ok(Call::Prepare));
            assert_eq!(observed.recv_timeout(TEST_TIMEOUT), Ok(Call::Build));
            assert!(!control.has_input());
            assert_eq!(
                observed.recv_timeout(Duration::from_millis(50)),
                Err(mpsc::RecvTimeoutError::Timeout),
                "an opened stream must stay inactive without PCM"
            );

            if send_pcm {
                sender.publish(0, Instant::now(), &[0.25; 240]); // One complete packet at 48 kHz.
                assert!(control.has_input());
                assert_eq!(
                    observed.recv_timeout(TEST_TIMEOUT),
                    Ok(Call::Play { has_input: true })
                );
            }
            control.stop();
            if send_pcm {
                assert_eq!(observed.recv_timeout(TEST_TIMEOUT), Ok(Call::Pause));
            }
            assert_eq!(observed.recv_timeout(TEST_TIMEOUT), Ok(Call::Drop));
            assert_eq!(worker.join().unwrap(), Ok(()));
            assert_eq!(observed.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        });
    }

    #[test]
    fn native_monitor_permit_outlives_stream_drop() {
        use crate::audio_process_lease::AudioProcessLease;
        let input = AudioProcessLease::try_acquire_capture().unwrap();
        let permit = input.try_share_wasapi_monitor().unwrap();
        let (_sender, receiver, control) = live_monitor_channel(48_000, 1, 0, 0.0).unwrap();
        thread::scope(|scope| {
            let (calls, observed) = mpsc::channel();
            let worker_control = control.clone();
            let worker = scope.spawn(move || {
                run_wasapi_monitor_eager_with_backend(
                    wasapi_route(),
                    48_000,
                    receiver,
                    worker_control,
                    TestBackend {
                        calls,
                        prepare: |_, _| Ok(()),
                        permit: Some(permit),
                        rendered: None,
                    },
                )
            });
            let _ = observed.recv_timeout(TEST_TIMEOUT);
            let built = observed.recv_timeout(TEST_TIMEOUT);
            control.stop();
            assert_eq!(built, Ok(Call::Build));
            assert_eq!(observed.recv_timeout(TEST_TIMEOUT), Ok(Call::Drop));
            assert_eq!(worker.join().unwrap(), Ok(()));
        });
        assert!(AudioProcessLease::try_acquire_wasapi_output().is_ok());
    }

    #[test]
    fn standalone_monitor_exits_after_playing_nonempty_graceful_eof() {
        for wait_before_open in [true, false] {
            assert_standalone_eof_lifecycle(wait_before_open, false);
        }
    }

    #[test]
    fn standalone_monitor_can_cancel_during_the_native_tail() {
        for wait_before_open in [true, false] {
            assert_standalone_eof_lifecycle(wait_before_open, true);
        }
    }

    fn assert_standalone_eof_lifecycle(wait_before_open: bool, cancel: bool) {
        use crate::audio_process_lease::{AudioLeaseError, AudioProcessLease};
        let input = AudioProcessLease::try_acquire_capture().unwrap();
        let permit = input.try_share_wasapi_monitor().unwrap();
        let (mut sender, receiver, control) = live_monitor_channel(48_000, 1, 0, 0.0).unwrap();
        sender.publish(0, Instant::now(), &[0.25; 128]);
        sender.finish_gracefully();
        thread::scope(|scope| {
            let (calls, observed) = mpsc::channel();
            let (rendered, pcm) = mpsc::channel();
            let (finished, result) = mpsc::channel();
            let worker_control = control.clone();
            let worker = scope.spawn(move || {
                let outcome = run_wasapi_monitor_with_backend(
                    wasapi_route(),
                    48_000,
                    receiver,
                    worker_control,
                    TestBackend {
                        calls,
                        prepare: |_, _| Ok(()),
                        permit: Some(permit),
                        rendered: Some(rendered),
                    },
                    wait_before_open,
                );
                finished.send((Instant::now(), outcome)).unwrap();
            });
            let played = pcm.recv_timeout(TEST_TIMEOUT);
            let held_during_tail = matches!(
                AudioProcessLease::try_acquire_wasapi_output(),
                Err(AudioLeaseError::Busy)
            );
            if cancel {
                control.stop();
            }
            let outcome = result.recv_timeout(if cancel {
                Duration::from_millis(65)
            } else {
                Duration::from_millis(750)
            });
            control.stop(); // Unblock a regressed runner before the scoped join, even after graceful EOF.
            worker.join().unwrap();
            let (rendered_at, played) = played.unwrap();
            assert!(played[..128 * 2].iter().any(|&sample| sample != 0.0));
            assert!(control.is_software_drained());
            assert!(held_during_tail);
            let (finished_at, outcome) =
                outcome.expect("standalone runner must return without a cleanup stop");
            assert_eq!(outcome, Ok(()));
            if !cancel {
                assert!(finished_at.duration_since(rendered_at) >= Duration::from_millis(80));
            }
            assert_eq!(
                observed.try_iter().collect::<Vec<_>>(),
                [
                    Call::Prepare,
                    Call::Build,
                    Call::Play { has_input: true },
                    Call::Pause,
                    Call::Drop
                ]
            );
        });
        assert!(AudioProcessLease::try_acquire_wasapi_output().is_ok());
    }

    #[test]
    fn native_tail_is_at_least_one_granted_buffer_at_the_client_rate() {
        let mut diagnostics = OutputDiagnosticsSnapshot {
            granted_buffer_frames: 2880,
            period_frames: 480,
            mix_sample_rate: 44_100,
            client_sample_rate: 48_000,
            autoconvert_used: true,
            callbacks: 0,
            render_glitches: 0,
            max_frames_requested: 0,
            priority_fallback_warned: false,
        };
        assert_eq!(native_playout_tail(None), Duration::from_millis(80));
        assert_eq!(
            native_playout_tail(Some(diagnostics)),
            Duration::from_millis(80)
        );
        diagnostics.granted_buffer_frames = 5760;
        assert_eq!(
            native_playout_tail(Some(diagnostics)),
            Duration::from_millis(120)
        );
    }

    #[test]
    fn monitor_requires_an_explicit_wasapi_route() {
        for host in [OutputHost::Wasapi, OutputHost::Asio] {
            let bound = OutputRoute::Bound(OutputEndpoint {
                host,
                device_id: "endpoint".into(),
                device_name: "Monitor".into(),
                sample_rate: 44_100,
            });
            let legacy = OutputRoute::Legacy {
                host,
                device_name: "Monitor".into(),
                sample_rate: None,
            };
            for route in [bound, legacy] {
                assert_eq!(
                    require_explicit_wasapi(&route).is_ok(),
                    host == OutputHost::Wasapi
                );
            }
        }
        assert!(require_explicit_wasapi(&OutputRoute::DefaultWasapi).is_err());
        assert_eq!(
            require_explicit_wasapi(&OutputRoute::Unavailable("需要重新绑定".into())),
            Err("需要重新绑定".into())
        );
    }

    #[test]
    fn cancellation_releases_first_input_gate_without_pcm() {
        let (_sender, _receiver, control) = live_monitor_channel(48_000, 1, 0, 0.0).unwrap();
        assert!(!control.has_input());
        control.stop();
        assert!(!wait_for_input(&control, &OutputEvents::default()));
    }

    #[test]
    fn valid_output_periods_extend_deadline_and_stalls_fail() {
        let events = OutputEvents::default();
        let start = Instant::now();
        let mut last = start;
        let next = start + CALLBACK_TIMEOUT;
        events.callback.store(true, Ordering::Release);
        assert_eq!(events.still_running(false, next, &mut last), Ok(true));
        assert_eq!(last, next);
        assert!(events
            .still_running(false, next + CALLBACK_TIMEOUT, &mut last)
            .is_err());
    }

    #[test]
    fn native_fault_stays_visible_after_logical_stop() {
        let events = OutputEvents::default();
        let mut last = Instant::now();
        let now = last + CALLBACK_TIMEOUT;
        assert_eq!(events.still_running(true, now, &mut last), Ok(false));
        assert!(events.record_fault(&cpal::ErrorKind::StreamInvalidated.into()));
        assert!(events.still_running(true, now, &mut last).is_err());
    }

    #[test]
    fn realtime_priority_notices_leave_the_stream_active() {
        let events = OutputEvents::default();
        assert!(!events.record_fault(&cpal::ErrorKind::RealtimeDenied.into()));
        assert!(!events.record_fault(&cpal::Error::with_message(
            cpal::ErrorKind::BackendError,
            "Failed to promote audio thread to real-time priority: Access is denied.",
        )));
        assert!(events.check_fault().is_ok());
        assert!(events.record_fault(&cpal::Error::with_message(
            cpal::ErrorKind::BackendError,
            "Failed to wait for audio event",
        )));
    }
}
