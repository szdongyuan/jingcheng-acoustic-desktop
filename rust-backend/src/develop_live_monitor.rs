//! Best-effort, switchable live audio monitoring for develop captures.
//!
//! Each capture window publishes raw multi-channel PCM directly from the
//! resident source fanout into a bounded PCM ring. One background manager
//! owns the WASAPI session and hands off between overlapping or successive
//! triggers without blocking capture or recording storage.

use std::collections::BTreeMap;
use std::ops::Bound::{Excluded, Unbounded};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::output_diagnostics::OutputDiagnosticsSnapshot;
use jingchen_backend::audio_output::{OutputEndpoint, OutputHost, OutputRoute};
use jingchen_backend::audio_process_lease::WasapiMonitorPermit;
use jingchen_backend::capture_worker::{
    live_monitor_channel_with_options, LiveMonitorControl, LiveMonitorReceiver, LiveMonitorSender,
};
use jingchen_backend::live_monitor_output::{
    native_playout_tail, run_wasapi_monitor_session, MonitorSessionHandle,
};
use serde_json::{json, Value};

use crate::auth;
use crate::develop_capture_plan::CapturePlan;

const MONITOR_CAPACITY_MS: usize = 1500;
const MONITOR_PREBUFFER_MS: usize = 120;
const MONITOR_FADE_IN_MS: usize = 20;
const REUSE_GRACE_WINDOW: Duration = Duration::from_millis(250);
const SESSION_POLL: Duration = Duration::from_millis(5);
const PERMIT_RETRY_BUDGET: Duration = Duration::from_millis(500);
const PERMIT_RETRY_POLL: Duration = Duration::from_millis(10);

type PermitFn = Box<dyn FnMut() -> Result<Option<WasapiMonitorPermit>, String> + Send>;
type OutputRunner = Arc<
    dyn Fn(
            OutputRoute,
            u32,
            (u64, LiveMonitorReceiver),
            LiveMonitorControl,
            Option<WasapiMonitorPermit>,
            MonitorSessionHandle,
        ) -> Result<(), String>
        + Send
        + Sync,
>;

#[derive(Clone, Debug, PartialEq)]
struct MonitorSettings {
    route: OutputRoute,
    output_device: String,
    source_channel: u16,
    gain_db: f64,
}

pub(crate) struct WindowMonitor {
    pub(crate) sender: LiveMonitorSender,
    pub(crate) source_channel: u16,
}

#[derive(Clone, Default)]
struct Counters {
    published_frames: u64,
    played_frames: u64,
    non_silent_frames: u64,
    dropped_frames: u64,
    underruns: u64,
    discontinuities: u64,
}

impl Counters {
    fn from_control(control: &LiveMonitorControl) -> Self {
        let snap = control.snapshot();
        Self {
            published_frames: control.published_frames(),
            played_frames: snap.rendered_frames,
            non_silent_frames: snap.non_silent_frames,
            dropped_frames: snap.dropped_frames,
            underruns: snap.underruns,
            discontinuities: control.discontinuities(),
        }
    }

    fn accumulate(&mut self, other: &Self) {
        self.published_frames = self.published_frames.saturating_add(other.published_frames);
        self.played_frames = self.played_frames.saturating_add(other.played_frames);
        self.non_silent_frames = self
            .non_silent_frames
            .saturating_add(other.non_silent_frames);
        self.dropped_frames = self.dropped_frames.saturating_add(other.dropped_frames);
        self.underruns = self.underruns.saturating_add(other.underruns);
        self.discontinuities = self.discontinuities.saturating_add(other.discontinuities);
    }
}

struct RunSlot {
    id: u64,
    run_id: String,
    config_id: i64,
    output_device: String,
    source_channel: usize,
    gain_db: f64,
    disabled: bool,
    control: LiveMonitorControl,
}

#[derive(Default)]
struct TelemetryState {
    accepted_id: u64,
    enabled: bool,
    live: BTreeMap<u64, RunSlot>,
    last: Option<RunSlot>,
    totals: Counters,
    last_error: Option<String>,
    diagnostics: Option<OutputDiagnosticsSnapshot>,
}

impl TelemetryState {
    fn accept(&mut self, run: RunSlot) {
        self.accepted_id = run.id;
        self.enabled = true;
        self.last_error = None;
        self.last = None;
        self.live.insert(run.id, run);
    }

    fn finish(&mut self, id: u64) {
        if let Some(run) = self.live.remove(&id) {
            self.totals
                .accumulate(&Counters::from_control(&run.control));
            if !run.disabled && self.last.as_ref().is_none_or(|last| last.id < id) {
                self.last = Some(run);
            }
        }
    }

    fn disable_config(&mut self, config_id: i64, error: Option<String>) {
        for slot in self
            .live
            .values_mut()
            .filter(|slot| slot.config_id == config_id)
        {
            slot.disabled = true;
            slot.control.stop();
        }
        if self
            .last
            .as_ref()
            .is_some_and(|run| run.config_id == config_id)
        {
            self.last = None;
        }
        if self.current().is_none() {
            self.enabled = error.is_some();
            self.last_error = error;
        } else if error.is_some() {
            self.last_error = error;
        }
    }

    fn current(&self) -> Option<&RunSlot> {
        self.live.values().rev().find(|slot| !slot.disabled)
    }
}

struct MonitorRequest {
    run: RunSlot,
    route: OutputRoute,
    input_rate: u32,
    receiver: LiveMonitorReceiver,
    share_permit: PermitFn,
}

enum Command {
    Start(MonitorRequest),
    FinishRun(String),
    DisableConfig {
        config_id: i64,
        error: Option<String>,
    },
    ReleaseIdleGrace,
    StopAll,
    Shutdown,
}

