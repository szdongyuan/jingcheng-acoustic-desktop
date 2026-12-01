use std::{
    ops::ControlFlow,
    ptr, slice,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{channel, Receiver, Sender},
        Arc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use windows::Win32::{
    Foundation::{self, PROPERTYKEY, WAIT_OBJECT_0},
    Media::Audio,
    System::{Performance, SystemServices, Threading},
};

use crate::{
    host::{
        emit_error, equilibrium::fill_equilibrium, latch::Latch, ErrorCallbackArc,
    },
    capture_integrity::{self, CaptureIntegrityHandle},
    output_diagnostics::OutputDiagnosticsHandle,
    traits::StreamTrait,
    Data, Error, ErrorKind, FrameCount, InputCallbackInfo, InputStreamTimestamp,
    OutputCallbackInfo, OutputStreamTimestamp, ResultExt, SampleFormat, SampleRate, StreamConfig,
    StreamInstant,
};

/// Returns the current default audio endpoint for `flow`, or `None` if none exists.
///
/// Used by `OnDeviceStateChanged` and `OnDeviceRemoved` to cover the edge case where the
/// default device becomes unavailable with no replacement: in that situation Windows does
/// not fire `OnDefaultDeviceChanged`, so these callbacks must signal the run loop instead.
/// When a replacement *does* exist this returns `Some` and we skip signalling, letting
/// `OnDefaultDeviceChanged` fire as the sole notifier and avoiding a double wakeup.
fn get_current_default(flow: Audio::EDataFlow) -> Option<Audio::IMMDevice> {
    super::device::current_default_endpoint(flow)
}

/// Fires a Windows auto-reset event when the system default audio device changes.
pub(crate) struct DefaultDeviceMonitor {
    enumerator: Audio::IMMDeviceEnumerator,
    client: Audio::IMMNotificationClient,
    event: Foundation::HANDLE,
    pub(crate) flow: Audio::EDataFlow,
    pub(crate) pending_device_changed: Arc<AtomicBool>,
    capture_integrity: CaptureIntegrityHandle,
}

// SAFETY: `IMMDeviceEnumerator` and `IMMNotificationClient` are COM objects used only for
// register/unregister (in new/drop) and `SetEvent` (from the Windows notification thread).
// All of these are thread-safe operations on Windows.
unsafe impl Send for DefaultDeviceMonitor {}
unsafe impl Sync for DefaultDeviceMonitor {}

impl DefaultDeviceMonitor {
    pub fn new(
        enumerator: Audio::IMMDeviceEnumerator,
        flow: Audio::EDataFlow,
    ) -> Result<Self, Error> {
        let event =
            unsafe { Threading::CreateEventW(None, false, false, None).map_err(Error::from)? };

        let pending_device_changed = Arc::new(AtomicBool::new(false));
        let capture_integrity = CaptureIntegrityHandle::default();
        let client: Audio::IMMNotificationClient = DefaultDeviceNotificationImpl {
            flow,
            event,
            pending_device_changed: pending_device_changed.clone(),
            _callback_guard: capture_integrity.callback_guard(),
            capture_integrity: capture_integrity.clone(),
        }
        .into();

        unsafe {
            enumerator
                .RegisterEndpointNotificationCallback(&client)
                .map_err(Error::from)?;
        }

        Ok(Self {
            enumerator,
            client,
            event,
            flow,
            pending_device_changed,
            capture_integrity,
        })
    }
}

impl Drop for DefaultDeviceMonitor {
    fn drop(&mut self) {
        // Ensure COM is initialised on this thread before making COM calls. Drop can run on
        // any thread (e.g. the audio run thread), which may not have called CoInitialize.
        crate::host::com::com_initialized();
        unsafe {
            // Synchronous: waits for any in-progress IMMNotificationClient callback to finish
            // before returning. Notification callbacks must not invoke the user error callback:
            // if the user dropped the Stream in response, this call would deadlock waiting for
            // the in-progress callback. Instead, callbacks set `pending_device_changed` and
            // the audio thread delivers the error on its next iteration.
            //
            // Only close the event handle on success; if unregister fails the callback may
            // still hold a reference and could later call SetEvent on a closed/reused handle.
            if self
                .enumerator
                .UnregisterEndpointNotificationCallback(&self.client)
                .is_ok()
            {
                let _ = Foundation::CloseHandle(self.event);
            }
        }
    }
}

#[windows::core::implement(Audio::IMMNotificationClient)]
struct DefaultDeviceNotificationImpl {
    flow: Audio::EDataFlow,
    event: Foundation::HANDLE,
    pending_device_changed: Arc<AtomicBool>,
    _callback_guard: capture_integrity::CallbackGuard,
    capture_integrity: CaptureIntegrityHandle,
}

impl Audio::IMMNotificationClient_Impl for DefaultDeviceNotificationImpl_Impl {
    fn OnDefaultDeviceChanged(
        &self,
        flow: Audio::EDataFlow,
        role: Audio::ERole,
        _pwstrdefaultdeviceid: &windows::core::PCWSTR,
    ) -> windows::core::Result<()> {
        if flow == self.flow && role == Audio::eConsole {
            self.capture_integrity.latch(capture_integrity::CONFIG_CHANGED);
            // SAFETY: event handle is valid for the lifetime of DefaultDeviceMonitor, which
            // outlives all uses of this HANDLE copy.
            unsafe {
                if Threading::SetEvent(self.event).is_err() {
                    self.pending_device_changed.store(true, Ordering::Relaxed);
                }
            }
        }
        Ok(())
    }

    fn OnDeviceStateChanged(
        &self,
        _pwstrdeviceid: &windows::core::PCWSTR,
        dwnewstate: Audio::DEVICE_STATE,
    ) -> windows::core::Result<()> {
        // `DEVICE_STATE_UNPLUGGED`: physical jack disconnected; endpoint still exists in the
        // collection but produces no audio. `OnDeviceRemoved` does *not* fire for this state.
        // `DEVICE_STATE_NOTPRESENT`: hardware absent; endpoint may persist as a ghost record.
        // `DEVICE_STATE_DISABLED`: device was manually disabled by the user.
        //
        // Only signal when there is no replacement default; if one exists `OnDefaultDeviceChanged`
        // will fire instead, avoiding a double wakeup.
        let is_unavailable = dwnewstate == Audio::DEVICE_STATE_DISABLED
            || dwnewstate == Audio::DEVICE_STATE_NOTPRESENT
            || dwnewstate == Audio::DEVICE_STATE_UNPLUGGED;
        if is_unavailable && get_current_default(self.flow).is_none() {
            self.capture_integrity.latch(capture_integrity::CONFIG_CHANGED);
            // SAFETY: event handle is valid for the lifetime of DefaultDeviceMonitor.
            unsafe {
                if Threading::SetEvent(self.event).is_err() {
                    self.pending_device_changed.store(true, Ordering::Relaxed);
                }
            }
        }
        Ok(())
    }

    fn OnDeviceAdded(&self, _pwstrdeviceid: &windows::core::PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDeviceRemoved(&self, _pwstrdeviceid: &windows::core::PCWSTR) -> windows::core::Result<()> {
        // Only signal when there is no replacement default; if one exists `OnDefaultDeviceChanged`
        // will fire instead, avoiding a double wakeup.
        if get_current_default(self.flow).is_none() {
            self.capture_integrity.latch(capture_integrity::CONFIG_CHANGED);
            // SAFETY: event handle is valid for the lifetime of DefaultDeviceMonitor.
            unsafe {
                if Threading::SetEvent(self.event).is_err() {
                    self.pending_device_changed.store(true, Ordering::Relaxed);
                }
            }
        }
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _pwstrdeviceid: &windows::core::PCWSTR,
        _key: &PROPERTYKEY,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

pub struct Stream {
    capture_integrity: Option<CaptureIntegrityHandle>,
    output_diagnostics: Option<OutputDiagnosticsHandle>,
    /// The high-priority audio processing thread calling callbacks.
    /// Option used for moving out in destructor.
    ///
    /// TODO: Actually set the thread priority.
    thread: Option<JoinHandle<()>>,

    // Commands processed by the `run()` method that is currently running.
    // `pending_scheduled_event` must be signalled whenever a command is added here, so that it
    // will get picked up.
    commands: Sender<Command>,

    // This event is signalled after a new entry is added to `commands`, so that the `run()`
    // method can be notified.
    pending_scheduled_event: Foundation::HANDLE,

    // Callback size in frames.
    period_frames: FrameCount,

    // QueryPerformanceFrequency result, cached at construction (constant for the system lifetime).
    qpc_frequency: u64,

    // Present for default-device streams. Dropped after the run thread joins, ensuring the
    // HANDLE is not waited on when it is closed.
    _default_device_monitor: Option<DefaultDeviceMonitor>,

    // Latch that ensures no callbacks fire before the caller receives the `Stream` handle.
    latch: Latch,
}

// SAFETY: Windows Event HANDLEs are safe to send between threads - they are designed for
// synchronization. All fields of Stream are Send:
// - JoinHandle<()> is Send
// - Sender<Command> is Send
// - Foundation::HANDLE is Send (Windows synchronization primitive)
// - Latch is Send
// See: https://learn.microsoft.com/en-us/windows/win32/api/synchapi/nf-synchapi-createeventa
unsafe impl Send for Stream {}

// SAFETY: Windows Event HANDLEs are safe to access from multiple threads simultaneously.
// All synchronization operations (SetEvent, WaitForSingleObject) are thread-safe.
// All fields of Stream are Sync:
// - JoinHandle<()> is Sync
// - Sender<Command> is Sync (uses internal synchronization)
// - Foundation::HANDLE for event objects supports concurrent access
// - Latch is Sync
// The audio thread owns all COM objects, so no cross-thread COM access occurs.
unsafe impl Sync for Stream {}

// Compile-time assertion that Stream is Send and Sync
crate::assert_stream_send!(Stream);
crate::assert_stream_sync!(Stream);

struct RunContext {
    // Streams that have been created in this event loop.
    stream: StreamInner,

    // Handles corresponding to the `event` field of each element of `voices`. Must always be in
    // sync with `voices`, except that the first element is always `pending_scheduled_event`.
    handles: Vec<Foundation::HANDLE>,

    commands: Receiver<Command>,

    // Set by a device-change notification callback when SetEvent fails.
    pending_device_changed: Option<Arc<AtomicBool>>,

    // Set when this stream tracks the default device, rather than a pinned one.
    default_device_flow: Option<Audio::EDataFlow>,

    // Owned here so the worker thread closes it on exit in a self-join case.
    pending_scheduled_event: Foundation::HANDLE,
}

impl Drop for RunContext {
    fn drop(&mut self) {
        unsafe {
            let _ = Foundation::CloseHandle(self.pending_scheduled_event);
        }
    }
}

// Once we start running the eventloop, the RunContext will not be moved.
unsafe impl Send for RunContext {}

pub enum Command {
    PlayStream,
    PauseStream,
    Terminate,
}

pub enum AudioClientFlow {
    Render {
        render_client: Audio::IAudioRenderClient,
        diagnostics: OutputDiagnosticsHandle,
    },
    Capture {
        capture_client: Audio::IAudioCaptureClient,
    },
}

pub struct StreamInner {
    pub audio_client: Audio::IAudioClient,
    pub audio_clock: Audio::IAudioClock,
    pub client_flow: AudioClientFlow,
    // Event that is signalled by WASAPI whenever audio data must be written.
    pub event: Foundation::HANDLE,
    // True if the stream is currently playing. False if paused.
    pub playing: bool,
    // Number of frames of audio data in the underlying buffer allocated by WASAPI.
    pub max_frames_in_buffer: FrameCount,
    // Callback size in frames.
    pub period_frames: FrameCount,
    // Number of bytes that each frame occupies.
    pub bytes_per_frame: u16,
    // The configuration with which the stream was created.
    pub config: StreamConfig,
    // The sample format with which the stream was created.
    pub sample_format: SampleFormat,
    // Hardware pipeline latency.
    pub stream_latency: Duration,
}

impl Stream {
    pub(crate) fn new_input<D>(
        stream_inner: StreamInner,
        mut data_callback: D,
        error_callback: ErrorCallbackArc,
        default_device_monitor: Option<DefaultDeviceMonitor>,
    ) -> Result<Stream, Error>
    where
        D: FnMut(&Data, &InputCallbackInfo) + Send + 'static,
    {
        // The performance-counter frequency is fixed for this Windows boot.
        // Validate it before acquiring resources and share it with the audio
        // thread; never query the frequency in the packet callback.
        let mut qpc_frequency: i64 = 0;
        unsafe { Performance::QueryPerformanceFrequency(&mut qpc_frequency) }
            .map_err(Error::from)?;
        let qpc_frequency = u64::try_from(qpc_frequency)
            .ok().filter(|frequency| *frequency > 0)
            .ok_or_else(|| Error::with_message(ErrorKind::BackendError, "invalid QPC frequency"))?;
        let capture_integrity = default_device_monitor.as_ref()
            .map(|monitor| monitor.capture_integrity.clone())
            .unwrap_or_else(CaptureIntegrityHandle::with_wasapi_prefix);
        let callback_guard = capture_integrity.callback_guard();
        let callback_integrity = capture_integrity.clone();
        let pending_scheduled_event = unsafe {
            Threading::CreateEventA(None, false, false, windows::core::PCSTR(ptr::null()))
        }
        .expect("cpal: could not create input stream event");
        let (tx, rx) = channel();

        let period_frames = stream_inner.period_frames;
        let mut handles = vec![pending_scheduled_event, stream_inner.event];
        if let Some(ref monitor) = default_device_monitor {
            handles.push(monitor.event);
        }

        let pending_device_changed = default_device_monitor
            .as_ref()
            .map(|m| m.pending_device_changed.clone());
        let default_device_flow = default_device_monitor.as_ref().map(|m| m.flow);
        let run_context = RunContext {
            handles,
            stream: stream_inner,
            commands: rx,
            pending_device_changed,
            default_device_flow,
            pending_scheduled_event,
        };

        // The latch is released just before the `Stream` is returned so the worker cannot fire any
        // callbacks before the caller has the handle.
        let mut latch = Latch::new();
        let waiter = latch.waiter();

        let thread = thread::Builder::new()
            .name("cpal_wasapi_in".to_owned())
            .spawn(move || {
                let _callback_guard = callback_guard;
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    waiter.wait();
                    run_input(run_context, &mut data_callback, &error_callback, &callback_integrity, qpc_frequency)
                }));
                if result.is_err() {
                    callback_integrity.latch_diagnostic(capture_integrity::STREAM_ERROR,
                        capture_integrity::stage::THREAD_PANIC, 0, 0, 0);
                }
            })
            .map_err(|e| {
                Error::with_message(
                    ErrorKind::ResourceExhausted,
                    format!("Failed to create audio thread: {e}"),
                )
            })?;

        latch.add_thread(thread.thread().clone());
        let stream = Stream {
            capture_integrity: Some(capture_integrity),
            output_diagnostics: None,
            thread: Some(thread),
            commands: tx,
            pending_scheduled_event,
            period_frames,
            qpc_frequency,
            _default_device_monitor: default_device_monitor,
            latch,
        };
        Ok(stream)
    }

    pub(crate) fn new_output<D>(
        stream_inner: StreamInner,
        mut data_callback: D,
        error_callback: ErrorCallbackArc,
        default_device_monitor: Option<DefaultDeviceMonitor>,
    ) -> Result<Stream, Error>
    where
        D: FnMut(&mut Data, &OutputCallbackInfo) + Send + 'static,
    {
        let AudioClientFlow::Render { diagnostics, .. } = &stream_inner.client_flow else {
            unreachable!("output streams use a render client");
        };
        let output_diagnostics = Some(diagnostics.clone());
        let pending_scheduled_event = unsafe {
            Threading::CreateEventA(None, false, false, windows::core::PCSTR(ptr::null()))
        }
        .expect("cpal: could not create output stream event");
        let (tx, rx) = channel();

        let period_frames = stream_inner.period_frames;
        let mut qpc_frequency: i64 = 0;
        unsafe {
            Performance::QueryPerformanceFrequency(&mut qpc_frequency)
                .expect("QueryPerformanceFrequency failed");
            debug_assert_ne!(qpc_frequency, 0, "QueryPerformanceFrequency returned zero");
        }

        let mut handles = vec![pending_scheduled_event, stream_inner.event];
        if let Some(ref monitor) = default_device_monitor {
            handles.push(monitor.event);
        }

        let pending_device_changed = default_device_monitor
            .as_ref()
            .map(|m| m.pending_device_changed.clone());
        let default_device_flow = default_device_monitor.as_ref().map(|m| m.flow);
        let run_context = RunContext {
            handles,
            stream: stream_inner,
            commands: rx,
            pending_device_changed,
            default_device_flow,
            pending_scheduled_event,
        };

        // The latch is released just before the `Stream` is returned so the worker cannot fire any
        // callbacks before the caller has the handle.
        let mut latch = Latch::new();
        let waiter = latch.waiter();

        let thread = thread::Builder::new()
            .name("cpal_wasapi_out".to_owned())
            .spawn(move || {
                waiter.wait();
                run_output(run_context, &mut data_callback, &error_callback)
            })
            .map_err(|e| {
                Error::with_message(
                    ErrorKind::ResourceExhausted,
                    format!("Failed to create audio thread: {e}"),
                )
            })?;

        latch.add_thread(thread.thread().clone());
        let stream = Stream {
            capture_integrity: None,
            output_diagnostics,
            thread: Some(thread),
            commands: tx,
            pending_scheduled_event,
            period_frames,
            qpc_frequency: qpc_frequency as u64,
            _default_device_monitor: default_device_monitor,
            latch,
        };
        Ok(stream)
    }

    /// Releases the latch so the worker thread can begin processing audio callbacks.
    pub(crate) fn signal_ready(&self) {
        self.latch.release();
    }

    fn push_command(&self, command: Command) -> Result<(), Error> {
        let invalidated = || {
            Error::with_message(
                ErrorKind::StreamInvalidated,
                "Stream command channel closed",
            )
        };
        self.commands.send(command).map_err(|_| invalidated())?;
        unsafe {
            // The worker thread may have already closed this handle on exit.
            Threading::SetEvent(self.pending_scheduled_event).map_err(|_| invalidated())?;
        }
        Ok(())
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // Release the latch in case the stream is dropped before signal_ready() was called.
        self.signal_ready();

        let _ = self.push_command(Command::Terminate);
        if let Some(handle) = self.thread.take() {
            // Prevent self-join: Terminate was sent; the thread exits after the current callback
            // returns. pending_scheduled_event is closed by RunContext::drop on the worker thread,
            // covering both the self-join case (where we cannot join here) and the normal case
            // (where the thread exits and drops RunContext before join() returns).
            if handle.thread().id() != std::thread::current().id() {
                let _ = handle.join();
            }
        }
    }
}

impl StreamTrait for Stream {
    fn capture_integrity_handle(&self) -> Option<CaptureIntegrityHandle> {
        self.capture_integrity.clone()
    }

    fn output_diagnostics_handle(&self) -> Option<OutputDiagnosticsHandle> {
        self.output_diagnostics.clone()
    }

    fn play(&self) -> Result<(), Error> {
        self.push_command(Command::PlayStream)
    }

    fn pause(&self) -> Result<(), Error> {
        self.push_command(Command::PauseStream)
    }

    fn now(&self) -> StreamInstant {
        let mut counter: i64 = 0;
        unsafe {
            Performance::QueryPerformanceCounter(&mut counter)
                .expect("QueryPerformanceCounter failed");
        }
        // Convert to 100-nanosecond units first, matching the precision of WASAPI QPCPosition
        // values delivered to callbacks. This keeps `now()` on the same 100 ns grid as
        // callback/capture/playback instants, avoiding false sub-100 ns deltas.
        let units_100ns = counter as u128 * 10_000_000 / self.qpc_frequency as u128;
        let nanos = units_100ns * 100;
        StreamInstant::new(
            (nanos / 1_000_000_000) as u64,
            (nanos % 1_000_000_000) as u32,
        )
    }

    fn buffer_size(&self) -> Result<FrameCount, Error> {
        Ok(self.period_frames)
    }
}

impl Drop for StreamInner {
    fn drop(&mut self) {
        unsafe {
            let _ = Foundation::CloseHandle(self.event);
        }
    }
}

// Process any pending commands that are queued within the `RunContext`.
// Returns `true` if the loop should continue running, `false` if it should terminate.
fn process_commands(
    run_context: &mut RunContext,
    integrity: Option<&CaptureIntegrityHandle>,
    mut frames_written: Option<&mut u64>,
) -> Result<bool, Error> {
    // Process the pending commands.
    for command in run_context.commands.try_iter() {
        match command {
            Command::PlayStream => unsafe {
                if !run_context.stream.playing {
                    let stream = &run_context.stream;
                    if let AudioClientFlow::Render { render_client, .. } = &stream.client_flow {
                        prefill_render_silence(
                            stream.max_frames_in_buffer,
                            frames_written
                                .as_deref_mut()
                                .expect("render frames are tracked"),
                            || stream.audio_client.GetCurrentPadding(),
                            |frames| render_client.GetBuffer(frames),
                            |frames, flags| render_client.ReleaseBuffer(frames, flags),
                        )?;
                    }
                    if let Err(error) = run_context.stream.audio_client.Start() {
                        if let Some(handle) = integrity { handle.latch_diagnostic(capture_integrity::STREAM_ERROR,
                            capture_integrity::stage::CONTROL, error.code().0, 1, 0); }
                        return Err(Error::from(error));
                    }
                    run_context.stream.playing = true;
                }
            },
            Command::PauseStream => unsafe {
                if run_context.stream.playing {
                    if let Err(error) = run_context.stream.audio_client.Stop() {
                        if let Some(handle) = integrity { handle.latch_diagnostic(capture_integrity::STREAM_ERROR,
                            capture_integrity::stage::CONTROL, error.code().0, 2, 0); }
                        return Err(Error::from(error));
                    }
                    run_context.stream.playing = false;
                }
            },
            Command::Terminate => {
                return Ok(false);
            }
        }
    }

    Ok(true)
}
// Wait for any of the given handles to be signalled.
//
// Returns the index of the `handle` that was signalled, or an `Err` if
// `WaitForMultipleObjectsEx` fails.
//
// This is called when the `run` thread is ready to wait for the next event. The
// next event might be some command submitted by the user (the first handle) or
// might indicate that one of the streams is ready to deliver or receive audio.
fn wait_for_handle_signal(handles: &[Foundation::HANDLE], integrity: Option<&CaptureIntegrityHandle>) -> Result<usize, Error> {
    debug_assert!(handles.len() <= SystemServices::MAXIMUM_WAIT_OBJECTS as usize);
    let result = unsafe {
        Threading::WaitForMultipleObjectsEx(
            handles,
            false,               // Don't wait for all, just wait for the first
            Threading::INFINITE, // TODO: allow setting a timeout
            false,               // irrelevant parameter here
        )
    };
    if result == Foundation::WAIT_FAILED {
        if let Some(handle) = integrity {
            let code = unsafe { Foundation::GetLastError().0 };
            let hresult = if code == 0 { 0 } else { ((code & 0xffff) | 0x8007_0000) as i32 };
            handle.latch_diagnostic(capture_integrity::STREAM_ERROR,
                capture_integrity::stage::WAIT, hresult, handles.len() as u64, 0);
        }
        return Err(Error::with_message(
            ErrorKind::StreamInvalidated,
            "Failed to wait for audio event",
        ));
    }
    // Notifying the corresponding task handler.
    let handle_idx = (result.0 - WAIT_OBJECT_0.0) as usize;
    Ok(handle_idx)
}

// Get the number of available frames that are available for writing/reading.
#[inline]
fn get_available_frames(stream: &StreamInner) -> Result<FrameCount, Error> {
    unsafe {
        let padding = stream
            .audio_client
            .GetCurrentPadding()
            .context("Failed to get current padding")?;
        Ok(stream.max_frames_in_buffer - padding)
    }
}

fn run_input(
    mut run_ctxt: RunContext,
    data_callback: &mut dyn FnMut(&Data, &InputCallbackInfo),
    error_callback: &ErrorCallbackArc,
    integrity: &CaptureIntegrityHandle,
    qpc_frequency: u64,
) {
    #[cfg(feature = "realtime")]
    if let Err(err) = boost_current_thread_priority(
        run_ctxt.stream.period_frames,
        run_ctxt.stream.config.sample_rate,
    ) {
        integrity.warn(capture_integrity::REALTIME_PRIORITY_UNAVAILABLE);
        let _ = err; // sticky input fault is polled outside the real-time thread
    }

    let stream = &run_ctxt.stream;
    // One aligned, preallocated buffer serves both silent packets and I24
    // conversion; no allocation is performed while processing audio.
    let scratch_bytes = stream.max_frames_in_buffer as usize * stream.bytes_per_frame as usize;
    let mut scratch_buffer = vec![0_u64; scratch_bytes.div_ceil(size_of::<u64>())].into_boxed_slice();
    let mut packet_tracker = InputPacketTracker::default();

    loop {
        match process_commands_and_await_signal(&mut run_ctxt, error_callback, Some(integrity), None) {
            ControlFlow::Break(()) => break,
            ControlFlow::Continue(false) => continue,
            ControlFlow::Continue(true) => {}
        }
        let capture_client = match run_ctxt.stream.client_flow {
            AudioClientFlow::Capture { ref capture_client } => capture_client.clone(),
            _ => unreachable!(),
        };
        if let Err(err) = process_input(
            &run_ctxt.stream,
            capture_client,
            data_callback,
            &mut scratch_buffer,
            &mut packet_tracker,
            integrity,
            qpc_frequency,
        ) {
            integrity.latch(capture_integrity::STREAM_ERROR);
            let _ = err; // do not execute arbitrary user callbacks on this thread
            break;
        }
    }
}

fn run_output(
    mut run_ctxt: RunContext,
    data_callback: &mut dyn FnMut(&mut Data, &OutputCallbackInfo),
    error_callback: &ErrorCallbackArc,
) {
    #[cfg(feature = "realtime")]
    if let Err(err) = boost_current_thread_priority(
        run_ctxt.stream.period_frames,
        run_ctxt.stream.config.sample_rate,
    ) {
        let AudioClientFlow::Render { diagnostics, .. } = &run_ctxt.stream.client_flow else {
            unreachable!("output streams use a render client");
        };
        diagnostics.mark_priority_fallback();
        emit_error(error_callback, err);
    }

    // The clock frequency is constant for the stream's lifetime.
    let clock_frequency = match unsafe { run_ctxt.stream.audio_clock.GetFrequency() }
        .context("Failed to get audio clock frequency")
    {
        Ok(0) => {
            emit_error(
                error_callback,
                Error::with_message(
                    ErrorKind::BackendError,
                    "IAudioClock::GetFrequency returned zero",
                ),
            );
            return;
        }
        Ok(frequency) => frequency,
        Err(err) => {
            emit_error(error_callback, err);
            return;
        }
    };
    let mut frames_written: u64 = 0;

    loop {
        match process_commands_and_await_signal(
            &mut run_ctxt,
            error_callback,
            None,
            Some(&mut frames_written),
        ) {
            ControlFlow::Break(()) => break,
            ControlFlow::Continue(false) => continue,
            ControlFlow::Continue(true) => {}
        }
        let AudioClientFlow::Render {
            render_client,
            diagnostics,
        } = &run_ctxt.stream.client_flow
        else {
            unreachable!("output streams use a render client");
        };
        if let Err(err) = process_output(
            &run_ctxt.stream,
            render_client,
            diagnostics,
            data_callback,
            clock_frequency,
            &mut frames_written,
        ) {
            emit_error(error_callback, err);
            break;
        }
    }
}

/// Attempts to elevate the current thread to real-time or high-priority scheduling.
#[cfg(feature = "realtime")]
fn boost_current_thread_priority(
    period_frames: FrameCount,
    sample_rate: SampleRate,
) -> Result<(), Error> {
    match audio_thread_priority::promote_current_thread_to_real_time(period_frames, sample_rate) {
        Ok(_) => Ok(()),
        Err(_) => unsafe {
            let thread_handle = Threading::GetCurrentThread();
            Threading::SetThreadPriority(thread_handle, Threading::THREAD_PRIORITY_TIME_CRITICAL)
                .context("Failed to promote audio thread to real-time priority")
        },
    }
}

// WASAPI never rebinds the IAudioClient, so report what's actually true instead of DeviceChanged.
fn default_device_change_error(flow: Option<Audio::EDataFlow>) -> Error {
    match flow.and_then(get_current_default) {
        None => ErrorKind::DeviceNotAvailable.into(),
        Some(_) => ErrorKind::StreamInvalidated.into(),
    }
}

fn process_commands_and_await_signal(
    run_context: &mut RunContext,
    error_callback: &ErrorCallbackArc,
    integrity: Option<&CaptureIntegrityHandle>,
    frames_written: Option<&mut u64>,
) -> ControlFlow<(), bool> {
    // Process queued commands.
    match process_commands(run_context, integrity, frames_written) {
        Ok(true) => (),
        Ok(false) => return ControlFlow::Break(()),
        Err(err) => {
            if let Some(handle) = integrity { handle.latch(capture_integrity::STREAM_ERROR); }
            else { emit_error(error_callback, err); }
            return ControlFlow::Break(());
        }
    };

    if let Some(ref flag) = run_context.pending_device_changed {
        if flag.swap(false, Ordering::Relaxed) {
            if let Some(handle) = integrity { handle.latch(capture_integrity::CONFIG_CHANGED); }
            else { emit_error(error_callback, default_device_change_error(run_context.default_device_flow)); }
        }
    }

    // Wait for any of the handles to be signalled.
    let handle_idx = match wait_for_handle_signal(&run_context.handles, integrity) {
        Ok(idx) => idx,
        Err(err) => {
            if let Some(handle) = integrity { handle.latch(capture_integrity::STREAM_ERROR); }
            else { emit_error(error_callback, err); }
            return ControlFlow::Break(());
        }
    };

    // Handle layout: 0 = pending_scheduled_event (commands), 1 = WASAPI audio event,
    // 2+ = default-device change event (only present for default-device streams).
    // Continue(true)  = audio event fired, proceed to process audio this iteration.
    // Continue(false) = command or device-change event, loop around and wait again.
    if handle_idx >= 2 {
        if let Some(handle) = integrity { handle.latch(capture_integrity::CONFIG_CHANGED); }
        else { emit_error(error_callback, default_device_change_error(run_context.default_device_flow)); }
        return ControlFlow::Continue(false);
    }
    ControlFlow::Continue(handle_idx != 0)
}

/// Convert an input packet without allocating. WASAPI permits a NULL pointer
/// for SILENT packets and requires consumers to synthesize equilibrium data.
unsafe fn prepare_capture_packet(
    buffer: *mut u8,
    frames: u32,
    flags: u32,
    bytes_per_frame: u16,
    format: SampleFormat,
    scratch: &mut [u64],
) -> Result<(*mut (), usize), Error> {
    let byte_count = (frames as usize).checked_mul(bytes_per_frame as usize)
        .ok_or_else(|| Error::with_message(ErrorKind::BackendError, "capture packet size overflow"))?;
    let scratch_len = scratch.len().checked_mul(size_of::<u64>())
        .ok_or_else(|| Error::with_message(ErrorKind::BackendError, "capture scratch size overflow"))?;
    if byte_count > scratch_len || byte_count % format.sample_size() != 0 {
        return Err(Error::with_message(ErrorKind::BackendError, "capture packet exceeds configured buffer"));
    }
    let samples = byte_count / format.sample_size();
    let scratch_bytes = slice::from_raw_parts_mut(scratch.as_mut_ptr().cast::<u8>(), scratch_len);
    if flags & Audio::AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
        fill_equilibrium(&mut scratch_bytes[..byte_count], format);
        return Ok((scratch_bytes.as_mut_ptr().cast(), samples));
    }
    if buffer.is_null() {
        return Err(Error::with_message(ErrorKind::BackendError, "capture packet has a null data pointer"));
    }
    if format == SampleFormat::I24 {
        let source = slice::from_raw_parts(buffer.cast::<i32>(), byte_count / size_of::<i32>());
        let dst = slice::from_raw_parts_mut(scratch.as_mut_ptr().cast::<i32>(), source.len());
        for (target, value) in dst.iter_mut().zip(source) { *target = *value >> 8; }
        Ok((dst.as_mut_ptr().cast(), samples))
    } else {
        Ok((buffer.cast(), samples))
    }
}

