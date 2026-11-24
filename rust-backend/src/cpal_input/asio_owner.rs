//! Keep the native ASIO driver and its streams on one process-lifetime thread.

use std::cell::Cell;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;

use cpal::capture_integrity::CaptureIntegrityHandle;
use cpal::traits::StreamTrait;

use crate::audio_process_lease::AudioProcessLease;

type Job = Box<dyn FnOnce() + Send>;

static OWNER: Mutex<Option<mpsc::SyncSender<Job>>> = Mutex::new(None);
thread_local! { static ON_OWNER: Cell<bool> = const { Cell::new(false) }; }

fn submit(job: Job) -> Result<(), String> {
    if ON_OWNER.with(Cell::get) {
        return Err("ASIO owner cannot wait on a nested ASIO request".into());
    }
    let mut owner = OWNER
        .lock()
        .map_err(|_| "ASIO owner state is unavailable")?;
    if owner.is_none() {
        let (sender, jobs) = mpsc::sync_channel::<Job>(1);
        thread::Builder::new()
            .name("cpal-asio-owner".into())
            .spawn(move || {
                ON_OWNER.with(|flag| flag.set(true));
                // CPAL initializes COM here when this thread first opens its
                // ASIO host. Driver and COM lifetime both remain on this thread.
                for job in jobs {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                }
            })
            .map_err(|error| format!("cannot start ASIO owner: {error}"))?;
        *owner = Some(sender);
    }
    owner
        .as_ref()
        .expect("ASIO owner was initialized")
        .try_send(job)
        .map_err(|error| match error {
            mpsc::TrySendError::Full(_) => "ASIO owner queue is busy".into(),
            mpsc::TrySendError::Disconnected(_) => "ASIO owner is unavailable".into(),
        })
}

pub(crate) fn run<T: Send + 'static>(
    task: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let (reply, outcome) = mpsc::sync_channel(1);
    submit(Box::new(move || {
        let _ = reply.send(task());
    }))?;
    outcome
        .recv()
        .map_err(|_| "ASIO owner did not finish the request".to_string())?
}

pub(crate) fn guard_setup<T>(
    lease: &Arc<AudioProcessLease>,
    panic_message: &str,
    setup: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let result = lease.guard_native_setup(panic_message, setup);
    #[cfg(feature = "asio")]
    if let Some(reason) = cpal::platform::asio_driver_release_failure() {
        let error = format!("ASIO 临时驱动卸载未确认。{reason}");
        lease.quarantine(error.clone());
        std::mem::forget(Arc::clone(lease));
        if let Ok(owner) = result {
            std::mem::forget(owner);
        }
        return Err(error);
    }
    result
}

pub(super) fn open<T: Send + 'static>(
    lease: Arc<AudioProcessLease>,
    open: impl FnOnce() -> Result<(cpal::Stream, T), String> + Send + 'static,
) -> Result<(OwnedStream, T), String> {
    open_stream(Mode::Capture, lease, open)
}

#[cfg(feature = "asio")]
pub(crate) fn open_playback<T: Send + 'static>(
    lease: Arc<AudioProcessLease>,
    open: impl FnOnce() -> Result<(cpal::Stream, T), String> + Send + 'static,
) -> Result<(OwnedStream, T), String> {
    open_stream(Mode::Playback, lease, open)
}

enum Mode {
    Capture,
    #[cfg(feature = "asio")]
    Playback,
}

