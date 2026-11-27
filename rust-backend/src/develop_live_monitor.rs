//! Best-effort, switchable live audio monitoring for develop captures.
//!
//! Each capture window publishes raw multi-channel PCM directly from the
//! resident source fanout into a bounded rtrb ring (`1200 ms` buffer, `90 ms`
//! prebuffer, `20 ms` fade-in) while a single background output manager swaps
//! the shared WASAPI output worker between back-to-back or overlapping triggers
//! without ever blocking capture or recording storage.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use jingchen_backend::audio_output::{OutputEndpoint, OutputHost, OutputRoute};
use jingchen_backend::audio_process_lease::WasapiMonitorPermit;
use jingchen_backend::capture_worker::{
    live_monitor_channel_with_options, LiveMonitorControl, LiveMonitorReceiver, LiveMonitorSender,
};
use jingchen_backend::live_monitor_output::run_wasapi_monitor_eager;
use serde_json::{json, Value};

use crate::auth;
use crate::develop_capture_plan::CapturePlan;

const MONITOR_CAPACITY_MS: usize = 1200;
const MONITOR_PREBUFFER_MS: usize = 90;
const MONITOR_FADE_IN_MS: usize = 20;
const FINISH_DRAIN_WAIT: Duration = Duration::from_millis(100);
const PERMIT_RETRY_BUDGET: Duration = Duration::from_millis(500);
const PERMIT_RETRY_POLL: Duration = Duration::from_millis(10);

type PermitFn = Box<dyn FnMut() -> Result<Option<WasapiMonitorPermit>, String> + Send>;
type OutputRunner = Arc<
    dyn Fn(
            OutputRoute,
            u32,
            LiveMonitorReceiver,
            LiveMonitorControl,
            Option<WasapiMonitorPermit>,
        ) -> Result<(), String>
        + Send
        + Sync,
>;

#[derive(Clone, Debug, PartialEq)]
struct MonitorSettings {
    route: OutputRoute,
    output_device: String,
    source_channel: usize,
    gain_db: f64,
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
        self.non_silent_frames = self.non_silent_frames.saturating_add(other.non_silent_frames);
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
    active: bool,
    control: LiveMonitorControl,
}

#[derive(Default)]
struct TelemetryState {
    next_id: u64,
    enabled: bool,
    current: Option<RunSlot>,
    retiring: Vec<RunSlot>,
    totals: Counters,
    last_error: Option<String>,
}

struct MonitorRequest {
    id: u64,
    run_id: String,
    route: OutputRoute,
    input_rate: u32,
    receiver: LiveMonitorReceiver,
    control: LiveMonitorControl,
    share_permit: PermitFn,
}

enum Command {
    Start(MonitorRequest),
    FinishRun(String),
    StopAll,
    Shutdown,
}

struct ActiveWorker {
    id: u64,
    run_id: String,
    control: LiveMonitorControl,
    join: Option<JoinHandle<Result<(), String>>>,
}

/// Manages single-stream WASAPI shared monitoring across concurrent or
/// back-to-back develop capture windows without blocking audio ingestion.
pub(crate) struct DevelopLiveMonitor {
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
        Self::with_runner(Arc::new(|route, rate, receiver, control, permit| {
            let permit = permit.ok_or_else(|| "实时监听缺少 WASAPI 输出许可".to_owned())?;
            run_wasapi_monitor_eager(route, rate, receiver, control, permit)
        }))
    }
}

impl DevelopLiveMonitor {
    pub(crate) fn with_runner(runner: OutputRunner) -> Self {
        Self {
            state: Mutex::new(ManagerState::default()),
            telemetry: Arc::new(Mutex::new(TelemetryState::default())),
            runner,
        }
    }

    pub(crate) fn start_for_window(
        &self,
        run_id: &str,
        config_id: i64,
        plan: &CapturePlan,
        input_rate: u32,
        input_channels: usize,
        share_permit: impl FnMut() -> Result<Option<WasapiMonitorPermit>, String> + Send + 'static,
    ) -> Option<LiveMonitorSender> {
        let machine = auth::device_binding_fingerprint().ok();
        let settings = match parse_settings(plan, input_channels, machine.as_deref()) {
            Ok(Some(settings)) => settings,
            Ok(None) => {
                self.retire_current_on_disabled();
                self.send_command(Command::StopAll);
                return None;
            }
            Err(reason) => {
                self.record_setup_error(reason);
                self.send_command(Command::StopAll);
                return None;
            }
        };

        let (sender, receiver, control) = match live_monitor_channel_with_options(
            input_rate,
            input_channels,
            settings.source_channel,
            settings.gain_db,
            MONITOR_CAPACITY_MS,
            MONITOR_PREBUFFER_MS,
            MONITOR_FADE_IN_MS,
        ) {
            Ok(parts) => parts,
            Err(error) => {
                self.record_setup_error(error);
                self.send_command(Command::StopAll);
                return None;
            }
        };

        let id = {
            let mut telemetry = self
                .telemetry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            telemetry.next_id += 1;
            let id = telemetry.next_id;
            if let Some(old) = telemetry.current.take() {
                old.control.stop();
                telemetry.retiring.push(old);
            }
            telemetry.enabled = true;
            telemetry.last_error = None;
            telemetry.current = Some(RunSlot {
                id,
                run_id: run_id.to_owned(),
                config_id,
                output_device: settings.output_device.clone(),
                source_channel: settings.source_channel,
                gain_db: settings.gain_db,
                active: true,
                control: control.clone(),
            });
            id
        };

        self.send_command(Command::Start(MonitorRequest {
            id,
            run_id: run_id.to_owned(),
            route: settings.route,
            input_rate,
            receiver,
            control,
            share_permit: Box::new(share_permit),
        }));
        Some(sender)
    }

