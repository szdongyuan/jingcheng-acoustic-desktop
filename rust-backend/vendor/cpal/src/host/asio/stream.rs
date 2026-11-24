extern crate asio_sys as sys;
extern crate num_traits;

use std::{
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};

mod output_clock;
mod capture_duplex;
use capture_duplex::{CaptureLayout, CaptureMode, CaptureSetup, Monitor};
use output_clock::{check_prime_wait, OutputClock, OutputPeriods, StartupClockProof};

use self::num_traits::{FromPrimitive, PrimInt};
use super::Device;
use crate::{
    capture_integrity::{self, CaptureIntegrityHandle},
    host::{
        com,
        equilibrium::fill_equilibrium,
        error_emit::{emit_error, try_emit_error},
        frames_to_duration,
    },
    BufferSize, Data, Error, ErrorKind, FrameCount, InputCallbackInfo, InputStreamTimestamp,
    OutputCallbackInfo, OutputStreamTimestamp, Sample, SampleFormat, SampleRate, StreamConfig,
    StreamInstant, I24,
};

/// Shared state for extending the 32-bit `timeGetTime()` millisecond counter into a
/// monotonic 64-bit nanosecond value, shared between `now()` and audio callbacks.
#[derive(Default)]
struct TimeBase {
    last_ns: AtomicU64,
    epoch_ns: AtomicU64,
}

/// Nanosecond span of one full `timeGetTime()` wrap period (~49.7 days).
const TIMEGETIME_WRAP_NS: u64 = (u32::MAX as u64 + 1) * 1_000_000;

impl TimeBase {
    /// Convert a nanosecond timestamp to a monotonic `StreamInstant`.
    fn to_stream_instant(&self, ns: u64) -> StreamInstant {
        // `Relaxed` is sufficient: callbacks run on a single ASIO thread. The only
        // cross-thread caller is `now()`, which may race at wrap time (~1µs every 49.7 days).
        let prev = self.last_ns.swap(ns, Ordering::Relaxed);
        let epoch = if ns < prev {
            self.epoch_ns
                .fetch_add(TIMEGETIME_WRAP_NS, Ordering::Relaxed)
                + TIMEGETIME_WRAP_NS
        } else {
            self.epoch_ns.load(Ordering::Relaxed)
        };
        StreamInstant::from_nanos(epoch + ns)
    }
}

/// Matches the `startTimer(500)` call JUCE uses for debouncing ASIO driver event notifications.
const ASIO_EVENT_DEBOUNCE: Duration = Duration::from_millis(500);

fn input_message_fault(selector: sys::AsioMessageSelectors, ever_started: bool) -> u32 {
    use sys::AsioMessageSelectors::*;
    match selector {
        kAsioResetRequest if ever_started => capture_integrity::RESET,
        kAsioResyncRequest if ever_started => capture_integrity::RESYNC,
        kAsioOverload if ever_started => capture_integrity::OVERRUN,
        kAsioLatenciesChanged | kAsioBufferSizeChange => capture_integrity::CONFIG_CHANGED,
        _ => 0,
    }
}

/// Check device frame positions before delivering a block. A duplicate is
/// ignored only when both its index and absolute position are identical.
#[derive(Default)]
struct InputSequence {
    previous: Option<(u64, i32, u64)>,
}

impl InputSequence {
    fn inspect(&mut self, info: &sys::CallbackInfo, buffer_frames: i32) -> Result<bool, u32> {
        if info.configuration_changed { return Err(capture_integrity::CONFIG_CHANGED); }
        if !info.system_time_valid { return Err(capture_integrity::TIMESTAMP_INVALID); }
        let position = info.sample_position.ok_or(capture_integrity::TIMESTAMP_INVALID)?;
        if buffer_frames <= 0 || !(0..=1).contains(&info.buffer_index) {
            return Err(capture_integrity::STREAM_ERROR);
        }
        let frames = buffer_frames as u64;
        if let Some((previous, index, previous_frames)) = self.previous {
            if position == previous && info.buffer_index == index { return Ok(false); }
            let expected = previous.checked_add(previous_frames).ok_or(capture_integrity::STREAM_ERROR)?;
            if position != expected || info.buffer_index == index {
                return Err(capture_integrity::OVERRUN);
            }
        }
        self.previous = Some((position, info.buffer_index, frames));
        Ok(true)
    }
}

#[cfg(test)]
mod capture_fault_tests {
    use super::*;
    use sys::AsioMessageSelectors::*;

    #[test]
    fn input_faults_are_classified_synchronously_after_start() {
        assert_eq!(input_message_fault(kAsioOverload, true), capture_integrity::OVERRUN);
        assert_eq!(input_message_fault(kAsioResetRequest, true), capture_integrity::RESET);
        assert_eq!(input_message_fault(kAsioResyncRequest, true), capture_integrity::RESYNC);
        assert_eq!(input_message_fault(kAsioBufferSizeChange, true), capture_integrity::CONFIG_CHANGED);
        assert_eq!(input_message_fault(kAsioLatenciesChanged, true), capture_integrity::CONFIG_CHANGED);
        assert_eq!(input_message_fault(kAsioOverload, false), 0);
        assert_eq!(input_message_fault(kAsioResetRequest, false), 0);
    }

    fn callback(position: Option<u64>, buffer_index: i32) -> sys::CallbackInfo {
        sys::CallbackInfo { buffer_index, system_time: 100, sample_position: position,
            system_time_valid: true, sample_rate: None, configuration_changed: false, callback_flag: 0 }
    }

    #[test]
    fn frame_position_distinguishes_exact_duplicates_from_skipped_buffers() {
        let mut sequence = InputSequence::default();
        assert_eq!(sequence.inspect(&callback(Some(100), 0), 4), Ok(true));
        assert_eq!(sequence.inspect(&callback(Some(100), 0), 4), Ok(false));
        assert_eq!(sequence.inspect(&callback(Some(104), 1), 4), Ok(true));
        assert_eq!(sequence.inspect(&callback(Some(112), 1), 4), Err(capture_integrity::OVERRUN));
    }

    #[test]
    fn missing_time_flags_positions_and_device_gaps_fail_closed() {
        let mut sequence = InputSequence::default();
        assert_eq!(sequence.inspect(&callback(None, 0), 4), Err(capture_integrity::TIMESTAMP_INVALID));
        let mut bad_time = callback(Some(0), 0);
        bad_time.system_time_valid = false;
        assert_eq!(sequence.inspect(&bad_time, 4), Err(capture_integrity::TIMESTAMP_INVALID));
        let mut changed = callback(Some(0), 0);
        changed.configuration_changed = true;
        assert_eq!(sequence.inspect(&changed, 4), Err(capture_integrity::CONFIG_CHANGED));
        assert_eq!(sequence.inspect(&callback(Some(0), 0), 4), Ok(true));
        assert_eq!(sequence.inspect(&callback(Some(8), 1), 4), Err(capture_integrity::OVERRUN));
    }

    #[test]
    fn standalone_output_reset_and_resize_remain_fatal_during_silence() {
        let clock = OutputClock::default();
        let priming = StreamState::PrimingOutput;
        assert_eq!(exclusive_output_message_fault(kAsioResetRequest, StreamState::Starting, &clock), capture_integrity::RESET);
        assert_eq!(exclusive_output_message_fault(kAsioResetRequest, priming, &clock), capture_integrity::RESET);
        assert_eq!(exclusive_output_message_fault(kAsioOverload, priming, &clock), capture_integrity::OVERRUN);
        assert_eq!(exclusive_output_message_fault(kAsioBufferSizeChange, priming, &clock), capture_integrity::CONFIG_CHANGED);
        let before = clock.observation().unwrap();
        assert_eq!(exclusive_output_message_fault(kAsioLatenciesChanged, priming, &clock), 0);
        assert!(!clock.observation().unwrap().same_generation(before));
        assert_eq!(exclusive_output_message_fault(kAsioLatenciesChanged, StreamState::Playing, &clock), capture_integrity::CONFIG_CHANGED);
    }

    #[test]
    fn standalone_output_layout_checks_native_width_alignment_and_double_buffer_geometry() {
        let mut native = [0u32; 8];
        let start = native.as_mut_ptr();
        let channel = sys::AsioBufferInfo {
            is_input: 0,
            channel_num: 0,
            buffers: [start.cast(), start.wrapping_add(4).cast()],
        };
        let mut slot = sys::AsioStream { buffer_infos: vec![channel], buffer_size: 4 };
        assert!(PreparedOutputBuffers::read(&slot, 4).is_ok());
        slot.buffer_size = 5;
        assert_eq!(PreparedOutputBuffers::read(&slot, 4).err(), Some("native output buffer halves partially overlap"));
        slot.buffer_size = 4;
        slot.buffer_infos[0].buffers = [start.cast(), start.cast()];
        assert!(PreparedOutputBuffers::read(&slot, 4).is_ok());
        slot.buffer_infos[0].buffers = [start.cast(), std::ptr::null_mut()];
        assert_eq!(PreparedOutputBuffers::read(&slot, 4).err(), Some("a native output buffer is missing"));
        slot.buffer_infos[0].buffers = [start.cast(), start.cast::<u8>().wrapping_add(17).cast()];
        assert_eq!(PreparedOutputBuffers::read(&slot, 4).err(), Some("a native output buffer is misaligned"));
    }

    #[test]
    fn standalone_output_rejects_existing_slots_without_calling_native_create() {
        for occupied_input in [true, false] {
            let existing = sys::AsioStream { buffer_infos: Vec::new(), buffer_size: 17 };
            let mut slots = if occupied_input {
                sys::AsioStreams { input: Some(existing), output: None }
            } else {
                sys::AsioStreams { input: None, output: Some(existing) }
            };
            let mut called = false;
            let result = install_exclusive_output_buffers(&mut slots, 1, 16, || {
                called = true;
                Ok(sys::AsioStreams { input: None, output: None })
            });
            assert!(matches!(result, Err(ExclusiveOutputPrepareFailure::Rejected(_))));
            assert!(!called);
            let kept = slots.input.as_ref().or(slots.output.as_ref()).unwrap();
            assert_eq!(kept.buffer_size, 17);
            assert_eq!(slots.input.is_some(), occupied_input);
        }
    }

    #[test]
    fn standalone_output_keeps_rejection_separate_from_possible_native_ownership() {
        let mut slots = sys::AsioStreams { input: None, output: None };
        assert!(matches!(install_exclusive_output_buffers(&mut slots, 1, 16, || {
            Err(sys::CapturePrepareError::Rejected(sys::AsioError::InvalidInput))
        }), Err(ExclusiveOutputPrepareFailure::Rejected(_))));
        assert!(matches!(install_exclusive_output_buffers(&mut slots, 1, 16, || {
            Err(sys::CapturePrepareError::NativeUnconfirmed(sys::AsioError::HardwareStuck))
        }), Err(ExclusiveOutputPrepareFailure::NativeUnconfirmed(_))));
        // Even a nominally successful SDK result cannot authorize releasing
        // custody when the returned native stream shape is inconsistent.
        assert!(matches!(install_exclusive_output_buffers(&mut slots, 1, 16, || {
            Ok(sys::AsioStreams { input: None, output: None })
        }), Err(ExclusiveOutputPrepareFailure::NativeUnconfirmed(_))));
        assert!(slots.input.is_none() && slots.output.is_none());
    }