fn open_stream<T: Send + 'static>(
    mode: Mode,
    lease: Arc<AudioProcessLease>,
    open: impl FnOnce() -> Result<(cpal::Stream, T), String> + Send + 'static,
) -> Result<(OwnedStream, T), String> {
    let (reply, outcome) = mpsc::sync_channel(1);
    submit(Box::new(move || {
        let opened = guard_setup(&lease, "ASIO 打开流时异常终止，无法确认驱动已释放", open);
        let (stream, data) = match opened {
            Ok(stream) => stream,
            Err(error) => {
                drop(lease);
                let _ = reply.send(Err(error));
                return;
            }
        };
        let native = NativeStream {
            mode,
            stream,
            _lease: lease,
        };
        #[cfg(feature = "asio")]
        {
            let startup_error = match (&native.mode, native.stream.as_inner()) {
                (Mode::Capture, cpal::platform::StreamInner::Asio(stream)) => stream
                    .capture_startup_error()
                    .map(str::to_owned)
                    .or_else(|| {
                        stream
                            .capture_integrity_handle()
                            .is_none()
                            .then(|| "audio input backend lacks an input-integrity handle".to_owned())
                    }),
                (Mode::Playback, cpal::platform::StreamInner::Asio(stream)) => {
                    stream.exclusive_output_startup_error().map(str::to_owned)
                }
                _ => None,
            };
            if let Some(error) = startup_error {
                // The prepared stream was refused before Start, but its
                // buffers were allocated. Preserve the format evidence and
                // append a close error only if native release is uncertain.
                let closed = match native.mode {
                    Mode::Capture => close_capture(native),
                    Mode::Playback => close_playback(native).map(|_| ()),
                };
                let error = match closed {
                    Ok(()) => error,
                    Err(close) => format!("{error}（ASIO 关闭异常：{close}）"),
                };
                let _ = reply.send(Err(error));
                return;
            }
        }
        let (sender, commands) = mpsc::sync_channel(1);
        // A failed send drops its OwnedStream, which closes this stream's
        // private command channel before we begin waiting on it.
        let _ = reply.send(Ok((OwnedStream { sender }, data)));
        serve(native, commands);
    }))?;
    outcome
        .recv()
        .map_err(|_| "ASIO owner did not finish opening the stream".to_string())?
}

enum Command {
    Play(mpsc::SyncSender<Result<(), String>>),
    #[cfg(feature = "asio")]
    PrimePlayback {
        cancelled: Box<dyn Fn() -> bool + Send>,
        reply: mpsc::SyncSender<Result<u32, String>>,
    },
    #[cfg(feature = "asio")]
    ClosePrimingPlayback(mpsc::SyncSender<Result<PlaybackPrimingClose, String>>),
    Close(mpsc::SyncSender<Result<(), String>>),
}

/// Proof of native release, separate from faults raised by the silent trial.
#[cfg(feature = "asio")]
#[derive(Debug)]
pub(crate) struct PlaybackPrimingClose {
    pub(crate) reset_during_prime: bool,
    pub(crate) faults: u32,
}

/// A capability for one stream. Dropping it disconnects only that stream.
pub(crate) struct OwnedStream {
    sender: mpsc::SyncSender<Command>,
}

impl OwnedStream {
    #[cfg(feature = "asio")]
    pub(crate) fn prime_playback(
        &self,
        cancelled: impl Fn() -> bool + Send + 'static,
    ) -> Result<u32, String> {
        let (reply, outcome) = mpsc::sync_channel(1);
        self.sender
            .try_send(Command::PrimePlayback {
                cancelled: Box::new(cancelled),
                reply,
            })
            .map_err(|_| "ASIO 输出未接受静音启动请求".to_owned())?;
        outcome
            .recv()
            .map_err(|_| "未收到 ASIO 输出时钟确认".to_owned())?
    }

    pub(crate) fn play(&self) -> Result<(), String> {
        let (reply, outcome) = mpsc::sync_channel(1);
        self.sender
            .try_send(Command::Play(reply))
            .map_err(|_| "ASIO stream could not accept the play request".to_string())?;
        outcome
            .recv()
            .map_err(|_| "ASIO owner did not finish starting the stream".to_string())?
    }