struct StreamTap {
    control: LiveMonitorControl,
    // Needed only until the callback acknowledges the takeover. On fault it
    // acquires a new permit after the previous stream has been joined.
    retry_permit: Option<PermitFn>,
}

struct ActiveWorker {
    route: OutputRoute,
    input_rate: u32,
    session: MonitorSessionHandle,
    taps: BTreeMap<u64, StreamTap>,
    current_id: u64,
    eof_observed_at: Option<Instant>,
    native_tail_end: Option<Instant>,
    join: JoinHandle<Result<(), String>>,
}

/// Manages single-stream WASAPI shared monitoring across concurrent or
/// back-to-back develop capture windows without blocking audio ingestion.
pub(crate) struct DevelopLiveMonitor {
    next_id: AtomicU64,
    state: Mutex<ManagerState>,
    telemetry: Arc<Mutex<TelemetryState>>,
    runner: OutputRunner,
}

#[derive(Default)]
struct ManagerState {
    commands: Option<Sender<Command>>,
    worker: Option<JoinHandle<()>>,
}

impl Default for DevelopLiveMonitor {
    fn default() -> Self {
        Self::with_runner(Arc::new(
            |route, rate, initial, control, permit, session| {
                let permit = permit.ok_or_else(|| "实时监听缺少 WASAPI 输出许可".to_owned())?;
                run_wasapi_monitor_session(route, rate, initial, control, permit, session)
            },
        ))
    }
}

impl DevelopLiveMonitor {
    pub(crate) fn with_runner(runner: OutputRunner) -> Self {
        Self {
            next_id: AtomicU64::new(0),
            state: Mutex::new(ManagerState::default()),
            telemetry: Arc::new(Mutex::new(TelemetryState::default())),
            runner,
        }
    }

    pub(crate) fn reserve_start_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    #[cfg(test)]
    pub(crate) fn start_for_window(
        &self,
        run_id: &str,
        config_id: i64,
        plan: &CapturePlan,
        input_rate: u32,
        input_channels: u16,
        share_permit: impl FnMut() -> Result<Option<WasapiMonitorPermit>, String> + Send + 'static,
    ) -> Option<LiveMonitorSender> {
        self.start_for_window_with_id(
            self.reserve_start_id(),
            run_id,
            config_id,
            plan,
            input_rate,
            input_channels,
            share_permit,
        ).map(|monitor| monitor.sender)
    }

    pub(crate) fn start_for_window_with_id(
        &self,
        monitor_order: u64,
        run_id: &str,
        config_id: i64,
        plan: &CapturePlan,
        input_rate: u32,
        input_channels: u16,
        share_permit: impl FnMut() -> Result<Option<WasapiMonitorPermit>, String> + Send + 'static,
    ) -> Option<WindowMonitor> {
        let machine = auth::device_binding_fingerprint().ok();
        let settings = match parse_settings(plan, input_channels, machine.as_deref()) {
            Ok(Some(settings)) => settings,
            Ok(None) => {
                self.send_command(Command::DisableConfig {
                    config_id,
                    error: None,
                });
                return None;
            }
            Err(reason) => {
                self.send_command(Command::DisableConfig {
                    config_id,
                    error: Some(reason),
                });
                return None;
            }
        };

        let (sender, receiver, control) = match live_monitor_channel_with_options(
            input_rate,
            usize::from(input_channels),
            usize::from(settings.source_channel),
            settings.gain_db,
            MONITOR_CAPACITY_MS,
            MONITOR_PREBUFFER_MS,
            MONITOR_FADE_IN_MS,
        ) {
            Ok(parts) => parts,
            Err(error) => {
                self.send_command(Command::DisableConfig {
                    config_id,
                    error: Some(error),
                });
                return None;
            }
        };

        self.send_command(Command::Start(MonitorRequest {
            run: RunSlot {
                id: monitor_order,
                run_id: run_id.to_owned(),
                config_id,
                output_device: settings.output_device,
                source_channel: usize::from(settings.source_channel),
                gain_db: settings.gain_db,
                disabled: false,
                control,
            },
            route: settings.route,
            input_rate,
            receiver,
            share_permit: Box::new(share_permit),
        }));
        Some(WindowMonitor { sender, source_channel: settings.source_channel })
    }

    pub(crate) fn release_idle_grace(&self) {
        self.send_command(Command::ReleaseIdleGrace);
    }

    pub(crate) fn finish_run(&self, run_id: &str) {
        self.send_command(Command::FinishRun(run_id.to_owned()));
    }

    pub(crate) fn stop_all(&self) {
        if let Ok(telemetry) = self.telemetry.lock() {
            for slot in telemetry.live.values() {
                slot.control.stop();
            }
        }
        self.send_command(Command::StopAll);
    }

    pub(crate) fn is_active(&self) -> bool {
        self.telemetry
            .lock()
            .is_ok_and(|state| !state.live.is_empty())
    }

