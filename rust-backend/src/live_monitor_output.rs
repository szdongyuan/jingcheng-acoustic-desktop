//! Best-effort WASAPI shared-mode output of the live monitor lane.
//!
//! The caller runs this on its monitor worker, with the capture's output
//! permit held through native teardown. The recorder never waits on it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, StreamTrait};

use crate::audio_output::{OutputHost, OutputRoute};
use crate::audio_process_lease::WasapiMonitorPermit;
use crate::capture_worker::{LiveMonitorControl, LiveMonitorReceiver};
use crate::playback_output::prepare_wasapi_output;

const INPUT_WAIT_POLL: Duration = Duration::from_millis(5);
const WORKER_POLL: Duration = Duration::from_millis(10);
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(3);

/// Monitor only an explicitly selected WASAPI endpoint. Wait for the first
/// writer-accepted source data before attempting to open the output. The
/// native client runs at the input's nominal rate with WASAPI conversion to
/// the endpoint's mix rate. The callbacks supply silence when input lags.
///
/// A return from this function means the native stream and callbacks have
/// closed. Logical cancellation silences them before this close completes.
pub fn run_wasapi_monitor(
    route: OutputRoute,
    input_rate: u32,
    receiver: LiveMonitorReceiver,
    control: LiveMonitorControl,
    permit: WasapiMonitorPermit,
) -> Result<(), String> {
    run_wasapi_monitor_impl(route, input_rate, receiver, control, permit, true)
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
    run_wasapi_monitor_impl(route, input_rate, receiver, control, permit, false)
}

fn run_wasapi_monitor_impl(
    route: OutputRoute,
    input_rate: u32,
    mut receiver: LiveMonitorReceiver,
    control: LiveMonitorControl,
    permit: WasapiMonitorPermit,
    wait_before_open: bool,
) -> Result<(), String> {
    if control.is_stopped() {
        return Ok(());
    }
    require_explicit_wasapi(&route)?;
    if wait_before_open && !wait_for_input(&control) {
        return Ok(());
    }

    let prepared = prepare_wasapi_output(&route, input_rate);
    if control.is_stopped() {
        return Ok(());
    }
    let (device, config) = prepared?;
    let channels = usize::from(config.channels);
    let events = Arc::new(OutputEvents::default());
    let output_events = Arc::clone(&events);
    let error_events = Arc::clone(&events);
    let error_control = control.clone();
    let stream = permit.guard_native_setup(
        "WASAPI 打开监听流时异常终止，无法确认设备已释放",
        || {
            device
                .build_output_stream(
                    config,
                    move |samples: &mut [f32], _| {
                        if samples.is_empty() || samples.len() % channels != 0 {
                            samples.fill(0.0);
                            return;
                        }
                        receiver.fill(samples, channels);
                        output_events.callback.store(true, Ordering::Release);
                    },
                    move |error| {
                        if error_events.record_fault(&error) {
                            error_control.stop();
                        }
                    },
                    None,
                )
                .map_err(|error| format!("无法创建 WASAPI 监听输出流：{error}"))
        },
    )?;

    let started = !control.is_stopped() && (wait_before_open || wait_for_input(&control));
    let run = if started {
        stream
            .play()
            .map_err(|error| format!("无法启动 WASAPI 监听输出：{error}"))
            .and_then(|()| watch_output(&control, &events))
    } else {
        Ok(())
    };
    control.stop();
    let pause = if started { stream.pause() } else { Ok(()) };
    // CPAL WASAPI Drop joins its callback thread. Keep the permit across
    // this operation, including when pause or startup reported an error.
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

fn wait_for_input(control: &LiveMonitorControl) -> bool {
    while !control.is_stopped() && !control.has_input() {
        thread::sleep(INPUT_WAIT_POLL);
    }
    !control.is_stopped()
}

fn watch_output(control: &LiveMonitorControl, events: &OutputEvents) -> Result<(), String> {
    let mut last_callback = Instant::now();
    while events.still_running(control.is_stopped(), Instant::now(), &mut last_callback)? {
        thread::sleep(WORKER_POLL);
    }
    Ok(())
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
        let wasapi_priority_notice = kind == cpal::ErrorKind::BackendError
            && error.message().is_some_and(|message| {
                message.starts_with("Failed to promote audio thread to real-time priority: ")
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
    use crate::audio_process_lease::{AudioLeaseError, AudioProcessLease};
    use crate::capture_worker::live_monitor_channel;
    use std::sync::mpsc;

    #[test]
    fn eager_monitor_short_circuits_stop_and_validates_output_before_first_pcm() {
        // The permit uses a real process-wide audio lease, also used by Dyblue tests.
        let deadline = Instant::now() + Duration::from_secs(20);
        let lease = loop {
            match AudioProcessLease::try_acquire_capture() {
                Ok(lease) => break lease,
                Err(AudioLeaseError::Busy) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("could not acquire monitor test lease: {error}"),
            }
        };
        let run_without_pcm = |run: fn(_, _, _, _, _) -> _, route, rate, stopped| {
            let permit = lease.try_share_wasapi_monitor().unwrap();
            let (_sender, receiver, control) = live_monitor_channel(48_000, 1, 0, 0.0).unwrap();
            if stopped {
                control.stop();
            }
            thread::scope(|scope| {
                let (done, result) = mpsc::channel();
                let worker_control = control.clone();
                scope.spawn(move || {
                    let _ = done.send(run(route, rate, receiver, worker_control, permit));
                });
                let outcome = result.recv_timeout(Duration::from_secs(2));
                control.stop(); // Release a regressed worker before the scope joins it.
                outcome.expect("monitor should return without waiting for PCM")
            })
        };

        let unavailable = OutputRoute::Unavailable("需要重新绑定".into());
        assert_eq!(
            run_without_pcm(run_wasapi_monitor_eager, unavailable.clone(), 48_000, true),
            Ok(())
        );
        let asio = OutputRoute::Legacy {
            host: OutputHost::Asio,
            device_name: "Monitor".into(),
            sample_rate: None,
        };
        for route in [OutputRoute::DefaultWasapi, asio, unavailable] {
            let ordinary = run_without_pcm(run_wasapi_monitor, route.clone(), 48_000, false);
            assert!(ordinary.is_err());
            assert_eq!(
                run_without_pcm(run_wasapi_monitor_eager, route, 48_000, false),
                ordinary
            );
        }

        // A bad client rate fails in output preparation without touching audio hardware.
        let wasapi = OutputRoute::Legacy {
            host: OutputHost::Wasapi,
            device_name: "Monitor".into(),
            sample_rate: None,
        };
        assert_eq!(
            run_without_pcm(run_wasapi_monitor_eager, wasapi, 0, false),
            Err("WASAPI 输出采样率超出支持范围".into())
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
        assert!(!wait_for_input(&control));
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