    #[test]
    fn standalone_output_scratch_is_aligned_and_matches_sample_geometry() {
        for format in [SampleFormat::I16, SampleFormat::I24, SampleFormat::I32, SampleFormat::F32] {
            let mut scratch = InputScratch::new(17, 1, format).unwrap();
            let bytes = scratch.as_bytes_mut();
            assert_eq!(bytes.len(), 17 * format.sample_size());
            assert_eq!((bytes.as_ptr() as usize) % std::mem::align_of::<u64>(), 0);
            assert!(bytes.iter().all(|byte| *byte == 0));
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum StreamState {
    Starting = 0,
    Paused = 1,
    Playing = 2,
    Closing = 3,
    Closed = 4,
    PrimingOutput = 5,
    PrimedOutput = 6,
}

impl StreamState {
    fn load(atom: &AtomicU8, order: Ordering) -> Self {
        match atom.load(order) {
            1 => Self::Paused,
            2 => Self::Playing,
            3 => Self::Closing,
            4 => Self::Closed,
            5 => Self::PrimingOutput,
            6 => Self::PrimedOutput,
            _ => Self::Starting,
        }
    }

    fn store(self, atom: &AtomicU8, order: Ordering) {
        atom.store(self as u8, order);
    }
}

pub struct Stream {
    state: Arc<AtomicU8>,
    ever_started: Arc<AtomicBool>,
    capture_integrity: Option<CaptureIntegrityHandle>,
    exclusive_capture: Option<CaptureSetup>,
    exclusive_output: Option<ExclusiveOutput>,
    driver: Arc<sys::Driver>,
    asio_streams: Arc<Mutex<sys::AsioStreams>>,
    callback_id: Option<sys::BufferCallbackId>,
    driver_event_callback_id: Option<sys::DriverEventCallbackId>,
    time_base: Arc<TimeBase>,
}

struct ExclusiveOutput {
    integrity: CaptureIntegrityHandle,
    hardware_latency: Arc<AtomicU32>,
    clock: Arc<OutputClock>,
    sample_rate: SampleRate,
    sample_type: sys::AsioSampleType,
    sample_bytes: usize,
    prepared_buffers: Option<PreparedOutputBuffers>,
    startup_error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PreparedOutputBuffers {
    period_frames: i32,
    addresses: [usize; 2],
}

impl PreparedOutputBuffers {
    fn read(slot: &sys::AsioStream, sample_bytes: usize) -> Result<Self, &'static str> {
        let [channel] = slot.buffer_infos.as_slice() else {
            return Err("the driver did not prepare exactly one output channel");
        };
        if channel.is_input != 0 || channel.channel_num != 0 || slot.buffer_size <= 0 {
            return Err("the native buffer does not describe the requested output channel and period");
        }
        let buffers = channel.buffers;
        let addresses = buffers.map(|buffer| buffer as usize);
        let overflow = "native output buffer extent overflows the address space";
        let length = (slot.buffer_size as usize).checked_mul(sample_bytes).ok_or(overflow)?;
        let alignment = match sample_bytes {
            2 | 4 | 8 => sample_bytes,
            3 => 1,
            _ => return Err("unsupported native output sample width"),
        };
        if addresses.contains(&0) {
            return Err("a native output buffer is missing");
        }
        if addresses.iter().any(|&address| address % alignment != 0) {
            return Err("a native output buffer is misaligned");
        }
        let [first, second] = addresses;
        let first_end = first.checked_add(length).ok_or(overflow)?;
        let second_end = second.checked_add(length).ok_or(overflow)?;
        // Some drivers reuse one host buffer for both indices. The callback
        // only borrows the slice for the index currently assigned by ASIO.
        if first != second && first_end > second && second_end > first {
            return Err("native output buffer halves partially overlap");
        }
        Ok(Self { period_frames: slot.buffer_size, addresses })
    }
}

impl ExclusiveOutput {
    fn confirm_layout(&self, driver: &sys::Driver, stage: &str) -> Result<(), String> {
        let rate = driver.sample_rate();
        let sample_type = driver.output_data_type();
        if rate.as_ref().is_ok_and(|&rate| {
            rate.is_finite() && (rate - f64::from(self.sample_rate)).abs() < 1.0
        }) && sample_type.as_ref().is_ok_and(|&sample_type| sample_type == self.sample_type) {
            return Ok(());
        }
        Err(format!(
            "ASIO output layout mismatch {stage}: expected {} Hz / {:?}, observed {rate:?} Hz / {sample_type:?}",
            self.sample_rate, self.sample_type,
        ))
    }

    fn observe_clock(&self, driver: &sys::Driver) -> Result<Option<u32>, String> {
        let rate = driver.sample_rate();
        let sample_type = driver.output_data_type();
        if !sample_type.as_ref().is_ok_and(|&sample_type| sample_type == self.sample_type) {
            return Err(format!(
                "ASIO output layout changed after buffer preparation: expected {:?}, observed {sample_type:?} at {rate:?} Hz",
                self.sample_type,
            ));
        }
        let streams = driver.streams();
        let slots = streams.lock().map_err(|_| "ASIO output buffer slots are unavailable")?;
        let observed_buffers = slots.output.as_ref()
            .and_then(|slot| PreparedOutputBuffers::read(slot, self.sample_bytes).ok());
        if slots.input.is_some() || observed_buffers.is_none() || observed_buffers != self.prepared_buffers {
            return Err("ASIO output buffer shape changed after preparation".into());
        }
        match rate {
            Ok(0.0) | Err(sys::AsioError::NoRate) => Ok(None),
            Ok(rate) => OutputClock::sample_rate(rate).map(Some)
                .ok_or_else(|| format!("ASIO output reported an unsupported clock rate {rate} Hz")),
            Err(error) => Err(format!("cannot read ASIO output clock: {error}")),
        }
    }
}

// Compile-time assertion that Stream is Send and Sync
crate::assert_stream_send!(Stream);
crate::assert_stream_sync!(Stream);

impl Stream {
    pub fn now(&self) -> StreamInstant {
        // `ASIOTimeInfo::systemTime` is specified by the ASIO SDK as nanoseconds
        // derived from `timeGetTime()`, so calling it here gives a value on the
        // same clock as the `system_time` field delivered to every callback.
        let ms = unsafe { windows::Win32::Media::timeGetTime() };
        self.time_base.to_stream_instant(ms as u64 * 1_000_000)
    }

    pub fn play(&self) -> Result<(), Error> {
        if let Some(capture) = &self.exclusive_capture {
            match capture.mode {
                CaptureMode::Qualified => self.wait_prepared_capture(capture, true)?,
                CaptureMode::InputOnly => {
                    let already_playing = StreamState::load(&self.state, Ordering::Acquire)
                        == StreamState::Playing;
                    if !already_playing {
                        // A refused stream can deliberately have no layout.
                        self.verify_prepared_capture(capture)?;
                    }
                    let layout = capture.layout.as_ref().expect("prepared capture layout");
                    let integrity = self.capture_integrity.as_ref().expect("prepared capture evidence");
                    if !already_playing {
                        if !layout.admission.attempted_start.load(Ordering::Acquire)
                            || !layout.admission.admit_without_witness()
                        {
                            return Err(Error::with_message(ErrorKind::StreamInvalidated,
                                "ASIO input-only capture is not startable"));
                        }
                    }
                    if layout.reset_requested(integrity) || integrity.faults() != 0 {
                        return Err(Error::with_message(ErrorKind::StreamInvalidated,
                            "ASIO input-only capture changed during admission"));
                    }
                }
            }
        }
        if let Some(output) = &self.exclusive_output {
            self.enable_primed_output(output)?;
        }
        self.ever_started.store(true, Ordering::Release);
        StreamState::Playing.store(&self.state, Ordering::Release);
        Ok(())
    }

    fn start_input_only_capture(&self) -> Result<(), Error> {
        let capture = self.exclusive_capture.as_ref().expect("exclusive capture setup");
        debug_assert_eq!(capture.mode, CaptureMode::InputOnly);
        self.verify_prepared_capture(capture)?;
        let integrity = self.capture_integrity.as_ref().expect("prepared capture evidence");
        let layout = capture.layout.as_ref().expect("prepared capture layout");
        if layout.admission.attempted_start.swap(true, Ordering::AcqRel) {
            return Err(Error::with_message(ErrorKind::StreamInvalidated,
                "ASIO capture already attempted native Start"));
        }
        if layout.reset_requested(integrity) {
            return Err(capture_duplex::reset_error());
        }
        // Preserve the legacy input-only sequence: ASIO starts during build,
        // with business samples gated until play. A failed Start is now held
        // as StartUnconfirmed until explicit native Stop succeeds.
        self.driver.start_exclusive().map_err(build_stream_err).inspect_err(|_| {
            integrity.latch(capture_integrity::STREAM_ERROR);
        })?;
        self.verify_prepared_capture(capture)
    }

    fn prime_prepared_capture(&self) -> Result<(), Error> {
        let capture = self.exclusive_capture.as_ref().expect("exclusive capture setup");
        self.verify_prepared_capture(capture)?;
        let integrity = self.capture_integrity.as_ref().expect("prepared capture evidence");
        let layout = capture.layout.as_ref().expect("prepared capture layout");
        if layout.admission.attempted_start.swap(true, Ordering::AcqRel) {
            return Err(Error::with_message(ErrorKind::StreamInvalidated, "ASIO capture already attempted native Start"));
        }
        if layout.reset_requested(integrity) {
            return Err(capture_duplex::reset_error());
        }
        // The PCM gate stays closed while new ASIO periods and the prepared
        // rate/layout are checked. A native RESET still invalidates the trial.
        self.driver.start_exclusive().map_err(build_stream_err).inspect_err(|_| {
            integrity.latch(capture_integrity::STREAM_ERROR);
        })?;
        self.wait_prepared_capture(capture, false)
    }

    fn wait_prepared_capture(&self, capture: &CaptureSetup, admit: bool) -> Result<(), Error> {
        self.verify_prepared_capture(capture)?;
        let layout = capture.layout.as_ref().expect("prepared capture layout");
        let integrity = self.capture_integrity.as_ref().expect("prepared capture evidence");
        if !layout.admission.attempted_start.load(Ordering::Acquire) {
            return Err(Error::with_message(ErrorKind::StreamInvalidated, "ASIO capture was not primed"));
        }
        let deadline = Instant::now() + output_clock::PRIME_TIMEOUT;
        loop {
            if integrity.faults() != 0 {
                return self.verify_prepared_capture(capture);
            }
            if let Some(seen) = layout.admission.witness() {
                self.verify_prepared_capture(capture)?;
                let stable = if admit {
                    layout.admission.admit(seen)
                } else {
                    layout.admission.witness() == Some(seen)
                };
                if stable {
                    if layout.reset_requested(integrity) {
                        return Err(capture_duplex::reset_error());
                    }
                    if integrity.faults() == 0 {
                        return Ok(());
                    }
                }
            }
            if Instant::now() >= deadline {
                return Err(Error::with_message(ErrorKind::StreamInvalidated,
                    "ASIO did not deliver two contiguous periods at the capture clock"));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn verify_prepared_capture(&self, capture: &CaptureSetup) -> Result<(), Error> {
        if let Some(error) = &capture.startup_error {
            return Err(Error::with_message(ErrorKind::StreamInvalidated, error.clone()));
        }
        let layout = capture.layout.as_ref().expect("prepared capture layout");
        let integrity = self.capture_integrity.as_ref().expect("prepared capture evidence");
        if layout.reset_requested(integrity) {
            return Err(capture_duplex::reset_error());
        }
        if StreamState::load(&self.state, Ordering::Acquire) != StreamState::Paused
            || integrity.faults() != 0
        {
            return Err(Error::with_message(ErrorKind::StreamInvalidated, format!(
                "ASIO capture is no longer startable (integrity {})", integrity.faults(),
            )));
        }
        layout.confirm_format(&self.driver).inspect_err(|_| {
            integrity.latch(capture_integrity::CONFIG_CHANGED);
        })?;
        let matches = self.asio_streams.lock().is_ok_and(|slots| layout.matches_all_buffers(&slots));
        if !matches {
            integrity.latch(capture_integrity::CONFIG_CHANGED);
        }
        if layout.reset_requested(integrity) {
            return Err(capture_duplex::reset_error());
        }
        if integrity.faults() != 0 {
            return Err(Error::with_message(ErrorKind::StreamInvalidated, "ASIO capture layout or driver state changed during Start"));
        }
        Ok(())
    }

    fn refuse_capture_start(&mut self, reason: String) {
        let capture = self.exclusive_capture.as_mut().expect("exclusive capture setup");
        capture.startup_error = Some(reason);
        self.capture_integrity.as_ref().expect("prepared capture evidence")
            .latch(capture_integrity::STREAM_ERROR);
    }

    /// There is no safe native stream to start until the owner closes it.
    #[doc(hidden)]
    pub fn capture_startup_error(&self) -> Option<&str> {
        self.exclusive_capture.as_ref()?.startup_error.as_deref()
    }

    /// Reports safe pre-start fallback or rejection of a monitor-only write.
    #[doc(hidden)]
    pub fn duplex_monitor_error(&self) -> Option<&str> {
        let capture = self.exclusive_capture.as_ref()?;
        capture.monitor_error.as_deref().or_else(|| {
            capture.layout.as_ref().filter(|layout| layout.monitor_failed())
                .map(|_| "ASIO monitor stopped producing audio")
        })
    }

    /// Sticky monitor-only fault flag. Absent when capture did not acquire a
    /// usable monitor lane. The application observes this without owning the
    /// native stream or accessing ASIO from another thread.
    #[doc(hidden)]
    pub fn duplex_monitor_fault_handle(&self) -> Option<Arc<AtomicBool>> {
        let capture = self.exclusive_capture.as_ref()?;
        if capture.startup_error.is_some() {
            return None;
        }
        capture.layout.as_ref()?.monitor_fault_handle()
    }

    fn enable_primed_output(&self, output: &ExclusiveOutput) -> Result<(), Error> {
        if StreamState::load(&self.state, Ordering::Acquire) != StreamState::PrimedOutput {
            return Err(Error::with_message(ErrorKind::StreamInvalidated, "ASIO output has no primed clock"));
        }
        let selected = output.clock.confirmed_rate().ok_or_else(|| {
            Error::with_message(ErrorKind::StreamInvalidated, "ASIO output clock changed before enable")
        })?;
        let observed = output.observe_clock(&self.driver);
        if !matches!(&observed, Ok(Some(rate)) if *rate == selected)
            || output.clock.confirmed_rate() != Some(selected) || output.integrity.faults() != 0
        {
            output.integrity.latch(capture_integrity::CONFIG_CHANGED);
            return Err(Error::with_message(ErrorKind::StreamInvalidated,
                format!("ASIO output clock changed before enable: confirmed {selected} Hz, observed {observed:?}")));
        }
        Ok(())
    }

    /// Start the native standalone output with its prepared double buffer
    /// left at equilibrium. The application enables PCM separately via play.
    #[doc(hidden)]
    pub fn prime_output(&self, cancelled: impl Fn() -> bool) -> Result<u32, Error> {
        let output = self.exclusive_output.as_ref().ok_or_else(|| {
            Error::with_message(ErrorKind::UnsupportedOperation, "not a standalone ASIO output stream")
        })?;
        if let Some(error) = &output.startup_error {
            return Err(Error::with_message(ErrorKind::StreamInvalidated, error.clone()));
        }
        let started = Instant::now();
        let check = || check_prime_wait(started.elapsed(), cancelled(), output.integrity.faults())
            .map_err(|detail| Error::with_message(ErrorKind::StreamInvalidated, detail));
        check()?;
        self.state.compare_exchange(StreamState::Starting as u8, StreamState::PrimingOutput as u8,
            Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| Error::with_message(ErrorKind::StreamInvalidated, "ASIO output can only start its clock once"))?;
        self.driver.start_exclusive().map_err(build_stream_err)?;

        let mut proof = StartupClockProof::default();
        let mut last = None;
        loop {
            check()?;
            if let Some(before) = output.clock.observation().filter(|seen| Some(*seen) != last) {
                let rate = output.observe_clock(&self.driver).map_err(|error| {
                    output.integrity.latch(capture_integrity::CONFIG_CHANGED);
                    Error::with_message(ErrorKind::StreamInvalidated, error)
                })?;
                if let Some(after) = output.clock.observation().filter(|seen| seen.same_generation(before)) {
                    // Count only periods that are known to have occurred
                    // before this rate observation, even if a callback ran
                    // while the SDK getter was executing.
                    last = Some(before);
                    if proof.observe(rate, before) {
                        let rate = rate.expect("a confirmed ASIO clock has a rate");
                        let latency = self.driver.latencies().map_err(build_stream_err)?.output;
                        output.hardware_latency.store(latency.max(0) as u32, Ordering::Release);
                        check()?;
                        output.clock.confirm(rate, after);
                        StreamState::PrimedOutput.store(&self.state, Ordering::Release);
                        if output.clock.confirmed_rate() != Some(rate) {
                            return Err(Error::with_message(ErrorKind::StreamInvalidated, "ASIO output clock changed during priming"));
                        }
                        return Ok(rate);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    pub fn capture_integrity_handle(&self) -> Option<CaptureIntegrityHandle> {
        self.capture_integrity.clone()
    }

    pub fn pause(&self) -> Result<(), Error> {
        StreamState::Paused.store(&self.state, Ordering::Release);
        Ok(())
    }

    pub(super) fn stop_native_capture(&self) -> Result<(), Error> {
        let integrity = self.capture_integrity.as_ref().ok_or_else(|| {
            Error::with_message(ErrorKind::UnsupportedOperation, "not an ASIO capture stream")
        })?;
        if self.exclusive_capture.is_some() {
            let phase = if StreamState::load(&self.state, Ordering::Acquire) == StreamState::Playing {
                StreamState::Closing
            } else {
                StreamState::Closed
            };
            phase.store(&self.state, Ordering::Release);
            return capture_duplex::close_native_capture(&self.driver, || {
                StreamState::Closed.store(&self.state, Ordering::Release);
            }).inspect_err(|_| { integrity.latch(capture_integrity::STREAM_ERROR); });
        }
        self.pause()?;
        self.driver.dispose_buffers().map_err(|error| {
            integrity.latch(capture_integrity::STREAM_ERROR);
            Error::with_message(
                ErrorKind::StreamInvalidated,
                format!("ASIO capture stop or buffer disposal failed: {error}"),
            )
        })
    }

    #[doc(hidden)]
    pub fn retain_driver_for_release(&self) -> super::NativeDriverRelease {
        super::NativeDriverRelease((*self.driver).clone())
    }

    /// Native evidence for a stream built by `build_exclusive_output_stream_raw`.
    /// Retain the handle through callback retirement after destroying the stream.
    #[doc(hidden)]
    pub fn exclusive_output_integrity(&self) -> Option<CaptureIntegrityHandle> {
        self.exclusive_output.as_ref().map(|output| output.integrity.clone())
    }

    /// A prepared but unstartable output still needs explicit native close.
    #[doc(hidden)]
    pub fn exclusive_output_startup_error(&self) -> Option<&str> {
        self.exclusive_output.as_ref()?.startup_error.as_deref()
    }

    /// Permanently stop and dispose this standalone output on the ASIO owner.
    /// Keep the stream and its lease on failure. This never disposes a duplex stream.
    #[doc(hidden)]
    pub fn stop_native_playback(&self) -> Result<(), Error> {
        let output = self.exclusive_output.as_ref().ok_or_else(|| {
            Error::with_message(ErrorKind::UnsupportedOperation, "not a standalone ASIO output stream")
        })?;
        if self.ever_started.load(Ordering::Acquire) {
            StreamState::Closing.store(&self.state, Ordering::Release);
        } else {
            // The prepared buffers are already zero. After a failed start
            // the driver may have changed format, so leave them untouched.
            StreamState::Closed.store(&self.state, Ordering::Release);
        }
        self.driver.stop().map_err(|error| {
            output.integrity.latch(capture_integrity::STREAM_ERROR);
            Error::with_message(ErrorKind::StreamInvalidated, format!("ASIO output stop failed: {error}"))
        })?;
        // A successful ASIOStop prohibits further native buffer switches.
        // Stop reading the pointers before disposing them even if a driver
        // emits a late notification or later refuses buffer disposal.
        StreamState::Closed.store(&self.state, Ordering::Release);
        while sys::dispatch_callbacks_active() != 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        self.driver.dispose_buffers().map_err(|error| {
            output.integrity.latch(capture_integrity::STREAM_ERROR);
            Error::with_message(ErrorKind::StreamInvalidated, format!("ASIO output buffer disposal failed: {error}"))
        })?;
        // Native disposal is confirmed. A poisoned Rust slot must still
        // report failure, but its stored buffer pointers can now be retired.
        let mut slots = self.asio_streams.lock().unwrap_or_else(|poisoned| {
            output.integrity.latch(capture_integrity::STREAM_ERROR);
            poisoned.into_inner()
        });
        slots.output = None;
        Ok(())
    }

    pub fn buffer_size(&self) -> Result<FrameCount, Error> {
        let streams = self.asio_streams.lock().map_err(|_| {
            Error::with_message(ErrorKind::StreamInvalidated, "Stream lock poisoned")
        })?;
        Ok(streams
            .output
            .as_ref()
            .or(streams.input.as_ref())
            .expect("ASIO stream has neither input nor output")
            .buffer_size as FrameCount)
    }
}

struct InputScratch {
    aligned: Vec<u64>,
    len_bytes: usize,
}

impl InputScratch {
    fn new(frames: usize, channels: u16, format: SampleFormat) -> Result<Self, Error> {
        let len_bytes = frames.checked_mul(usize::from(channels))
            .and_then(|samples| samples.checked_mul(format.sample_size()))
            .filter(|len| *len > 0 && *len <= isize::MAX as usize - 7)
            .ok_or(ErrorKind::UnsupportedConfig)?;
        // The input conversion takes typed views (including u64 and I24)
        // of this byte range. Allocate it with their required alignment.
        let len = len_bytes.div_ceil(std::mem::size_of::<u64>());
        let mut aligned = Vec::new();
        aligned.try_reserve_exact(len).map_err(|_| ErrorKind::ResourceExhausted)?;
        aligned.resize(len, 0);
        Ok(Self { aligned, len_bytes })
    }

    fn as_bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: the initialized u64 allocation covers this byte range.
        unsafe { std::slice::from_raw_parts_mut(self.aligned.as_mut_ptr().cast(), self.len_bytes) }
    }
}

enum ExclusiveOutputPrepareFailure {
    Rejected(Error),
    NativeUnconfirmed(String),
}

/// Hold the slot lock across this function. An existing stream is never
/// consumed or replaced, and a possibly partial native create is not
/// flattened into an ordinary rejection.
fn install_exclusive_output_buffers(
    slots: &mut sys::AsioStreams,
    channels: u16,
    period: i32,
    create: impl FnOnce() -> Result<sys::AsioStreams, sys::CapturePrepareError>,
) -> Result<(), ExclusiveOutputPrepareFailure> {
    if slots.input.is_some() || slots.output.is_some() {
        return Err(ExclusiveOutputPrepareFailure::Rejected(Error::with_message(
            ErrorKind::UnsupportedOperation, "ASIO driver already has a stream",
        )));
    }
    let prepared = create().map_err(|error| match error {
        sys::CapturePrepareError::Rejected(error) =>
            ExclusiveOutputPrepareFailure::Rejected(build_stream_err(error)),
        sys::CapturePrepareError::NativeUnconfirmed(error) =>
            ExclusiveOutputPrepareFailure::NativeUnconfirmed(format!(
                "ASIO output buffer creation has unconfirmed native ownership: {error}"
            )),
    })?;
    let matches = prepared.input.is_none() && prepared.output.as_ref().is_some_and(|output| {
        output.buffer_size == period && output.buffer_infos.len() == usize::from(channels)
    });
    if !matches {
        return Err(ExclusiveOutputPrepareFailure::NativeUnconfirmed(
            "ASIO reported a malformed exclusive output layout after native creation".into(),
        ));
    }
    *slots = prepared;
    Ok(())
}

/// Carry even a partially created native output to the same explicit close
/// path as a successfully prepared stream. No callbacks were registered.
fn unstartable_exclusive_output(
    driver: sys::Driver,
    config: StreamConfig,
    sample_type: sys::AsioSampleType,
    sample_bytes: usize,
    error: String,
) -> Stream {
    let integrity = CaptureIntegrityHandle::with_external(
        sys::dispatch_fault_generation, sys::dispatch_callbacks_active,
    );
    integrity.latch(capture_integrity::STREAM_ERROR);
    let driver = Arc::new(driver);
    let asio_streams = driver.streams();
    Stream {
        state: Arc::new(AtomicU8::new(StreamState::Closed as u8)),
        ever_started: Arc::new(AtomicBool::new(false)),
        capture_integrity: None,
        exclusive_capture: None,
        exclusive_output: Some(ExclusiveOutput {
            integrity,
            hardware_latency: Arc::new(AtomicU32::new(0)),
            clock: Arc::new(OutputClock::default()),
            sample_rate: config.sample_rate,
            sample_type,
            sample_bytes,
            prepared_buffers: None,
            startup_error: Some(error),
        }),
        driver,
        asio_streams,
        callback_id: None,
        driver_event_callback_id: None,
        time_base: Arc::new(TimeBase::default()),
    }
}

fn exclusive_output_period(
    driver: &sys::Driver,
    config: StreamConfig,
    maximum: u32,
) -> Result<i32, Error> {
    let range = driver.buffersize_range().map_err(build_stream_err)?;
    let frames = match config.buffer_size {
        BufferSize::Fixed(frames) => frames,
        BufferSize::Default => match range.preferred {
            sys::BufferPreference::Only(frames) | sys::BufferPreference::Preferred(frames) => frames,
            sys::BufferPreference::Stepped { preferred, .. } => preferred,
        },
    };
    if !(1..=maximum).contains(&frames)
        || i32::try_from(frames).map_or(true, |frames| !(range.min..=range.max).contains(&frames))
    {
        return Err(Error::with_message(ErrorKind::UnsupportedConfig,
            "ASIO output block exceeds the supported playback capacity"));
    }
    Ok(frames as i32)
}

fn checked_output_type(driver: &sys::Driver, sample_format: SampleFormat) -> Result<sys::AsioSampleType, Error> {
    let stream_type = driver.output_data_type().map_err(build_stream_err)?;
    let expected = super::device::convert_data_type(&stream_type).ok_or_else(|| {
        Error::with_message(ErrorKind::UnsupportedConfig, "Output sample format is not supported")
    })?;
    if sample_format != expected {
        return Err(Error::with_message(ErrorKind::UnsupportedConfig,
            format!("Sample format {sample_format} is not supported; expected {expected}")));
    }
    Ok(stream_type)
}

impl Device {
    pub fn build_input_stream_raw<D, E>(
        &self,
        config: StreamConfig,
        sample_format: SampleFormat,
        data_callback: D,
        error_callback: E,
        _timeout: Option<Duration>,
    ) -> Result<Stream, Error>
    where
        D: FnMut(&Data, &InputCallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        self.build_input_only_capture_stream_raw(config, sample_format, data_callback, error_callback)
    }

    #[allow(clippy::too_many_arguments)]
    fn install_capture_callbacks<D, E>(
        &self,
        driver: sys::Driver,
        config: StreamConfig,
        sample_format: SampleFormat,
        stream_type: sys::AsioSampleType,
        buffer_size: usize,
        mut scratch: InputScratch,
        make_data_callback: impl FnOnce(CaptureIntegrityHandle) -> D,
        error_callback: E,
        exclusive_capture: Option<CaptureSetup>,
        mut monitor: Option<Monitor>,
    ) -> Result<Stream, Error>
    where
        D: FnMut(&Data, &InputCallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        // Latency can pull a capture timestamp backward. Keep the same input
        // gate and timestamp conversion for both native capture layouts.
        let observe_paused = exclusive_capture.as_ref()
            .is_some_and(|capture| capture.mode == CaptureMode::Qualified);
        let layout = exclusive_capture.as_ref().and_then(|capture| capture.layout.clone());

        // Query hardware input latency (order matters: needs buffers created above).
        // Wrapped in Arc<AtomicUsize> so the message callback can update it on
        // kAsioLatenciesChanged without touching the buffer callback.
        let hardware_input_latency = Arc::new(AtomicU32::new(
            driver
                .latencies()
                .map(|latencies| latencies.input.max(0) as u32)
                .unwrap_or(0),
        ));

        let state = Arc::new(AtomicU8::new(StreamState::Starting as u8));
        let ever_started = Arc::new(AtomicBool::new(false));
        let capture_integrity = CaptureIntegrityHandle::with_external_prefix(
            sys::dispatch_fault_generation,
            sys::dispatch_callbacks_active,
            sys::reset_request_generation,
        );
        let mut data_callback = crate::host::monotonic_input_callback(make_data_callback(capture_integrity.clone()));
        let driver_event_callback_id = match self.add_event_callback(
                &driver,
                error_callback,
                Arc::clone(&hardware_input_latency),
                true,
                Arc::clone(&state),
                Arc::clone(&ever_started),
                Some(capture_integrity.clone()),
                exclusive_capture.is_some().then_some(config.sample_rate),
                layout.clone(),
            ) {
            Ok(id) => id,
            Err(error) if exclusive_capture.is_some() => {
                return Ok(capture_duplex::unstartable(driver, error.to_string()));
            }
            Err(error) => {
                // Roll back the input stream stored by get_or_create_input_stream.
                if let Ok(mut streams) = driver.streams().lock() {
                    streams.input = None;
                }
                return Err(error);
            }
        };

        let state_cb = Arc::clone(&state);
        let asio_streams = driver.streams();
        let current_buffer_size = buffer_size as i32;
        let mut input_sequence = InputSequence::default();
        let mut admission_epoch = 0;
        let mut pending_clean: Option<(u64, u64)> = None;
        let mut delivered_frames: u64 = 0;

        let time_base = Arc::new(TimeBase::default());
        let time_base_cb = Arc::clone(&time_base);
        let data_guard = capture_integrity.callback_guard();
        let data_integrity = capture_integrity.clone();

        // Set the input callback.
        // This is most performance critical part of the ASIO bindings.
        let callback_id = driver.add_callback(move |callback_info| unsafe {
            let _keep_callback_guard_alive = &data_guard;
            if data_integrity.faults() != 0
                || layout.as_ref().is_some_and(|layout| layout.reset_requested(&data_integrity))
            {
                pending_clean = None;
                return;
            }
            let phase = StreamState::load(&state_cb, Ordering::Acquire);
            if phase != StreamState::Playing && !(phase == StreamState::Closing && monitor.is_some()) {
                if phase == StreamState::Paused && observe_paused {
                    if let Some(layout) = &layout {
                        layout.observe_before_admission(callback_info, &mut input_sequence,
                            &mut admission_epoch, &data_integrity);
                    }
                }
                pending_clean = None;
                return;
            }

            // A competing stream reconfiguration must not block a driver
            // callback or silently discard this buffer.
            let mut stream_lock = match asio_streams.try_lock() {
                Ok(streams) => streams,
                Err(_) => { pending_clean = None; data_integrity.latch(capture_integrity::OVERRUN); return; }
            };
            let asio_stream = match stream_lock.input {
                Some(ref asio_stream) => asio_stream,
                None => { pending_clean = None; data_integrity.latch(capture_integrity::STREAM_ERROR); return; }
            };

            // Resize the buffer only when the driver issues a buffer size change request.
            // In normal operation this branch is never taken.
            if asio_stream.buffer_size != current_buffer_size {
                pending_clean = None;
                data_integrity.latch(capture_integrity::CONFIG_CHANGED);
                return;
            }
            if let Some(layout) = &layout {
                if !layout.matches_clock(callback_info) || !layout.matches_input(asio_stream) {
                    pending_clean = None;
                    data_integrity.latch(capture_integrity::CONFIG_CHANGED);
                    return;
                }
                if phase == StreamState::Closing {
                    pending_clean = None;
                    if let Some(monitor) = &mut monitor {
                        layout.render_monitor(monitor, stream_lock.output.as_mut(), callback_info.buffer_index, &state_cb, &data_integrity);
                    }
                    return;
                }
            }
            match input_sequence.inspect(callback_info, asio_stream.buffer_size) {
                Ok(true) => {},
                Ok(false) => { pending_clean = None; return; }
                Err(fault) => { pending_clean = None; data_integrity.latch(fault); return; }
            }
            if data_integrity.faults() != 0 {
                pending_clean = None;
                return;
            }
            if let Some((prev_start, prev_end)) = pending_clean.take() {
                // Only publish the prior period once the driver advances cleanly
                // into this period with no intervening fault, reset, or drop.
                data_integrity.publish_clean_through(prev_start, prev_end);
            }

            let hardware_input_latency = hardware_input_latency.load(Ordering::Relaxed) as usize;

            let callback_instant = time_base_cb.to_stream_instant(callback_info.system_time);
            let mut interleaved = scratch.as_bytes_mut();

            /// 1. Write from the ASIO buffer to the interleaved CPAL buffer.
            /// 2. Deliver the CPAL buffer to the user callback.
            #[allow(clippy::too_many_arguments)]
            unsafe fn process_input_callback<A, D, F>(
                data_callback: &mut D,
                interleaved: &mut [u8],
                asio_stream: &sys::AsioStream,
                asio_info: &sys::CallbackInfo,
                sample_rate: SampleRate,
                format: SampleFormat,
                from_endianness: F,
                hardware_latency_frames: usize,
                callback_instant: StreamInstant,
            ) where
                A: Copy,
                D: FnMut(&Data, &InputCallbackInfo) + Send + 'static,
                F: Fn(A) -> A,
            {
                // 1. Write the ASIO channels to the CPAL buffer.
                let interleaved: &mut [A] = cast_slice_mut(interleaved);
                let n_frames = asio_stream.buffer_size as usize;
                let n_channels = interleaved.len() / n_frames;
                let buffer_index = asio_info.buffer_index as usize;
                for ch_ix in 0..n_channels {
                    let asio_channel =
                        asio_channel_slice::<A>(asio_stream, buffer_index, ch_ix, None);
                    for (frame, s_asio) in interleaved.chunks_mut(n_channels).zip(asio_channel) {
                        frame[ch_ix] = from_endianness(*s_asio);
                    }
                }

                // 2. Deliver the interleaved buffer to the callback.
                apply_input_callback_to_data::<A, _>(
                    data_callback,
                    interleaved,
                    callback_instant,
                    sample_rate,
                    format,
                    hardware_latency_frames,
                );
            }

            match (&stream_type, sample_format) {
                (&sys::AsioSampleType::ASIOSTInt16LSB, SampleFormat::I16) => {
                    process_input_callback::<i16, _, _>(
                        &mut data_callback,
                        &mut interleaved,
                        asio_stream,
                        callback_info,
                        config.sample_rate,
                        SampleFormat::I16,
                        from_le,
                        hardware_input_latency,
                        callback_instant,
                    );
                }
                (&sys::AsioSampleType::ASIOSTInt16MSB, SampleFormat::I16) => {
                    process_input_callback::<i16, _, _>(
                        &mut data_callback,
                        &mut interleaved,
                        asio_stream,
                        callback_info,
                        config.sample_rate,
                        SampleFormat::I16,
                        from_be,
                        hardware_input_latency,
                        callback_instant,
                    );
                }

                (&sys::AsioSampleType::ASIOSTFloat32LSB, SampleFormat::F32) => {
                    process_input_callback::<u32, _, _>(
                        &mut data_callback,
                        &mut interleaved,
                        asio_stream,
                        callback_info,
                        config.sample_rate,
                        SampleFormat::F32,
                        from_le,
                        hardware_input_latency,
                        callback_instant,
                    );
                }
                (&sys::AsioSampleType::ASIOSTFloat32MSB, SampleFormat::F32) => {
                    process_input_callback::<u32, _, _>(
                        &mut data_callback,
                        &mut interleaved,
                        asio_stream,
                        callback_info,
                        config.sample_rate,
                        SampleFormat::F32,
                        from_be,
                        hardware_input_latency,
                        callback_instant,
                    );
                }

                (&sys::AsioSampleType::ASIOSTInt32LSB, SampleFormat::I32) => {
                    process_input_callback::<i32, _, _>(
                        &mut data_callback,
                        &mut interleaved,
                        asio_stream,
                        callback_info,
                        config.sample_rate,
                        SampleFormat::I32,
                        from_le,
                        hardware_input_latency,
                        callback_instant,
                    );
                }
                (&sys::AsioSampleType::ASIOSTInt32MSB, SampleFormat::I32) => {
                    process_input_callback::<i32, _, _>(
                        &mut data_callback,
                        &mut interleaved,
                        asio_stream,
                        callback_info,
                        config.sample_rate,
                        SampleFormat::I32,
                        from_be,
                        hardware_input_latency,
                        callback_instant,
                    );
                }

                (&sys::AsioSampleType::ASIOSTFloat64LSB, SampleFormat::F64) => {
                    process_input_callback::<u64, _, _>(
                        &mut data_callback,
                        &mut interleaved,
                        asio_stream,
                        callback_info,
                        config.sample_rate,
                        SampleFormat::F64,
                        from_le,
                        hardware_input_latency,
                        callback_instant,
                    );
                }
                (&sys::AsioSampleType::ASIOSTFloat64MSB, SampleFormat::F64) => {
                    process_input_callback::<u64, _, _>(
                        &mut data_callback,
                        &mut interleaved,
                        asio_stream,
                        callback_info,
                        config.sample_rate,
                        SampleFormat::F64,
                        from_be,
                        hardware_input_latency,
                        callback_instant,
                    );
                }

                (&sys::AsioSampleType::ASIOSTInt24LSB, SampleFormat::I24) => {
                    process_input_callback_i24(
                        &mut data_callback,
                        &mut interleaved,
                        asio_stream,
                        callback_info,
                        config.sample_rate,
                        true,
                        hardware_input_latency,
                        callback_instant,
                    );
                }
                (&sys::AsioSampleType::ASIOSTInt24MSB, SampleFormat::I24) => {
                    process_input_callback_i24(
                        &mut data_callback,
                        &mut interleaved,
                        asio_stream,
                        callback_info,
                        config.sample_rate,
                        false,
                        hardware_input_latency,
                        callback_instant,
                    );
                }

                unsupported_format_pair => unreachable!(
                    "`build_input_stream_raw` should have returned with unsupported \
                     format {:?}",
                    unsupported_format_pair
                ),
            }
            let start = delivered_frames;
            let end = start.saturating_add(asio_stream.buffer_size as u64);
            delivered_frames = end;
            if data_integrity.faults() == 0 && end > start {
                pending_clean = Some((start, end));
            } else {
                pending_clean = None;
            }
            // Capture has already received this verified period. The monitor
            // can only touch the separately validated native output span.
            if let (Some(layout), Some(monitor)) = (&layout, &mut monitor) {
                layout.render_monitor(monitor, stream_lock.output.as_mut(), callback_info.buffer_index, &state_cb, &data_integrity);
            }
        });

        let driver = Arc::new(driver);
        let asio_streams = driver.streams();

        if exclusive_capture.is_none() {
            if let Err(e) = driver.start() {
                driver.remove_event_callback(driver_event_callback_id);
                driver.remove_callback(callback_id);
                if let Ok(mut streams) = asio_streams.lock() {
                    streams.input = None;
                }
                return Err(build_stream_err(e));
            }
        }

        StreamState::Paused.store(&state, Ordering::Release);
        Ok(Stream {
            state,
            ever_started,
            capture_integrity: Some(capture_integrity),
            exclusive_capture,
            exclusive_output: None,
            driver,
            asio_streams,
            callback_id: Some(callback_id),
            driver_event_callback_id: Some(driver_event_callback_id),
            time_base: Arc::clone(&time_base),
        })
    }

    pub fn build_output_stream_raw<D, E>(
        &self,
        config: StreamConfig,
        sample_format: SampleFormat,
        data_callback: D,
        error_callback: E,
        _timeout: Option<Duration>,
    ) -> Result<Stream, Error>
    where
        D: FnMut(&mut Data, &OutputCallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        self.build_output(config, sample_format, data_callback, error_callback, None)
    }

    /// One finite playback stream whose caller exclusively owns the driver.
    /// Driver setup, start, and confirmed teardown must use the same owner.
    #[doc(hidden)]
    pub fn build_exclusive_output_stream_raw<D>(
        &self,
        config: StreamConfig,
        sample_format: SampleFormat,
        max_callback_frames: u32,
        data_callback: D,
    ) -> Result<Stream, Error>
    where
        D: FnMut(&mut Data, &OutputCallbackInfo) + Send + 'static,
    {
        self.build_output(config, sample_format, data_callback, |_| {}, Some(max_callback_frames))
    }

    fn build_output<D, E>(
        &self,
        config: StreamConfig,
        sample_format: SampleFormat,
        data_callback: D,
        error_callback: E,
        exclusive_frames: Option<u32>,
    ) -> Result<Stream, Error>
    where
        D: FnMut(&mut Data, &OutputCallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        crate::validate_stream_config(&config)?;
        if exclusive_frames.is_some()
            && (config.channels != 1 || !matches!(sample_format,
                SampleFormat::I16 | SampleFormat::I24 | SampleFormat::I32 | SampleFormat::F32))
        {
            return Err(Error::with_message(ErrorKind::UnsupportedConfig,
                "standalone ASIO playback requires one channel in a supported native format"));
        }
        // Keep `playback` monotonic: kAsioLatenciesChanged (e.g. the user changes the buffer
        // size in the ASIO driver's control panel) can lower outputLatency, pulling `playback`
        // backward.
        let mut data_callback = crate::host::monotonic_output_callback(data_callback);
        com::com_initialized();
        let description = self.description()?;
        let driver = super::GLOBAL_ASIO
            .get()
            .ok_or_else(|| {
                Error::with_message(
                    ErrorKind::DeviceNotAvailable,
                    "ASIO driver is not initialized",
                )
            })?
            .load_driver(description.name())
            .map_err(load_driver_err)?;

        // Serialize exclusive clock selection and native preparation with
        // every stream's slots. No competing owner can appear between the
        // empty check and a clock change or buffer allocation.
        let exclusive_slot_owner = exclusive_frames.map(|_| driver.streams());
        let mut exclusive_slots = match &exclusive_slot_owner {
            Some(slots) => Some(slots.lock().map_err(|_| Error::new(ErrorKind::StreamInvalidated))?),
            None => None,
        };

        let num_channels = config.channels;
        let native_sample_bytes = if sample_format == SampleFormat::I24 { 3 } else { sample_format.sample_size() };
        let (stream_type, buffer_size, mut interleaved, mut aligned_output, reset_epoch) =
            if let Some(maximum) = exclusive_frames {
                let existing = exclusive_slots.as_ref().expect("exclusive slots are held");
                if existing.input.is_some() || existing.output.is_some() {
                    return Err(Error::with_message(ErrorKind::UnsupportedOperation,
                        "ASIO driver already has a stream"));
                }
                if !driver.exclusive_output_available().map_err(build_stream_err)? {
                    return Err(Error::with_message(ErrorKind::UnsupportedOperation,
                        "ASIO driver already has native buffers or an unconfirmed owner"));
                }
                // Snapshot before changing the clock or allocating scratch.
                // Keep this epoch through registration of the event callback.
                let reset_epoch = sys::reset_request_generation();
                let plan = (|| -> Result<_, Error> {
                    if reset_epoch == u64::MAX {
                        return Err(Error::with_message(ErrorKind::StreamInvalidated,
                            "ASIO reset history is saturated"));
                    }
                    // Changing the clock can also change the output format.
                    let requested_rate = f64::from(config.sample_rate);
                    let current_rate = driver.sample_rate().map_err(build_stream_err)?;
                    if !current_rate.is_finite() || (current_rate - requested_rate).abs() >= 1.0 {
                        if !driver.can_sample_rate(requested_rate).map_err(build_stream_err)? {
                            return Err(Error::with_message(ErrorKind::UnsupportedConfig,
                                "ASIO output does not support the requested sample rate"));
                        }
                        driver.set_sample_rate_immediate(requested_rate).map_err(|error| {
                            Error::with_message(ErrorKind::UnsupportedConfig,
                                format!("ASIO output could not apply {requested_rate} Hz before opening: {error}"))
                        })?;
                    }
                    if driver.channels().map_err(build_stream_err)?.outs < i32::from(num_channels) {
                        return Err(Error::with_message(ErrorKind::UnsupportedConfig,
                            "ASIO driver no longer provides the requested output channel"));
                    }
                    let stream_type = checked_output_type(&driver, sample_format)?;
                    let period = exclusive_output_period(&driver, config, maximum)?;
                    // Allocate exactly once, aligned for the typed callback,
                    // before issuing the native buffer-creation call.
                    let scratch = InputScratch::new(period as usize, num_channels, sample_format)?;
                    Ok((stream_type, period, scratch))
                })();
                let (stream_type, period, scratch) = match plan {
                    Ok(plan) => plan,
                    Err(error) => {
                        drop(exclusive_slots);
                        // No callback will use the placeholder sample type.
                        // The original rejection remains visible to the owner,
                        // which must still explicitly release this driver.
                        return Ok(unstartable_exclusive_output(driver, config,
                            sys::AsioSampleType::ASIOSTInt32LSB, native_sample_bytes,
                            error.to_string()));
                    }
                };
                if reset_epoch != sys::reset_request_generation() {
                    drop(exclusive_slots);
                    return Ok(unstartable_exclusive_output(driver, config, stream_type,
                        native_sample_bytes, "ASIO requested reset during output preflight".into()));
                }
                let result = install_exclusive_output_buffers(
                    exclusive_slots.as_deref_mut().expect("exclusive slots are held"),
                    num_channels, period,
                    || driver.prepare_exclusive_output(num_channels, period),
                );
                let reset_changed = reset_epoch != sys::reset_request_generation();
                match result {
                    Ok(()) if !reset_changed => (stream_type, period as usize, Vec::new(), Some(scratch), Some(reset_epoch)),
                    result => {
                        let reason = match result {
                            Err(ExclusiveOutputPrepareFailure::NativeUnconfirmed(reason)) => reason,
                            Err(ExclusiveOutputPrepareFailure::Rejected(error)) if !reset_changed => error.to_string(),
                            Err(ExclusiveOutputPrepareFailure::Rejected(error)) => format!(
                                "ASIO reset interrupted output setup after rejection: {error}"),
                            Ok(()) => "ASIO requested reset during output buffer preparation".into(),
                        };
                        drop(exclusive_slots);
                        return Ok(unstartable_exclusive_output(
                            driver, config, stream_type, native_sample_bytes, reason,
                        ));
                    }
                }
            } else {
                let stream_type = checked_output_type(&driver, sample_format)?;
                let buffer_size = self.get_or_create_output_stream(&driver, config, sample_format)?;
                let len_bytes = buffer_size * num_channels as usize * sample_format.sample_size();
                (stream_type, buffer_size, vec![0u8; len_bytes], None, None)
            };
        drop(exclusive_slots);
        let current_callback_flag = self.current_callback_flag.clone();

        // Query hardware output latency (order matters: needs buffers created above).
        // Wrapped in Arc<AtomicUsize> so the message callback can update it on
        // kAsioLatenciesChanged without touching the buffer callback.
        let hardware_output_latency = Arc::new(AtomicU32::new(
            driver
                .latencies()
                .map(|latencies| latencies.output.max(0) as u32)
                .unwrap_or(0),
        ));

        let state = Arc::new(AtomicU8::new(StreamState::Starting as u8));
        let ever_started = Arc::new(AtomicBool::new(false));
        let mut exclusive_output = exclusive_frames.map(|_| ExclusiveOutput {
            integrity: CaptureIntegrityHandle::with_external(sys::dispatch_fault_generation, sys::dispatch_callbacks_active),
            hardware_latency: Arc::clone(&hardware_output_latency),
            clock: Arc::new(OutputClock::default()),
            sample_rate: config.sample_rate,
            sample_type: stream_type,
            sample_bytes: native_sample_bytes,
            prepared_buffers: None,
            startup_error: None,
        });
        let driver_event_callback_id = if let Some(output) = &mut exclusive_output {
            // Install the event listener before examining or clearing the
            // prepared buffers; the epoch below covers the preceding gap.
            let event_id = add_exclusive_output_events(&driver, &output.integrity, &state, &output.clock);
            let streams = driver.streams();
            // ASIOStart can fetch output before the application's play gate
            // opens. Confirm the allocated layout before touching either half.
            let reset = reset_epoch.expect("exclusive output captured a reset epoch");
            let reset_changed = || reset == u64::MAX || reset != sys::reset_request_generation();
            let (fault, detail) = if reset_changed() {
                (capture_integrity::RESET, Some("ASIO requested reset before output event registration".into()))
            } else { match output.confirm_layout(&driver, "after buffer preparation") {
                Err(error) => (capture_integrity::CONFIG_CHANGED, Some(error)),
                Ok(()) => {
                    let prepared = match streams.lock() {
                        Ok(mut slots) if slots.input.is_none() => slots.output.as_mut().ok_or(
                            "the native driver did not prepare output buffers",
                        ).and_then(|slot| {
                            if reset_changed() || output.integrity.faults() != 0 {
                                return Err("the native output changed before buffer initialization");
                            }
                            let layout = PreparedOutputBuffers::read(slot, native_sample_bytes)?;
                            if layout.period_frames != buffer_size as i32 {
                                return Err("the prepared native period differs from the requested period");
                            }
                            if !silence_output(slot, 0, native_sample_bytes)
                                || (layout.addresses[0] != layout.addresses[1]
                                    && !silence_output(slot, 1, native_sample_bytes)) {
                                return Err("the native output buffers could not be cleared");
                            }
                            Ok(layout)
                        }),
                        Ok(_) => Err("the output driver already has an input stream"),
                        Err(_) => Err("the native buffer slots are unavailable"),
                    };
                    let detail = match prepared {
                        Ok(layout) => {
                            output.prepared_buffers = Some(layout);
                            None
                        }
                        Err(detail) => Some(format!("ASIO output buffers could not be initialized: {detail}")),
                    };
                    (capture_integrity::STREAM_ERROR, detail)
                }
            }};
            if let Some(detail) = detail {
                // ASIOCreateBuffers already succeeded. Return the unstarted
                // stream so its owner confirms native teardown on failure.
                output.integrity.latch(fault);
                output.startup_error = Some(detail);
            }
            if reset_changed() {
                output.integrity.latch(capture_integrity::RESET);
                output.startup_error.get_or_insert_with(||
                    "ASIO requested reset while preparing output".into());
            }
            event_id
        } else {
            self.add_event_callback(
                &driver, error_callback, Arc::clone(&hardware_output_latency), false,
                Arc::clone(&state), Arc::clone(&ever_started), None, None, None,
            ).inspect_err(|_| {
                if let Ok(mut streams) = driver.streams().lock() {
                    streams.output = None;
                }
            })?
        };

        let state_cb = Arc::clone(&state);
        let asio_streams = driver.streams();
        let mut current_buffer_size = buffer_size as i32;
        let mut last_buffer_index: i32 = -1;

        let time_base = Arc::new(TimeBase::default());
        let time_base_cb = Arc::clone(&time_base);
        let exclusive_integrity = exclusive_output.as_ref().map(|output| output.integrity.clone());
        let exclusive_clock = exclusive_output.as_ref().map(|output| Arc::clone(&output.clock));
        let exclusive_buffers = exclusive_output.as_ref().and_then(|output| output.prepared_buffers);
        let exclusive_callback_guard = exclusive_integrity.as_ref().map(|integrity| integrity.callback_guard());
        let mut periods = OutputPeriods::default();

        let callback_id = driver.add_callback(move |callback_info| unsafe {
            let _keep_callback_guard_alive = &exclusive_callback_guard;
            let state = StreamState::load(&state_cb, Ordering::Acquire);
            if matches!(state, StreamState::Starting | StreamState::Closed)
                || (exclusive_integrity.is_none() && state != StreamState::Playing)
            {
                return;
            }

            let mut render_sample_rate = config.sample_rate;
            let mut stream_lock = if let (Some(integrity), Some(clock)) = (&exclusive_integrity, &exclusive_clock) {
                let silent_start = matches!(state, StreamState::PrimingOutput | StreamState::PrimedOutput);
                if (silent_start || state == StreamState::Playing) && integrity.faults() == 0 {
                    match periods.inspect(state, callback_info, current_buffer_size, clock) {
                        Ok(true) => (),
                        Ok(false) => return,
                        Err(fault) => integrity.latch(fault),
                    }
                }
                if silent_start {
                    // The driver already holds two zeroed buffers. Obtain
                    // positional evidence here without touching that memory.
                    return;
                }
                if state == StreamState::Playing {
                    if let Some(rate) = clock.confirmed_rate() {
                        render_sample_rate = rate;
                    } else {
                        integrity.latch(capture_integrity::CONFIG_CHANGED);
                    }
                }
                match asio_streams.try_lock() {
                    Ok(streams) => streams,
                    Err(_) => { integrity.latch(capture_integrity::OVERRUN); return; }
                }
            } else {
                if callback_info.buffer_index == last_buffer_index { return; }
                last_buffer_index = callback_info.buffer_index;
                asio_streams.lock().unwrap()
            };
            let asio_stream = match stream_lock.output {
                Some(ref mut asio_stream) => asio_stream,
                None => return,
            };

            if let Some(integrity) = &exclusive_integrity {
                let layout = PreparedOutputBuffers::read(asio_stream, native_sample_bytes).ok();
                if !(0..=1).contains(&callback_info.buffer_index) || layout.is_none() || layout != exclusive_buffers {
                    integrity.latch(capture_integrity::STREAM_ERROR);
                    return;
                }
                if state != StreamState::Playing || integrity.faults() != 0 {
                    if !silence_output(asio_stream, callback_info.buffer_index as usize, native_sample_bytes) {
                        integrity.latch(capture_integrity::STREAM_ERROR);
                    }
                    return;
                }
            }

            // Resize the buffer only when the driver issues a buffer size change request.
            // In normal operation this branch is never taken.
            if exclusive_integrity.is_none() && asio_stream.buffer_size != current_buffer_size {
                current_buffer_size = asio_stream.buffer_size;
                interleaved.resize(
                    current_buffer_size as usize
                        * num_channels as usize
                        * sample_format.sample_size(),
                    0,
                );
            }

            let mut interleaved = match &mut aligned_output {
                Some(scratch) => scratch.as_bytes_mut(),
                None => interleaved.as_mut_slice(),
            };

            let hardware_output_latency = hardware_output_latency.load(Ordering::Relaxed) as usize;

            let callback_instant = time_base_cb.to_stream_instant(callback_info.system_time);

            // Silence the ASIO buffer that is about to be used.
            //
            // Check if any other callbacks have already silenced the buffer associated with
            // the current callback. The flag is updated once per buffer switch.
            let silence = exclusive_clock.is_some()
                || current_callback_flag.load(Ordering::Acquire) != callback_info.callback_flag;

            if silence {
                current_callback_flag.store(callback_info.callback_flag, Ordering::Release);
            }

            /// 1. Render the given callback to the given buffer of interleaved samples.
            /// 2. If required, silence the ASIO buffer.
            /// 3. Finally, write the interleaved data to the non-interleaved ASIO buffer,
            ///    performing endianness conversions as necessary.
            #[allow(clippy::too_many_arguments)]
            unsafe fn process_output_callback<A, D, F>(
                data_callback: &mut D,
                interleaved: &mut [u8],
                silence_asio_buffer: bool,
                asio_stream: &mut sys::AsioStream,
                asio_info: &sys::CallbackInfo,
                sample_rate: SampleRate,
                format: SampleFormat,
                mix_samples: F,
                hardware_latency_frames: usize,
                callback_instant: StreamInstant,
            ) where
                A: Copy + Sample,
                D: FnMut(&mut Data, &OutputCallbackInfo) + Send + 'static,
                F: Fn(A, A) -> A,
            {
                let interleaved: &mut [A] = cast_slice_mut(interleaved);
                apply_output_callback_to_data::<A, _>(
                    data_callback,
                    interleaved,
                    callback_instant,
                    sample_rate,
                    format,
                    hardware_latency_frames,
                );
                let n_channels = interleaved.len() / asio_stream.buffer_size as usize;
                let buffer_index = asio_info.buffer_index as usize;

                // Write interleaved samples to ASIO channels, one channel at a time.
                for ch_ix in 0..n_channels {
                    let asio_channel =
                        asio_channel_slice_mut::<A>(asio_stream, buffer_index, ch_ix, None);
                    if silence_asio_buffer {
                        asio_channel.fill(A::EQUILIBRIUM);
                    }
                    for (frame, s_asio) in interleaved.chunks(n_channels).zip(asio_channel) {
                        *s_asio = mix_samples(*s_asio, frame[ch_ix]);
                    }
                }
            }

            fill_equilibrium(&mut interleaved, sample_format);
            match (sample_format, &stream_type) {
                (SampleFormat::I16, &sys::AsioSampleType::ASIOSTInt16LSB) => {
                    process_output_callback::<i16, _, _>(
                        &mut data_callback,
                        &mut interleaved,
                        silence,
                        asio_stream,
                        callback_info,
                        render_sample_rate,
                        SampleFormat::I16,
                        |old_sample, new_sample| {
                            from_le(old_sample).saturating_add(new_sample).to_le()
                        },
                        hardware_output_latency,
                        callback_instant,
                    );
                }
                (SampleFormat::I16, &sys::AsioSampleType::ASIOSTInt16MSB) => {
                    process_output_callback::<i16, _, _>(
                        &mut data_callback,
                        &mut interleaved,
                        silence,
                        asio_stream,
                        callback_info,
                        render_sample_rate,
                        SampleFormat::I16,
                        |old_sample, new_sample| {
                            from_be(old_sample).saturating_add(new_sample).to_be()
                        },
                        hardware_output_latency,
                        callback_instant,
                    );
                }
                (SampleFormat::F32, &sys::AsioSampleType::ASIOSTFloat32LSB) => {
                    process_output_callback::<u32, _, _>(
                        &mut data_callback,
                        &mut interleaved,
                        silence,
                        asio_stream,
                        callback_info,
                        render_sample_rate,
                        SampleFormat::F32,
                        |old_sample, new_sample| {
                            (f32::from_bits(from_le(old_sample)) + f32::from_bits(new_sample))
                                .to_bits()
                                .to_le()
                        },
                        hardware_output_latency,
                        callback_instant,
                    );
                }

                (SampleFormat::F32, &sys::AsioSampleType::ASIOSTFloat32MSB) => {
                    process_output_callback::<u32, _, _>(
                        &mut data_callback,
                        &mut interleaved,
                        silence,
                        asio_stream,
                        callback_info,
                        render_sample_rate,
                        SampleFormat::F32,
                        |old_sample, new_sample| {
                            (f32::from_bits(from_be(old_sample)) + f32::from_bits(new_sample))
                                .to_bits()
                                .to_be()
                        },
                        hardware_output_latency,
                        callback_instant,
                    );
                }

                (SampleFormat::I32, &sys::AsioSampleType::ASIOSTInt32LSB) => {
                    process_output_callback::<i32, _, _>(
                        &mut data_callback,
                        &mut interleaved,
                        silence,
                        asio_stream,
                        callback_info,
                        render_sample_rate,
                        SampleFormat::I32,
                        |old_sample, new_sample| {
                            from_le(old_sample).saturating_add(new_sample).to_le()
                        },
                        hardware_output_latency,
                        callback_instant,
                    );
                }
                (SampleFormat::I32, &sys::AsioSampleType::ASIOSTInt32MSB) => {
                    process_output_callback::<i32, _, _>(
                        &mut data_callback,
                        &mut interleaved,
                        silence,
                        asio_stream,
                        callback_info,
                        render_sample_rate,
                        SampleFormat::I32,
                        |old_sample, new_sample| {
                            from_be(old_sample).saturating_add(new_sample).to_be()
                        },
                        hardware_output_latency,
                        callback_instant,
                    );
                }

                (SampleFormat::F64, &sys::AsioSampleType::ASIOSTFloat64LSB) => {
                    process_output_callback::<u64, _, _>(
                        &mut data_callback,
                        &mut interleaved,
                        silence,
                        asio_stream,
                        callback_info,
                        render_sample_rate,
                        SampleFormat::F64,
                        |old_sample, new_sample| {
                            (f64::from_bits(from_le(old_sample)) + f64::from_bits(new_sample))
                                .to_bits()
                                .to_le()
                        },
                        hardware_output_latency,
                        callback_instant,
                    );
                }

                (SampleFormat::F64, &sys::AsioSampleType::ASIOSTFloat64MSB) => {
                    process_output_callback::<u64, _, _>(
                        &mut data_callback,
                        &mut interleaved,
                        silence,
                        asio_stream,
                        callback_info,
                        render_sample_rate,
                        SampleFormat::F64,
                        |old_sample, new_sample| {
                            (f64::from_bits(from_be(old_sample)) + f64::from_bits(new_sample))
                                .to_bits()
                                .to_be()
                        },
                        hardware_output_latency,
                        callback_instant,
                    );
                }

                (SampleFormat::I24, &sys::AsioSampleType::ASIOSTInt24LSB) => {
                    process_output_callback_i24::<_>(
                        &mut data_callback,
                        &mut interleaved,
                        silence,
                        true,
                        asio_stream,
                        callback_info,
                        render_sample_rate,
                        hardware_output_latency,
                        callback_instant,
                    );
                }

                (SampleFormat::I24, &sys::AsioSampleType::ASIOSTInt24MSB) => {
                    process_output_callback_i24::<_>(
                        &mut data_callback,
                        &mut interleaved,
                        silence,
                        false,
                        asio_stream,
                        callback_info,
                        render_sample_rate,
                        hardware_output_latency,
                        callback_instant,
                    );
                }

                unsupported_format_pair => unreachable!(
                    "`build_output_stream_raw` should have returned with unsupported \
                     format {unsupported_format_pair:?}"
                ),
            }
        });

        let driver = Arc::new(driver);
        let asio_streams = driver.streams();

        if exclusive_output.is_none() {
            if let Err(e) = driver.start() {
                driver.remove_event_callback(driver_event_callback_id);
                driver.remove_callback(callback_id);
                if let Ok(mut streams) = asio_streams.lock() {
                    streams.output = None;
                }
                return Err(build_stream_err(e));
            }
            StreamState::Paused.store(&state, Ordering::Release);
        }

        Ok(Stream {
            state,
            ever_started,
            capture_integrity: None,
            exclusive_capture: None,
            exclusive_output,
            driver,
            asio_streams,
            callback_id: Some(callback_id),
            driver_event_callback_id: Some(driver_event_callback_id),
            time_base: Arc::clone(&time_base),
        })
    }

    /// Create a new CPAL Output Stream.
    ///
    /// If there is no existing ASIO Output Stream it will be created.
    fn get_or_create_output_stream(
        &self,
        driver: &sys::Driver,
        config: StreamConfig,
        sample_format: SampleFormat,
    ) -> Result<usize, Error> {
        let num_asio_channels = self.default_output_config()?.channels;
        check_config(driver, config, sample_format, num_asio_channels)?;
        let num_channels = config.channels as usize;
        let buffer_size = match config.buffer_size {
            BufferSize::Fixed(frames) => Some(frames as i32),
            BufferSize::Default => None,
        };
        let asio_streams = driver.streams();
        let mut streams = asio_streams.lock().map_err(|_| {
            Error::with_message(ErrorKind::StreamInvalidated, "Stream lock poisoned")
        })?;
        // Either create a stream if thers none or had back the
        // size of the current one.
        match streams.output {
            Some(ref output) => Ok(output.buffer_size as usize),
            None => {
                let input = streams.input.take();
                driver
                    .prepare_output_stream(input, num_channels, buffer_size)
                    .map(|new_streams| {
                        let bs = match new_streams.output {
                            Some(ref out) => out.buffer_size as usize,
                            None => unreachable!(),
                        };
                        *streams = new_streams;
                        bs
                    })
                    .map_err(build_stream_err)
            }
        }
    }

    fn add_event_callback<E>(
        &self,
        driver: &sys::Driver,
        error_callback: E,
        hardware_latency: Arc<AtomicU32>,
        is_input: bool,
        state: Arc<AtomicU8>,
        ever_started: Arc<AtomicBool>,
        capture_integrity: Option<CaptureIntegrityHandle>,
        fixed_capture_rate: Option<SampleRate>,
        capture_layout: Option<Arc<CaptureLayout>>,
    ) -> Result<sys::DriverEventCallbackId, Error>
    where
        E: FnMut(Error) + Send + 'static,
    {
        let configured_sample_rate = fixed_capture_rate.map(f64::from).or_else(|| match driver.sample_rate() {
            Ok(r) if r > 0.0 => Some(r),
            _ => {
                // Some drivers do not report a sample rate before a stream has started.
                None
            }
        });
        // A capture invalidates itself on a latency change. Keep its driver
        // ownership off notification threads, including in-flight callbacks
        // that may outlive callback registration during native shutdown.
        let driver_for_latency = (!is_input).then(|| driver.clone());
        let asio_streams_for_event = driver.streams();

        // Input faults are latched synchronously below and never delivered
        // through the debounce timer. Do not leave an idle timer holding the
        // application's error callback and its driver lease after teardown.
        let output_delivery = output_event_delivery(is_input, error_callback)?;

        let event_guard = capture_integrity.as_ref().map(|handle| handle.callback_guard());
        Ok(driver.add_event_callback(move |event| {
            let _keep_event_guard_alive = &event_guard;
            if is_input {
                if let sys::AsioDriverEvent::Message { selector, .. } = event {
                    let fault = input_message_fault(selector,
                        capture_layout.is_some() || ever_started.load(Ordering::Acquire));
                    if fault != 0 {
                        if let Some(handle) = &capture_integrity {
                            if let Some(layout) = &capture_layout {
                                layout.admission.message(fault, handle);
                            } else {
                                handle.latch(fault);
                            }
                        }
                    }
                }
            }
            match event {
                sys::AsioDriverEvent::Message {
                    selector: msg,
                    value,
                } => match msg {
                    sys::AsioMessageSelectors::kAsioSelectorSupported => {
                        // Signal which selectors this stream opts into.
                        matches!(
                            sys::AsioMessageSelectors::from_i64(value as i64),
                            Some(sys::AsioMessageSelectors::kAsioBufferSizeChange)
                                | Some(sys::AsioMessageSelectors::kAsioOverload)
                        )
                    }
                    sys::AsioMessageSelectors::kAsioResetRequest => {
                        if is_input {
                            return true;
                        }
                        // Guard on Starting: some USB ASIO drivers (ASIO4ALL, Focusrite, etc.)
                        // fire spurious reset/resync requests during driver.start().
                        if StreamState::load(&state, Ordering::Acquire) != StreamState::Starting {
                            if let Some(delivery) = &output_delivery {
                                let _ = delivery.timer.send(Error::with_message(
                                    ErrorKind::StreamInvalidated,
                                    "Stream reset was requested by the ASIO driver",
                                ));
                            }
                        }
                        true
                    }
                    sys::AsioMessageSelectors::kAsioResyncRequest => {
                        if is_input {
                            return true;
                        }
                        // Per the ASIO spec (and matching JUCE's behavior), kAsioResyncRequest
                        // means the driver needs a full stop/reinit/start. It is *not* a simple
                        // xrun notification.
                        if StreamState::load(&state, Ordering::Acquire) != StreamState::Starting {
                            if let Some(delivery) = &output_delivery {
                                let _ = delivery.timer.send(Error::with_message(
                                    ErrorKind::StreamInvalidated,
                                    "Stream resynchronization was requested by the ASIO driver",
                                ));
                            }
                        }
                        true
                    }
                    sys::AsioMessageSelectors::kAsioOverload => {
                        if is_input {
                            return true;
                        }
                        if StreamState::load(&state, Ordering::Acquire) == StreamState::Playing {
                            if let Some(delivery) = &output_delivery {
                                let _ = try_emit_error(&delivery.callback, Error::new(ErrorKind::Xrun));
                            }
                        }
                        true
                    }
                    sys::AsioMessageSelectors::kAsioLatenciesChanged => {
                        let Some(driver) = driver_for_latency.as_ref() else {
                            return false;
                        };
                        if let Ok(latencies) = driver.latencies() {
                            hardware_latency.store(latencies.output.max(0) as u32, Ordering::Relaxed);
                        }
                        false
                    }
                    sys::AsioMessageSelectors::kAsioBufferSizeChange => {
                        if is_input {
                            return true;
                        }
                        if value > 0 {
                            let mut streams = asio_streams_for_event
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            let stream = if is_input {
                                streams.input.as_mut()
                            } else {
                                streams.output.as_mut()
                            };
                            if let Some(s) = stream {
                                s.buffer_size = value;
                            }
                        }
                        true
                    }
                    _ => false,
                },
                sys::AsioDriverEvent::SampleRateChanged(new_rate) => {
                    let should_notify = match configured_sample_rate {
                        Some(rate) if fixed_capture_rate.is_some() => new_rate != rate,
                        Some(rate) => (new_rate - rate).abs() >= 1.0,
                        None => {
                            // Unknown baseline: any reported change is treated as invalidating.
                            true
                        }
                    };
                    if should_notify && is_input {
                        if let Some(handle) = &capture_integrity {
                            if let Some(layout) = &capture_layout {
                                layout.admission.timing_fault(capture_integrity::CONFIG_CHANGED, handle);
                            } else {
                                handle.latch(capture_integrity::CONFIG_CHANGED);
                            }
                        }
                        return false;
                    }
                    if should_notify
                        && StreamState::load(&state, Ordering::Acquire) != StreamState::Starting
                    {
                        if let Some(delivery) = &output_delivery {
                            let _ = delivery.timer.send(Error::with_message(
                                ErrorKind::StreamInvalidated,
                                format!("Sample rate changed to {new_rate} Hz by the ASIO driver"),
                            ));
                        }
                    }
                    false
                }
            }
        }))
    }
}

/// The ordinary output path retains its existing debounced error delivery.
/// Input reports integrity faults without invoking this callback or a timer.
struct OutputEventDelivery<E> {
    callback: Arc<Mutex<E>>,
    timer: mpsc::Sender<Error>,
}

fn output_event_delivery<E>(
    is_input: bool,
    callback: E,
) -> Result<Option<OutputEventDelivery<E>>, Error>
where
    E: FnMut(Error) + Send + 'static,
{
    if is_input {
        drop(callback);
        return Ok(None);
    }
    let callback = Arc::new(Mutex::new(callback));
    let (timer, timer_rx) = mpsc::channel::<Error>();
    let error_cb_for_timer = Arc::clone(&callback);
    std::thread::Builder::new()
        .name("cpal-asio-event-timer".into())
        .spawn(move || {
            let mut pending: Option<Error> = None;
            loop {
                let result = if pending.is_some() {
                    timer_rx.recv_timeout(ASIO_EVENT_DEBOUNCE)
                } else {
                    timer_rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                };
                match result {
                    Ok(err) => pending = Some(err),
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if let Some(err) = pending.take() {
                            emit_error(&error_cb_for_timer, err);
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
        })
        .map_err(|e| Error::with_message(
            ErrorKind::ResourceExhausted,
            format!("Failed to spawn event timer thread: {e}"),
        ))?;
    Ok(Some(OutputEventDelivery { callback, timer }))
}

#[cfg(test)]
mod event_delivery_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct LeaseProbe(Arc<AtomicUsize>);
    impl Drop for LeaseProbe {
        fn drop(&mut self) { self.0.fetch_add(1, Ordering::SeqCst); }
    }

    #[test]
    fn input_does_not_spawn_timer_or_retain_the_error_callback() {
        let dropped = Arc::new(AtomicUsize::new(0));
        let lease = LeaseProbe(Arc::clone(&dropped));
        let delivery = output_event_delivery(true, move |_: Error| { let _ = &lease; }).unwrap();
        assert!(delivery.is_none());
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn ordinary_output_keeps_direct_and_debounced_delivery() {
        let (send, receive) = mpsc::channel();
        let delivery = output_event_delivery(false, move |error: Error| {
            let _ = send.send(error.kind());
        }).unwrap().expect("output error delivery");
        try_emit_error(&delivery.callback, Error::new(ErrorKind::Xrun)).unwrap();
        assert_eq!(receive.recv_timeout(Duration::from_secs(3)).unwrap(), ErrorKind::Xrun);
        delivery.timer.send(Error::new(ErrorKind::StreamInvalidated)).unwrap();
        assert_eq!(receive.recv_timeout(Duration::from_secs(3)).unwrap(), ErrorKind::StreamInvalidated);
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if let Some(id) = self.callback_id {
            self.driver.remove_callback(id);
        }
        if let Some(id) = self.driver_event_callback_id {
            self.driver.remove_event_callback(id);
        }
    }
}

fn add_exclusive_output_events(
    driver: &sys::Driver,
    integrity: &CaptureIntegrityHandle,
    state: &Arc<AtomicU8>,
    clock: &Arc<OutputClock>,
) -> sys::DriverEventCallbackId {
    use sys::AsioMessageSelectors::*;

    let callback_guard = integrity.callback_guard();
    let integrity = integrity.clone();
    let state = Arc::clone(state);
    let clock = Arc::clone(clock);
    driver.add_event_callback(move |event| {
        let _keep_callback_guard_alive = &callback_guard;
        let phase = StreamState::load(&state, Ordering::Acquire);
        if matches!(phase, StreamState::Closing | StreamState::Closed) {
            return false;
        }
        match event {
            sys::AsioDriverEvent::Message { selector: kAsioSelectorSupported, value } => {
                value == kAsioOverload as i32
            }
            sys::AsioDriverEvent::Message { selector, .. } => {
                // Never call the SDK here. Stop can hold the driver lock
                // while the driver is itself dispatching this notification.
                integrity.latch(exclusive_output_message_fault(selector, phase, &clock));
                false
            }
            sys::AsioDriverEvent::SampleRateChanged(rate) => {
                integrity.latch(clock.rate_changed(phase, rate));
                false
            }
        }
    })
}

fn exclusive_output_message_fault(selector: sys::AsioMessageSelectors, phase: StreamState, clock: &OutputClock) -> u32 {
    use sys::AsioMessageSelectors::{kAsioLatenciesChanged, kAsioResetRequest};
    // Buffers already exist in Starting. A reset cannot be discarded in the
    // interval after the initial reset-generation check and before priming.
    if matches!(selector, kAsioResetRequest) {
        return capture_integrity::RESET;
    }
    if matches!(phase, StreamState::Starting | StreamState::PrimingOutput)
        && matches!(selector, kAsioLatenciesChanged)
    {
        // Latency is sampled once the native clock settles. Invalidate any
        // earlier startup observations without changing the prepared layout.
        clock.change();
        return 0;
    }
    input_message_fault(selector, phase != StreamState::Starting)
}

/// The prepared ASIO stream owns the named native output buffers until stop
/// and disposal. This writes exactly one native half without allocation.
fn silence_output(stream: &mut sys::AsioStream, index: usize, native_sample_bytes: usize) -> bool {
    for channel in &stream.buffer_infos {
        let data = channel.buffers[index].cast::<u8>();
        if data.is_null() {
            return false;
        }
        unsafe { data.write_bytes(0, stream.buffer_size as usize * native_sample_bytes) };
    }
    true
}

/// Check whether or not the desired config is supported by the stream.
///
/// Checks sample rate, data type, number of channels, and buffer size.
fn check_config(
    driver: &sys::Driver,
    config: StreamConfig,
    sample_format: SampleFormat,
    num_asio_channels: u16,
) -> Result<(), Error> {
    let StreamConfig {
        channels,
        sample_rate,
        buffer_size,
    } = config;

    // Validate buffer size if `Fixed` is specified. This is necessary because ASIO's
    // `create_buffers` only validates the upper bound (returns `InvalidBufferSize` if > max) but
    // does NOT validate the lower bound. Passing a buffer size below min would be accepted but
    // behavior is unspecified.
    if let BufferSize::Fixed(requested_size) = buffer_size {
        let range = driver.buffersize_range().map_err(build_stream_err)?;
        let requested_size_i32 = requested_size as i32;
        if !(range.min..=range.max).contains(&requested_size_i32) {
            return Err(Error::with_message(
                ErrorKind::UnsupportedConfig,
                format!(
                    "Buffer size {requested_size} is not in the supported range {min}..={max}",
                    min = range.min,
                    max = range.max
                ),
            ));
        }
        if let sys::BufferPreference::Stepped { step, .. } = range.preferred {
            let offset = requested_size_i32 - range.min;
            if offset % step as i32 != 0 {
                return Err(Error::with_message(
                    ErrorKind::UnsupportedConfig,
                    format!(
                        "Buffer size {requested_size} is not valid; sizes must start at {min} and increment by {step}",
                        min = range.min
                    ),
                ));
            }
        }
    }

    // Try and set the sample rate to what the user selected.
    let sample_rate = sample_rate.into();
    if sample_rate != driver.sample_rate().map_err(build_stream_err)? {
        if driver
            .can_sample_rate(sample_rate)
            .map_err(build_stream_err)?
        {
            driver
                .set_sample_rate(sample_rate)
                .map_err(build_stream_err)?;
        } else {
            return Err(Error::with_message(
                ErrorKind::UnsupportedConfig,
                format!("Sample rate {sample_rate} Hz is not supported"),
            ));
        }
    }
    // unsigned formats are not supported by asio
    match sample_format {
        SampleFormat::I16 | SampleFormat::I24 | SampleFormat::I32 | SampleFormat::F32 => (),
        _ => {
            return Err(Error::with_message(
                ErrorKind::UnsupportedConfig,
                format!("Sample format {sample_format} is not supported"),
            ))
        }
    }
    if channels > num_asio_channels {
        return Err(Error::with_message(
            ErrorKind::UnsupportedConfig,
            format!("Channel count {channels} exceeds the maximum of {num_asio_channels}"),
        ));
    }
    Ok(())
}

/// Cast a byte slice into a mutable slice of desired type.
///
/// Safety: it's up to the caller to ensure that the input slice has valid bit representations.
#[inline]
unsafe fn cast_slice_mut<T>(v: &mut [u8]) -> &mut [T] {
    debug_assert!(v.len() % std::mem::size_of::<T>() == 0);
    std::slice::from_raw_parts_mut(v.as_mut_ptr() as *mut T, v.len() / std::mem::size_of::<T>())
}

/// Helper function to convert from little endianness.
#[inline]
fn from_le<T: PrimInt>(t: T) -> T {
    T::from_le(t)
}

/// Helper function to convert from big endianness.
#[inline]
fn from_be<T: PrimInt>(t: T) -> T {
    T::from_be(t)
}

/// Shorthand for retrieving the asio buffer slice associated with a channel.
///
/// The channel length is automatically inferred from the buffer size or some
/// value can be passed to enforce a certain length (for odd sized sample formats)
#[inline]
unsafe fn asio_channel_slice<T>(
    asio_stream: &sys::AsioStream,
    buffer_index: usize,
    channel_index: usize,
    requested_channel_length: Option<usize>,
) -> &[T] {
    let channel_length = requested_channel_length.unwrap_or(asio_stream.buffer_size as usize);
    let buff_ptr: *const T =
        asio_stream.buffer_infos[channel_index].buffers[buffer_index] as *const _;
    std::slice::from_raw_parts(buff_ptr, channel_length)
}

/// Shorthand for retrieving the asio buffer slice associated with a channel.
///
/// The channel length is automatically inferred from the buffer size or some
/// value can be passed to enforce a certain length (for odd sized sample formats)
#[inline]
unsafe fn asio_channel_slice_mut<T>(
    asio_stream: &mut sys::AsioStream,
    buffer_index: usize,
    channel_index: usize,
    requested_channel_length: Option<usize>,
) -> &mut [T] {
    let channel_length = requested_channel_length.unwrap_or(asio_stream.buffer_size as usize);
    let buff_ptr: *mut T = asio_stream.buffer_infos[channel_index].buffers[buffer_index] as *mut _;
    std::slice::from_raw_parts_mut(buff_ptr, channel_length)
}

fn load_driver_err(e: sys::LoadDriverError) -> Error {
    match e {
        sys::LoadDriverError::LoadDriverFailed | sys::LoadDriverError::DriverAlreadyExists => {
            Error::with_message(ErrorKind::DeviceNotAvailable, e.to_string())
        }
        sys::LoadDriverError::InitializationFailed(asio_err) => build_stream_err(asio_err),
        error @ sys::LoadDriverError::PreviousDriverReleaseFailed(_) => {
            Error::with_message(ErrorKind::StreamInvalidated, error.to_string())
        }
    }
}

fn build_stream_err(e: sys::AsioError) -> Error {
    match e {
        sys::AsioError::NoDrivers | sys::AsioError::HardwareMalfunction => {
            Error::with_message(ErrorKind::DeviceNotAvailable, e.to_string())
        }
        sys::AsioError::InvalidInput | sys::AsioError::BadMode => {
            Error::with_message(ErrorKind::InvalidInput, e.to_string())
        }
        sys::AsioError::InvalidBufferSize | sys::AsioError::NoRate => {
            Error::with_message(ErrorKind::UnsupportedConfig, e.to_string())
        }
        sys::AsioError::HardwareStuck => Error::with_message(ErrorKind::DeviceBusy, e.to_string()),
        err => Error::with_message(ErrorKind::BackendError, err.to_string()),
    }
}

/// Convert i24 bytes to i32
#[inline]
fn i24_bytes_to_i32(i24_bytes: &[u8; 3], little_endian: bool) -> i32 {
    let sample = if little_endian {
        i32::from_le_bytes([i24_bytes[0], i24_bytes[1], i24_bytes[2], 0u8])
    } else {
        i32::from_le_bytes([i24_bytes[2], i24_bytes[1], i24_bytes[0], 0u8])
    };
    if sample & 0x800000 != 0 {
        sample | -0x1000000
    } else {
        sample
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn process_output_callback_i24<D>(
    data_callback: &mut D,
    interleaved: &mut [u8],
    silence_asio_buffer: bool,
    little_endian: bool,
    asio_stream: &mut sys::AsioStream,
    asio_info: &sys::CallbackInfo,
    sample_rate: SampleRate,
    hardware_latency_frames: usize,
    callback_instant: StreamInstant,
) where
    D: FnMut(&mut Data, &OutputCallbackInfo) + Send + 'static,
{
    let format = SampleFormat::I24;
    let interleaved: &mut [I24] = cast_slice_mut(interleaved);
    apply_output_callback_to_data::<I24, _>(
        data_callback,
        interleaved,
        callback_instant,
        sample_rate,
        format,
        hardware_latency_frames,
    );

    // Size of samples in the ASIO buffer (has to be 3 in this case)
    let asio_sample_size_bytes = 3;
    let n_channels = interleaved.len() / asio_stream.buffer_size as usize;
    let buffer_index = asio_info.buffer_index as usize;

    // Write interleaved samples to ASIO channels, one channel at a time.
    for ch_ix in 0..n_channels {
        // Take channel as u8 array ([u8; 3] packets to represent i24)
        let asio_channel = asio_channel_slice_mut(
            asio_stream,
            buffer_index,
            ch_ix,
            Some(asio_stream.buffer_size as usize * asio_sample_size_bytes),
        );

        if silence_asio_buffer {
            fill_equilibrium(asio_channel, format);
        }

        // Fill in every channel from the interleaved vector
        for (channel_sample, sample_in_buffer) in asio_channel
            .chunks_mut(asio_sample_size_bytes)
            .zip(interleaved.iter().skip(ch_ix).step_by(n_channels))
        {
            // Add samples from buffer if no silence was applied, otherwise just overwrite
            let result = if silence_asio_buffer {
                sample_in_buffer.inner()
            } else {
                let sample = i24_bytes_to_i32(
                    &[channel_sample[0], channel_sample[1], channel_sample[2]],
                    little_endian,
                );
                (sample_in_buffer.inner() + sample).clamp(-8388608, 8388607)
            };
            let bytes = result.to_le_bytes();
            if little_endian {
                channel_sample[0] = bytes[0];
                channel_sample[1] = bytes[1];
                channel_sample[2] = bytes[2];
            } else {
                channel_sample[2] = bytes[0];
                channel_sample[1] = bytes[1];
                channel_sample[0] = bytes[2];
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn process_input_callback_i24<D>(
    data_callback: &mut D,
    interleaved: &mut [u8],
    asio_stream: &sys::AsioStream,
    asio_info: &sys::CallbackInfo,
    sample_rate: SampleRate,
    little_endian: bool,
    hardware_latency_frames: usize,
    callback_instant: StreamInstant,
) where
    D: FnMut(&Data, &InputCallbackInfo) + Send + 'static,
{
    let format = SampleFormat::I24;

    // 1. Write the ASIO channels to the CPAL buffer.
    let interleaved: &mut [I24] = cast_slice_mut(interleaved);
    let n_frames = asio_stream.buffer_size as usize;
    let n_channels = interleaved.len() / n_frames;
    let buffer_index = asio_info.buffer_index as usize;
    let asio_sample_size_bytes = 3;

    for ch_ix in 0..n_channels {
        let asio_channel = asio_channel_slice::<u8>(
            asio_stream,
            buffer_index,
            ch_ix,
            Some(n_frames * asio_sample_size_bytes),
        );
        for (channel_sample, sample_in_buffer) in asio_channel
            .chunks(asio_sample_size_bytes)
            .zip(interleaved.iter_mut().skip(ch_ix).step_by(n_channels))
        {
            let sample = i24_bytes_to_i32(
                &[channel_sample[0], channel_sample[1], channel_sample[2]],
                little_endian,
            );
            *sample_in_buffer = I24::new(sample).unwrap();
        }
    }

    // 2. Deliver the interleaved buffer to the callback.
    apply_input_callback_to_data::<I24, _>(
        data_callback,
        interleaved,
        callback_instant,
        sample_rate,
        format,
        hardware_latency_frames,
    );
}

/// Apply the output callback to the interleaved buffer.
#[inline]
unsafe fn apply_output_callback_to_data<A, D>(
    data_callback: &mut D,
    interleaved: &mut [A],
    callback_instant: StreamInstant,
    sample_rate: SampleRate,
    sample_format: SampleFormat,
    hardware_latency_frames: usize,
) where
    A: Copy,
    D: FnMut(&mut Data, &OutputCallbackInfo) + Send + 'static,
{
    let mut data = Data::from_parts(
        interleaved.as_mut_ptr() as *mut (),
        interleaved.len(),
        sample_format,
    );
    let delay = frames_to_duration(hardware_latency_frames as FrameCount, sample_rate);
    let playback = callback_instant + delay;
    let timestamp = OutputStreamTimestamp {
        callback: callback_instant,
        playback,
    };
    let info = OutputCallbackInfo { timestamp };
    data_callback(&mut data, &info);
}

/// Apply the input callback to the interleaved buffer.
#[inline]
unsafe fn apply_input_callback_to_data<A, D>(
    data_callback: &mut D,
    interleaved: &mut [A],
    callback_instant: StreamInstant,
    sample_rate: SampleRate,
    format: SampleFormat,
    hardware_latency_frames: usize,
) where
    A: Copy,
    D: FnMut(&Data, &InputCallbackInfo) + Send + 'static,
{
    let data = Data::from_parts(
        interleaved.as_mut_ptr() as *mut (),
        interleaved.len(),
        format,
    );
    let delay = frames_to_duration(hardware_latency_frames as FrameCount, sample_rate);
    let capture = callback_instant
        .checked_sub(delay)
        .unwrap_or(StreamInstant::ZERO);
    let timestamp = InputStreamTimestamp {
        callback: callback_instant,
        capture,
    };
    let info = InputCallbackInfo { timestamp };
    data_callback(&data, &info);
}