fn capture_packet_faults(flags: u32, seen_packet: bool) -> u32 {
    let mut faults = 0;
    // The flag is undefined on the first packet after Start.
    if seen_packet && flags & Audio::AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0 {
        faults |= capture_integrity::OVERRUN;
    }
    if flags & Audio::AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0 {
        faults |= capture_integrity::TIMESTAMP_INVALID;
    }
    faults
}

#[derive(Default)]
struct InputPacketTracker {
    next_device_position: Option<u64>,
    delivered_frames: u64,
}

impl InputPacketTracker {
    /// Plan only; committed watermark is advanced strictly after ReleaseBuffer.
    fn inspect(&self, position: u64, frames: u32, flags: u32) -> Result<(u64, u64), u32> {
        let flags = capture_packet_faults(flags, self.next_device_position.is_some());
        if flags != 0 { return Err(flags); }
        if self.next_device_position.is_some_and(|expected| expected != position) {
            return Err(capture_integrity::OVERRUN);
        }
        let next_position = position.checked_add(u64::from(frames)).ok_or(capture_integrity::STREAM_ERROR)?;
        let delivered = self.delivered_frames.checked_add(u64::from(frames)).ok_or(capture_integrity::STREAM_ERROR)?;
        Ok((next_position, delivered))
    }