    #[cfg(feature = "asio")]
    pub(crate) fn close_priming_playback(self) -> Result<PlaybackPrimingClose, String> {
        let (reply, outcome) = mpsc::sync_channel(1);
        self.sender
            .try_send(Command::ClosePrimingPlayback(reply))
            .map_err(|_| "ASIO 输出未接受静音流关闭请求".to_owned())?;
        outcome
            .recv()
            .map_err(|_| "未收到 ASIO 静音输出关闭确认".to_owned())?
    }

    pub(crate) fn close(self) -> mpsc::Receiver<Result<(), String>> {
        let (reply, outcome) = mpsc::sync_channel(1);
        // A failed offer disconnects the acknowledgment and drops this
        // sender. The owner still closes the stream without our receiver.
        let _ = self.sender.try_send(Command::Close(reply));
        outcome
    }
}

struct NativeStream {
    mode: Mode,
    // Field order keeps the lease alive through native destruction on unwind.
    stream: cpal::Stream,
    _lease: Arc<AudioProcessLease>,
}

fn serve(native: NativeStream, commands: mpsc::Receiver<Command>) {
    #[cfg(feature = "asio")]
    let mut priming_reset = None;
    let close_reply = loop {
        match commands.recv() {
            Ok(Command::Play(reply)) => {
                #[cfg(feature = "asio")]
                {
                    // A stream offered for PCM cannot authorize startup recovery.
                    priming_reset = Some(false);
                }
                let play = || native.stream.play().map_err(|error| error.to_string());
                let result = match native.mode {
                    Mode::Capture => native_call("ASIO 录音启动异常终止", play),
                    #[cfg(feature = "asio")]
                    Mode::Playback => native_call("ASIO 输出启动异常终止", play),
                };
                if reply.send(result).is_err() {
                    break None;
                }
            }
            #[cfg(feature = "asio")]
            Ok(Command::PrimePlayback { cancelled, reply }) => {
                let result = if priming_reset.is_some() {
                    Err("ASIO 输出只能尝试静音启钟一次".into())
                } else {
                    let mut reset = false;
                    let result = native_call("ASIO 输出静音启动异常终止", || {
                        match (&native.mode, native.stream.as_inner()) {
                            (Mode::Playback, cpal::platform::StreamInner::Asio(stream)) => {
                                stream.prime_output(cancelled).map_err(|error| {
                                    reset = error.kind() == cpal::ErrorKind::StreamInvalidated
                                        && stream.exclusive_output_integrity().is_some_and(
                                            |integrity| {
                                                integrity.faults() == cpal::capture_integrity::RESET
                                            },
                                        );
                                    error.to_string()
                                })
                            }
                            _ => Err("静音启钟仅适用于独占 ASIO 输出".into()),
                        }
                    });
                    priming_reset = Some(reset);
                    result
                };
                if reply.send(result).is_err() {
                    break None;
                }
            }
            #[cfg(feature = "asio")]
            Ok(Command::ClosePrimingPlayback(reply)) => {
                let outcome = match native.mode {
                    Mode::Playback => close_playback(native).map(|faults| PlaybackPrimingClose {
                        reset_during_prime: priming_reset == Some(true),
                        faults,
                    }),
                    Mode::Capture => {
                        close_capture(native).and(Err("静音输出关闭仅适用于独占 ASIO 输出".into()))
                    }
                };
                let _ = reply.send(outcome);
                return;
            }
            Ok(Command::Close(reply)) => break Some(reply),
            Err(_) => break None,
        }
    };
    let outcome = close_native(native);
    if let Some(reply) = close_reply {
        let _ = reply.send(outcome);
    }
}

fn close_native(native: NativeStream) -> Result<(), String> {
    match native.mode {
        Mode::Capture => close_capture(native),
        #[cfg(feature = "asio")]
        Mode::Playback => {
            let faults = close_playback(native)?;
            if faults != 0 {
                return Err(format!("ASIO 输出流异常（驱动状态 {faults}）"));
            }
            Ok(())
        }
    }
}