    pub(crate) fn shutdown(&self) {
        self.stop_all();
        let worker = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(commands) = state.commands.take() {
                let _ = commands.send(Command::Shutdown);
            }
            state.worker.take()
        };
        if let Some(worker) = worker {
            let _ = worker.join();
        }
    }

    pub(crate) fn snapshot(&self) -> Value {
        let telemetry = self
            .telemetry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut sum = telemetry.totals.clone();
        for slot in telemetry.live.values() {
            sum.accumulate(&Counters::from_control(&slot.control));
        }
        let active = telemetry.current();
        let current = active.or(telemetry.last.as_ref());
        let diagnostics = telemetry.diagnostics;
        json!({
            "enabled": telemetry.enabled,
            "active": active.is_some(),
            "run_id": current.map(|slot| slot.run_id.as_str()),
            "config_id": current.map(|slot| slot.config_id.to_string()),
            "output_device": current.map(|slot| slot.output_device.as_str()),
            "source_channel": current.map(|slot| slot.source_channel),
            "gain_db": current.map(|slot| slot.gain_db),
            "published_frames": sum.published_frames,
            "played_frames": sum.played_frames,
            "non_silent_frames": sum.non_silent_frames,
            "dropped_frames": sum.dropped_frames,
            "underruns": sum.underruns,
            "discontinuities": sum.discontinuities,
            "error": telemetry.last_error,
            "wasapi_buffer_frames": diagnostics.map(|d| d.granted_buffer_frames),
            "wasapi_period_frames": diagnostics.map(|d| d.period_frames),
            "wasapi_mix_rate": diagnostics.map(|d| d.mix_sample_rate),
            "wasapi_autoconvert": diagnostics.map(|d| d.autoconvert_used),
            "wasapi_render_glitches": diagnostics.map(|d| d.render_glitches),
            "wasapi_priority_warned": diagnostics.map(|d| d.priority_fallback_warned),
        })
    }

    fn send_command(&self, command: Command) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let needs_spawn = state
            .worker
            .as_ref()
            .is_none_or(|worker| worker.is_finished())
            || state.commands.is_none();
        if needs_spawn && !matches!(&command, Command::Start(_) | Command::DisableConfig { .. }) {
            return;
        }
        if needs_spawn {
            let (tx, rx) = mpsc::channel();
            let telemetry = Arc::clone(&self.telemetry);
            let runner = Arc::clone(&self.runner);
            match thread::Builder::new()
                .name("develop-live-monitor-mgr".into())
                .spawn(move || manager_loop(rx, telemetry, runner))
            {
                Ok(worker) => {
                    state.worker = Some(worker);
                    state.commands = Some(tx);
                }
                Err(error) => {
                    let mut telemetry = self
                        .telemetry
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    telemetry.enabled = true;
                    telemetry.last_error = Some(format!("无法启动监听管理线程：{error}"));
                    return;
                }
            }
        }
        if let Some(commands) = &state.commands {
            if commands.send(command).is_err() {
                state.commands = None;
                self.telemetry
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .last_error = Some("监听管理线程已退出".into());
            }
        }
    }
}

