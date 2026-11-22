//! Exclusive, fixed-clock capture and its optional single-channel monitor.

use super::{
    build_stream_err, capture_integrity, load_driver_err, silence_output, sys, BufferSize,
    CaptureIntegrityHandle, Data, Device, Error, ErrorKind, InputCallbackInfo, InputSequence,
    PreparedOutputBuffers, SampleFormat, SampleRate, Stream, StreamConfig, StreamState, TimeBase,
};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

const CLOSE_DISPATCH_TIMEOUT: Duration = Duration::from_secs(3);
const ADMITTED: u64 = u64::MAX;
const EPOCH_STEP: u64 = 4;
const PERIODS_MASK: u64 = EPOCH_STEP - 1;
const LAST_EPOCH: u64 = ADMITTED & !PERIODS_MASK;

#[derive(Default)]
pub(super) struct CaptureAdmission {
    pub(super) attempted_start: AtomicBool,
    progress: AtomicU64,
}

impl CaptureAdmission {
    pub(super) fn witness(&self) -> Option<u64> {
        let seen = self.progress.load(Ordering::Acquire);
        ((seen & PERIODS_MASK) == 2 && seen < LAST_EPOCH).then_some(seen)
    }

    pub(super) fn admit(&self, seen: u64) -> bool {
        self.progress
            .compare_exchange(seen, ADMITTED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Input-only streams preserve their existing immediate play gate: they
    /// have no monitor clock trial and need not wait for silent periods. The
    /// same atomic transition still makes subsequent timing faults sticky.
    pub(super) fn admit_without_witness(&self) -> bool {
        self.progress
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |seen| {
                (seen < LAST_EPOCH || seen == ADMITTED).then_some(ADMITTED)
            })
            .is_ok()
    }

    fn period(&self, seen: u64) {
        if seen < LAST_EPOCH && (seen & PERIODS_MASK) < 2 {
            let _ =
                self.progress
                    .compare_exchange(seen, seen + 1, Ordering::AcqRel, Ordering::Acquire);
        }
    }

    /// Startup timing faults invalidate the successive-period proof. Once
    /// admitted, a racing timing notification must latch the capture fault.
    pub(super) fn timing_fault(&self, fault: u32, integrity: &CaptureIntegrityHandle) {
        if self
            .progress
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                (state != ADMITTED).then_some(
                    (state & !PERIODS_MASK)
                        .saturating_add(EPOCH_STEP)
                        .min(LAST_EPOCH),
                )
            })
            .is_err()
        {
            integrity.latch(fault);
        }
    }

    pub(super) fn message(&self, fault: u32, integrity: &CaptureIntegrityHandle) {
        match fault {
            capture_integrity::RESYNC | capture_integrity::OVERRUN => {
                self.timing_fault(fault, integrity)
            }
            0 => {}
            // A driver RESET invalidates even buffers with no application PCM.
            _ => integrity.latch(fault),
        }
    }
}

pub(super) struct CaptureSetup {
    pub(super) layout: Option<Arc<CaptureLayout>>,
    pub(super) monitor_error: Option<String>,
    pub(super) startup_error: Option<String>,
    pub(super) mode: CaptureMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CaptureMode {
    /// Existing input-only behavior: start while paused, admit at play.
    InputOnly,
    /// Monitor and its fallback use the independently qualified clock.
    Qualified,
}

pub(super) struct CaptureLayout {
    pub(super) admission: CaptureAdmission,
    reset_epoch: ResetEpoch,
    rate: SampleRate,
    input_type: sys::AsioSampleType,
    period: i32,
    inputs: Vec<[Span; 2]>,
    output: Option<(MonoFormat, PreparedOutputBuffers)>,
    monitor_fault: Arc<AtomicBool>,
}

type MonitorRender = Box<dyn FnMut(&mut [f32]) -> bool + Send>;

pub(super) struct Monitor {
    samples: Vec<f32>,
    render: MonitorRender,
}

impl Device {
    /// Prepare only input buffers under exclusive native custody. Unlike a
    /// duplex trial this does not open an output or wait for silent periods.
    /// Any failed native allocation is explicitly closed or returned as an
    /// unstartable stream so the caller can retain/close the same owner.
    pub(super) fn build_input_only_capture_stream_raw<D, E>(
        &self,
        config: StreamConfig,
        input_format: SampleFormat,
        data_callback: D,
        error_callback: E,
    ) -> Result<Stream, Error>
    where
        D: FnMut(&Data, &InputCallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        crate::validate_stream_config(&config)?;
        super::com::com_initialized();
        let description = self.description()?;
        let driver = super::super::GLOBAL_ASIO
            .get()
            .ok_or(ErrorKind::DeviceNotAvailable)?
            .load_driver(description.name())
            .map_err(load_driver_err)?;

        // Reject ordinary channel/format/period errors before even the
        // guarded fallback clock cycle can allocate native buffers. Re-read
        // them after changing clocks, then allocate scratch exactly once.
        CaptureInput::inspect_geometry(&driver, config, input_format)?;
        let layout_memory = CaptureLayoutMemory::new(usize::from(config.channels))?;
        if let Err(immediate) = select_recording_rate(&driver, config.sample_rate) {
            match driver.set_capture_fallback_rate(f64::from(config.sample_rate)) {
                Ok(()) => confirm_rate(&driver, config.sample_rate)?,
                Err(sys::CapturePrepareError::Rejected(error)) => {
                    return Err(Error::with_message(
                        ErrorKind::UnsupportedConfig,
                        format!("ASIO could not select the input clock: {immediate}; {error}"),
                    ));
                }
                Err(sys::CapturePrepareError::NativeUnconfirmed(error)) => {
                    return Ok(unstartable(driver, format!(
                        "ASIO input clock cycle has unconfirmed native ownership: {error}"
                    )));
                }
            }
        }
        // Input conversion scratch is allocated before ASIOCreateBuffers.
        let input = CaptureInput::inspect(&driver, config, input_format)?;
        let layout = match prepare_with_memory(
            &driver, config, input.native_type, input.period, None, Some(layout_memory),
        ) {
            Ok(layout) => layout,
            Err(failure) => {
                return match release_failed_preparation(&driver, config.sample_rate, failure) {
                    Ok(released) => Err(released.error),
                    Err(unconfirmed) => Ok(unstartable(driver, unconfirmed)),
                };
            }
        };
        let mut stream = self.install_capture_callbacks(
            driver, config, input_format, input.native_type, input.period as usize,
            input.scratch, |_| data_callback, error_callback,
            Some(CaptureSetup {
                layout: Some(Arc::new(layout)), monitor_error: None,
                startup_error: None, mode: CaptureMode::InputOnly,
            }), None,
        )?;
        if stream.capture_startup_error().is_none() {
            if let Err(error) = stream.start_input_only_capture() {
                stream.refuse_capture_start(error.to_string());
            }
        }
        Ok(stream)
    }