    fn commit(&mut self, candidate: (u64, u64), handle: &CaptureIntegrityHandle) {
        let start = self.delivered_frames;
        self.next_device_position = Some(candidate.0);
        self.delivered_frames = candidate.1;
        if handle.faults() == 0 { handle.publish_clean_through(start, candidate.1); }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum InputPacketOutputError {
    FrameCountMismatch = 1,
    MissingFlags = 2,
    MissingDevicePosition = 3,
    MissingQpcPosition = 4,
}

struct InputPacketOutput {
    buffer: *mut u8,
    flags: u32,
    device_position: u64,
    qpc_position: u64,
}

/// Only inspect outputs after proving that GetBuffer returned the expected,
/// nonempty packet. A zero-sized or mismatched packet may leave them unwritten.
fn inspect_input_packet_output<F>(
    expected_frames: u32,
    actual_frames: u32,
    read_output: F,
) -> Result<Option<InputPacketOutput>, InputPacketOutputError>
where
    F: FnOnce() -> InputPacketOutput,
{
    if actual_frames != expected_frames || actual_frames == u32::MAX {
        return Err(InputPacketOutputError::FrameCountMismatch);
    }
    if actual_frames == 0 {
        return Ok(None);
    }
    let output = read_output();
    if output.flags == u32::MAX {
        return Err(InputPacketOutputError::MissingFlags);
    }
    if output.device_position == u64::MAX {
        return Err(InputPacketOutputError::MissingDevicePosition);
    }
    if output.qpc_position == u64::MAX {
        return Err(InputPacketOutputError::MissingQpcPosition);
    }
    Ok(Some(output))
}

// Once GetBuffer has handed us a packet, every path must release it exactly
// once. The guard also covers an unwinding data callback or clock helper.
// Successful release is required before publishing the clean prefix.
struct InputPacketRelease<'a, R: FnOnce(u32) -> windows::core::Result<()>> {
    release: Option<R>,
    frames: u32,
    integrity: &'a CaptureIntegrityHandle,
}

impl<R: FnOnce(u32) -> windows::core::Result<()>> InputPacketRelease<'_, R> {
    fn release_once(&mut self, frames_read: u32) -> windows::core::Result<()> {
        let Some(release) = self.release.take() else { return Ok(()); };
        let result = release(frames_read);
        if let Err(error) = &result {
            self.integrity.latch_diagnostic(capture_integrity::STREAM_ERROR | capture_integrity::RELEASE_FAILED,
                capture_integrity::stage::RELEASE_BUFFER, error.code().0, self.frames as u64, 0);
        }
        result
    }
}