    pub(crate) fn finish_run(&self, run_id: &str) {
        self.send_command(Command::FinishRun(run_id.to_owned()));
    }

    pub(crate) fn stop_all(&self) {
        if let Ok(mut telemetry) = self.telemetry.lock() {
            if let Some(current) = &mut telemetry.current {
                current.control.stop();
            }
            for old in &telemetry.retiring {
                old.control.stop();
            }
        }
        self.send_command(Command::StopAll);
    }

    pub(crate) fn is_active(&self) -> bool {
        self.telemetry
            .lock()
            .map_or(false, |state| state.current.as_ref().is_some_and(|slot| slot.active))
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
        for old in &telemetry.retiring {
            sum.accumulate(&Counters::from_control(&old.control));
        }
        if let Some(current) = &telemetry.current {
            sum.accumulate(&Counters::from_control(&current.control));
        }
        let current = telemetry.current.as_ref();
        json!({
            "enabled": telemetry.enabled,
            "active": current.is_some_and(|slot| slot.active),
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
        })
    }

    fn retire_current_on_disabled(&self) {
        let mut telemetry = self
            .telemetry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        telemetry.enabled = false;
        telemetry.last_error = None;
        if let Some(old) = telemetry.current.take() {
            old.control.stop();
            telemetry.retiring.push(old);
        }
    }