    /// Prepare all physical inputs and, if possible, the first native output
    /// together. Start on the owner with the application gate closed, so
    /// incompatible native clocks can be refused before recording.
    ///
    /// A stream with a capture startup error still holds native ownership and
    /// must be stopped explicitly. Only a released attempt can fall back to
    /// input-only preparation.
    #[doc(hidden)]
    pub fn build_duplex_capture_stream_raw<D, E, M>(
        &self,
        config: StreamConfig,
        input_format: SampleFormat,
        data_callback: D,
        error_callback: E,
        render_monitor: M,
    ) -> Result<Stream, Error>
    where
        D: FnMut(&Data, &InputCallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
        M: FnMut(&mut [f32]) + Send + 'static,
    {
        crate::validate_stream_config(&config)?;
        super::com::com_initialized();
        let description = self.description()?;
        let driver = super::super::GLOBAL_ASIO
            .get()
            .ok_or(ErrorKind::DeviceNotAvailable)?
            .load_driver(description.name())
            .map_err(load_driver_err)?;
        let callbacks = AppCallbacks {
            data: Arc::new(Mutex::new(Some(data_callback))),
            error: Arc::new(Mutex::new(error_callback)),
        };
        let monitor_callback = Arc::new(Mutex::new(Some(render_monitor)));

        let mut prior_reset = None;
        let monitor_error = loop {
            let failure = match select_recording_rate(&driver, config.sample_rate) {
                Ok(()) => {
                    let input = CaptureInput::inspect(&driver, config, input_format)?;
                    match prepare_monitor(
                        &driver,
                        input.output_channels,
                        input.period,
                        monitor_handoff(Arc::clone(&monitor_callback)),
                    ) {
                        Ok((format, monitor)) => match prepare(
                            &driver,
                            config,
                            input.native_type,
                            input.period,
                            Some(format),
                        ) {
                            Ok(layout) => {
                                let stream = self.install_capture_candidate(
                                    &driver,
                                    config,
                                    input_format,
                                    input,
                                    layout,
                                    &callbacks,
                                    Some(monitor),
                                    None,
                                )?;
                                match qualify_monitor(&driver, stream) {
                                    Ok(stream) => return Ok(stream),
                                    Err(error) => error,
                                }
                            }
                            Err(failure) => match release_failed_preparation(
                                &driver,
                                config.sample_rate,
                                failure,
                            ) {
                                Ok(reason) => reason,
                                Err(unconfirmed) => return Ok(unstartable(driver, unconfirmed)),
                            },
                        },
                        Err(error) => ReleasedTrial {
                            error,
                            retry_duplex: false,
                        },
                    }
                }
                Err(error) => ReleasedTrial {
                    error,
                    retry_duplex: false,
                },
            };
            if failure.retry_duplex && prior_reset.is_none() {
                prior_reset = Some(failure.error);
                continue;
            }
            break match prior_reset {
                Some(first) => format!(
                    "ASIO monitor reset: {first}; retry failed: {}",
                    failure.error
                ),
                None => failure.error.to_string(),
            };
        };
        drop(monitor_callback);

        // The optional output failed while the application gate was closed.
        // The native trial is fully retired (or never took ownership).
        if let Err(immediate) = select_recording_rate(&driver, config.sample_rate) {
            match driver.set_capture_fallback_rate(f64::from(config.sample_rate)) {
                Ok(()) => confirm_rate(&driver, config.sample_rate)?,
                Err(sys::CapturePrepareError::Rejected(error)) => {
                    return Err(Error::with_message(
                        ErrorKind::UnsupportedConfig,
                        format!("ASIO could not restore the input clock: {immediate}; {error}"),
                    ));
                }
                Err(sys::CapturePrepareError::NativeUnconfirmed(error)) => {
                    return Ok(unstartable(
                        driver,
                        format!("ASIO input clock cycle has unconfirmed native ownership: {error}"),
                    ));
                }
            }
        }
        let input = CaptureInput::inspect(&driver, config, input_format)?;
        let layout = match prepare(&driver, config, input.native_type, input.period, None) {
            Ok(layout) => layout,
            Err(failure) => {
                return match release_failed_preparation(&driver, config.sample_rate, failure) {
                    Ok(released) => Err(released.error),
                    Err(unconfirmed) => Ok(unstartable(driver, unconfirmed)),
                };
            }
        };
        let mut stream = self.install_capture_candidate(
            &driver,
            config,
            input_format,
            input,
            layout,
            &callbacks,
            None,
            Some(monitor_error),
        )?;
        if stream.capture_startup_error().is_none() {
            if let Err(error) = stream.prime_prepared_capture() {
                // No monitor is left to downgrade. Let the normal ASIO owner
                // prove close, even if the driver failed during Start.
                stream.refuse_capture_start(error.to_string());
            }
        }
        Ok(stream)
    }

    #[allow(clippy::too_many_arguments)]
    fn install_capture_candidate<D, E>(
        &self,
        driver: &sys::Driver,
        config: StreamConfig,
        input_format: SampleFormat,
        input: CaptureInput,
        layout: CaptureLayout,
        callbacks: &AppCallbacks<D, E>,
        monitor: Option<Monitor>,
        monitor_error: Option<String>,
    ) -> Result<Stream, Error>
    where
        D: FnMut(&Data, &InputCallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        let handoff = Arc::clone(&callbacks.data);
        let error_callback = Arc::clone(&callbacks.error);
        self.install_capture_callbacks(
            driver.clone(),
            config,
            input_format,
            input.native_type,
            input.period as usize,
            input.scratch,
            move |integrity| {
                let mut data_callback = None;
                move |data: &Data, info: &InputCallbackInfo| {
                    if data_callback.is_none() {
                        // A silent trial never invokes this closure. Only the
                        // admitted stream takes the actual application sink,
                        // once, without waiting on any other thread.
                        data_callback = handoff.try_lock().ok().and_then(|mut slot| slot.take());
                    }
                    if let Some(callback) = &mut data_callback {
                        callback(data, info);
                    } else {
                        integrity.latch(capture_integrity::STREAM_ERROR);
                    }
                }
            },
            move |error| {
                // ASIO delivers this on its event timer, never the data path.
                error_callback
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())(error);
            },
            Some(CaptureSetup {
                layout: Some(Arc::new(layout)),
                monitor_error,
                startup_error: None,
                mode: CaptureMode::Qualified,
            }),
            monitor,
        )
    }
}

struct AppCallbacks<D, E> {
    data: Arc<Mutex<Option<D>>>,
    error: Arc<Mutex<E>>,
}

fn monitor_handoff<M>(handoff: Arc<Mutex<Option<M>>>) -> MonitorRender
where
    M: FnMut(&mut [f32]) + Send + 'static,
{
    let mut render = None;
    Box::new(move |out| {
        if render.is_none() {
            // A closed-gate trial cannot take the renderer. An admitted
            // stream takes it once and never touches the mutex again.
            render = handoff.try_lock().ok().and_then(|mut slot| slot.take());
        }
        let Some(render) = &mut render else {
            return false;
        };
        render(out);
        true
    })
}

struct CaptureInput {
    output_channels: i32,
    native_type: sys::AsioSampleType,
    period: i32,
    scratch: super::InputScratch,
}

impl CaptureInput {
    fn inspect_geometry(
        driver: &sys::Driver,
        config: StreamConfig,
        format: SampleFormat,
    ) -> Result<(i32, sys::AsioSampleType, i32), Error> {
        let channels = driver.channels().map_err(build_stream_err)?;
        confirm_requested_channels(channels, config.channels, false)?;
        let native_type = driver.input_data_type().map_err(build_stream_err)?;
        if super::super::device::convert_data_type(&native_type) != Some(format) {
            return Err(unsupported(
                "ASIO capture input format differs from the requested format",
            ));
        }
        confirm_input_types(driver, config.channels, native_type)?;
        let period = capture_period(driver, config.buffer_size)?;
        Ok((channels.outs, native_type, period))
    }