impl<R: FnOnce(u32) -> windows::core::Result<()>> Drop for InputPacketRelease<'_, R> {
    // An early return or unwinding callback has not completed consumption.
    fn drop(&mut self) { let _ = self.release_once(0); }
}

fn finish_input_packet<T, D, R>(
    timestamp: T,
    data_callback: D,
    release: R,
    frames: u32,
    packet_tracker: &mut InputPacketTracker,
    candidate: (u64, u64),
    integrity: &CaptureIntegrityHandle,
) -> Result<(), Error>
where
    T: FnOnce() -> Result<InputStreamTimestamp, Error>,
    D: FnOnce(InputStreamTimestamp),
    R: FnOnce(u32) -> windows::core::Result<()>,
{
    let mut packet = InputPacketRelease { release: Some(release), frames, integrity };
    let timestamp = timestamp()?;
    data_callback(timestamp);
    // A normal callback return permits CPAL to release the whole packet. It
    // does not prove application queue acceptance: commit separately checks
    // the application's exact acknowledgement before publishing a cutoff.
    packet.release_once(frames).map_err(Error::from)?;
    packet_tracker.commit(candidate, integrity);
    Ok(())
}

/// Validate GetBuffer outputs without touching them on empty or mismatched
/// frame counts. If a nonempty packet is invalid, release it as unread.
fn validate_input_packet_output<F, R>(
    expected_frames: u32,
    actual_frames: u32,
    read_output: F,
    release_unread: R,
    integrity: &CaptureIntegrityHandle,
) -> Result<Option<InputPacketOutput>, Error>
where
    F: FnOnce() -> InputPacketOutput,
    R: FnOnce(u32) -> windows::core::Result<()>,
{
    match inspect_input_packet_output(expected_frames, actual_frames, read_output) {
        Ok(output) => Ok(output),
        Err(reason) => {
            integrity.latch_diagnostic(capture_integrity::STREAM_ERROR,
                capture_integrity::stage::PACKET_FORMAT, 0,
                ((expected_frames as u64) << 32) | actual_frames as u64, reason as u64);
            if actual_frames != 0 {
                let mut packet = InputPacketRelease {
                    release: Some(release_unread), frames: 0, integrity,
                };
                // Failure is independently sticky via RELEASE_FAILED; retain
                // PACKET_FORMAT as the first diagnostic and still stop.
                let _ = packet.release_once(0);
            }
            Err(Error::with_message(ErrorKind::BackendError, "invalid or mismatched capture packet outputs"))
        }
    }
}