impl Drop for DevelopLiveMonitor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn manager_loop(
    commands: Receiver<Command>,
    telemetry: Arc<Mutex<TelemetryState>>,
    runner: OutputRunner,
) {
    let mut active: Option<ActiveWorker> = None;
    let state = || {
        telemetry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    loop {
        let command = if active.is_some() {
            match commands.recv_timeout(SESSION_POLL) {
                Ok(command) => Some(command),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => Some(Command::Shutdown),
            }
        } else {
            Some(commands.recv().unwrap_or(Command::Shutdown))
        };
        let release_idle_grace = matches!(&command, Some(Command::ReleaseIdleGrace));
        match command {
            Some(Command::Start(MonitorRequest {
                run,
                route,
                input_rate,
                mut receiver,
                share_permit,
            })) => {
                let id = run.id;
                if run.control.is_stopped() || id <= state().accepted_id {
                    continue; // Dropping the stale receiver stops only this request.
                }
                let control = run.control.clone();
                if let Some(worker) = active.as_mut().filter(|worker| {
                    !worker.join.is_finished()
                        && worker.route == route
                        && worker.input_rate == input_rate
                }) {
                    match worker.session.try_swap(id, receiver) {
                        Ok(()) => {
                            worker.taps.insert(
                                id,
                                StreamTap {
                                    control,
                                    retry_permit: Some(share_permit),
                                },
                            );
                            state().accept(run);
                            continue;
                        }
                        Err(returned) => receiver = returned,
                    }
                }
                if let Some(worker) = active.take() {
                    worker.finish(&telemetry, &runner, false);
                }
                {
                    let mut telemetry = state();
                    telemetry.accept(run);
                    telemetry.diagnostics = None;
                }
                active = start_worker(
                    route,
                    input_rate,
                    (id, receiver),
                    control,
                    share_permit,
                    &telemetry,
                    &runner,
                );
            }
            Some(Command::DisableConfig { config_id, error }) => {
                state().disable_config(config_id, error)
            }
            Some(Command::FinishRun(run_id)) => {
                // Writer settlement is only a wakeup. EOF and cancellation
                // come from the source, not the lifetime of the writer guard.
                if !state().live.values().any(|run| run.run_id == run_id) {
                    continue;
                }
            }
            Some(Command::StopAll | Command::Shutdown) => {
                if let Some(worker) = active.take() {
                    worker.finish(&telemetry, &runner, false);
                }
                if matches!(command, Some(Command::Shutdown)) {
                    break;
                }
            }
            Some(Command::ReleaseIdleGrace) | None => {}
        }
        if let Some(worker) = active.as_mut() {
            if worker.join.is_finished() {
                active = active.take().unwrap().finish(&telemetry, &runner, true);
            } else if worker.poll(&telemetry, release_idle_grace) {
                active.take().unwrap().finish(&telemetry, &runner, false);
            }
        }
    }
}

fn start_worker(
    route: OutputRoute,
    input_rate: u32,
    initial: (u64, LiveMonitorReceiver),
    control: LiveMonitorControl,
    share_permit: PermitFn,
    telemetry: &Mutex<TelemetryState>,
    runner: &OutputRunner,
) -> Option<ActiveWorker> {
    let id = initial.0;
    let start = || {
        let permit = acquire_permit_with_retry(share_permit, &control)
            .map_err(|error| (!control.is_stopped()).then_some(error))?;
        let worker_control = control.clone();
        let session = MonitorSessionHandle::default();
        let worker_session = session.clone();
        let output_route = route.clone();
        let runner = Arc::clone(runner);
        let join = thread::Builder::new()
            .name("develop-live-monitor".into())
            .spawn(move || {
                runner(
                    output_route,
                    input_rate,
                    initial,
                    worker_control,
                    permit,
                    worker_session,
                )
            })
            .map_err(|error| Some(format!("无法启动监听输出线程：{error}")))?;
        Ok::<_, Option<String>>((join, session))
    };
    match start() {
        Ok((join, session)) => Some(ActiveWorker {
            route,
            input_rate,
            session,
            join,
            current_id: id,
            taps: BTreeMap::from([(
                id,
                StreamTap {
                    control,
                    retry_permit: None,
                },
            )]),
            eof_observed_at: None,
            native_tail_end: None,
        }),
        Err(error) => {
            let mut telemetry = telemetry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            telemetry.finish(id);
            if error.is_some() {
                telemetry.last_error = error;
            }
            None
        }
    }
}

fn acquire_permit_with_retry(
    mut share_permit: PermitFn,
    control: &LiveMonitorControl,
) -> Result<Option<WasapiMonitorPermit>, String> {
    let deadline = Instant::now() + PERMIT_RETRY_BUDGET;
    loop {
        if control.is_stopped() {
            return Err("实时监听已停止".into());
        }
        match share_permit() {
            Ok(permit) => return Ok(permit),
            Err(error) => {
                if Instant::now() >= deadline {
                    return Err(error);
                }
                thread::sleep(PERMIT_RETRY_POLL);
            }
        }
    }
}

impl ActiveWorker {
    /// Drain runtime retirements on the manager, not on the native render thread.
    fn poll(&mut self, telemetry: &Mutex<TelemetryState>, release_idle_grace: bool) -> bool {
        let diagnostics = self.session.diagnostics();
        {
            let mut state = telemetry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.diagnostics = diagnostics;
            while let Some((id, receiver)) = self.session.pop_retired() {
                drop(receiver);
                self.taps.remove(&id);
                state.finish(id);
            }
        }
        let applied_id = self.session.applied_id().max(self.current_id);
        if self.current_id != applied_id {
            self.current_id = applied_id;
            self.eof_observed_at = None;
            self.native_tail_end = None;
            self.taps
                .get_mut(&applied_id)
                .expect("acknowledged monitor tap")
                .retry_permit = None;
        }
        let control = &self.taps[&applied_id].control;
        let should_close = if control.is_stopped() {
            true
        } else if control.is_sender_finished() {
            let now = Instant::now();
            let grace_end = *self.eof_observed_at.get_or_insert(now) + REUSE_GRACE_WINDOW;
            let playout_finished = control.is_software_drained()
                && now
                    >= *self.native_tail_end.get_or_insert_with(|| {
                        (now + native_playout_tail(diagnostics)).min(grace_end)
                    });
            now >= grace_end || (release_idle_grace && playout_finished)
        } else {
            false
        };
        // A pending tap delays teardown, not the applied tap's EOF clock.
        should_close
            && !self
                .taps
                .range((Excluded(applied_id), Unbounded))
                .any(|(_, tap)| !tap.control.is_stopped())
    }

    fn finish(
        mut self,
        telemetry: &Mutex<TelemetryState>,
        runner: &OutputRunner,
        recover: bool,
    ) -> Option<Self> {
        self.session.stop();
        if !recover {
            for tap in self.taps.values() {
                tap.control.stop();
            }
        }
        let outcome = self
            .join
            .join()
            .unwrap_or_else(|_| Err("监听输出线程异常结束".into()));
        let applied_id = self.session.applied_id().max(self.current_id);
        let newest = self
            .session
            .returned_after_join()
            .filter(|(id, _)| {
                recover
                    && *id > applied_id
                    && self
                        .taps
                        .get(id)
                        .is_some_and(|tap| !tap.control.is_stopped())
            })
            .max_by_key(|(id, _)| *id);
        let takeover = newest.map(|(id, receiver)| {
            let tap = self.taps.remove(&id).expect("unapplied monitor tap");
            (id, receiver, tap)
        });
        {
            let mut state = telemetry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.diagnostics = self.session.diagnostics();
            if let Err(error) = outcome {
                state.last_error = Some(error);
            }
            for (id, tap) in self.taps {
                tap.control.stop();
                state.finish(id);
            }
        }
        takeover.and_then(|(id, receiver, tap)| {
            start_worker(
                self.route,
                self.input_rate,
                (id, receiver),
                tap.control,
                tap.retry_permit
                    .expect("unapplied takeover has a permit source"),
                telemetry,
                runner,
            )
        })
    }
}

fn parse_settings(
    plan: &CapturePlan,
    input_channels: u16,
    machine_fingerprint: Option<&str>,
) -> Result<Option<MonitorSettings>, String> {
    let config = &plan.config_snapshot["config"];
    if plan.frozen_output.is_none()
        && [
            "output_device_name",
            "output_device_hostapi",
            "output_device_samplerate",
        ]
        .into_iter()
        .all(|key| {
            config[key].is_null()
                || config[key]
                    .as_str()
                    .is_some_and(|text| text.trim().is_empty())
        })
    {
        return Ok(None);
    }
    let route =
        OutputRoute::from_snapshot(plan.frozen_output.as_ref(), config, machine_fingerprint);
    let output_device = match &route {
        OutputRoute::Unavailable(reason) => return Err(reason.clone()),
        OutputRoute::Bound(OutputEndpoint {
            host: OutputHost::Wasapi,
            device_name,
            ..
        })
        | OutputRoute::Legacy {
            host: OutputHost::Wasapi,
            device_name,
            ..
        } => device_name.clone(),
        OutputRoute::DefaultWasapi
        | OutputRoute::Bound(OutputEndpoint {
            host: OutputHost::Asio,
            ..
        })
        | OutputRoute::Legacy {
            host: OutputHost::Asio,
            ..
        } => return Err("实时监听目前仅支持指定的 WASAPI 输出设备".into()),
    };
    let source_channel = match &config["monitor_channel_index"] {
        Value::Null => plan
            .physical_columns
            .first()
            .copied()
            .ok_or_else(|| "实时监听缺少有效的输入通道".to_owned())?,
        other => other
            .as_f64()
            .filter(|v| {
                v.is_finite() && v.fract() == 0.0 && *v >= 0.0 && *v < input_channels as f64
            })
            .map(|v| v as u16)
            .ok_or_else(|| "监听通道无效或超出输入硬件范围".to_owned())?,
    };
    let gain_db = match &config["monitor_gain_db"] {
        Value::Null => 0.0,
        other => other
            .as_f64()
            .filter(|v| v.is_finite() && (-60.0..=35.0).contains(v))
            .ok_or_else(|| "监听增益必须是 -60 至 35 dB 的有限数值".to_owned())?,
    };
    Ok(Some(MonitorSettings {
        route,
        output_device,
        source_channel,
        gain_db,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::develop_managed_inputs::{
        parse_calibration_json, ManagedInputAsset, StoredEndpointDescriptor,
    };
    use jingchen_backend::wav_store::WavSpec;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn test_plan(monitor_ch: Option<u64>, gain_db: f64, output_name: Option<&str>) -> CapturePlan {
        let cal = parse_calibration_json(
            r#"{"version":1,"channels":[{"channel_index":0,"trusted":true,"channel_calibration_revision":1,"correction_db":0.0},{"channel_index":1,"trusted":true,"channel_calibration_revision":1,"correction_db":0.0},{"channel_index":2,"trusted":true,"channel_calibration_revision":1,"correction_db":0.0},{"channel_index":3,"trusted":true,"channel_calibration_revision":1,"correction_db":0.0}]}"#,
            4,
        )
        .unwrap();
        CapturePlan {
            config_id: 1,
            filter_policy: jingchen_backend::audio::CaptureFilterPolicy::disabled(),
            hardware: ManagedInputAsset {
                hardware_id: 1,
                alias: "Dongyuan".into(),
                hardware_revision: 1,
                stable_backend_uid: None,
                descriptor: StoredEndpointDescriptor {
                    device_name: "Dongyuan 6CH".into(),
                    hostapi_name: "Windows WASAPI".into(),
                    sample_rate_hz: 48000.0,
                    input_channels: 4,
                },
                calibration_revision: 1,
                calibration: cal,
                calibration_sha256: String::new(),
            },
            physical_columns: vec![0, 2],
            spec: WavSpec {
                sample_rate: 48000,
                channels: 2,
                expected_frames: 48000,
            },
            config_snapshot: json!({
                "config": {
                    "output_device_name": output_name,
                    "output_device_hostapi": output_name.map(|_| "Windows WASAPI"),
                    "output_device_samplerate": output_name.map(|_| 48000.0),
                    "monitor_channel_index": monitor_ch,
                    "monitor_gain_db": gain_db,
                }
            }),
            calibration_snapshot: json!({}),
            frozen_output: None,
            current_meter: Ok(None),
        }
    }

    const TEST_TIMEOUT: Duration = Duration::from_secs(2);

    enum Drive {
        Render(usize, Sender<Vec<f32>>),
        Fault,
    }

    struct OpenStream {
        drive: Sender<Drive>,
        session: MonitorSessionHandle,
    }

    impl OpenStream {
        fn render(&self, frames: usize) -> Vec<f32> {
            let (tx, rx) = mpsc::channel();
            self.drive.send(Drive::Render(frames, tx)).unwrap();
            rx.recv_timeout(TEST_TIMEOUT).unwrap()
        }
    }

    fn simulated_monitor() -> (DevelopLiveMonitor, Receiver<OpenStream>) {
        use jingchen_backend::live_monitor_output::MonitorCallbackSlot;
        let (opens, opened) = mpsc::channel();
        let monitor =
            DevelopLiveMonitor::with_runner(Arc::new(move |_, rate, initial, _, _, session| {
                let (drive, driven) = mpsc::channel();
                let mut slot = MonitorCallbackSlot::new(session.clone(), initial, rate, 1);
                opens
                    .send(OpenStream {
                        drive,
                        session: session.clone(),
                    })
                    .unwrap();
                loop {
                    match driven.recv_timeout(Duration::from_millis(5)) {
                        Ok(Drive::Render(frames, response)) => {
                            let mut out = vec![9.0; frames];
                            slot.fill(&mut out);
                            response.send(out).unwrap();
                        }
                        Ok(Drive::Fault) => return Err("simulated stream fault".into()),
                        Err(RecvTimeoutError::Timeout) if !session.is_stopped() => {}
                        Err(_) => return Ok(()),
                    }
                }
            }));
        (monitor, opened)
    }

    fn wait_until(mut predicate: impl FnMut() -> bool) {
        let until = Instant::now() + TEST_TIMEOUT;
        while !predicate() {
            assert!(
                Instant::now() < until,
                "monitor did not reach expected state"
            );
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn start_station(monitor: &DevelopLiveMonitor, name: &str, config: i64) -> LiveMonitorSender {
        monitor
            .start_for_window(
                name,
                config,
                &test_plan(Some(0), 0.0, Some("Speaker")),
                48_000,
                1,
                || Ok(None),
            )
            .unwrap()
    }

    fn prime_station(sender: &mut LiveMonitorSender, amplitude: f32) {
        sender.publish(0, Instant::now(), &[amplitude; 3840]);
        sender.publish(3840, Instant::now(), &[amplitude; 2880]);
    }

    #[test]
    fn overlapping_stations_keep_one_stream_and_crossfade_continuously() {
        let (monitor, opens) = simulated_monitor();
        let mut a = start_station(&monitor, "station-a", 11);
        let stream = opens.recv_timeout(TEST_TIMEOUT).unwrap();
        prime_station(&mut a, 0.25);
        assert_eq!(stream.render(960)[959], 0.25 * (959.0 / 960.0));
        let mut b = start_station(&monitor, "station-b", 22);
        wait_until(|| monitor.snapshot()["run_id"] == "station-b");
        for period in 0..9 {
            a.publish(6720 + period * 240, Instant::now(), &[0.25; 240]);
            b.publish(period * 240, Instant::now(), &[0.75; 240]);
            assert_eq!(stream.render(240), [0.25; 240]);
        }
        a.finish_gracefully();
        for period in 9..23 {
            b.publish(period * 240, Instant::now(), &[0.75; 240]);
            assert_eq!(stream.render(240), [0.25; 240]);
        }
        b.publish(5520, Instant::now(), &[0.75; 480]);
        let ramp = stream.render(480);
        assert_eq!(ramp[0], 0.25);
        assert_eq!(ramp[479], 0.75);
        assert!(ramp.windows(2).all(|p| p[0] < p[1] && p[1] - p[0] < 0.002));
        assert_eq!(stream.session.applied_id(), 2);
        assert!(opens.try_recv().is_err());
        monitor.shutdown();
    }

    #[test]
    fn fault_recovers_intact_takeover_before_and_after_callback_dequeue() {
        for dequeue in [false, true] {
            let (monitor, opens) = simulated_monitor();
            let mut a = start_station(&monitor, "station-a", 11);
            let first = opens.recv_timeout(TEST_TIMEOUT).unwrap();
            prime_station(&mut a, 0.25);
            first.render(960);
            let mut b = start_station(&monitor, "station-b", 22);
            wait_until(|| monitor.snapshot()["run_id"] == "station-b");
            if dequeue {
                assert_eq!(first.render(240), [0.25; 240]);
            }
            assert_eq!(first.session.applied_id(), 1);
            first.drive.send(Drive::Fault).unwrap();
            let recovered = opens.recv_timeout(TEST_TIMEOUT).unwrap();
            assert!(!b.is_stopped());
            prime_station(&mut b, 0.75);
            assert_eq!(recovered.render(961)[960], 0.75);
            assert_eq!(recovered.session.applied_id(), 2);
            assert_eq!(monitor.snapshot()["run_id"], "station-b");
            monitor.shutdown();
        }
    }

    #[test]
    fn obsolete_start_does_not_stop_newer_station() {
        let (monitor, opens) = simulated_monitor();
        let mut a = start_station(&monitor, "station-a", 11);
        let stream = opens.recv_timeout(TEST_TIMEOUT).unwrap();
        prime_station(&mut a, 0.25);
        stream.render(960);
        let mut b = start_station(&monitor, "station-b", 22);
        wait_until(|| monitor.snapshot()["run_id"] == "station-b");
        prime_station(&mut b, 0.75);
        assert_eq!(stream.render(480)[479], 0.75);
        assert_eq!(stream.session.applied_id(), 2);
        let (tx, receiver, control) =
            live_monitor_channel_with_options(48_000, 1, 0, 0.0, 1500, 120, 20).unwrap();
        monitor.send_command(Command::Start(MonitorRequest {
            run: RunSlot {
                id: 1,
                run_id: "delayed-a".into(),
                config_id: 11,
                output_device: "Speaker".into(),
                source_channel: 0,
                gain_db: 0.0,
                disabled: false,
                control,
            },
            route: parse_settings(&test_plan(Some(0), 0.0, Some("Speaker")), 1, None)
                .unwrap()
                .unwrap()
                .route,
            input_rate: 48_000,
            receiver,
            share_permit: Box::new(|| Ok(None)),
        }));
        wait_until(|| tx.is_stopped());
        assert!(!b.is_stopped());
        assert_eq!(stream.render(480), [0.75; 480]);
        assert!(opens.try_recv().is_err());
        assert_eq!(monitor.snapshot()["run_id"], "station-b");
        monitor.shutdown();
    }

    #[test]
    fn other_configs_disabled_invalid_and_channel_failures_preserve_active_and_pending() {
        let (monitor, opens) = simulated_monitor();
        let mut a = start_station(&monitor, "station-a", 11);
        let stream = opens.recv_timeout(TEST_TIMEOUT).unwrap();
        prime_station(&mut a, 0.25);
        stream.render(960);
        let mut next = start_station(&monitor, "station-a-next", 11);
        wait_until(|| monitor.snapshot()["run_id"] == "station-a-next");
        for (plan, rate, error) in [
            (test_plan(None, 0.0, None), 48_000, None),
            (
                test_plan(Some(12), 0.0, Some("Speaker")),
                48_000,
                Some("监听通道无效或超出输入硬件范围"),
            ),
            (
                test_plan(Some(0), 0.0, Some("Speaker")),
                0,
                Some("音频监听通道、采样率或增益无效"),
            ),
        ] {
            assert!(monitor
                .start_for_window("station-b", 22, &plan, rate, 1, || Ok(None))
                .is_none());
            if let Some(reason) = error {
                wait_until(|| monitor.snapshot()["error"] == reason);
            }
            assert_eq!(stream.render(240), [0.25; 240]);
            assert!(!next.is_stopped());
        }
        prime_station(&mut next, 0.75);
        assert_eq!(stream.render(480)[479], 0.75);
        assert!(opens.try_recv().is_err());
        monitor.shutdown();
    }

    #[test]
    fn eof_not_writer_settlement_anchors_native_tail_and_reusable_grace() {
        for reuse in [true, false] {
            let (monitor, opens) = simulated_monitor();
            let mut a = start_station(&monitor, "station-a", 11);
            let stream = opens.recv_timeout(TEST_TIMEOUT).unwrap();
            a.publish(0, Instant::now(), &[0.25; 128]);
            a.finish_gracefully();
            let eof = Instant::now();
            monitor.release_idle_grace();
            let out = stream.render(240);
            assert!(out.iter().any(|&value| value != 0.0));
            monitor.release_idle_grace();
            thread::sleep(Duration::from_millis(40));
            assert_eq!(stream.render(240), [0.0; 240]);
            thread::sleep(Duration::from_millis(175).saturating_sub(eof.elapsed()));
            assert!(monitor.is_active());
            if reuse {
                let mut b = start_station(&monitor, "station-b", 22);
                wait_until(|| monitor.snapshot()["run_id"] == "station-b");
                monitor.finish_run("station-a"); // The old writer finally settles.
                thread::sleep(Duration::from_millis(275).saturating_sub(eof.elapsed()));
                prime_station(&mut b, 0.75);
                assert_eq!(stream.render(961)[960], 0.75);
                assert!(!b.is_stopped());
                assert!(opens.try_recv().is_err());
            } else {
                monitor.release_idle_grace();
                let deadline = Instant::now() + Duration::from_millis(55);
                while monitor.is_active() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(2));
                }
                assert!(
                    !monitor.is_active(),
                    "release must close before natural EOF deadline"
                );
            }
            monitor.shutdown();
        }
    }

    #[test]
    fn canceled_unapplied_takeover_preserves_applied_eof_and_native_tail() {
        for (eof_before_takeover, release) in [(true, true), (false, true), (false, false)] {
            let (monitor, opens) = simulated_monitor();
            let mut a = start_station(&monitor, "station-a", 11);
            let stream = opens.recv_timeout(TEST_TIMEOUT).unwrap();
            prime_station(&mut a, 0.25);
            assert_eq!(stream.render(4800)[4799], 0.25);
            let start_b = || {
                let b = start_station(&monitor, "station-b", 22);
                wait_until(|| monitor.snapshot()["run_id"] == "station-b");
                b
            };
            let b = (!eof_before_takeover).then(start_b);
            let eof = Instant::now();
            a.finish_gracefully();
            assert!(stream.render(2400).iter().any(|&sample| sample != 0.0));
            assert_eq!(stream.session.applied_id(), 1, "B must not be acknowledged");
            // For release, cancel during silent grace; for natural expiry,
            // keep B pending beyond A's original deadline.
            let cancel_after = if release {
                Duration::from_millis(150)
            } else {
                Duration::from_millis(285)
            };
            thread::sleep(cancel_after.saturating_sub(eof.elapsed()));
            let b = b.unwrap_or_else(start_b);
            assert!(
                monitor.is_active(),
                "a live pending B protects the session from teardown"
            );
            drop(b);
            if release {
                monitor.release_idle_grace();
            }
            let deadline = Instant::now() + Duration::from_millis(65);
            while monitor.is_active() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(2));
            }
            assert!(!monitor.is_active(), "a canceled takeover must not restart A's deadlines (EOF before takeover: {eof_before_takeover}; explicit release: {release})");
            assert!(opens.try_recv().is_err());
        }
    }

    #[test]
    fn unused_eof_grace_expires_without_a_writer_finish_notification() {
        let (monitor, opens) = simulated_monitor();
        let mut sender = start_station(&monitor, "station-a", 11);
        let stream = opens.recv_timeout(TEST_TIMEOUT).unwrap();
        sender.publish(0, Instant::now(), &[0.25; 128]);
        let eof = Instant::now();
        sender.finish_gracefully();
        assert!(stream.render(240).iter().any(|&sample| sample != 0.0));
        wait_until(|| !monitor.is_active());
        assert!(eof.elapsed() >= REUSE_GRACE_WINDOW);
        assert_eq!(monitor.snapshot()["underruns"], 0);
    }

    #[test]
    fn optional_wasapi_diagnostics_are_additive_to_monitor_snapshot() {
        let monitor = DevelopLiveMonitor::default();
        let mut state = monitor.telemetry.lock().unwrap();
        state.diagnostics = Some(OutputDiagnosticsSnapshot {
            granted_buffer_frames: 2880,
            period_frames: 480,
            mix_sample_rate: 48_000,
            client_sample_rate: 48_000,
            autoconvert_used: false,
            callbacks: 14,
            render_glitches: 2,
            max_frames_requested: 2880,
            priority_fallback_warned: true,
        });
        drop(state);
        let snapshot = monitor.snapshot();
        assert_eq!(snapshot["active"], false);
        assert_eq!(snapshot["played_frames"], 0);
        assert_eq!(snapshot["wasapi_buffer_frames"], 2880);
        assert_eq!(snapshot["wasapi_period_frames"], 480);
        assert_eq!(snapshot["wasapi_mix_rate"], 48_000);
        assert_eq!(snapshot["wasapi_autoconvert"], false);
        assert_eq!(snapshot["wasapi_render_glitches"], 2);
        assert_eq!(snapshot["wasapi_priority_warned"], true);
    }

    #[test]
    fn parses_unrecorded_monitor_channel_and_35db_gain() {
        let plan = test_plan(Some(3), 35.0, Some("Dongyuan Speaker"));
        let settings = parse_settings(&plan, 4, None).unwrap().unwrap();
        assert_eq!(settings.source_channel, 3);
        assert_eq!(settings.gain_db, 35.0);
        assert_eq!(settings.output_device, "Dongyuan Speaker");

        let disabled = test_plan(None, 0.0, None);
        assert!(parse_settings(&disabled, 4, None).unwrap().is_none());
    }

    #[test]
    fn develop_window_prebuffers_three_bursts_and_fades_in_over_20ms() {
        let (send_receiver, receive_receiver) = mpsc::channel();
        let monitor =
            DevelopLiveMonitor::with_runner(Arc::new(move |_, _, (_, receiver), _, _, session| {
                send_receiver.send(receiver).unwrap();
                while !session.is_stopped() {
                    thread::sleep(SESSION_POLL);
                }
                Ok(())
            }));
        let plan = test_plan(Some(1), 0.0, Some("Dongyuan Speaker"));
        let mut sender = monitor
            .start_for_window("run", 101, &plan, 48_000, 4, || Ok(None))
            .unwrap();
        let mut receiver = receive_receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        let now = Instant::now();
        let input = [0.0, 0.25, 0.0, 0.0].repeat(2048);
        let mut output = [9.0; 1200 * 2];
        for burst in 0..2 {
            sender.publish(burst * 2048, now, &input);
            assert_eq!(receiver.fill(&mut output, 2), 0);
        }
        sender.publish(2 * 2048, now, &input);
        assert_eq!(receiver.fill(&mut output, 2), 1200);
        assert_eq!(&output[..2], &[0.0, 0.0]);
        assert_eq!(&output[480 * 2..481 * 2], &[0.125, 0.125]);
        assert_eq!(&output[960 * 2..], &[0.25; 240 * 2]);

        // One 1200-frame render frees that many frames in the 1500 ms pool.
        for burst in 3..37 {
            sender.publish(burst * 2048, now, &input);
        }
        assert_eq!(
            monitor.snapshot()["dropped_frames"],
            37 * 2048 - 1200 - 72_000
        );
    }

    #[test]
    fn swaps_active_runs_and_accumulates_telemetry_without_blocking() {
        let monitor = DevelopLiveMonitor::with_runner(Arc::new(
            |_route, _rate, (_, mut rx), control, _permit, session| {
                let mut out = vec![0.0_f32; 960 * 2];
                while !session.is_stopped() {
                    if control.has_input() {
                        rx.fill(&mut out, 2);
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Ok(())
            },
        ));

        let plan_a = test_plan(Some(0), 6.0, Some("Dongyuan Speaker"));
        let mut sender_a = monitor
            .start_for_window("run-a", 101, &plan_a, 48000, 4, || Ok(None))
            .expect("sender a");
        let block: Vec<f32> = (0..2400).flat_map(|_| [0.1_f32, 0.2, 0.3, 0.4]).collect();
        sender_a.publish(0, Instant::now(), &block);
        sender_a.publish(2400, Instant::now(), &block);
        sender_a.publish(4800, Instant::now(), &block);
        thread::sleep(Duration::from_millis(80));

        // Rapid swap from run-a to run-b without blocking capture
        drop(sender_a);
        monitor.finish_run("run-a");
        let plan_b = test_plan(Some(1), 12.0, Some("Dongyuan Speaker"));
        let mut sender_b = monitor
            .start_for_window("run-b", 102, &plan_b, 48000, 4, || Ok(None))
            .expect("sender b");
        sender_b.publish(0, Instant::now(), &block);
        sender_b.publish(2400, Instant::now(), &block);
        sender_b.publish(4800, Instant::now(), &block);
        thread::sleep(Duration::from_millis(80));
        drop(sender_b);
        monitor.finish_run("run-b");
        monitor.shutdown();

        let snap = monitor.snapshot();
        assert_eq!(snap["enabled"], true);
        assert_eq!(snap["active"], false);
        assert_eq!(snap["dropped_frames"], 0);
        assert!(snap["published_frames"].as_u64().unwrap() >= 14_400);
        assert!(snap["played_frames"].as_u64().unwrap() > 0);
        assert_eq!(snap["error"], Value::Null);
    }

    #[test]
    fn simulated_output_failure_records_error_without_blocking_capture() {
        let fail_flag = Arc::new(AtomicBool::new(false));
        let flag_clone = Arc::clone(&fail_flag);
        let monitor = DevelopLiveMonitor::with_runner(Arc::new(move |_, _, _, _, _, _| {
            flag_clone.store(true, Ordering::Release);
            Err("模拟扬声器输出不可用".into())
        }));
        let plan = test_plan(Some(0), 0.0, Some("Broken Speaker"));
        let sender = monitor.start_for_window("run-err", 101, &plan, 48000, 4, || Ok(None));
        assert!(sender.is_some());
        for _ in 0..50 {
            if fail_flag.load(Ordering::Acquire) && !monitor.is_active() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let snap = monitor.snapshot();
        assert_eq!(snap["active"], false);
        assert_eq!(snap["error"], "模拟扬声器输出不可用");
        monitor.shutdown();
    }
}