    fn inspect(
        driver: &sys::Driver,
        config: StreamConfig,
        format: SampleFormat,
    ) -> Result<Self, Error> {
        let (output_channels, native_type, period) =
            Self::inspect_geometry(driver, config, format)?;
        let scratch = super::InputScratch::new(period as usize, config.channels, format)?;
        Ok(Self {
            output_channels,
            native_type,
            period,
            scratch,
        })
    }
}

fn confirm_requested_channels(
    channels: sys::Channels,
    requested: u16,
    monitor: bool,
) -> Result<(), Error> {
    if channels.ins < i32::from(requested) || (monitor && channels.outs < 1) {
        return Err(unsupported(
            "ASIO no longer provides the configured capture channels",
        ));
    }
    Ok(())
}

struct ReleasedTrial {
    error: Error,
    retry_duplex: bool,
}

fn retry_after_reset(
    reset_recovered: bool,
    observed_rate: Option<f64>,
    nominal: SampleRate,
) -> bool {
    reset_recovered && observed_rate == Some(f64::from(nominal))
}

fn qualify_monitor(driver: &sys::Driver, mut stream: Stream) -> Result<Stream, ReleasedTrial> {
    if stream.capture_startup_error().is_some() {
        return Ok(stream);
    }
    let Err(error) = stream.prime_prepared_capture() else {
        return Ok(stream);
    };
    let layout = stream
        .exclusive_capture
        .as_ref()
        .and_then(|capture| capture.layout.as_ref())
        .expect("prepared capture layout");
    let (reset_epoch, nominal) = (layout.reset_epoch, layout.rate);
    let observed_rate = driver.sample_rate().ok();
    if let Err(close) = stream.stop_native_capture() {
        stream.refuse_capture_start(format!(
            "ASIO silent monitor trial failed: {error}; native release unconfirmed: {close}"
        ));
        return Ok(stream);
    }
    let integrity = stream
        .capture_integrity_handle()
        .expect("prepared capture evidence");
    let retired = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(stream))).is_ok();
    let deadline = Instant::now() + CLOSE_DISPATCH_TIMEOUT;
    if retired {
        while !integrity.is_quiescent() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        if integrity.is_quiescent() {
            // SDK RESET requires ASIOExit then ASIOInit. A previously
            // validated layout cannot survive this notification.
            return match reset_after_release(driver, reset_epoch, integrity.faults() & capture_integrity::RESET != 0) {
                Ok(reset_recovered) => Err(ReleasedTrial {
                    error,
                    retry_duplex: retry_after_reset(
                        reset_recovered && integrity.faults() & capture_integrity::CONFIG_CHANGED == 0,
                        observed_rate, nominal,
                    ),
                }),
                Err(reset) => Ok(unstartable(driver.clone(), format!(
                    "ASIO silent monitor trial failed: {error}; driver reset was not confirmed: {reset}",
                ))),
            };
        }
    }
    Ok(unstartable(
        driver.clone(),
        format!("ASIO silent monitor trial failed: {error}; callback retirement unconfirmed"),
    ))
}

fn unsupported(message: &'static str) -> Error {
    Error::with_message(ErrorKind::UnsupportedConfig, message)
}

fn select_recording_rate(driver: &sys::Driver, rate: SampleRate) -> Result<(), Error> {
    let nominal = f64::from(rate);
    if driver.sample_rate().ok() != Some(nominal) {
        if !driver.can_sample_rate(nominal).map_err(build_stream_err)? {
            return Err(unsupported("ASIO cannot select the fixed recording clock"));
        }
        // The ordinary ASIO setter can run a dummy start/stop cycle. The
        // exclusive path must confirm the clock without allocating buffers.
        driver
            .set_sample_rate_immediate(nominal)
            .map_err(build_stream_err)?;
    }
    confirm_rate(driver, rate)
}

fn confirm_rate(driver: &sys::Driver, rate: SampleRate) -> Result<(), Error> {
    let actual = driver.sample_rate().map_err(build_stream_err)?;
    if actual != f64::from(rate) {
        return Err(Error::with_message(
            ErrorKind::StreamInvalidated,
            format!("ASIO capture clock changed: expected {rate} Hz, observed {actual} Hz"),
        ));
    }
    Ok(())
}

fn confirm_input_types(
    driver: &sys::Driver,
    channels: u16,
    expected: sys::AsioSampleType,
) -> Result<(), Error> {
    for channel in 0..channels {
        let observed = driver
            .input_channel_data_type(channel)
            .map_err(build_stream_err)?;
        if observed != expected {
            return Err(Error::with_message(
                ErrorKind::UnsupportedConfig,
                format!("ASIO input lane {channel} has type {observed:?}, expected {expected:?}"),
            ));
        }
    }
    Ok(())
}

fn capture_period(driver: &sys::Driver, buffer_size: BufferSize) -> Result<i32, Error> {
    let range = driver.buffersize_range().map_err(build_stream_err)?;
    let preferred = match range.preferred {
        sys::BufferPreference::Only(frames) | sys::BufferPreference::Preferred(frames) => frames,
        sys::BufferPreference::Stepped { preferred, .. } => preferred,
    };
    let requested = match buffer_size {
        BufferSize::Default => preferred,
        BufferSize::Fixed(frames) => frames,
    };
    let frames =
        i32::try_from(requested).map_err(|_| unsupported("invalid ASIO capture period"))?;
    if frames <= 0 || !(range.min..=range.max).contains(&frames) {
        return Err(unsupported(
            "ASIO capture period is outside the reported range",
        ));
    }
    if let sys::BufferPreference::Stepped { step, .. } = range.preferred {
        if step == 0 || (i64::from(frames) - i64::from(range.min)) % i64::from(step) != 0 {
            return Err(unsupported(
                "ASIO capture period does not match driver granularity",
            ));
        }
    }
    Ok(frames)
}