fn release_unread_input_packet<R>(release: R, integrity: &CaptureIntegrityHandle)
where
    R: FnOnce(u32) -> windows::core::Result<()>,
{
    let mut packet = InputPacketRelease { release: Some(release), frames: 0, integrity };
    let _ = packet.release_once(0);
}

#[cfg(test)]
mod capture_packet_tests {
    use super::*;

    #[test]
    fn silent_null_packet_uses_aligned_preallocated_silence() {
        let mut scratch = [u64::MAX; 4];
        let (data, samples) = unsafe { prepare_capture_packet(
            ptr::null_mut(), 2, Audio::AUDCLNT_BUFFERFLAGS_SILENT.0 as u32,
            8, SampleFormat::F32, &mut scratch,
        ) }.unwrap();
        assert_eq!(samples, 4);
        assert_eq!(unsafe { slice::from_raw_parts(data.cast::<f32>(), samples) }, &[0.0; 4]);
        assert_eq!(capture_packet_faults(Audio::AUDCLNT_BUFFERFLAGS_SILENT.0 as u32, true), 0);
    }

    #[test]
    fn unsigned_silence_uses_equilibrium_not_zero_and_never_reads_source() {
        let mut scratch = [0_u64; 2];
        let mut garbage = [1_u8, 2, 3, 4];
        let (data, count) = unsafe { prepare_capture_packet(
            garbage.as_mut_ptr(), 4, Audio::AUDCLNT_BUFFERFLAGS_SILENT.0 as u32,
            1, SampleFormat::U8, &mut scratch,
        ) }.unwrap();
        assert_eq!(unsafe { slice::from_raw_parts(data.cast::<u8>(), count) }, &[128; 4]);
    }

    #[test]
    fn null_nonsilent_and_oversized_packets_are_errors() {
        let mut scratch = [0_u64; 1];
        assert!(unsafe { prepare_capture_packet(ptr::null_mut(), 1, 0, 4, SampleFormat::F32, &mut scratch) }.is_err());
        assert!(unsafe { prepare_capture_packet(ptr::null_mut(), 3, Audio::AUDCLNT_BUFFERFLAGS_SILENT.0 as u32, 4, SampleFormat::F32, &mut scratch) }.is_err());
    }

    #[test]
    fn i24_non_silent_conversion_preserves_signed_values() {
        let mut source = [0x12345600_i32, -256_i32];
        let mut scratch = [0_u64; 2];
        let (data, count) = unsafe { prepare_capture_packet(
            source.as_mut_ptr().cast(), 2, 0, 4, SampleFormat::I24, &mut scratch,
        ) }.unwrap();
        assert_eq!(unsafe { slice::from_raw_parts(data.cast::<i32>(), count) }, &[0x123456, -1]);
    }

    #[test]
    fn discontinuity_is_sticky_after_first_packet_and_bad_timestamps_are_flagged() {
        let discontinuity = Audio::AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32;
        let timestamp = Audio::AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32;
        assert_eq!(capture_packet_faults(discontinuity, false), 0);
        assert_eq!(capture_packet_faults(discontinuity, true), capture_integrity::OVERRUN);
        assert_eq!(capture_packet_faults(discontinuity | timestamp, true),
            capture_integrity::OVERRUN | capture_integrity::TIMESTAMP_INVALID);
    }

    #[test]
    fn clean_prefix_advances_only_after_release_and_never_crosses_a_gap() {
        let handle = CaptureIntegrityHandle::with_wasapi_prefix();
        let mut packets = InputPacketTracker::default();
        assert_eq!(handle.clean_through_frames(), Some(0));
        let first = packets.inspect(100, 4, 0).unwrap();
        assert_eq!(handle.clean_through_frames(), Some(0)); // before ReleaseBuffer
        assert_eq!(handle.acknowledge_input_block(0, 4), Some(true));
        packets.commit(first, &handle);
        assert_eq!(handle.clean_through_frames(), Some(4));
        let second = packets.inspect(104, 4, 0).unwrap();
        assert_eq!(handle.clean_through_frames(), Some(4)); // failed/not-yet-released packet
        assert_eq!(handle.acknowledge_input_block(4, 8), Some(true));
        packets.commit(second, &handle);
        assert_eq!(handle.clean_through_frames(), Some(8));
        assert_eq!(packets.inspect(109, 4, 0), Err(capture_integrity::OVERRUN));
        handle.latch(capture_integrity::OVERRUN);
        assert_eq!(handle.clean_through_frames(), Some(8));
        assert_eq!(CaptureIntegrityHandle::default().clean_through_frames(), None);
    }

