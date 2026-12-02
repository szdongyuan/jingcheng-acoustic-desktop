//! Keep optional monitoring outside the source, writer, and finalizer.

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};

use jingchen_backend::audio_output::{OutputHost, OutputRoute};
use jingchen_backend::capture_worker::{
    live_monitor_channel, live_monitor_channel_with_options, LiveMonitorControl, LiveMonitorReceiver,
    LiveMonitorSender,
};
use jingchen_backend::cpal_input::{HostKind, InputConfig};
use jingchen_backend::live_monitor_output::run_wasapi_monitor_eager;
use jingchen_backend::reserved_capture_session::ReservedCaptureSession;
use serde_json::{json, Value};

use crate::test_run_plan::MonitorPlan;

static MONITOR_WORKERS: AtomicUsize = AtomicUsize::new(0);

struct MonitorActivity;

impl MonitorActivity {
    fn start() -> Self {
        MONITOR_WORKERS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for MonitorActivity {
    fn drop(&mut self) {
        MONITOR_WORKERS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Called after capture shutdown closed admission and requested monitor silence.
/// Normal recording finalization does not wait here.
pub(crate) fn wait_for_device_close(timeout: Duration) -> bool {
    let started = Instant::now();
    while MONITOR_WORKERS.load(Ordering::Acquire) != 0 {
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return false;
        }
        thread::sleep(remaining.min(Duration::from_millis(5)));
    }
    true
}

#[derive(Default)]
pub(crate) struct MonitorView {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    stop_requested: bool,
    control: Option<LiveMonitorControl>,
    failure: Option<String>,
}

pub(crate) enum MonitorSetup {
    Disabled,
    Wasapi(MonitorPlan),
    Asio {
        route: OutputRoute,
        sender: LiveMonitorSender,
        receiver: LiveMonitorReceiver,
        control: LiveMonitorControl,
    },
}

impl MonitorView {
    pub(crate) fn prepare(
        &self,
        plan: Option<Result<MonitorPlan, String>>,
        input: &InputConfig,
    ) -> MonitorSetup {
        match plan.map(|plan| plan.and_then(|plan| self.prepare_sink(plan, input))) {
            None => MonitorSetup::Disabled,
            Some(Ok(setup)) => setup,
            Some(Err(error)) => {
                self.fail(error);
                MonitorSetup::Disabled
            }
        }
    }

    fn prepare_sink(&self, plan: MonitorPlan, input: &InputConfig) -> Result<MonitorSetup, String> {
        let host = match &plan.route {
            OutputRoute::Bound(endpoint) => endpoint.host,
            OutputRoute::Legacy { host, .. } => *host,
            OutputRoute::Unavailable(error) => return Err(error.clone()),
            OutputRoute::DefaultWasapi => return Ok(MonitorSetup::Disabled),
        };
        if host == OutputHost::Wasapi {
            return Ok(MonitorSetup::Wasapi(plan));
        }
        if input.host != HostKind::Asio {
            return Err("ASIO 录中监听要求输入和输出使用同一 ASIO 驱动".into());
        }
        let (sender, receiver, control) = live_monitor_channel(
            input.sample_rate,
            usize::from(input.channels),
            plan.source_channel,
            plan.gain_db,
        )?;
        if !self.install(control.clone()) {
            return Ok(MonitorSetup::Disabled);
        }
        Ok(MonitorSetup::Asio {
            route: plan.route,
            sender,
            receiver,
            control,
        })
    }

    pub(crate) fn start_wasapi(
        self: &Arc<Self>,
        plan: MonitorPlan,
        session: &ReservedCaptureSession,
        sample_rate: u32,
        input_channels: usize,
    ) -> Option<LiveMonitorSender> {
        match self.start_wasapi_sink(plan, session, sample_rate, input_channels) {
            Ok(sender) => sender,
            Err(error) => {
                self.fail(error);
                None
            }
        }
    }

    fn start_wasapi_sink(
        self: &Arc<Self>,
        plan: MonitorPlan,
        session: &ReservedCaptureSession,
        sample_rate: u32,
        input_channels: usize,
    ) -> Result<Option<LiveMonitorSender>, String> {
        let MonitorPlan {
            route,
            source_channel,
            gain_db,
        } = plan;
        let permit = session.try_share_wasapi_monitor()?;
        let (sender, receiver, control) = live_monitor_channel_with_options(
            sample_rate, input_channels, source_channel, gain_db, 1500, 120, 20,
        )?;
        if !self.install(control.clone()) {
            return Ok(None);
        }
        let view = Arc::clone(self);
        let activity = MonitorActivity::start();
        thread::Builder::new()
            .name("wasapi-live-monitor".into())
            .spawn(move || {
                let _activity = activity;
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_wasapi_monitor_eager(route, sample_rate, receiver, control, permit)
                }));
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => view.fail(error),
                    Err(_) => view.fail("监听输出线程异常退出".into()),
                }
            })
            .map_err(|error| format!("无法启动监听输出线程：{error}"))?;
        Ok(Some(sender))
    }

    fn install(&self, control: LiveMonitorControl) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.stop_requested {
            return false;
        }
        state.control = Some(control);
        true
    }

    pub(crate) fn stop(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.stop_requested = true;
        if let Some(control) = &state.control {
            control.stop();
        }
    }

    pub(crate) fn fail(&self, error: String) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(control) = &state.control {
            control.stop();
        }
        state.failure.get_or_insert(error);
    }

    pub(crate) fn snapshot(&self) -> Option<Value> {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(error) = &state.failure {
            return Some(json!({"phase":"unavailable", "message":error}));
        }
        let control = state.control.as_ref()?;
        if control.native_failed() {
            return Some(json!({
                "phase":"unavailable", "message":"ASIO 监听输出出现缓冲区异常"
            }));
        }
        let phase = if control.is_stopped() {
            "stopped"
        } else if control.snapshot().rendered_frames != 0 {
            "listening"
        } else {
            "starting"
        };
        Some(json!({"phase":phase, "message":null}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asio_monitor_is_prepared_only_for_a_recording_with_asio_input() {
        let mut input = InputConfig {
            dyblue: None,
            host: HostKind::Wasapi,
            device_id: "fixture-input".into(),
            sample_rate: 48_000,
            channels: 6,
            channel_scales_v: vec![1.0; 6],
            max_callback_frames: 960,
            queue_capacity: 8,
        };
        let plan = || {
            Some(Ok(MonitorPlan {
                route: OutputRoute::Legacy {
                    host: OutputHost::Asio,
                    device_name: "ASIO fixture".into(),
                    sample_rate: Some(44_100),
                },
                source_channel: 3,
                gain_db: -60.0,
            }))
        };
        let mixed = MonitorView::default();
        assert!(matches!(
            mixed.prepare(plan(), &input),
            MonitorSetup::Disabled
        ));
        assert_eq!(mixed.snapshot().unwrap()["phase"], "unavailable");
        input.host = HostKind::Asio;
        let paired = MonitorView::default();
        let _monitor = paired.prepare(plan(), &input);
        assert!(matches!(_monitor, MonitorSetup::Asio { .. }));
        assert_eq!(paired.snapshot().unwrap()["phase"], "starting");
        paired.stop();
        assert_eq!(paired.snapshot().unwrap()["phase"], "stopped");
    }

    #[test]
    fn shutdown_waits_for_monitor_native_teardown_after_logical_stop() {
        use std::sync::mpsc;

        let activity = MonitorActivity::start();
        let (close, ready) = mpsc::channel();
        let worker = thread::spawn(move || {
            let _activity = activity;
            ready.recv().unwrap();
        });
        assert!(!wait_for_device_close(Duration::ZERO));
        close.send(()).unwrap();
        worker.join().unwrap();
        assert!(wait_for_device_close(Duration::ZERO));
    }
}