fn prepare_monitor(
    driver: &sys::Driver,
    output_channels: i32,
    period: i32,
    render: MonitorRender,
) -> Result<(MonoFormat, Monitor), Error> {
    if output_channels < 1 {
        return Err(unsupported("ASIO driver has no output lane for monitoring"));
    }
    let sample_type = driver.output_data_type().map_err(build_stream_err)?;
    let format = MonoFormat::new(sample_type)
        .ok_or_else(|| unsupported("unsupported ASIO monitor format"))?;
    let period = period as usize;
    let mut samples = Vec::new();
    samples
        .try_reserve_exact(period)
        .map_err(|_| ErrorKind::ResourceExhausted)?;
    samples.resize(period, 0.0);
    Ok((format, Monitor { render, samples }))
}

enum PrepareFailure {
    Rejected(Error),
    Native {
        error: Error,
        reset_epoch: ResetEpoch,
        reset_interrupted: bool,
    },
}

fn classify_prepare_failure(
    error: sys::CapturePrepareError,
    reset_epoch: ResetEpoch,
    reset_is_current: bool,
) -> PrepareFailure {
    match error {
        sys::CapturePrepareError::Rejected(error) if reset_is_current => {
            PrepareFailure::Rejected(build_stream_err(error))
        }
        sys::CapturePrepareError::Rejected(error)
        | sys::CapturePrepareError::NativeUnconfirmed(error) => PrepareFailure::Native {
            error: build_stream_err(error),
            reset_epoch,
            reset_interrupted: !reset_is_current,
        },
    }
}

#[derive(Clone, Copy)]
struct ResetEpoch(u64);

impl ResetEpoch {
    fn snapshot() -> Self {
        Self(sys::reset_request_generation())
    }

    fn matches(self, generation: u64) -> bool {
        self.0 != u64::MAX && self.0 == generation
    }

    fn is_current(self) -> bool {
        self.matches(sys::reset_request_generation())
    }

    fn verify(self) -> Result<(), Error> {
        if self.is_current() {
            Ok(())
        } else {
            Err(reset_error())
        }
    }
}

pub(super) fn reset_error() -> Error {
    Error::with_message(
        ErrorKind::StreamInvalidated,
        "ASIO requested a driver reset during capture setup",
    )
}

fn prepare(
    driver: &sys::Driver,
    config: StreamConfig,
    input_type: sys::AsioSampleType,
    period: i32,
    output: Option<MonoFormat>,
) -> Result<CaptureLayout, PrepareFailure> {
    prepare_with_memory(driver, config, input_type, period, output, None)
}

fn prepare_with_memory(
    driver: &sys::Driver,
    config: StreamConfig,
    input_type: sys::AsioSampleType,
    period: i32,
    output: Option<MonoFormat>,
    memory: Option<CaptureLayoutMemory>,
) -> Result<CaptureLayout, PrepareFailure> {
    let streams = driver.streams();
    let mut slots = streams.lock().map_err(|_| {
        PrepareFailure::Rejected(Error::with_message(
            ErrorKind::StreamInvalidated,
            "ASIO capture buffer slots are unavailable",
        ))
    })?;
    if slots.input.is_some() || slots.output.is_some() {
        return Err(PrepareFailure::Rejected(unsupported(
            "ASIO capture needs exclusive driver buffers",
        )));
    }
    // Native code can request RESET from ASIOCreateBuffers before any
    // Rust stream listener exists. Keep this baseline through retirement.
    let reset_epoch = ResetEpoch::snapshot();
    reset_epoch.verify().map_err(PrepareFailure::Rejected)?;
    let native = |error| PrepareFailure::Native {
        error,
        reset_epoch,
        reset_interrupted: false,
    };
    let reset = |error| PrepareFailure::Native {
        error,
        reset_epoch,
        reset_interrupted: true,
    };
    *slots = driver
        .prepare_exclusive_capture(config.channels, output.is_some(), period)
        .map_err(|error| classify_prepare_failure(error, reset_epoch, reset_epoch.is_current()))?;
    reset_epoch.verify().map_err(reset)?;
    let layout = match memory {
        Some(memory) => CaptureLayout::inspect_with_memory(
            &slots, config, input_type, period, output, reset_epoch, memory,
        ),
        None => CaptureLayout::inspect(&slots, config, input_type, period, output, reset_epoch),
    }.map_err(native)?;
    layout.confirm_format(driver).map_err(native)?;
    if let Some(output) = slots.output.as_mut() {
        layout.clear_prepared_output(output).map_err(|error| {
            if reset_epoch.is_current() {
                native(error)
            } else {
                reset(error)
            }
        })?;
    }
    reset_epoch.verify().map_err(reset)?;
    Ok(layout)
}

fn release_failed_preparation(
    driver: &sys::Driver,
    nominal: SampleRate,
    failure: PrepareFailure,
) -> Result<ReleasedTrial, String> {
    match failure {
        PrepareFailure::Rejected(error) => Ok(ReleasedTrial {
            error,
            retry_duplex: false,
        }),
        PrepareFailure::Native {
            error,
            reset_epoch,
            reset_interrupted,
        } => {
            let observed_rate = (!reset_epoch.is_current())
                .then(|| driver.sample_rate().ok())
                .flatten();
            close_native_capture(driver, || {}).map_err(|close| {
                format!(
                    "ASIO capture preparation failed: {error}; native release unconfirmed: {close}",
                )
            })?;
            let reset_recovered =
                reset_after_release(driver, reset_epoch, false).map_err(|reset| {
                    format!(
                "ASIO capture preparation failed: {error}; driver reset was not confirmed: {reset}",
            )
                })?;
            Ok(ReleasedTrial {
                error,
                retry_duplex: retry_after_reset(
                    reset_recovered && reset_interrupted,
                    observed_rate,
                    nominal,
                ),
            })
        }
    }
}

fn reset_after_release(
    driver: &sys::Driver,
    reset_epoch: ResetEpoch,
    observed_reset: bool,
) -> Result<bool, Error> {
    if observed_reset || !reset_epoch.is_current() {
        let resetting = ResetEpoch::snapshot();
        resetting.verify()?;
        driver.reset_exclusive_capture().map_err(build_stream_err)?;
        resetting.verify()?;
        return Ok(true);
    }
    Ok(false)
}

pub(super) fn unstartable(driver: sys::Driver, error: String) -> Stream {
    let integrity = CaptureIntegrityHandle::with_external(
        sys::dispatch_fault_generation,
        sys::dispatch_callbacks_active,
    );
    integrity.latch(capture_integrity::STREAM_ERROR);
    let asio_streams = driver.streams();
    Stream {
        state: Arc::new(AtomicU8::new(StreamState::Closed as u8)),
        ever_started: Arc::new(AtomicBool::new(false)),
        capture_integrity: Some(integrity),
        exclusive_capture: Some(CaptureSetup {
            layout: None,
            monitor_error: None,
            startup_error: Some(error),
            mode: CaptureMode::Qualified,
        }),
        exclusive_output: None,
        driver: Arc::new(driver),
        asio_streams,
        callback_id: None,
        driver_event_callback_id: None,
        time_base: Arc::new(TimeBase::default()),
    }
}