    #[test]
    fn clean_prefix_is_not_visible_until_callback_and_release_complete() {
        let handle = CaptureIntegrityHandle::with_wasapi_prefix();
        let observer = handle.clone();
        let (send, receive) = std::sync::mpsc::channel();
        let (release, after_release) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut packets = InputPacketTracker::default();
            let packet = packets.inspect(0, 8, 0).unwrap();
            assert_eq!(handle.acknowledge_input_block(0, 8), Some(true));
            send.send(()).unwrap(); // data callback has returned, ReleaseBuffer has not
            after_release.recv().unwrap();
            packets.commit(packet, &handle);
        });
        receive.recv().unwrap();
        assert_eq!(observer.clean_through_frames(), Some(0));
        release.send(()).unwrap();
        worker.join().unwrap();
        assert_eq!(observer.clean_through_frames(), Some(8));
    }

    #[test]
    fn later_bad_packet_never_revokes_or_extends_an_earlier_proven_prefix() {
        let handle = CaptureIntegrityHandle::with_wasapi_prefix();
        let mut packets = InputPacketTracker::default();
        let first = packets.inspect(500, 10, 0).unwrap();
        assert_eq!(handle.acknowledge_input_block(0, 10), Some(true));
        packets.commit(first, &handle);
        let timestamp_error = Audio::AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32;
        let fault = packets.inspect(510, 10, timestamp_error).unwrap_err();
        handle.latch(fault);
        assert_eq!(fault, capture_integrity::TIMESTAMP_INVALID);
        assert_eq!(handle.clean_through_frames(), Some(10));
        assert_ne!(handle.faults(), 0);
    }

    #[test]
    fn dropped_or_unacknowledged_blocks_permanently_freeze_the_prefix() {
        let handle = CaptureIntegrityHandle::with_wasapi_prefix();
        let mut packets = InputPacketTracker::default();
        let first = packets.inspect(200, 4, 0).unwrap();
        assert_eq!(handle.acknowledge_input_block(0, 4), Some(true));
        packets.commit(first, &handle);
        let missing = packets.inspect(204, 4, 0).unwrap();
        packets.commit(missing, &handle); // application queue did not accept it
        assert_eq!(handle.clean_through_frames(), Some(4));
        let later = packets.inspect(208, 4, 0).unwrap();
        assert_eq!(handle.acknowledge_input_block(4, 8), Some(true));
        packets.commit(later, &handle);
        assert_eq!(handle.clean_through_frames(), Some(4));
        assert_eq!(CaptureIntegrityHandle::default().acknowledge_input_block(0, 4), None);
    }

    #[test]
    fn silent_first_packet_with_nonzero_device_origin_advances_from_zero() {
        let handle = CaptureIntegrityHandle::with_wasapi_prefix();
        let mut packets = InputPacketTracker::default();
        let silent = Audio::AUDCLNT_BUFFERFLAGS_SILENT.0 as u32;
        let packet = packets.inspect(42_000, 64, silent).unwrap();
        assert_eq!(handle.acknowledge_input_block(0, 64), Some(true));
        packets.commit(packet, &handle);
        assert_eq!(handle.clean_through_frames(), Some(64));
        assert!(packets.inspect(42_064, 64, 0).is_ok());
    }

    #[test]
    fn noncontiguous_application_acknowledgement_is_a_fault() {
        let handle = CaptureIntegrityHandle::with_wasapi_prefix();
        assert_eq!(handle.acknowledge_input_block(2, 4), Some(false));
        assert_ne!(handle.faults() & capture_integrity::STREAM_ERROR, 0);
        assert_eq!(handle.clean_through_frames(), Some(0));
    }

    #[test]
    fn empty_or_mismatched_frames_do_not_read_outputs_or_advance_prefix() {
        use std::cell::Cell;
        for (expected, actual, release_fails) in [
            (0, 0, false), (64, 0, false), (64, 63, false),
            (64, 65, false), (64, u32::MAX, true),
        ] {
            let handle = CaptureIntegrityHandle::with_wasapi_prefix();
            let mut packets = InputPacketTracker::default();
            let previous = packets.inspect(10, 4, 0).unwrap();
            assert_eq!(handle.acknowledge_input_block(0, 4), Some(true));
            packets.commit(previous, &handle);
            let read_count = Cell::new(0);
            let release_count = Cell::new(0);
            // The deliberately uninitialized flags represent an API which did
            // not write any packet outputs. The closure may never be invoked.
            let uninitialized_flags = std::mem::MaybeUninit::<u32>::uninit();
            let result = validate_input_packet_output(expected, actual,
                || {
                    read_count.set(read_count.get() + 1);
                    let _ = &uninitialized_flags;
                    panic!("empty/mismatched frame count must not inspect output");
                },
                |frames_read| {
                    assert_eq!(frames_read, 0);
                    release_count.set(release_count.get() + 1);
                    if release_fails {
                        Err(windows::core::Error::from_hresult(windows::core::HRESULT(0x80004005u32 as i32)))
                    } else { Ok(()) }
                }, &handle);
            assert_eq!(read_count.get(), 0);
            assert_eq!(release_count.get(), u32::from(actual != 0));
            assert_eq!(handle.clean_through_frames(), Some(4));
            if expected == 0 && actual == 0 {
                assert!(matches!(result, Ok(None)));
                assert_eq!(handle.faults(), 0);
            } else {
                assert!(result.is_err());
                assert_ne!(handle.faults() & capture_integrity::STREAM_ERROR, 0);
                assert_eq!(handle.diagnostic().unwrap().stage, capture_integrity::stage::PACKET_FORMAT);
                assert_eq!(handle.faults() & capture_integrity::RELEASE_FAILED != 0, release_fails);
            }
        }
    }

    #[test]
    fn unmodified_output_sentinels_cause_unread_packet_release() {
        use std::cell::Cell;
        for omitted in 0..3 {
            let handle = CaptureIntegrityHandle::with_wasapi_prefix();
            let released = Cell::new(0);
            let output = InputPacketOutput {
                buffer: ptr::null_mut(),
                flags: if omitted == 0 { u32::MAX } else { 0 },
                device_position: if omitted == 1 { u64::MAX } else { 1 },
                qpc_position: if omitted == 2 { u64::MAX } else { 1 },
            };
            let result = validate_input_packet_output(64, 64, || output,
                |read| { assert_eq!(read, 0); released.set(released.get() + 1); Ok(()) }, &handle);
            assert!(result.is_err());
            assert_eq!(released.get(), 1);
            assert_eq!(handle.clean_through_frames(), Some(0));
            assert_ne!(handle.faults() & capture_integrity::STREAM_ERROR, 0);
            assert_eq!(handle.diagnostic().unwrap().context_b, (omitted + 2) as u64);
        }
    }

    #[test]
    fn qpc_conversion_uses_checked_integer_scaling() {
        assert_eq!(qpc_ticks_to_100ns(0, 10_000_000), Some(0));
        assert_eq!(qpc_ticks_to_100ns(5, 10_000_000), Some(5));
        assert_eq!(qpc_ticks_to_100ns(1, 3), Some(3_333_333));
        assert_eq!(qpc_ticks_to_100ns(10, 4), Some(25_000_000));
        assert_eq!(qpc_ticks_to_100ns(i64::MAX, 10_000_000), Some(i64::MAX as u64));
        assert_eq!(qpc_ticks_to_100ns(-1, 10_000_000), None);
        assert_eq!(qpc_ticks_to_100ns(1, 0), None);
        assert_eq!(qpc_ticks_to_100ns(i64::MAX, 1), None);
    }

    #[test]
    fn input_timestamp_uses_direct_counter_not_stale_device_clock() {
        for old_qpc in [0, 1, u64::MAX] {
            let handle = CaptureIntegrityHandle::with_wasapi_prefix();
            let timestamp = input_timestamp(4_500, 10_000_000, &handle,
                || Ok((17, old_qpc)), || Ok(5_000)).unwrap();
            assert_eq!(timestamp.capture.as_nanos(), 450_000);
            assert_eq!(timestamp.callback.as_nanos(), 500_000);
            assert_eq!(handle.faults(), 0);
        }
    }

    #[test]
    fn timestamp_failures_release_once_latch_fault_and_freeze_prefix() {
        use std::cell::Cell;
        for scenario in 0..5 {
            let handle = CaptureIntegrityHandle::with_wasapi_prefix();
            let mut packets = InputPacketTracker::default();
            let first = packets.inspect(100, 4, 0).unwrap();
            assert_eq!(handle.acknowledge_input_block(0, 4), Some(true));
            packets.commit(first, &handle);
            let next = packets.inspect(104, 4, 0).unwrap();
            let released = Cell::new(0);
            let callback_called = Cell::new(false);
            let native_error = || windows::core::Error::from_hresult(windows::core::HRESULT(0x80004005u32 as i32));
            let frequency = if scenario == 3 { 0 } else if scenario == 4 { 1 } else { 10_000_000 };
            let result = finish_input_packet(
                || input_timestamp(42, frequency, &handle,
                    || if scenario == 0 { Err(native_error()) } else { Ok((10, 0)) },
                    || match scenario { 1 => Err(native_error()), 2 => Ok(-1), 4 => Ok(i64::MAX), _ => Ok(100) }),
                |_| callback_called.set(true),
                |read| { assert_eq!(read, 0); released.set(released.get() + 1); Ok(()) },
                4, &mut packets, next, &handle,
            );
            assert!(result.is_err(), "scenario {scenario}");
            assert_eq!(released.get(), 1, "scenario {scenario}");
            assert!(!callback_called.get(), "scenario {scenario}");
            assert_ne!(handle.faults() & capture_integrity::STREAM_ERROR, 0);
            assert_eq!(handle.clean_through_frames(), Some(4));
            let expected_stage = if scenario == 0 { capture_integrity::stage::CLOCK_POSITION }
                else { capture_integrity::stage::CALLBACK_QPC };
            assert_eq!(handle.diagnostic().unwrap().stage, expected_stage);
        }
    }

    #[test]
    fn release_failure_and_callback_panic_do_not_advance_clean_prefix() {
        use std::cell::Cell;
        for panic_callback in [false, true] {
            let handle = CaptureIntegrityHandle::with_wasapi_prefix();
            let mut packets = InputPacketTracker::default();
            let candidate = packets.inspect(0, 4, 0).unwrap();
            let released = Cell::new(0);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                finish_input_packet(
                    || input_timestamp(42, 10_000_000, &handle, || Ok((0, 0)), || Ok(100)),
                    |_| {
                        assert_eq!(handle.acknowledge_input_block(0, 4), Some(true));
                        if panic_callback { panic!("injected callback panic"); }
                    },
                    |read| {
                        assert_eq!(read, if panic_callback { 0 } else { 4 });
                        released.set(released.get() + 1);
                        if panic_callback { Ok(()) } else {
                            Err(windows::core::Error::from_hresult(windows::core::HRESULT(0x80004005u32 as i32)))
                        }
                    },
                    4, &mut packets, candidate, &handle,
                )
            }));
            assert_eq!(released.get(), 1);
            assert_eq!(handle.clean_through_frames(), Some(0));
            if panic_callback {
                assert!(result.is_err());
                // The outer run_input thread catches and latches THREAD_PANIC.
            } else {
                assert!(result.unwrap().is_err());
                assert_ne!(handle.faults() & capture_integrity::STREAM_ERROR, 0);
                assert_eq!(handle.diagnostic().unwrap().stage, capture_integrity::stage::RELEASE_BUFFER);
            }
        }
    }

    #[test]
    fn normal_callback_return_does_not_prove_queue_acceptance() {
        use std::cell::Cell;
        for queue_accepted in [false, true] {
            let handle = CaptureIntegrityHandle::with_wasapi_prefix();
            let mut packets = InputPacketTracker::default();
            let candidate = packets.inspect(0, 4, 0).unwrap();
            let released = Cell::new(0);
            let result = finish_input_packet(
                || input_timestamp(42, 10_000_000, &handle, || Ok((0, 0)), || Ok(100)),
                |_| if queue_accepted { assert_eq!(handle.acknowledge_input_block(0, 4), Some(true)); },
                |read| { assert_eq!(read, 4); released.set(released.get() + 1); Ok(()) },
                4, &mut packets, candidate, &handle,
            );
            assert!(result.is_ok());
            assert_eq!(released.get(), 1);
            assert_eq!(handle.clean_through_frames(), Some(if queue_accepted { 4 } else { 0 }));
        }
    }

    #[test]
    fn unread_packet_release_failure_is_sticky() {
        use std::cell::Cell;
        let handle = CaptureIntegrityHandle::with_wasapi_prefix();
        let released = Cell::new(0);
        release_unread_input_packet(|read| {
            assert_eq!(read, 0);
            released.set(released.get() + 1);
            Err(windows::core::Error::from_hresult(windows::core::HRESULT(0x80004005u32 as i32)))
        }, &handle);
        assert_eq!(released.get(), 1);
        assert_ne!(handle.faults() & capture_integrity::RELEASE_FAILED, 0);
        assert_eq!(handle.diagnostic().unwrap().stage, capture_integrity::stage::RELEASE_BUFFER);
        assert_eq!(handle.clean_through_frames(), Some(0));
    }
}