fn close_capture(native: NativeStream) -> Result<(), String> {
    let close = native_call("ASIO 录音停流或缓冲释放异常终止", || {
        let integrity = native.stream.capture_integrity_handle();
        native
            .stream
            .stop_native_capture()
            .map_err(|error| error.to_string())?;
        integrity.ok_or_else(|| "ASIO 录音流缺少关闭确认句柄".to_owned())
    });
    let integrity = match close {
        Ok(integrity) => integrity,
        Err(error) => {
            // A failed native stop does not establish that the driver no
            // longer uses its buffers. Keep the stream and exclusive driver
            // lease until process exit and surface the failure to capture.
            native._lease.quarantine(error.clone());
            std::mem::forget(native);
            return Err(error);
        }
    };
    retire_callbacks(native, &integrity, "ASIO 录音回调注销或驱动卸载异常终止").map(|_| ())
}

fn native_call<T>(
    panic_error: &str,
    call: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(call))
        .unwrap_or_else(|_| Err(panic_error.to_owned()))
}

#[cfg(feature = "asio")]
fn close_playback(native: NativeStream) -> Result<u32, String> {
    // Hold NativeStream outside the unwind boundary. If the SDK state is
    // poisoned, teardown can panic before it has confirmed native release.
    let close = native_call("ASIO 输出停流或缓冲释放异常终止", || match native
        .stream
        .as_inner()
    {
        cpal::platform::StreamInner::Asio(stream) => stream
            .exclusive_output_integrity()
            .ok_or_else(|| "ASIO 输出流缺少关闭确认句柄".to_owned())
            .and_then(|integrity| {
                stream
                    .stop_native_playback()
                    .map(|()| integrity)
                    .map_err(|error| error.to_string())
            }),
        _ => Err("独占 ASIO 输出未取得原生流".into()),
    });
    let integrity = match close {
        Ok(integrity) => integrity,
        Err(error) => {
            // The SDK did not confirm stop and disposal. Quarantine the
            // driver and keep the shared cross-process lease until exit.
            native._lease.quarantine(error.clone());
            std::mem::forget(native);
            return Err(error);
        }
    };
    retire_callbacks(native, &integrity, "ASIO 输出回调注销或驱动卸载异常终止")
}

fn retire_callbacks(
    native: NativeStream,
    integrity: &CaptureIntegrityHandle,
    panic_error: &str,
) -> Result<u32, String> {
    #[cfg(feature = "asio")]
    let mut driver = match native.stream.as_inner() {
        cpal::platform::StreamInner::Asio(stream) => stream.retain_driver_for_release(),
        _ => {
            let error = "无法取得原 ASIO 驱动的卸载确认句柄".to_owned();
            native._lease.quarantine(error.clone());
            std::mem::forget(native);
            return Err(error);
        }
    };
    let NativeStream { stream, _lease, .. } = native;
    let outcome = native_call(panic_error, || {
        drop(stream);
        // An already dispatched notification can survive deregistration.
        while !integrity.is_quiescent() {
            thread::sleep(std::time::Duration::from_millis(1));
        }
        #[cfg(feature = "asio")]
        driver.confirm().map_err(|error| error.to_string())?;
        Ok(integrity.faults())
    });
    match outcome {
        Ok(faults) => {
            #[cfg(feature = "asio")]
            drop(driver);
            drop(_lease);
            Ok(faults)
        }
        Err(error) => {
            _lease.quarantine(error.clone());
            #[cfg(feature = "asio")]
            std::mem::forget(driver);
            std::mem::forget(_lease);
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_from_different_threads_use_the_same_owner() {
        let caller = thread::current().id();
        let first = run(|| Ok(thread::current().id())).unwrap();
        let second = thread::spawn(|| run(|| Ok(thread::current().id())).unwrap())
            .join()
            .unwrap();
        assert_ne!(caller, first);
        assert_eq!(first, second);
        assert!(run(|| run(|| Ok(()))).unwrap_err().contains("nested"));
    }
}