/// The caller disables capture and render before asking the driver to stop.
/// Do not dispose or retire any pointers until the active dispatches leave.
pub(super) fn close_native_capture(
    driver: &sys::Driver,
    disable_buffers: impl FnOnce(),
) -> Result<(), Error> {
    driver.stop().map_err(build_stream_err)?;
    disable_buffers();
    if !sys::wait_for_dispatch_idle(CLOSE_DISPATCH_TIMEOUT) {
        return Err(Error::with_message(
            ErrorKind::StreamInvalidated,
            "ASIO capture callbacks did not quiesce after native stop",
        ));
    }
    driver.dispose_buffers().map_err(build_stream_err)?;
    let slots = driver.streams();
    let mut slots = slots.lock().unwrap_or_else(|error| error.into_inner());
    slots.input = None;
    slots.output = None;
    Ok(())
}

struct CaptureLayoutMemory {
    inputs: Vec<[Span; 2]>,
    monitor_fault: Arc<AtomicBool>,
}

impl CaptureLayoutMemory {
    fn new(channels: usize) -> Result<Self, Error> {
        let mut inputs = Vec::new();
        inputs.try_reserve_exact(channels).map_err(|_| ErrorKind::ResourceExhausted)?;
        Ok(Self { inputs, monitor_fault: Arc::new(AtomicBool::new(false)) })
    }
}

impl CaptureLayout {
    fn inspect(
        slots: &sys::AsioStreams,
        config: StreamConfig,
        input_type: sys::AsioSampleType,
        period: i32,
        output: Option<MonoFormat>,
        reset_epoch: ResetEpoch,
    ) -> Result<Self, Error> {
        let memory = CaptureLayoutMemory::new(usize::from(config.channels))?;
        Self::inspect_with_memory(slots, config, input_type, period, output, reset_epoch, memory)
    }

    fn inspect_with_memory(
        slots: &sys::AsioStreams,
        config: StreamConfig,
        input_type: sys::AsioSampleType,
        period: i32,
        output: Option<MonoFormat>,
        reset_epoch: ResetEpoch,
        memory: CaptureLayoutMemory,
    ) -> Result<Self, Error> {
        let input = slots
            .input
            .as_ref()
            .ok_or_else(|| unsupported("ASIO omitted its capture buffers"))?;
        let width = MonoFormat::new(input_type)
            .ok_or_else(|| unsupported("invalid ASIO input width"))?
            .width;
        if input.buffer_size != period || input.buffer_infos.len() != usize::from(config.channels) {
            return Err(unsupported("ASIO did not prepare the full capture layout"));
        }
        let CaptureLayoutMemory { mut inputs, monitor_fault } = memory;
        if !inputs.is_empty() || inputs.capacity() < input.buffer_infos.len() {
            return Err(Error::with_message(ErrorKind::ResourceExhausted,
                "ASIO input layout was not reserved before native allocation"));
        }
        for (index, channel) in input.buffer_infos.iter().enumerate() {
            if channel.is_input != 1 || channel.channel_num != index as i32 {
                return Err(unsupported(
                    "ASIO input buffer does not match its physical channel",
                ));
            }
            let [first, second] = channel.buffers.map(|ptr| ptr as usize);
            let first = Span::native(first, period, width)?;
            let second = Span::native(second, period, width)?;
            if first != second && first.overlaps(second) {
                return Err(unsupported("ASIO capture buffer halves partially overlap"));
            }
            if inputs
                .iter()
                .flatten()
                .any(|&earlier| first.overlaps(earlier) || second.overlaps(earlier))
            {
                return Err(unsupported("ASIO physical input buffer ranges overlap"));
            }
            inputs.push([first, second]);
        }
        let output = match (output, &slots.output) {
            (None, None) => None,
            (Some(format), Some(slot)) => {
                let layout =
                    PreparedOutputBuffers::read(slot, format.width).map_err(unsupported)?;
                if layout.period_frames != period {
                    return Err(unsupported("ASIO monitor and input periods differ"));
                }
                for address in layout.addresses {
                    let output = Span::native(address, period, format.width)?;
                    if inputs.iter().flatten().any(|&input| output.overlaps(input)) {
                        return Err(unsupported(
                            "ASIO monitor overlaps the recording input buffers",
                        ));
                    }
                }
                Some((format, layout))
            }
            _ => {
                return Err(unsupported(
                    "ASIO did not prepare the requested monitor layout",
                ))
            }
        };
        Ok(Self {
            admission: CaptureAdmission::default(),
            reset_epoch,
            rate: config.sample_rate,
            input_type,
            period,
            inputs,
            output,
            monitor_fault,
        })
    }

    pub(super) fn confirm_format(&self, driver: &sys::Driver) -> Result<(), Error> {
        confirm_rate(driver, self.rate)?;
        let channels = driver.channels().map_err(build_stream_err)?;
        confirm_requested_channels(channels, self.inputs.len() as u16, self.output.is_some())?;
        confirm_input_types(driver, self.inputs.len() as u16, self.input_type)?;
        if let Some((format, _)) = self.output {
            let actual = driver.output_data_type().map_err(build_stream_err)?;
            if actual != format.sample_type {
                return Err(Error::with_message(
                    ErrorKind::StreamInvalidated,
                    format!(
                        "ASIO monitor type changed from {:?} to {actual:?}",
                        format.sample_type
                    ),
                ));
            }
        }
        Ok(())
    }

    fn clear_prepared_output(&self, output: &mut sys::AsioStream) -> Result<(), Error> {
        let (format, buffers) = self.output.expect("validated output buffer");
        // This owner still holds the inspected buffer slot. Check the native
        // reset epoch before each distinct half is first written.
        for index in 0..=usize::from(buffers.addresses[0] != buffers.addresses[1]) {
            self.reset_epoch.verify()?;
            if !silence_output(output, index, format.width) {
                return Err(unsupported("ASIO monitor buffers could not be cleared"));
            }
        }
        Ok(())
    }

    pub(super) fn reset_requested(&self, integrity: &CaptureIntegrityHandle) -> bool {
        if self.reset_epoch.is_current() {
            return false;
        }
        integrity.latch(capture_integrity::RESET);
        true
    }

    pub(super) fn matches_clock(&self, info: &sys::CallbackInfo) -> bool {
        !info.configuration_changed
            && info
                .sample_rate
                .is_none_or(|rate| rate == f64::from(self.rate))
    }