// The loop for processing pending input data.
fn process_input(
    stream: &StreamInner,
    capture_client: Audio::IAudioCaptureClient,
    data_callback: &mut dyn FnMut(&Data, &InputCallbackInfo),
    scratch_buffer: &mut [u64],
    packet_tracker: &mut InputPacketTracker,
    integrity: &CaptureIntegrityHandle,
    qpc_frequency: u64,
) -> Result<(), Error> {
    unsafe {
        loop {
            let expected_frames = match capture_client.GetNextPacketSize() {
                Ok(0) => return Ok(()),
                Ok(f) => f,
                Err(err) => {
                    integrity.latch_diagnostic(capture_integrity::STREAM_ERROR,
                        capture_integrity::stage::NEXT_PACKET, err.code().0, 0, 0);
                    return Err(Error::from(err));
                }
            };
            // Reset every output before every call. A bad driver must never
            // let us reuse a previous packet's already-released pointer or
            // silently trust a previous packet's flags/timestamps.
            let mut buffer: *mut u8 = ptr::null_mut();
            let mut frames_available = u32::MAX;
            let mut flags = u32::MAX;
            let mut qpc_position = u64::MAX;
            let mut device_position = u64::MAX;
            let result = capture_client.GetBuffer(
                &mut buffer,
                &mut frames_available,
                &mut flags,
                Some(&mut device_position),
                Some(&mut qpc_position),
            );

            match result {
                // TODO: Can this happen?
                Err(e) if e.code() == Audio::AUDCLNT_S_BUFFER_EMPTY => continue,
                Err(e) => {
                    integrity.latch_diagnostic(capture_integrity::STREAM_ERROR,
                        capture_integrity::stage::GET_BUFFER, e.code().0, 0, 0);
                    return Err(Error::from(e));
                }
                Ok(_) => (),
            }

            let output = match validate_input_packet_output(expected_frames, frames_available,
                || InputPacketOutput { buffer, flags, device_position, qpc_position },
                |read| capture_client.ReleaseBuffer(read), integrity)? {
                Some(output) => output,
                // The API permits an empty result and requires no release.
                // Return to the event loop, never spin on repeated empty packets.
                None => return Ok(()),
            };
            let InputPacketOutput { buffer, flags, device_position, qpc_position } = output;
            let candidate = match packet_tracker.inspect(device_position, frames_available, flags) {
                Ok(candidate) => candidate,
                Err(faults) => {
                    integrity.latch(faults);
                    if faults & capture_integrity::STREAM_ERROR != 0 {
                        integrity.latch_diagnostic(capture_integrity::STREAM_ERROR,
                            capture_integrity::stage::POSITION_OVERFLOW, 0, device_position, frames_available as u64);
                    }
                    release_unread_input_packet(|read| capture_client.ReleaseBuffer(read), integrity);
                    return Err(Error::with_message(ErrorKind::Xrun, "input packet is discontinuous or has invalid timing"));
                }
            };
            let (data, len) = match prepare_capture_packet(
                buffer, frames_available, flags, stream.bytes_per_frame, stream.sample_format, scratch_buffer,
            ) {
                Ok(packet) => packet,
                Err(error) => {
                    integrity.latch_diagnostic(capture_integrity::STREAM_ERROR,
                        capture_integrity::stage::PACKET_FORMAT, 0, frames_available as u64,
                        ((stream.bytes_per_frame as u64) << 32) | scratch_buffer.len() as u64);
                    release_unread_input_packet(|read| capture_client.ReleaseBuffer(read), integrity);
                    return Err(error);
                }
            };
            let data = Data::from_parts(data, len, stream.sample_format);

            finish_input_packet(
                || input_timestamp(qpc_position, qpc_frequency, integrity,
                    || {
                        let mut position = 0;
                        let mut old_qpc = 0;
                        stream.audio_clock.GetPosition(&mut position, Some(&mut old_qpc))?;
                        Ok((position, old_qpc))
                    },
                    || {
                        let mut ticks = 0;
                        Performance::QueryPerformanceCounter(&mut ticks)?;
                        Ok(ticks)
                    }),
                |timestamp| data_callback(&data, &InputCallbackInfo { timestamp }),
                |read| capture_client.ReleaseBuffer(read),
                frames_available,
                packet_tracker,
                candidate,
                integrity,
            )?;
        }
    }
}

fn prefill_render_silence(
    max_frames_in_buffer: FrameCount,
    frames_written: &mut u64,
    get_padding: impl FnOnce() -> windows::core::Result<u32>,
    get_buffer: impl FnOnce(FrameCount) -> windows::core::Result<*mut u8>,
    release_buffer: impl FnOnce(FrameCount, u32) -> windows::core::Result<()>,
) -> Result<(), Error> {
    if get_padding()? == 0 && max_frames_in_buffer > 0 {
        get_buffer(max_frames_in_buffer)?;
        release_buffer(
            max_frames_in_buffer,
            Audio::AUDCLNT_BUFFERFLAGS_SILENT.0 as u32,
        )?;
        *frames_written += u64::from(max_frames_in_buffer);
    }
    Ok(())
}

fn timestamp_then_acquire(
    query_timestamp: impl FnOnce() -> Result<OutputStreamTimestamp, Error>,
    get_buffer: impl FnOnce() -> windows::core::Result<*mut u8>,
) -> Result<(OutputStreamTimestamp, *mut u8), Error> {
    // No fallible timestamp work may follow acquisition of the WASAPI render buffer.
    let timestamp = query_timestamp()?;
    Ok((timestamp, get_buffer()?))
}