    fn record_setup_error(&self, reason: String) {
        let mut telemetry = self
            .telemetry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        telemetry.enabled = true;
        telemetry.last_error = Some(reason);
        if let Some(old) = telemetry.current.take() {
            old.control.stop();
            telemetry.retiring.push(old);
        }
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
        if needs_spawn && matches!(command, Command::FinishRun(_) | Command::StopAll | Command::Shutdown) {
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
                    drop(state);
                    self.record_setup_error(format!("无法启动监听管理线程：{error}"));
                    return;
                }
            }
        }
        if let Some(commands) = &state.commands {
            if commands.send(command).is_err() {
                state.commands = None;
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
    let mut queued: Option<Command> = None;
    loop {
        if let Some(worker) = active.as_ref() {
            if worker.join.as_ref().is_some_and(|join| join.is_finished()) {
                if let Some(worker) = active.take() {
                    finish_worker(worker, &telemetry);
                }
            }
        }
        let command = if let Some(next) = queued.take() {
            next
        } else {
            let timeout = if active.is_some() {
                Duration::from_millis(25)
            } else {
                Duration::from_secs(60)
            };
            match commands.recv_timeout(timeout) {
                Ok(cmd) => cmd,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => Command::Shutdown,
            }
        };
        match command {
            Command::Start(request) => {
                if let Some(prev) = active.take() {
                    prev.control.stop();
                    finish_worker(prev, &telemetry);
                }
                active = start_worker(request, &telemetry, &runner);
            }
            Command::FinishRun(run_id) => {
                if active
                    .as_ref()
                    .is_some_and(|worker| worker.run_id == run_id && !worker.control.is_stopped())
                {
                    match commands.recv_timeout(FINISH_DRAIN_WAIT) {
                        Ok(next) => {
                            queued = Some(next);
                            continue;
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => queued = Some(Command::Shutdown),
                    }
                }
                if let Some(worker) = active.as_ref().filter(|worker| worker.run_id == run_id) {
                    worker.control.stop();
                    let worker = active.take().expect("active worker present");
                    finish_worker(worker, &telemetry);
                }
            }
            Command::StopAll => {
                if let Some(worker) = active.take() {
                    worker.control.stop();
                    finish_worker(worker, &telemetry);
                }
            }
            Command::Shutdown => {
                if let Some(worker) = active.take() {
                    worker.control.stop();
                    finish_worker(worker, &telemetry);
                }
                break;
            }
        }
    }
}

fn start_worker(
    request: MonitorRequest,
    telemetry: &Arc<Mutex<TelemetryState>>,
    runner: &OutputRunner,
) -> Option<ActiveWorker> {
    if request.control.is_stopped() {
        mark_finished(telemetry, request.id, None);
        return None;
    }
    let permit = match acquire_permit_with_retry(request.share_permit, &request.control) {
        Ok(permit) => permit,
        Err(detail) => {
            request.control.stop();
            mark_finished(telemetry, request.id, Some(detail));
            return None;
        }
    };
    let control = request.control.clone();
    let route = request.route;
    let input_rate = request.input_rate;
    let receiver = request.receiver;
    let runner = Arc::clone(runner);
    match thread::Builder::new()
        .name("develop-live-monitor".into())
        .spawn(move || runner(route, input_rate, receiver, control, permit))
    {
        Ok(join) => Some(ActiveWorker {
            id: request.id,
            run_id: request.run_id,
            control: request.control,
            join: Some(join),
        }),
        Err(error) => {
            request.control.stop();
            mark_finished(
                telemetry,
                request.id,
                Some(format!("无法启动监听输出线程：{error}")),
            );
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

fn finish_worker(mut worker: ActiveWorker, telemetry: &Arc<Mutex<TelemetryState>>) {
    let outcome = match worker.join.take() {
        Some(join) => match join.join() {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error),
            Err(_) => Some("监听输出线程异常结束".into()),
        },
        None => None,
    };
    mark_finished(telemetry, worker.id, outcome);
}

fn mark_finished(telemetry: &Arc<Mutex<TelemetryState>>, id: u64, error: Option<String>) {
    let mut state = telemetry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(pos) = state.retiring.iter().position(|slot| slot.id == id) {
        let slot = state.retiring.swap_remove(pos);
        let counts = Counters::from_control(&slot.control);
        state.totals.accumulate(&counts);
    }
    if let Some(current) = &mut state.current {
        if current.id == id {
            current.active = false;
            if let Some(detail) = error {
                state.last_error = Some(detail);
            }
            return;
        }
    }
    if error.is_some() && state.last_error.is_none() {
        state.last_error = error;
    }
}

fn parse_settings(
    plan: &CapturePlan,
    input_channels: usize,
    machine_fingerprint: Option<&str>,
) -> Result<Option<MonitorSettings>, String> {
    let config = &plan.config_snapshot["config"];
    if plan.frozen_output.is_none()
        && ["output_device_name", "output_device_hostapi", "output_device_samplerate"]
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
    let route = OutputRoute::from_snapshot(
        plan.frozen_output.as_ref(),
        config,
        machine_fingerprint,
    );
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
        | OutputRoute::Bound(OutputEndpoint { host: OutputHost::Asio, .. })
        | OutputRoute::Legacy { host: OutputHost::Asio, .. } => {
            return Err("实时监听目前仅支持指定的 WASAPI 输出设备".into())
        }
    };
    let source_channel = match &config["monitor_channel_index"] {
        Value::Null => plan
            .physical_columns
            .first()
            .map(|&col| usize::from(col))
            .ok_or_else(|| "实时监听缺少有效的输入通道".to_owned())?,
        other => other
            .as_f64()
            .filter(|v| v.is_finite() && v.fract() == 0.0 && *v >= 0.0 && *v < input_channels as f64)
            .map(|v| v as usize)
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
        let monitor = DevelopLiveMonitor::with_runner(Arc::new(move |_, _, receiver, _, _| {
            send_receiver.send(receiver).unwrap();
            Ok(())
        }));
        let plan = test_plan(Some(1), 0.0, Some("Dongyuan Speaker"));
        let mut sender = monitor
            .start_for_window("run", 101, &plan, 48_000, 4, || Ok(None))
            .unwrap();
        let mut receiver = receive_receiver.recv_timeout(Duration::from_secs(2)).unwrap();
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

        // One 1200-frame render leaves room for exactly 1200 ms of queued PCM.
        for burst in 3..29 {
            sender.publish(burst * 2048, now, &input);
        }
        assert_eq!(
            monitor.snapshot()["dropped_frames"],
            29 * 2048 - 1200 - 57_600
        );
    }

    #[test]
    fn swaps_active_runs_and_accumulates_telemetry_without_blocking() {
        let monitor = DevelopLiveMonitor::with_runner(Arc::new(
            |_route, _rate, mut rx, control, _permit| {
                let mut out = vec![0.0_f32; 960 * 2];
                while !control.is_stopped() {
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
        thread::sleep(Duration::from_millis(80));
        drop(sender_b);
        monitor.finish_run("run-b");
        monitor.shutdown();

        let snap = monitor.snapshot();
        assert_eq!(snap["enabled"], true);
        assert_eq!(snap["active"], false);
        assert_eq!(snap["dropped_frames"], 0);
        assert!(snap["published_frames"].as_u64().unwrap() >= 9600);
        assert!(snap["played_frames"].as_u64().unwrap() > 0);
        assert_eq!(snap["error"], Value::Null);
    }

    #[test]
    fn simulated_output_failure_records_error_without_blocking_capture() {
        let fail_flag = Arc::new(AtomicBool::new(false));
        let flag_clone = Arc::clone(&fail_flag);
        let monitor = DevelopLiveMonitor::with_runner(Arc::new(move |_, _, _, _, _| {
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