    pub(super) fn observe_before_admission(
        &self,
        info: &sys::CallbackInfo,
        sequence: &mut InputSequence,
        epoch: &mut u64,
        integrity: &CaptureIntegrityHandle,
    ) {
        if !self.admission.attempted_start.load(Ordering::Acquire) {
            return;
        }
        let seen = self.admission.progress.load(Ordering::Acquire);
        let generation = seen & !PERIODS_MASK;
        if seen != ADMITTED && *epoch != generation {
            *epoch = generation;
            *sequence = InputSequence::default();
        }
        if !self.matches_clock(info) {
            self.admission
                .timing_fault(capture_integrity::CONFIG_CHANGED, integrity);
            return;
        }
        match sequence.inspect(info, self.period) {
            Ok(true) => self.admission.period(seen),
            Ok(false) => {}
            Err(fault) => self.admission.timing_fault(fault, integrity),
        }
    }

    pub(super) fn matches_input(&self, slot: &sys::AsioStream) -> bool {
        slot.buffer_size == self.period
            && slot.buffer_infos.len() == self.inputs.len()
            && slot.buffer_infos.iter().zip(&self.inputs).enumerate().all(
                |(index, (info, ranges))| {
                    info.is_input == 1
                        && info.channel_num == index as i32
                        && info.buffers.map(|ptr| ptr as usize) == ranges.map(|span| span.start)
                },
            )
    }

    pub(super) fn matches_all_buffers(&self, slots: &sys::AsioStreams) -> bool {
        slots
            .input
            .as_ref()
            .is_some_and(|slot| self.matches_input(slot))
            && match (self.output, &slots.output) {
                (None, None) => true,
                (Some((format, expected)), Some(slot)) => {
                    PreparedOutputBuffers::read(slot, format.width).ok() == Some(expected)
                }
                _ => false,
            }
    }

    pub(super) fn monitor_failed(&self) -> bool {
        self.monitor_fault.load(Ordering::Acquire)
    }

    pub(super) fn monitor_fault_handle(&self) -> Option<Arc<AtomicBool>> {
        self.output.map(|_| Arc::clone(&self.monitor_fault))
    }