#[cfg(test)]
mod render_tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn prefill_empty_endpoint_acquires_and_releases_full_buffer_as_silent() {
        let mut frames_written = 123;
        let step = Cell::new(0);
        prefill_render_silence(
            3840,
            &mut frames_written,
            || {
                step.set(1);
                Ok(0)
            },
            |frames| {
                assert_eq!(step.replace(2), 1);
                assert_eq!(frames, 3840);
                Ok(ptr::null_mut())
            },
            |frames, flags| {
                assert_eq!(step.replace(3), 2);
                assert_eq!(frames, 3840);
                assert_eq!(flags, Audio::AUDCLNT_BUFFERFLAGS_SILENT.0 as u32);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(step.get(), 3);
        assert_eq!(frames_written, 3963);
    }

    #[test]
    fn prefill_skips_nonempty_and_zero_capacity_buffers() {
        let mut frames_written = 123;
        for (capacity, padding) in [(3840, 480), (0, 0)] {
            prefill_render_silence(
                capacity,
                &mut frames_written,
                || Ok(padding),
                |_| panic!("no buffer should be acquired"),
                |_, _| panic!("no buffer should be released"),
            )
            .unwrap();
        }
        assert_eq!(frames_written, 123);
    }

    #[test]
    fn failed_prefill_does_not_advance_written_frames() {
        let mut frames_written = 123;
        for failed_step in 0..3 {
            let failure = || windows::core::Error::from(Audio::AUDCLNT_E_DEVICE_INVALIDATED);
            let result = prefill_render_silence(
                3840,
                &mut frames_written,
                || {
                    if failed_step == 0 {
                        Err(failure())
                    } else {
                        Ok(0)
                    }
                },
                |_| match failed_step {
                    0 => panic!("padding query failed"),
                    1 => Err(failure()),
                    _ => Ok(ptr::null_mut()),
                },
                |_, _| {
                    assert_eq!(failed_step, 2);
                    Err(failure())
                },
            );
            assert!(result.is_err());
            assert_eq!(frames_written, 123);
        }
    }

    #[test]
    fn timestamp_error_does_not_acquire_a_render_buffer() {
        let result = timestamp_then_acquire(
            || Err(ErrorKind::StreamInvalidated.into()),
            || panic!("timestamp must succeed before GetBuffer"),
        );
        assert!(result.is_err_and(|err| err.kind() == ErrorKind::StreamInvalidated));
    }

    fn test_timestamp() -> OutputStreamTimestamp {
        OutputStreamTimestamp {
            callback: StreamInstant::new(1, 0),
            playback: StreamInstant::new(1, 1_000_000),
        }
    }

    fn assert_failed_render_does_not_advance_diagnostics(
        query_timestamp: impl FnOnce() -> Result<OutputStreamTimestamp, Error>,
        get_buffer_error: impl FnOnce() -> windows::core::Error,
        expected_error: ErrorKind,
    ) {
        let diagnostics = OutputDiagnosticsHandle::new(4, 2, 48_000, 48_000, false);
        let mut samples = [0_f32; 2];
        let mut called = false;
        unsafe {
            write_output_buffer(
                2,
                4,
                SampleFormat::F32,
                &diagnostics,
                || Ok(test_timestamp()),
                || Ok(samples.as_mut_ptr().cast()),
                &mut |_, _| {
                    called = true;
                    let snapshot = diagnostics.snapshot();
                    assert_eq!(snapshot.callbacks, 1);
                    assert_eq!(snapshot.render_glitches, 0);
                    assert_eq!(snapshot.max_frames_requested, 2);
                },
            )
        }
        .unwrap();
        assert!(called);

        let before = diagnostics.snapshot();
        let result = unsafe {
            write_output_buffer(
                4,
                4,
                SampleFormat::F32,
                &diagnostics,
                query_timestamp,
                || Err(get_buffer_error()),
                &mut |_, _| panic!("failed render must not invoke the callback"),
            )
        };
        assert!(result.is_err_and(|err| err.kind() == expected_error));
        assert_eq!(diagnostics.snapshot(), before);
    }

    #[test]
    fn failed_timestamp_does_not_count_as_a_render_callback() {
        assert_failed_render_does_not_advance_diagnostics(
            || Err(ErrorKind::StreamInvalidated.into()),
            || panic!("timestamp must succeed before GetBuffer"),
            ErrorKind::StreamInvalidated,
        );
    }

    #[test]
    fn failed_acquisition_does_not_count_as_a_render_callback() {
        assert_failed_render_does_not_advance_diagnostics(
            || Ok(test_timestamp()),
            || Audio::AUDCLNT_E_DEVICE_INVALIDATED.into(),
            ErrorKind::DeviceNotAvailable,
        );
    }
}

// The loop for writing output data.
fn process_output(
    stream: &StreamInner,
    render_client: &Audio::IAudioRenderClient,
    diagnostics: &OutputDiagnosticsHandle,
    data_callback: &mut dyn FnMut(&mut Data, &OutputCallbackInfo),
    clock_frequency: u64,
    frames_written: &mut u64,
) -> Result<(), Error> {
    // The number of frames available for writing.
    let frames_available = match get_available_frames(stream)? {
        0 => return Ok(()), // TODO: Can this happen?
        n => n,
    };

    unsafe {
        write_output_buffer(
            frames_available,
            stream.bytes_per_frame,
            stream.sample_format,
            diagnostics,
            || {
                output_timestamp(
                    stream,
                    stream.config.sample_rate,
                    clock_frequency,
                    *frames_written,
                )
            },
            || render_client.GetBuffer(frames_available),
            data_callback,
        )?;
        render_client.ReleaseBuffer(frames_available, 0)?;
    }
    *frames_written += frames_available as u64;
    Ok(())
}

/// On success, the caller must release the acquired buffer.
///
/// # Safety
/// A successful `get_buffer` must return an exclusive buffer of `frames_available * bytes_per_frame`
/// writable bytes, aligned to the sample format and valid throughout this call.
unsafe fn write_output_buffer(
    frames_available: FrameCount,
    bytes_per_frame: u16,
    sample_format: SampleFormat,
    diagnostics: &OutputDiagnosticsHandle,
    query_timestamp: impl FnOnce() -> Result<OutputStreamTimestamp, Error>,
    get_buffer: impl FnOnce() -> windows::core::Result<*mut u8>,
    data_callback: &mut dyn FnMut(&mut Data, &OutputCallbackInfo),
) -> Result<(), Error> {
    let (timestamp, buffer) = timestamp_then_acquire(query_timestamp, get_buffer)?;
    debug_assert!(!buffer.is_null());

    let byte_count = frames_available as usize * bytes_per_frame as usize;
    let buffer_slice = slice::from_raw_parts_mut(buffer, byte_count);
    fill_equilibrium(buffer_slice, sample_format);

    let len = byte_count / sample_format.sample_size();
    let mut data = Data::from_parts(buffer.cast(), len, sample_format);
    let info = OutputCallbackInfo { timestamp };
    diagnostics.record_render_request(frames_available);
    data_callback(&mut data, &info);

    if sample_format == SampleFormat::I24 {
        // WASAPI stores i24 in the upper bits
        #[expect(
            clippy::cast_ptr_alignment,
            reason = "WASAPI guarantees the buffer to be aligned to a frame boundary"
        )]
        let buffer_slice_i32 = slice::from_raw_parts_mut(buffer.cast::<i32>(), len);
        for sample in buffer_slice_i32 {
            *sample <<= 8;
        }
    }
    Ok(())
}

/// Reads the stream's `IAudioClock` in a single `GetPosition` call, returning the callback
/// [`StreamInstant`] together with the device position from that same snapshot.
#[inline]
fn clock_position(stream: &StreamInner) -> Result<(StreamInstant, u64), Error> {
    let mut position: u64 = 0;
    let mut qpc_position: u64 = 0;
    unsafe {
        stream
            .audio_clock
            .GetPosition(&mut position, Some(&mut qpc_position))
            .context("Failed to get clock position")?;
    };
    // The `qpc_position` is in 100-nanosecond units.
    let nanos = qpc_position as u128 * 100;
    let instant = StreamInstant::new(
        (nanos / 1_000_000_000) as u64,
        (nanos % 1_000_000_000) as u32,
    );
    Ok((instant, position))
}

/// Produce the input stream timestamp.
///
/// `buffer_qpc_position` is the `qpc_position` returned via the `GetBuffer` call on the capture
/// client. It represents the instant at which the first sample of the retrieved buffer was
/// captured.
#[inline]
fn input_timestamp<P, Q>(
    buffer_qpc_position: u64,
    qpc_frequency: u64,
    integrity: &CaptureIntegrityHandle,
    get_position: P,
    query_counter: Q,
) -> Result<InputStreamTimestamp, Error>
where
    P: FnOnce() -> windows::core::Result<(u64, u64)>,
    Q: FnOnce() -> windows::core::Result<i64>,
{
    // The `qpc_position` is in 100-nanosecond units.
    let nanos = buffer_qpc_position as u128 * 100;
    let capture = StreamInstant::new(
        (nanos / 1_000_000_000) as u64,
        (nanos % 1_000_000_000) as u32,
    );
    // Preserve GetPosition's existing device-error detection, but do not use
    // its QPC value as callback time: it corresponds to the sampled device
    // position and may be stale or zero, even when GetPosition succeeds.
    if let Err(error) = get_position() {
        integrity.latch_diagnostic(capture_integrity::STREAM_ERROR,
            capture_integrity::stage::CLOCK_POSITION, error.code().0, buffer_qpc_position, 0);
        return Err(Error::from(error));
    }
    let ticks = match query_counter() {
        Ok(ticks) => ticks,
        Err(error) => {
            integrity.latch_diagnostic(capture_integrity::STREAM_ERROR,
                capture_integrity::stage::CALLBACK_QPC, error.code().0, buffer_qpc_position, 0);
            return Err(Error::from(error));
        }
    };
    let Some(callback_qpc) = qpc_ticks_to_100ns(ticks, qpc_frequency) else {
        integrity.latch_diagnostic(capture_integrity::STREAM_ERROR,
            capture_integrity::stage::CALLBACK_QPC, 0, ticks as u64, qpc_frequency);
        return Err(Error::with_message(ErrorKind::BackendError, "invalid or overflowing QPC timestamp"));
    };
    let callback_nanos = u128::from(callback_qpc) * 100;
    let callback = StreamInstant::new(
        (callback_nanos / 1_000_000_000) as u64,
        (callback_nanos % 1_000_000_000) as u32,
    );
    Ok(InputStreamTimestamp { capture, callback })
}

/// Convert a signed QPC tick count to the WASAPI 100 ns grid, rounding down.
/// Use checked wide integer arithmetic; never cast a negative counter or
/// overflowing scaled value to an apparently valid timestamp.
fn qpc_ticks_to_100ns(ticks: i64, frequency: u64) -> Option<u64> {
    let ticks = u64::try_from(ticks).ok()?;
    let scaled = u128::from(ticks).checked_mul(10_000_000)?;
    let units = scaled.checked_div(u128::from(frequency))?;
    u64::try_from(units).ok()
}

/// Produce the output stream timestamp.
///
/// `sample_rate` is the rate at which audio frames are processed by the device.
///
/// `clock_frequency` is the device clock's constant tick rate, used to convert the reported clock
/// position into a played-out duration.
///
/// `frames_written` is the running total of frames submitted to the render buffer so far, used to
/// derive how much audio is buffered ahead of the device position.
#[inline]
fn output_timestamp(
    stream: &StreamInner,
    sample_rate: SampleRate,
    clock_frequency: u64,
    frames_written: u64,
) -> Result<OutputStreamTimestamp, Error> {
    let (callback, position) = clock_position(stream)?;
    // `buffered` is the amount of audio we've already submitted that has not yet been consumed by
    // the device at this instant; it determines when the next written frame will be heard.
    let consumed_nanos = position as u128 * 1_000_000_000 / clock_frequency as u128;
    let written_nanos = frames_written as u128 * 1_000_000_000 / sample_rate as u128;
    let buffered_nanos =
        u64::try_from(written_nanos.saturating_sub(consumed_nanos)).unwrap_or(u64::MAX);
    let buffered = Duration::from_nanos(buffered_nanos);

    let playback = callback + (buffered + stream.stream_latency);
    Ok(OutputStreamTimestamp { callback, playback })
}