    pub(super) fn render_monitor(
        &self,
        monitor: &mut Monitor,
        output: Option<&mut sys::AsioStream>,
        index: i32,
        state: &AtomicU8,
        integrity: &CaptureIntegrityHandle,
    ) {
        let Some((format, expected)) = self.output else {
            return;
        };
        let Some(output) = output
            .filter(|slot| PreparedOutputBuffers::read(slot, format.width).ok() == Some(expected))
        else {
            self.monitor_fault.store(true, Ordering::Release);
            return;
        };
        let Ok(index) = usize::try_from(index) else {
            return;
        };
        if index >= 2 || integrity.faults() != 0 || self.reset_requested(integrity) {
            return;
        }
        if StreamState::load(state, Ordering::Acquire) == StreamState::Playing
            && !self.monitor_failed()
        {
            monitor.samples.fill(0.0);
            // A monitor handler has no authority to invalidate the PCM already
            // delivered to capture. A handler failure leaves this lane silent.
            if !matches!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    (monitor.render)(&mut monitor.samples)
                })),
                Ok(true)
            ) {
                self.monitor_fault.store(true, Ordering::Release);
            }
        }
        if integrity.faults() != 0 || self.reset_requested(integrity) {
            return;
        }
        match StreamState::load(state, Ordering::Acquire) {
            StreamState::Playing if !self.monitor_failed() => {
                // Only the current ASIO half is borrowed. Input was read before
                // this stage and the prepared spans are disjoint from all input lanes.
                let bytes = unsafe {
                    super::asio_channel_slice_mut::<u8>(
                        output,
                        index,
                        0,
                        Some(monitor.samples.len() * format.width),
                    )
                };
                format.write(&monitor.samples, bytes);
            }
            StreamState::Playing | StreamState::Closing => {
                if !silence_output(output, index, format.width) {
                    self.monitor_fault.store(true, Ordering::Release);
                }
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Span {
    start: usize,
    end: usize,
}

impl Span {
    fn native(start: usize, frames: i32, width: usize) -> Result<Self, Error> {
        let alignment = if width == 3 { 1 } else { width };
        if start == 0 || start % alignment != 0 {
            return Err(unsupported("null or misaligned ASIO sample buffer"));
        }
        let bytes = usize::try_from(frames)
            .ok()
            .and_then(|frames| frames.checked_mul(width))
            .filter(|&bytes| (1..=isize::MAX as usize).contains(&bytes))
            .ok_or_else(|| unsupported("ASIO sample buffer extent is invalid"))?;
        let end = start
            .checked_add(bytes)
            .ok_or_else(|| unsupported("ASIO sample buffer extent overflows"))?;
        Ok(Self { start, end })
    }

    fn overlaps(self, other: Self) -> bool {
        self.start < other.end && other.start < self.end
    }
}

#[derive(Clone, Copy)]
struct MonoFormat {
    sample_type: sys::AsioSampleType,
    width: usize,
    little_endian: bool,
}

impl MonoFormat {
    fn new(sample_type: sys::AsioSampleType) -> Option<Self> {
        use sys::AsioSampleType::*;
        let (width, little_endian) = match sample_type {
            ASIOSTInt16LSB => (2, true),
            ASIOSTInt16MSB => (2, false),
            ASIOSTInt24LSB => (3, true),
            ASIOSTInt24MSB => (3, false),
            ASIOSTInt32LSB | ASIOSTFloat32LSB => (4, true),
            ASIOSTInt32MSB | ASIOSTFloat32MSB => (4, false),
            ASIOSTFloat64LSB => (8, true),
            ASIOSTFloat64MSB => (8, false),
            _ => return None,
        };
        Some(Self {
            sample_type,
            width,
            little_endian,
        })
    }

    fn write(self, samples: &[f32], output: &mut [u8]) {
        use sys::AsioSampleType::*;
        for (&sample, bytes) in samples.iter().zip(output.chunks_exact_mut(self.width)) {
            let sample = if sample.is_finite() {
                sample.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            match self.sample_type {
                ASIOSTInt16LSB | ASIOSTInt16MSB => {
                    let value = (f64::from(sample) * 32_768.0).round() as i16;
                    bytes.copy_from_slice(&if self.little_endian {
                        value.to_le_bytes()
                    } else {
                        value.to_be_bytes()
                    });
                }
                ASIOSTInt24LSB | ASIOSTInt24MSB => {
                    let value = ((f64::from(sample) * 8_388_608.0).round() as i32)
                        .clamp(-8_388_608, 8_388_607);
                    if self.little_endian {
                        bytes.copy_from_slice(&value.to_le_bytes()[..3]);
                    } else {
                        bytes.copy_from_slice(&value.to_be_bytes()[1..]);
                    }
                }
                ASIOSTInt32LSB | ASIOSTInt32MSB => {
                    let value = (f64::from(sample) * 2_147_483_648.0).round() as i32;
                    bytes.copy_from_slice(&if self.little_endian {
                        value.to_le_bytes()
                    } else {
                        value.to_be_bytes()
                    });
                }
                ASIOSTFloat32LSB | ASIOSTFloat32MSB => {
                    bytes.copy_from_slice(&if self.little_endian {
                        sample.to_le_bytes()
                    } else {
                        sample.to_be_bytes()
                    });
                }
                ASIOSTFloat64LSB | ASIOSTFloat64MSB => {
                    let value = f64::from(sample);
                    bytes.copy_from_slice(&if self.little_endian {
                        value.to_le_bytes()
                    } else {
                        value.to_be_bytes()
                    });
                }
                _ => unreachable!("validated ASIO monitor format"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sys::AsioSampleType::*;

    const PERIOD: i32 = 16;
    const CONFIG: StreamConfig = StreamConfig {
        channels: 2,
        sample_rate: 48_000,
        buffer_size: BufferSize::Fixed(PERIOD as u32),
    };

    #[test]
    fn typed_native_preparation_failure_retains_custody() {
        let epoch = ResetEpoch(7);
        assert!(matches!(
            classify_prepare_failure(
                sys::CapturePrepareError::Rejected(sys::AsioError::InvalidInput), epoch, true,
            ),
            PrepareFailure::Rejected(_)
        ));
        assert!(matches!(
            classify_prepare_failure(
                sys::CapturePrepareError::NativeUnconfirmed(sys::AsioError::HardwareStuck),
                epoch, true,
            ),
            PrepareFailure::Native { reset_interrupted: false, .. }
        ));
        assert!(matches!(
            classify_prepare_failure(
                sys::CapturePrepareError::Rejected(sys::AsioError::InvalidInput), epoch, false,
            ),
            PrepareFailure::Native { reset_interrupted: true, .. }
        ));
    }

    #[test]
    fn input_only_admission_needs_no_silent_period_and_latches_later_faults() {
        let admission = CaptureAdmission::default();
        let integrity = CaptureIntegrityHandle::default();
        assert!(admission.witness().is_none());
        assert!(admission.admit_without_witness());
        assert!(admission.admit_without_witness());
        admission.message(capture_integrity::OVERRUN, &integrity);
        assert_eq!(integrity.faults() & capture_integrity::OVERRUN, capture_integrity::OVERRUN);
    }

    fn native_lane(input: bool, channel_num: i32, addresses: [usize; 2]) -> sys::AsioBufferInfo {
        sys::AsioBufferInfo {
            is_input: i32::from(input),
            channel_num,
            buffers: addresses.map(|address| address as *mut _),
        }
    }

    fn test_slots(output: [usize; 2]) -> sys::AsioStreams {
        sys::AsioStreams {
            input: Some(sys::AsioStream {
                buffer_size: PERIOD,
                buffer_infos: vec![
                    native_lane(true, 0, [0x1000, 0x1100]),
                    native_lane(true, 1, [0x1200, 0x1300]),
                ],
            }),
            output: Some(sys::AsioStream {
                buffer_size: PERIOD,
                buffer_infos: vec![native_lane(false, 0, output)],
            }),
        }
    }

    fn inspect_test_slots(
        slots: &sys::AsioStreams,
        monitor: Option<MonoFormat>,
    ) -> Result<CaptureLayout, Error> {
        CaptureLayout::inspect(
            slots,
            CONFIG,
            ASIOSTInt32LSB,
            PERIOD,
            monitor,
            ResetEpoch::snapshot(),
        )
    }

    #[test]
    fn a_configured_input_subset_keeps_its_full_requested_layout() {
        let driver = sys::Channels { ins: 6, outs: 1 };
        assert!(confirm_requested_channels(driver, 2, true).is_ok());
        assert!(confirm_requested_channels(driver, 7, true).is_err());
        let slots = test_slots([0x2000, 0x2000]);
        let layout = inspect_test_slots(&slots, MonoFormat::new(ASIOSTInt32LSB)).unwrap();
        assert!(layout.matches_all_buffers(&slots));
    }

    #[test]
    fn a_monitor_only_fault_is_shared_without_invalidating_capture() {
        let mut slots = test_slots([0x2000, 0x2000]);
        let layout = inspect_test_slots(&slots, MonoFormat::new(ASIOSTInt32LSB)).unwrap();
        let fault = layout.monitor_fault_handle().unwrap();
        assert!(!fault.load(Ordering::Acquire));
        let mut monitor = Monitor {
            samples: vec![0.; PERIOD as usize],
            render: Box::new(|_| panic!("unexpected write")),
        };
        let state = AtomicU8::new(StreamState::Playing as u8);
        let integrity = CaptureIntegrityHandle::default();
        slots.output = None;
        layout.render_monitor(&mut monitor, slots.output.as_mut(), 0, &state, &integrity);
        assert!(fault.load(Ordering::Acquire));
        assert_eq!(integrity.faults(), 0);
        let input_only = inspect_test_slots(&slots, None).unwrap();
        assert!(input_only.monitor_fault_handle().is_none());
    }

    #[test]
    fn a_startup_resync_restarts_the_period_witness_but_post_admission_resync_faults() {
        let layout = inspect_test_slots(
            &test_slots([0x2000, 0x2000]),
            MonoFormat::new(ASIOSTInt32LSB),
        )
        .unwrap();
        let integrity = CaptureIntegrityHandle::default();
        layout
            .admission
            .attempted_start
            .store(true, Ordering::Release);
        let mut sequence = InputSequence::default();
        let mut epoch = 0;
        let mut period = |position: u64, index: i32| {
            let info = sys::CallbackInfo {
                buffer_index: index,
                system_time: 0,
                sample_position: Some(position),
                system_time_valid: true,
                sample_rate: Some(48_000.0),
                configuration_changed: false,
                callback_flag: 0,
            };
            layout.observe_before_admission(&info, &mut sequence, &mut epoch, &integrity);
        };
        period(32, 0);
        period(32, 0);
        assert!(layout.admission.witness().is_none());
        period(48, 1);
        let stale = layout.admission.witness().unwrap();
        layout
            .admission
            .message(capture_integrity::RESYNC, &integrity);
        assert!(!layout.admission.admit(stale));
        assert_eq!(integrity.faults(), 0);
        period(128, 0);
        period(144, 1);
        assert!(layout.admission.admit(layout.admission.witness().unwrap()));
        layout
            .admission
            .message(capture_integrity::RESYNC, &integrity);
        assert_eq!(integrity.faults(), capture_integrity::RESYNC);
    }

    #[test]
    fn a_driver_reset_is_sticky_even_during_silent_startup() {
        let ready = CaptureAdmission::default();
        let integrity = CaptureIntegrityHandle::default();
        ready.message(capture_integrity::RESET, &integrity);
        ready.period(0);
        ready.period(1);
        assert_eq!(integrity.faults(), capture_integrity::RESET);
    }

    #[test]
    fn reset_between_prepare_and_listener_prevents_native_output_writes() {
        let mut output = [[0x5A5A5A5A_i32; PERIOD as usize]; 2];
        let addresses = output.each_mut().map(|half| half.as_mut_ptr() as usize);
        let mut slots = test_slots(addresses);
        let mut layout = inspect_test_slots(&slots, MonoFormat::new(ASIOSTInt32LSB)).unwrap();
        let observed = sys::reset_request_generation();
        // Rebase the pure fixture to an invalidated allocation even though
        // no Stream event closure was installed for it.
        layout.reset_epoch = ResetEpoch(observed ^ 1);
        assert!(!layout.reset_epoch.matches(observed));
        assert!(layout
            .clear_prepared_output(slots.output.as_mut().unwrap())
            .is_err());
        assert_eq!(output, [[0x5A5A5A5A; PERIOD as usize]; 2]);
        let integrity = CaptureIntegrityHandle::default();
        assert!(layout.reset_requested(&integrity));
        assert_eq!(integrity.faults(), capture_integrity::RESET);
        assert!(!ResetEpoch(u64::MAX).matches(u64::MAX));
    }

    #[test]
    fn only_a_recovered_reset_at_the_requested_clock_can_retry_duplex() {
        assert!(retry_after_reset(true, Some(44_100.0), 44_100));
        assert!(!retry_after_reset(false, Some(44_100.0), 44_100));
        assert!(!retry_after_reset(true, Some(44_100.0), 48_000));
        assert!(!retry_after_reset(true, None, 48_000));
    }

    #[test]
    fn closed_trials_leave_renderer_for_admitted_stream_without_relocking() {
        let handoff = Arc::new(Mutex::new(Some(|samples: &mut [f32]| samples.fill(0.25))));
        drop(monitor_handoff(Arc::clone(&handoff)));
        assert!(handoff.lock().unwrap().is_some());
        let mut render = monitor_handoff(Arc::clone(&handoff));
        let mut output = [0.0];
        assert!(render(&mut output));
        assert_eq!(output, [0.25]);
        let held = handoff.lock().unwrap();
        assert!(held.is_none());
        // A monitor callback must not revisit this mutex once admitted.
        assert!(render(&mut output));
    }

    #[test]
    fn monitor_requires_complete_input_layout_and_disjoint_native_spans() {
        let output_type = MonoFormat::new(ASIOSTInt32LSB);
        let check = |slots: &sys::AsioStreams| inspect_test_slots(slots, output_type);
        assert!(check(&test_slots([0x2000, 0x2000])).is_ok());
        assert!(check(&test_slots([0x2000, 0x2040])).is_ok());
        for output in [
            [0x2000, 0x2020],
            [0x2000, 0x12f0],
            [0, 0x2000],
            [0x2002, 0x2040],
        ] {
            assert!(check(&test_slots(output)).is_err());
        }
        let mut slots = test_slots([0x2000, 0x2040]);
        slots.input.as_mut().unwrap().buffer_infos[1] = native_lane(true, 1, [0x1100, 0x1300]);
        assert!(check(&slots).is_err());
        slots.input.as_mut().unwrap().buffer_infos[1] = native_lane(true, 0, [0x1200, 0x1300]);
        assert!(check(&slots).is_err());
        slots.input.as_mut().unwrap().buffer_infos.pop();
        assert!(check(&slots).is_err());
    }

    #[test]
    fn monitor_converts_native_samples_without_writing_neighbor_bytes() {
        let samples = [-1.0, 0.5, 1.0, f32::NAN];
        let cases: &[(sys::AsioSampleType, &[u8])] = &[
            (ASIOSTInt16LSB, &[0, 0x80, 0, 0x40, 0xff, 0x7f, 0, 0]),
            (
                ASIOSTInt24MSB,
                &[0x80, 0, 0, 0x40, 0, 0, 0x7f, 0xff, 0xff, 0, 0, 0],
            ),
            (
                ASIOSTInt32LSB,
                &[
                    0, 0, 0, 0x80, 0, 0, 0, 0x40, 0xff, 0xff, 0xff, 0x7f, 0, 0, 0, 0,
                ],
            ),
            (
                ASIOSTFloat32MSB,
                &[
                    0xbf, 0x80, 0, 0, 0x3f, 0, 0, 0, 0x3f, 0x80, 0, 0, 0, 0, 0, 0,
                ],
            ),
        ];
        for &(sample_type, expected) in cases {
            let mut output = [0x5a; 40];
            let bytes = &mut output[1..1 + expected.len()];
            MonoFormat::new(sample_type).unwrap().write(&samples, bytes);
            assert_eq!(bytes, expected);
            assert_eq!(output[0], 0x5a);
            assert!(output[1 + expected.len()..]
                .iter()
                .all(|&byte| byte == 0x5a));
        }
        assert!(MonoFormat::new(ASIOSTInt32LSB24).is_none());
    }

    #[test]
    fn monitor_uses_only_the_current_half_and_silences_a_revocation() {
        let mut output = [[0i32; PERIOD as usize]; 2];
        let addresses = output.each_mut().map(|half| half.as_mut_ptr() as usize);
        let mut slots = test_slots(addresses);
        let layout = inspect_test_slots(&slots, MonoFormat::new(ASIOSTInt32LSB)).unwrap();
        let integrity = CaptureIntegrityHandle::default();
        let state = Arc::new(AtomicU8::new(StreamState::Playing as u8));
        let mut monitor = Monitor {
            samples: vec![0.0; PERIOD as usize],
            render: Box::new(|samples| {
                samples.fill(0.5);
                true
            }),
        };
        layout.render_monitor(&mut monitor, slots.output.as_mut(), 1, &state, &integrity);
        assert_eq!(output[0], [0; PERIOD as usize]);
        assert_eq!(output[1], [1 << 30; PERIOD as usize]);
        let revoked = Arc::clone(&state);
        monitor.render = Box::new(move |samples| {
            samples.fill(-1.0);
            StreamState::Closing.store(&revoked, Ordering::Release);
            true
        });
        layout.render_monitor(&mut monitor, slots.output.as_mut(), 1, &state, &integrity);
        assert_eq!(output[1], [0; PERIOD as usize]);
        assert_eq!(integrity.faults(), 0);
    }

    #[test]
    fn valid_time_information_cannot_advertise_a_different_clock() {
        let layout = inspect_test_slots(
            &test_slots([0x2000, 0x2000]),
            MonoFormat::new(ASIOSTInt32LSB),
        )
        .unwrap();
        let mut period = sys::CallbackInfo {
            buffer_index: 0,
            system_time: 0,
            sample_position: Some(0),
            system_time_valid: true,
            sample_rate: Some(48_000.0),
            configuration_changed: false,
            callback_flag: 0,
        };
        assert!(layout.matches_clock(&period));
        period.sample_rate = Some(44_100.0);
        assert!(!layout.matches_clock(&period));
        period.sample_rate = None;
        assert!(layout.matches_clock(&period));
        period.configuration_changed = true;
        assert!(!layout.matches_clock(&period));
    }
}
