//! WASAPI, ASIO and dyblue input. The audio callback only copies into a bounded,
//! preallocated queue; persistence and IPC belong on other threads.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample};
use crossbeam_queue::ArrayQueue;
use serde::{Deserialize, Serialize};

use crate::audio::AudioBlock;
use crate::audio_output::OutputRoute;
use crate::audio_process_lease::{AudioLeaseError, AudioProcessLease, WasapiMonitorPermit};
use crate::capture_worker::{LiveMonitorControl, LiveMonitorReceiver};
use crate::dyblue_input::{DyblueStream, DyblueTeardownReport};
use crate::dyblue_protocol::{
    probe_endpoints_detailed, DyblueEndpoint, DyblueInputType, DYBLUE_OPEN_TIMEOUT,
    DYBLUE_SAMPLE_RATE_MAX, DYBLUE_SAMPLE_RATE_MIN,
};

mod asio_monitor;
pub(crate) mod asio_owner;

const TIMEOUT_FLAG: u64 = 1 << 63;
/// Maximum requested preallocated input block after conversion to f32.
/// This is a memory bound, not a guarantee of callback duration or latency.
pub const MAX_PREALLOCATED_CALLBACK_BYTES: usize = 4 * 1024 * 1024;
const MAX_INPUT_POOL_BYTES: usize = 512 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostKind {
    Wasapi,
    Asio,
    Dyblue,
}

impl HostKind {
    pub(crate) fn cpal_id(self) -> Result<cpal::HostId, String> {
        match self {
            Self::Wasapi => Ok(cpal::HostId::Wasapi),
            Self::Dyblue => Err("dyblue 不使用 CPAL 驱动".into()),
            Self::Asio => {
                #[cfg(feature = "asio")]
                {
                    Ok(cpal::HostId::Asio)
                }
                #[cfg(not(feature = "asio"))]
                {
                    Err("this build does not include ASIO support".into())
                }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InputDevice {
    pub host: HostKind,
    pub id: String,
    pub name: String,
    pub formats: Vec<InputFormat>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InputFormat {
    pub channels: u16,
    pub min_sample_rate: u32,
    pub max_sample_rate: u32,
    pub sample_format: String,
}

/// Enumerate one explicitly selected host. Device identifiers are persistent
/// where the backend supports that; they are never interpreted as indexes.
pub fn enumerate(host_kind: HostKind) -> Result<Vec<InputDevice>, String> {
    let host_id = host_kind.cpal_id()?;
    let driver = AudioProcessLease::try_acquire().map_err(|error| error.to_string())?;
    if host_kind == HostKind::Asio {
        return asio_owner::run(move || {
            asio_owner::guard_setup(&Arc::new(driver), "ASIO 输入枚举异常终止，无法确认驱动已释放", || {
                enumerate_native(host_kind, host_id)
            })
        });
    }
    let _driver = driver;
    enumerate_native(host_kind, host_id)
}

/// Scan explicit TCP endpoints without acquiring or preparing a native driver.
pub fn enumerate_dyblue(endpoints: &[DyblueEndpoint]) -> Vec<InputDevice> {
    probe_endpoints_detailed(endpoints, Instant::now() + DYBLUE_OPEN_TIMEOUT)
        .unique
        .into_iter()
        .map(|(id, card)| InputDevice {
            host: HostKind::Dyblue,
            id: format!("dyblue:{id}"),
            name: format!("{} ({})", card.model, card.endpoint),
            formats: vec![InputFormat {
                channels: card.channels,
                min_sample_rate: DYBLUE_SAMPLE_RATE_MIN,
                max_sample_rate: DYBLUE_SAMPLE_RATE_MAX,
                sample_format: "F32".into(),
            }],
        })
        .collect()
}

fn enumerate_native(host_kind: HostKind, host_id: cpal::HostId) -> Result<Vec<InputDevice>, String> {
    let host = cpal::host_from_id(host_id).map_err(|e| e.to_string())?;
    let devices = host.input_devices().map_err(|e| e.to_string())?;
    devices
        .map(|device| {
            let id = device.id().map_err(|e| e.to_string())?.to_string();
            let name = device
                .description()
                .map_err(|e| e.to_string())?
                .name()
                .to_owned();
            let formats = device
                .supported_input_configs()
                .map_err(|e| e.to_string())?
                .map(|config| InputFormat {
                    channels: config.channels(),
                    min_sample_rate: config.min_sample_rate(),
                    max_sample_rate: config.max_sample_rate(),
                    sample_format: format!("{:?}", config.sample_format()),
                })
                .collect();
            Ok(InputDevice {
                host: host_kind,
                id,
                name,
                formats,
            })
        })
        .collect()
}

#[derive(Debug, Clone)]
pub struct DyblueOpenConfig {
    pub channels: u16,
    pub sample_rate: u32,
    pub channel_ranges_v: Vec<f64>,
    pub channel_input_types: Vec<DyblueInputType>,
    pub endpoints: Vec<DyblueEndpoint>,
}

#[derive(Debug, Clone)]
pub struct InputConfig {
    pub host: HostKind,
    pub device_id: String,
    pub sample_rate: u32,
    pub channels: u16,
    /// Per-channel conversion from native normalized samples to volts.
    pub channel_scales_v: Vec<f64>,
    /// Maximum frames per input callback. Larger blocks fault, never truncate.
    pub max_callback_frames: usize,
    /// Count of preallocated blocks available to the nonblocking callback.
    pub queue_capacity: usize,
    pub dyblue: Option<DyblueOpenConfig>,
}

impl InputConfig {
    /// Check the same allocation limits as a live stream without opening a
    /// driver or allocating the sample pool.
    pub fn validate_buffers(&self) -> Result<(), String> {
        input_buffer_sample_count(self).map(|_| ())
    }

    pub(crate) fn preallocated_sample_bytes(&self) -> Result<usize, String> {
        let samples_per_block = input_buffer_sample_count(self)?;
        Ok(samples_per_block * self.queue_capacity * std::mem::size_of::<f32>())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum InputFault {
    Xrun = 1,
    DeviceError = 2,
    QueueFull = 3,
    InvalidCallback = 4,
    CallbackTooLarge = 5,
    SampleIndexOverflow = 6,
    InputTimeout = 7,
    ConcurrentCallback = 8,
}

impl InputFault {
    fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Xrun),
            2 => Some(Self::DeviceError),
            3 => Some(Self::QueueFull),
            4 => Some(Self::InvalidCallback),
            5 => Some(Self::CallbackTooLarge),
            6 => Some(Self::SampleIndexOverflow),
            7 => Some(Self::InputTimeout),
            8 => Some(Self::ConcurrentCallback),
            _ => None,
        }
    }
}

/// Outcome of the basic checks on one WASAPI packet's CPAL timestamps.
///
/// When more than one check would fail, the first check in this order is
/// reported. This is a diagnostic only and does not establish clock accuracy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WasapiQpcValidity {
    Valid,
    CaptureZero,
    CaptureAfterCallback,
    CaptureNotOn100nsGrid,
    CaptureOutOfRange,
    CallbackNotOn100nsGrid,
    CallbackOutOfRange,
}

/// Raw values from CPAL before validating or converting them to 100 ns units.
/// They are only exposed for WASAPI; their presence is not clock approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WasapiQpcDiagnostic {
    pub capture_nanos: u128,
    pub callback_nanos: u128,
    pub validity: WasapiQpcValidity,
}

impl WasapiQpcDiagnostic {
    fn capture_qpc_100ns(self) -> Option<u64> {
        (self.validity == WasapiQpcValidity::Valid)
            .then(|| u64::try_from(self.capture_nanos / 100).ok())
            .flatten()
    }
}

struct Chunk {
    samples: Box<[f32]>,
    length: usize,
    sample_start: u64,
    callback_time: f64,
    capture_delay: Option<f64>,
    wasapi_qpc_diagnostic: Option<WasapiQpcDiagnostic>,
}

pub(crate) struct Shared {
    free: ArrayQueue<Chunk>,
    ready: ArrayQueue<Chunk>,
    channels: usize,
    channel_scales_v: Vec<f64>,
    max_frames: usize,
    positive_full_scale: f32,
    capture_clock_supported: bool,
    next_sample: AtomicU64,
    dyblue_clean_prefix: Option<AtomicU64>,
    // Registered data callbacks. MAX is a permanent saturation/fault
    // sentinel; it is never decremented or treated as a quiescent stream.
    callback_active: AtomicUsize,
    fault: AtomicU8,
    origin: Instant,
    last_callback_ns: AtomicU64,
    integrity: OnceLock<cpal::capture_integrity::CaptureIntegrityHandle>,
    realtime_denied: AtomicBool,
    stop_requested: AtomicBool,
    started_capture: AtomicBool,
}

struct CallbackGuard<'a> { shared: &'a Shared, completed: bool }

impl Drop for CallbackGuard<'_> {
    fn drop(&mut self) {
        if !self.completed { self.shared.fail(InputFault::InvalidCallback); }
        let previous = self.shared.callback_active.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |active| {
            Some(if active == 0 || active == usize::MAX { usize::MAX } else { active - 1 })
        }).expect("callback counter update always succeeds");
        if previous == 0 { self.shared.fail(InputFault::ConcurrentCallback); }
    }
}

/// Validate buffer arithmetic without allocating a potentially large pool.
fn input_buffer_sample_count(config: &InputConfig) -> Result<usize, String> {
    if config.sample_rate == 0
        || config.channels == 0
        || config.max_callback_frames == 0
        || config.queue_capacity < 2
        || config.queue_capacity > 8192
    {
        return Err("invalid sample rate, channel count or buffer limits".into());
    }
    if config.channel_scales_v.len() != usize::from(config.channels)
        || config.channel_scales_v.iter().any(|&v| !v.is_finite() || v <= 0.0)
    {
        return Err("invalid input channel voltage scales".into());
    }
    let sample_count = usize::from(config.channels)
        .checked_mul(config.max_callback_frames)
        .ok_or("audio buffer size overflow")?;
    let callback_bytes = sample_count.checked_mul(std::mem::size_of::<f32>())
        .ok_or("audio callback size overflow")?;
    if callback_bytes > MAX_PREALLOCATED_CALLBACK_BYTES {
        return Err("preallocated f32 callback block exceeds 4 MiB".into());
    }
    let total_bytes = callback_bytes.checked_mul(config.queue_capacity)
        .ok_or("audio pool size overflow")?;
    if total_bytes > MAX_INPUT_POOL_BYTES {
        return Err("audio pool exceeds 512 MiB".into());
    }
    Ok(sample_count)
}

impl Shared {
    fn new(config: &InputConfig) -> Result<Self, String> {
        let sample_count = input_buffer_sample_count(config)?;
        let free = ArrayQueue::new(config.queue_capacity);
        for _ in 0..config.queue_capacity {
            let mut samples = Vec::new();
            samples
                .try_reserve_exact(sample_count)
                .map_err(|e| e.to_string())?;
            samples.resize(sample_count, 0.0);
            let _ = free.push(Chunk {
                samples: samples.into_boxed_slice(),
                length: 0,
                sample_start: 0,
                callback_time: 0.0,
                capture_delay: None,
                wasapi_qpc_diagnostic: None,
            });
        }
        Ok(Self {
            free,
            ready: ArrayQueue::new(config.queue_capacity),
            channels: usize::from(config.channels),
            channel_scales_v: if config.host == HostKind::Dyblue {
                vec![1.0; usize::from(config.channels)]
            } else {
                config.channel_scales_v.clone()
            },
            max_frames: config.max_callback_frames,
            positive_full_scale: 1.0,
            // CPAL's ASIO capture timestamp is synthesized from the driver's
            // reported latency and a millisecond clock. It is not sufficient
            // evidence for a trigger-aligned production result.
            capture_clock_supported: config.host == HostKind::Wasapi,
            next_sample: AtomicU64::new(0),
            dyblue_clean_prefix: (config.host == HostKind::Dyblue).then(|| AtomicU64::new(0)),
            callback_active: AtomicUsize::new(0),
            fault: AtomicU8::new(0),
            origin: Instant::now(),
            last_callback_ns: AtomicU64::new(0),
            integrity: OnceLock::new(),
            realtime_denied: AtomicBool::new(false),
            stop_requested: AtomicBool::new(false),
            started_capture: AtomicBool::new(false),
        })
    }

    pub(crate) fn request_stop(&self) {
        self.stop_requested.store(true, Ordering::SeqCst);
    }

    pub(crate) fn stop_requested(&self) -> bool {
        self.stop_requested.load(Ordering::SeqCst)
    }

    pub(crate) fn fail(&self, fault: InputFault) {
        let _ = self
            .fault
            .compare_exchange(0, fault as u8, Ordering::AcqRel, Ordering::Acquire);
    }

    fn enter_callback<F: FnOnce()>(&self, on_conflict: F) -> Option<CallbackGuard<'_>> {
        let previous = self.callback_active.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |active| {
            Some(if active >= usize::MAX - 1 { usize::MAX } else { active + 1 })
        }).expect("callback counter update always succeeds");
        if previous >= usize::MAX - 1 {
            self.fail(InputFault::ConcurrentCallback);
            return None;
        }
        let mut guard = CallbackGuard { shared:self, completed:false };
        if previous != 0 {
            // This callback stays registered while it reports the conflict.
            // A concurrent clean-prefix reader cannot pass while it is paused.
            on_conflict();
            self.fail(InputFault::ConcurrentCallback);
            guard.completed = true;
            return None;
        }
        Some(guard)
    }

    /// A clean prefix is usable only across an idle/fault-free observation.
    /// The final fault read follows the final zero-active read so it observes
    /// a conflicting callback's fault before that callback unregisters.
    /// This also relies on the fixed WASAPI backend's serialized packet order:
    /// a later callback cannot invalidate an already released earlier prefix.
    fn stable_clean_prefix<F: FnOnce() -> Option<u64>>(&self, read_prefix: F) -> Option<u64> {
        if self.callback_active.load(Ordering::SeqCst) != 0
            || self.fault.load(Ordering::Acquire) != 0 || self.backend_faults() != 0 { return None; }
        let prefix = read_prefix()?;
        if self.callback_active.load(Ordering::SeqCst) != 0 { return None; }
        if self.fault.load(Ordering::Acquire) != 0 || self.backend_faults() != 0 { return None; }
        Some(prefix)
    }

    // Capability is not a frame certificate and may be queried while a
    // callback is active. Runtime confirmation must use stable_clean_prefix.
    fn supports_clean_prefix<F: FnOnce() -> Option<u64>>(&self, inspect: F) -> bool {
        inspect().is_some()
    }

    pub(crate) fn check_callback_quiescence(&self, native_quiescent: bool) -> bool {
        if native_quiescent && self.callback_active.load(Ordering::SeqCst) != 0 {
            // The vendored backend promised its callbacks had retired, while
            // an application callback is still active. Even if it later
            // exits, this stream can no longer be reported as clean.
            self.fail(InputFault::InvalidCallback);
            return false;
        }
        native_quiescent
    }

    fn accepted_prefix_sealed(&self) -> bool {
        // Registration and the stop gate share the same total order. Any
        // callback that registers after the idle read must observe the stop.
        self.stop_requested.load(Ordering::SeqCst)
            && self.callback_active.load(Ordering::SeqCst) == 0
    }

    fn note_callback(&self) -> bool {
        let now = elapsed_ns(self.origin);
        let mut last = self.last_callback_ns.load(Ordering::Acquire);
        loop {
            if last & TIMEOUT_FLAG != 0 {
                self.fail(InputFault::InputTimeout);
                return false;
            }
            match self.last_callback_ns.compare_exchange_weak(
                last,
                now,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(value) => last = value,
            }
        }
    }

    #[cfg(test)]
    fn push<T: SizedSample>(&self, data: &[T], capture_delay: Option<f64>)
    where
        f64: FromSample<T>,
    {
        self.push_with_qpc(data, capture_delay, None);
    }

    #[cfg(test)]
    fn push_with_qpc<T: SizedSample>(
        &self,
        data: &[T],
        capture_delay: Option<f64>,
        wasapi_qpc_diagnostic: Option<WasapiQpcDiagnostic>,
    )
    where
        f64: FromSample<T>,
    {
        self.push_with_hooks(data, capture_delay, wasapi_qpc_diagnostic, || {}, || {}, || {});
    }

    // Tests force overlapping callbacks at specific publish boundaries.
    #[cfg(test)]
    fn push_with_hooks<T: SizedSample, F: FnOnce(), G: FnOnce(), H: FnOnce()>(
        &self,
        data: &[T],
        capture_delay: Option<f64>,
        wasapi_qpc_diagnostic: Option<WasapiQpcDiagnostic>,
        on_enter: F,
        before_enqueue: G,
        on_conflict: H,
    ) where f64: FromSample<T> {
        let Some(mut guard) = self.enter_callback(on_conflict) else { return; };
        on_enter();
        self.accept_callback(data, capture_delay, wasapi_qpc_diagnostic, before_enqueue);
        guard.completed = true;
    }

    fn accept_callback<T: SizedSample, F: FnOnce()>(
        &self,
        data: &[T],
        capture_delay: Option<f64>,
        wasapi_qpc_diagnostic: Option<WasapiQpcDiagnostic>,
        before_enqueue: F,
    ) -> Option<u64> where f64: FromSample<T> {
        if !self.started_capture.load(Ordering::Acquire)
            || self.stop_requested()
            || (self.dyblue_clean_prefix.is_none() && !self.note_callback())
            || self.fault.load(Ordering::Acquire) != 0
            || self.backend_faults() != 0
        {
            return None;
        }
        let callback_time = self.origin.elapsed().as_secs_f64();
        if data.is_empty() || data.len() % self.channels != 0 {
            self.fail(InputFault::InvalidCallback);
            return None;
        }
        let frames = data.len() / self.channels;
        if frames > self.max_frames {
            self.fail(InputFault::CallbackTooLarge);
            return None;
        }
        let start = self.next_sample.load(Ordering::Relaxed);
        let Some(end) = start.checked_add(frames as u64) else {
            self.fail(InputFault::SampleIndexOverflow);
            return None;
        };
        let Some(mut chunk) = self.free.pop() else {
            if self.dyblue_clean_prefix.is_none() || !self.stop_requested() {
                self.fail(InputFault::QueueFull);
            }
            return None;
        };
        for ((output, input), &scale) in chunk.samples[..data.len()]
            .iter_mut().zip(data).zip(self.channel_scales_v.iter().cycle())
        {
            let volts = (f64::from_sample(*input) * scale) as f32;
            if !volts.is_finite() {
                self.fail(InputFault::InvalidCallback);
                let _ = self.free.push(chunk);
                return None;
            }
            *output = volts;
        }
        chunk.length = data.len();
        chunk.sample_start = start;
        chunk.callback_time = callback_time;
        chunk.capture_delay = if self.capture_clock_supported {
            capture_delay.filter(|delay| delay.is_finite() && *delay >= 0.0 && *delay <= 5.0)
        } else { None };
        chunk.wasapi_qpc_diagnostic = if self.capture_clock_supported {
            wasapi_qpc_diagnostic
        } else {
            None
        };
        if self.fault.load(Ordering::Acquire) != 0 || self.backend_faults() != 0 {
            let _ = self.free.push(chunk);
            return None;
        }
        before_enqueue();
        if self.dyblue_clean_prefix.is_some() && self.stop_requested() {
            let _ = self.free.push(chunk);
            return None;
        }
        if let Err(chunk) = self.ready.push(chunk) {
            let _ = self.free.push(chunk);
            self.fail(InputFault::QueueFull);
            return None;
        }
        self.next_sample.store(end, Ordering::Release);
        if let Some(prefix) = &self.dyblue_clean_prefix {
            prefix.store(end, Ordering::Release);
        }
        // Advance clean prefix after this exact block was accepted by our queue
        // and the backend confirms contiguous period/release integrity.
        if self
            .integrity
            .get()
            .and_then(|handle| handle.acknowledge_input_block(start, end))
            == Some(false)
        {
            self.fail(InputFault::InvalidCallback);
        }
        Some(end)
    }

    pub(crate) fn accept_dyblue_callback(&self, data: &[f32]) -> bool {
        let Some(mut guard) = self.enter_callback(|| {}) else { return false; };
        let accepted = self.accept_callback(data, None, None, || {}).is_some();
        guard.completed = true;
        accepted
    }

    fn clean_prefix(&self) -> Option<u64> {
        if let Some(prefix) = &self.dyblue_clean_prefix {
            return Some(prefix.load(Ordering::Acquire));
        }
        self.integrity.get().and_then(|handle| handle.clean_through_frames())
    }

    fn backend_faults(&self) -> u32 {
        self.integrity.get().map_or(0, |handle| handle.faults())
    }
}

fn elapsed_ns(origin: Instant) -> u64 {
    u64::try_from(origin.elapsed().as_nanos())
        .unwrap_or(TIMEOUT_FLAG - 1)
        .min(TIMEOUT_FLAG - 1)
}

fn trigger_in_stream_clock(origin: Instant, start_returned_at: Option<Instant>, now: Instant, trigger: Instant) -> Result<f64, String> {
    let start_returned = start_returned_at.ok_or("input stream start has not returned")?;
    if trigger < start_returned {
        return Err("capture trigger occurred before input stream start returned".into());
    }
    if trigger > now {
        return Err("capture trigger cannot be in the future".into());
    }
    trigger.checked_duration_since(origin)
        .map(|elapsed| elapsed.as_secs_f64())
        .ok_or_else(|| "capture trigger predates the stream clock".into())
}

/// Owns a preallocated slot until dropped; never retain it across slow disk IO.
pub struct InputChunk {
    chunk: Option<Chunk>,
    shared: Arc<Shared>,
}

impl InputChunk {
    /// Raw packet QPC in 100 ns units, only when the source is WASAPI and
    /// the timestamp passed basic validity checks. It is not a timing-quality
    /// approval and makes no claim about hardware or trigger accuracy.
    pub fn wasapi_capture_qpc_100ns(&self) -> Option<u64> {
        self.wasapi_qpc_diagnostic()
            .and_then(WasapiQpcDiagnostic::capture_qpc_100ns)
    }

    /// The unmodified capture and callback timestamps and the first failed
    /// basic check, even if the validated capture timestamp is unavailable.
    /// ASIO does not expose its unrelated timestamp through this API.
    pub fn wasapi_qpc_diagnostic(&self) -> Option<WasapiQpcDiagnostic> {
        self.chunk.as_ref().and_then(|chunk| chunk.wasapi_qpc_diagnostic)
    }

    pub fn as_audio_block(&self) -> AudioBlock<'_> {
        let chunk = self.chunk.as_ref().expect("live input chunk");
        AudioBlock {
            sample_start: chunk.sample_start,
            data: &chunk.samples[..chunk.length],
            callback_monotonic_seconds: chunk.callback_time,
            capture_delay_seconds: chunk.capture_delay,
            // CPAL's timestamp delta is mapped using a separately sampled
            // Instant. Scheduling delay is not yet bounded, even for WASAPI.
            capture_clock_verified: false,
            input_overflow: false,
        }
    }
}

impl Drop for InputChunk {
    fn drop(&mut self) {
        if let Some(chunk) = self.chunk.take() {
            let _ = self.shared.free.push(chunk);
        }
    }
}

#[derive(Debug, Clone)]
pub struct StopReport {
    /// The application's accepted PCM prefix is stable and can be drained.
    pub quiescent: bool,
    /// The native driver was closed and its callbacks retired.
    pub native_closed: bool,
    // A caller's wait budget can expire while the original teardown is still
    // in progress. Only its completed result can qualify the recording.
    pending: bool,
    pub backend_faults: u32,
    pub fault: Option<InputFault>,
    pub pause_error: Option<String>,
    pub diagnostic: Option<cpal::capture_integrity::CaptureDiagnostic>,
}

impl StopReport {
    pub fn clean(&self) -> bool {
        self.quiescent
            && self.native_closed
            && self.backend_faults == 0
            && self.fault.is_none()
            && self.pause_error.is_none()
    }

    pub(crate) fn capture_failed(&self) -> bool {
        self.backend_faults != 0 || self.fault.is_some() || (!self.pending && !self.clean())
    }
}

pub struct InputStream {
    stream: Option<NativeInputStream>,
    shared: Arc<Shared>,
    // Raw chunks keep the sample pool alive independently of the driver.
    process_lease: Option<Arc<AudioProcessLease>>,
    started: bool,
    start_returned_at: Option<Instant>,
    start_attempted: bool,
    // A native-close/app-callback contradiction cannot be cleared by a later
    // quiet observation; only the original native fence could establish it.
    retirement_close_invalid: bool,
    stop_report: Option<StopReport>,
    stop_wait: Option<StopWait>,
}

/// A non-owning view of one input pool. Upgrading it is temporary; retaining
/// this handle does not keep the device or its sample buffers alive.
#[derive(Clone)]
pub(crate) struct InputCursorObserver {
    shared: Weak<Shared>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct InputCursorObservation {
    pub(crate) cursor: u64,
    pub(crate) observation_begin: Instant,
    pub(crate) observation_end: Instant,
    pub(crate) monotonic_seconds: f64,
}

impl InputCursorObserver {
    pub(crate) fn observe(&self) -> Option<InputCursorObservation> {
        let shared = self.shared.upgrade()?;
        let ready = || {
            shared.started_capture.load(Ordering::Acquire)
                && !shared.stop_requested.load(Ordering::SeqCst)
                && shared.fault.load(Ordering::Acquire) == 0
                && shared.backend_faults() == 0
        };
        if !ready() {
            return None;
        }
        let observation_begin = Instant::now();
        let cursor = shared.next_sample.load(Ordering::Acquire);
        let observation_end = Instant::now();
        if !ready() {
            return None;
        }
        let monotonic_seconds = observation_end
            .checked_duration_since(shared.origin)?
            .as_secs_f64();
        Some(InputCursorObservation {
            cursor,
            observation_begin,
            observation_end,
            monotonic_seconds,
        })
    }
}

pub(crate) struct AsioMonitorRequest {
    pub(crate) route: OutputRoute,
    pub(crate) receiver: LiveMonitorReceiver,
    pub(crate) control: LiveMonitorControl,
}

struct OpenedInput {
    shared: Arc<Shared>,
    monitor_error: Option<String>,
}

enum NativeInputStream {
    Wasapi(cpal::Stream),
    Asio(asio_owner::OwnedStream),
    Dyblue(DyblueStream),
}

impl NativeInputStream {
    fn play(&mut self) -> Result<(), String> {
        match self {
            Self::Wasapi(stream) => stream.play().map_err(|error| error.to_string()),
            Self::Asio(stream) => stream.play(),
            Self::Dyblue(stream) => stream.start(),
        }
    }
}

enum StopWait {
    Native(NativeStopWait),
    Dyblue(Receiver<DyblueTeardownReport>),
}

struct NativeStopWait {
    receiver: NativeStopReceiver,
    complete: bool,
    native_retained: bool,
    pause_error: Option<String>,
    handle: Option<cpal::capture_integrity::CaptureIntegrityHandle>,
}

enum StopReceiver {
    Native(NativeStopReceiver),
    Dyblue(Receiver<DyblueTeardownReport>),
}

enum NativeStopReceiver {
    Wasapi(Receiver<Option<String>>),
    Asio(Receiver<Result<(), String>>),
}

/// On spawn failure retain the resource on the caller, rather than dropping a
/// potentially blocking driver object as part of the rejected closure.
fn launch_teardown<R, T, F, S>(resource: R, teardown: F, spawn: S)
    -> Result<Receiver<T>, (R, std::io::Error)>
where
    R: Send + 'static,
    T: Send + 'static,
    F: FnOnce(R) -> T + Send + 'static,
    S: FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
{
    let held = Arc::new(Mutex::new(Some(resource)));
    let worker_held = Arc::clone(&held);
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let task: Box<dyn FnOnce() + Send> = Box::new(move || {
        let resource = worker_held.lock().unwrap_or_else(|error| error.into_inner())
            .take().expect("teardown resource is available");
        let _ = sender.send(teardown(resource));
    });
    match spawn(task) {
        Ok(()) => Ok(receiver),
        Err(error) => {
            let resource = held.lock().unwrap_or_else(|error| error.into_inner())
                .take().expect("failed spawn did not consume teardown resource");
            Err((resource, error))
        }
    }
}

impl StopWait {
    fn new(receiver: StopReceiver, handle: Option<cpal::capture_integrity::CaptureIntegrityHandle>) -> Self {
        match receiver {
            StopReceiver::Native(receiver) => Self::Native(NativeStopWait {
                receiver, complete: false, native_retained: false, pause_error: None, handle,
            }),
            StopReceiver::Dyblue(receiver) => Self::Dyblue(receiver),
        }
    }

    fn native_retained(&self) -> bool {
        matches!(self, Self::Native(wait) if wait.native_retained)
    }

    /// Returns (quiescent, pause/error text, terminal failure). A timeout is
    /// intentionally not terminal: the same receiver remains valid for retry.
    fn wait(&mut self, timeout: Duration) -> (bool, Option<String>, bool) {
        match self {
            Self::Native(wait) => wait.wait(timeout),
            Self::Dyblue(receiver) => match receiver.recv_timeout(timeout) {
                Ok(report) if report.reader_joined && report.sockets_closed && report.callback_quiescent =>
                    (true, report.error, false),
                Ok(report) => (false, report.error.or_else(|| Some("dyblue 采集未确认关闭".into())), true),
                Err(RecvTimeoutError::Timeout) => (false, Some("dyblue 采集仍在关闭，请稍后重试".into()), false),
                Err(RecvTimeoutError::Disconnected) => (false, Some("dyblue 关闭线程异常终止".into()), true),
            },
        }
    }
}

impl NativeStopWait {
    fn wait(&mut self, timeout: Duration) -> (bool, Option<String>, bool) {
        let start = Instant::now();
        if !self.complete {
            let result = match &self.receiver {
                NativeStopReceiver::Wasapi(receiver) => receiver.recv_timeout(timeout).map(Ok),
                NativeStopReceiver::Asio(receiver) => receiver.recv_timeout(timeout).map(|result| result.map(|()| None)),
            };
            match result {
                Ok(Ok(error)) => {
                    self.complete = true;
                    self.pause_error = error;
                }
                Ok(Err(error)) => {
                    self.complete = true;
                    self.native_retained = true;
                    self.pause_error = Some(error);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    return (false, Some("audio stream teardown timed out".into()), false);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return (
                        false,
                        Some("audio stream teardown thread terminated unexpectedly".into()),
                        true,
                    );
                }
            }
        }
        if self.native_retained {
            return (false, self.pause_error.clone(), true);
        }
        let Some(handle) = &self.handle else {
            return (
                false,
                Some("audio integrity handle is unavailable".into()),
                true,
            );
        };
        while !handle.is_quiescent() && start.elapsed() < timeout {
            std::thread::sleep(
                Duration::from_millis(1).min(timeout.saturating_sub(start.elapsed())),
            );
        }
        if !handle.is_quiescent() {
            return (
                false,
                Some("audio callbacks did not retire before timeout".into()),
                false,
            );
        }
        (true, self.pause_error.clone(), false)
    }
}

#[cfg(test)]
#[test]
fn asio_native_stop_error_never_certifies_native_release() {
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let error = "ASIO native capture stop failed".to_owned();
    sender.send(Err(error.clone())).unwrap();
    let mut wait = StopWait::new(
        StopReceiver::Native(NativeStopReceiver::Asio(receiver)),
        Some(cpal::capture_integrity::CaptureIntegrityHandle::default()),
    );
    assert_eq!(wait.wait(Duration::ZERO), (false, Some(error), true));
    assert!(wait.native_retained());
}

impl InputStream {
    pub fn open(config: &InputConfig) -> Result<Self, String> {
        Self::open_with_lease(config, AudioProcessLease::try_acquire, None, None)
            .map(|(stream, _)| stream)
    }

    pub(crate) fn open_for_recording(config: &InputConfig) -> Result<Self, String> {
        Self::open_with_lease(config, AudioProcessLease::try_acquire_capture, None, None)
            .map(|(stream, _)| stream)
    }

    /// Open one explicitly bound WASAPI stream in a resident input group.
    /// The owner retains its endpoint permit until callbacks and driver close.
    pub fn open_resident_wasapi(config: &InputConfig) -> Result<Self, String> {
        if config.host != HostKind::Wasapi {
            return Err("驻留输入组仅接收固定 WASAPI 端点".into());
        }
        Self::open_resident(config, None)
    }

    pub(crate) fn open_resident(
        config: &InputConfig,
        expected_formats: Option<Vec<String>>,
    ) -> Result<Self, String> {
        let acquire = || match config.host {
            HostKind::Wasapi => AudioProcessLease::try_acquire_wasapi_resident(&config.device_id),
            HostKind::Dyblue => AudioProcessLease::try_acquire_dyblue_resident(&config.device_id),
            HostKind::Asio => AudioProcessLease::try_acquire_capture(),
        };
        Self::open_with_lease(config, acquire, None, expected_formats).map(|(stream, _)| stream)
    }

    /// Open a same-driver duplex stream or a proven input-only fallback. A
    /// native setup error without confirmed release remains a capture error.
    pub(crate) fn open_for_recording_with_asio_monitor(
        config: &InputConfig,
        request: AsioMonitorRequest,
    ) -> Result<(Self, Option<String>), String> {
        Self::open_with_lease(config, AudioProcessLease::try_acquire_capture, Some(request), None)
    }

    fn open_with_lease(
        config: &InputConfig,
        acquire: impl FnOnce() -> Result<AudioProcessLease, AudioLeaseError>,
        monitor: Option<AsioMonitorRequest>,
        expected_formats: Option<Vec<String>>,
    ) -> Result<(Self, Option<String>), String> {
        let native_host = (config.host != HostKind::Dyblue).then(|| config.host.cpal_id()).transpose()?;
        let driver = Arc::new(acquire().map_err(|error| error.to_string())?);
        let (stream, opened) = match config.host {
            HostKind::Wasapi => {
                let host_id = native_host.expect("WASAPI host ID");
                let (stream, opened) = driver.guard_native_setup(
                    "WASAPI 打开输入流时异常终止，无法确认设备已释放",
                    || Self::build_native(config, host_id, &driver, monitor, expected_formats.as_deref()),
                )?;
                (NativeInputStream::Wasapi(stream), opened)
            }
            HostKind::Asio => {
                let host_id = native_host.expect("ASIO host ID");
                let config = config.clone();
                let open_driver = Arc::clone(&driver);
                let (stream, opened) = asio_owner::open(Arc::clone(&driver), move || {
                    Self::build_native(&config, host_id, &open_driver, monitor, expected_formats.as_deref())
                })?;
                (NativeInputStream::Asio(stream), opened)
            }
            HostKind::Dyblue => {
                if monitor.is_some() {
                    return Err("dyblue 不支持 ASIO 同驱动监听".into());
                }
                if expected_formats.as_deref().is_some_and(|formats| formats != ["F32"]) {
                    return Err("原输入设备的采样格式已变化，需要重新确认绑定".into());
                }
                let shared = Arc::new(Shared::new(config)?);
                let stream = DyblueStream::open(config, Arc::clone(&shared), Arc::clone(&driver))?;
                (NativeInputStream::Dyblue(stream), OpenedInput { shared, monitor_error: None })
            }
        };
        let stream = Self {
            stream: Some(stream),
            shared: opened.shared,
            process_lease: Some(driver),
            started: false,
            start_returned_at: None,
            start_attempted: false,
            retirement_close_invalid: false,
            stop_report: None,
            stop_wait: None,
        };
        Ok((stream, opened.monitor_error))
    }

    pub(crate) fn try_share_wasapi_monitor(&self) -> Result<WasapiMonitorPermit, String> {
        self.process_lease
            .as_ref()
            .ok_or("录音输入已释放")?
            .try_share_wasapi_monitor()
            .map_err(|error| error.to_string())
    }

    fn build_native(
        config: &InputConfig,
        host_id: cpal::HostId,
        driver: &Arc<AudioProcessLease>,
        monitor: Option<AsioMonitorRequest>,
        expected_formats: Option<&[String]>,
    ) -> Result<(cpal::Stream, OpenedInput), String> {
        let mut monitor = monitor.map(|request| {
            (
                asio_monitor::AsioMonitorTarget::for_input(request.route, config),
                request.receiver,
                request.control,
            )
        });
        let host = cpal::host_from_id(host_id).map_err(|e| e.to_string())?;
        let mut selected = None;
        for candidate in host.input_devices().map_err(|e| e.to_string())? {
            let candidate_id = candidate
                .id()
                .map_err(|e| format!("cannot identify an input device: {e}"))?;
            let is_recording_input = candidate_id.to_string() == config.device_id;
            if let Some((Ok(target), _, _)) = &mut monitor {
                target.observe(&candidate, is_recording_input);
            }
            if is_recording_input {
                if selected.is_some() {
                    return Err("multiple input devices have the same ID".into());
                }
                selected = Some(candidate);
            }
        }
        let device =
            selected.ok_or_else(|| format!("input device not found: {}", config.device_id))?;
        let (receiver, control, monitor_error) = match monitor {
            Some((target, receiver, control)) => match target.and_then(|target| target.confirm()) {
                Ok(()) => (Some(receiver), Some(control), None),
                Err(error) => (None, None, Some(error)),
            },
            None => (None, None, None),
        };
        let mut matching = device
            .supported_input_configs()
            .map_err(|e| e.to_string())?
            .filter(|range| {
                range.channels() == config.channels
                    && range.min_sample_rate() <= config.sample_rate
                    && config.sample_rate <= range.max_sample_rate()
                    && format_rank(range.sample_format()).is_some()
            });
        let format = if let Some(expected) = expected_formats {
            // Verify the bound endpoint on its owning driver thread instead
            // of acquiring a separate, conflicting enumeration lease.
            let ranges: Vec<_> = matching.by_ref().collect();
            let mut formats: Vec<_> = ranges.iter().map(|range| format!("{:?}", range.sample_format())).collect();
            formats.sort_unstable();
            formats.dedup();
            if formats != expected {
                return Err("原输入设备的采样格式已变化，需要重新确认绑定".into());
            }
            ranges.into_iter().min_by_key(|range| format_rank(range.sample_format()).unwrap())
        } else {
            matching.min_by_key(|range| format_rank(range.sample_format()).unwrap())
        }
            .ok_or("requested sample rate and channel count are unsupported")?;
        let format = format.sample_format();
        let stream_config = cpal::StreamConfig {
            channels: config.channels,
            sample_rate: config.sample_rate,
            buffer_size: cpal::BufferSize::Default,
        };
        let mut shared = Shared::new(config)?;
        if format.is_int() || format.is_uint() {
            // Normalized integer PCM reaches -1 exactly, with a positive
            // ceiling one code below +1 before rounding to f32.
            shared.positive_full_scale = (1.0 - 2.0_f64.powi(1 - format.bits_per_sample() as i32)) as f32;
        }
        let shared = Arc::new(shared);
        let stream = match format {
            SampleFormat::F32 => build::<f32>(&device, stream_config, shared.clone(), driver, receiver),
            SampleFormat::I16 => build::<i16>(&device, stream_config, shared.clone(), driver, receiver),
            SampleFormat::I24 => build::<cpal::I24>(&device, stream_config, shared.clone(), driver, receiver),
            SampleFormat::I32 => build::<i32>(&device, stream_config, shared.clone(), driver, receiver),
            SampleFormat::U8 => build::<u8>(&device, stream_config, shared.clone(), driver, receiver),
            SampleFormat::U16 => build::<u16>(&device, stream_config, shared.clone(), driver, receiver),
            SampleFormat::U24 => build::<cpal::U24>(&device, stream_config, shared.clone(), driver, receiver),
            SampleFormat::U32 => build::<u32>(&device, stream_config, shared.clone(), driver, receiver),
            SampleFormat::I8 => build::<i8>(&device, stream_config, shared.clone(), driver, receiver),
            SampleFormat::F64 => build::<f64>(&device, stream_config, shared.clone(), driver, receiver),
            _ => return Err(format!("unsupported input sample format: {format:?}")),
        }?;
        if let Some(integrity) = stream.capture_integrity_handle() {
            shared
                .integrity
                .set(integrity)
                .map_err(|_| "input-integrity handle already installed")?;
        } else if config.host == HostKind::Wasapi {
            return Err("audio input backend lacks an input-integrity handle".into());
        }
        // Leave even a refused ASIO stream in the owner's hands so it can
        // explicitly close or quarantine native buffers before returning.
        let monitor_error = match (stream.as_inner(), control) {
            #[cfg(feature = "asio")]
            (cpal::platform::StreamInner::Asio(stream), Some(control)) => {
                if stream.capture_startup_error().is_none() {
                    if let Some(failure) = stream.duplex_monitor_fault_handle() {
                        control.bind_native_failure(failure);
                    }
                }
                stream.duplex_monitor_error().map(str::to_owned).or(monitor_error)
            }
            _ => monitor_error,
        };
        Ok((
            stream,
            OpenedInput {
                shared,
                monitor_error,
            },
        ))
    }

    pub fn start(&mut self) -> Result<(), String> {
        self.start_with(|stream| stream.as_mut().ok_or("stream is closed")?.play())
    }

    fn start_with(
        &mut self,
        play: impl FnOnce(&mut Option<NativeInputStream>) -> Result<(), String>,
    ) -> Result<(), String> {
        if self.start_attempted {
            return Err("a stopped stream cannot be restarted".into());
        }
        self.start_attempted = true;
        if self.fault().is_some() || self.backend_faults() != 0 {
            return Err("audio backend faulted before capture start".into());
        }
        self.shared
            .last_callback_ns
            .store(elapsed_ns(self.shared.origin), Ordering::Release);
        self.shared.started_capture.store(true, Ordering::Release);
        if let Err(error) = play(&mut self.stream) {
            self.shared.started_capture.store(false, Ordering::Release);
            self.shared.fail(InputFault::DeviceError);
            return Err(error);
        }
        self.started = true;
        // CPAL play may enqueue asynchronous device work. This only marks the
        // API returning, not the time when the first sample became available.
        self.start_returned_at = Some(Instant::now());
        Ok(())
    }

    pub fn monotonic_seconds(&self) -> f64 {
        self.shared.origin.elapsed().as_secs_f64()
    }

    pub(crate) fn stream_clock_origin(&self) -> Instant {
        self.shared.origin
    }

    pub(crate) fn can_arm_fresh_source(&self) -> bool {
        !self.start_attempted && self.accepted_through() == 0
            && self.fault().is_none() && self.backend_faults() == 0
    }

    /// A failed `play` may already have accepted a callback. This check is
    /// intentionally stricter than `started == false` and does not infer
    /// native driver silence from the absence of an application start.
    pub(crate) fn never_started_and_empty(&self) -> bool {
        !self.start_attempted
            && !self.started
            && !self.shared.started_capture.load(Ordering::Acquire)
            && self.accepted_through() == 0
            && self.queued_blocks() == 0
    }

    /// Seal the application gate before waiting for native teardown. The
    /// caller must first establish the unstarted/empty ownership invariant.
    pub(crate) fn stop_unstarted(&mut self, timeout: Duration) -> StopReport {
        self.shared.request_stop();
        self.stop(timeout)
    }

    /// Native teardown and all driver references held by this input must be
    /// gone before its owner can release the surrounding capture lease.
    pub(crate) fn closed_and_quiescent(&mut self, report: &StopReport) -> bool {
        let active = self.shared.callback_active.load(Ordering::SeqCst);
        if report.native_closed && (!report.quiescent || active != 0) {
            self.retirement_close_invalid = true;
            self.shared.fail(InputFault::InvalidCallback);
        }
        report.native_closed
            && report.quiescent
            && !self.retirement_close_invalid
            && self.stream.is_none()
            && self.stop_wait.is_none()
            && self.process_lease.is_none()
            && active == 0
    }

    pub(crate) fn retirement_close_invalid(&self) -> bool {
        self.retirement_close_invalid
    }

    /// Translate an externally captured trigger into the stream clock domain.
    /// A trigger before stream start returned cannot be captured retroactively.
    /// The first real sample can still arrive later and is reported separately.
    pub fn trigger_seconds(&self, trigger: Instant) -> Result<f64, String> {
        trigger_in_stream_clock(self.shared.origin, self.start_returned_at, Instant::now(), trigger)
    }
    pub fn try_recv(&self) -> Option<InputChunk> {
        self.shared.ready.pop().map(|chunk| InputChunk {
            chunk: Some(chunk),
            shared: self.shared.clone(),
        })
    }
    /// Exclusive end of blocks accepted by the bounded application queue.
    /// Read after quiescence for a stable boundary. It does not prove WASAPI
    /// ReleaseBuffer or disk durability. It identifies the first software-
    /// queue rejection only for QueueFull, not arbitrary native driver loss.
    pub fn accepted_through(&self) -> u64 { self.shared.next_sample.load(Ordering::Acquire) }

    /// The observer is weak and cannot extend this input pool's lifetime.
    pub(crate) fn cursor_observer(&self) -> InputCursorObserver {
        InputCursorObserver { shared: Arc::downgrade(&self.shared) }
    }

    /// Includes callbacks already active when the caller began observing a
    /// stop, including a slot queued just before its accepted cursor store.
    pub(crate) fn stable_accepted_through(&self) -> Option<u64> {
        if self.shared.callback_active.load(Ordering::SeqCst) != 0 {
            return None;
        }
        let frame = self.accepted_through();
        (self.shared.callback_active.load(Ordering::SeqCst) == 0).then_some(frame)
    }

    /// Number of blocks currently held in the application input queue. While
    /// callbacks run this is a snapshot only; it is stable after quiescence.
    pub fn queued_blocks(&self) -> usize { self.shared.ready.len() }

    pub(crate) fn positive_full_scale(&self) -> f32 {
        self.shared.positive_full_scale
    }

    #[cfg(test)]
    pub(crate) fn synthetic(config: &InputConfig) -> Result<Self, String> {
        let shared = Arc::new(Shared::new(config)?);
        shared.started_capture.store(true, Ordering::Release);
        Ok(Self { stream: None, shared, process_lease:None, started: true, start_returned_at: Some(Instant::now()),
            start_attempted: true, retirement_close_invalid:false, stop_report: Some(StopReport { quiescent: true, native_closed: true, pending: false, backend_faults: 0,
                fault: None, pause_error: None, diagnostic: None }), stop_wait: None })
    }

    #[cfg(test)]
    pub(crate) fn synthetic_defer_teardown(&mut self) -> std::sync::mpsc::SyncSender<Option<String>> {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        self.stop_report = None;
        self.stop_wait = Some(StopWait::new(
            StopReceiver::Native(NativeStopReceiver::Wasapi(receiver)),
            Some(cpal::capture_integrity::CaptureIntegrityHandle::default()),
        ));
        sender
    }

    #[cfg(test)]
    pub(crate) fn synthetic_defer_asio_teardown(&mut self) -> std::sync::mpsc::SyncSender<Result<(), String>> {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        self.stop_report = None;
        self.stop_wait = Some(StopWait::new(
            StopReceiver::Native(NativeStopReceiver::Asio(receiver)),
            Some(cpal::capture_integrity::CaptureIntegrityHandle::default()),
        ));
        sender
    }

    #[cfg(test)]
    pub(crate) fn synthetic_unstarted(config: &InputConfig) -> Result<Self, String> {
        let mut input = Self::synthetic(config)?;
        input.shared.started_capture.store(false, Ordering::Release);
        input.started = false;
        input.start_attempted = false;
        input.start_returned_at = None;
        Ok(input)
    }

    #[cfg(test)]
    pub(crate) fn synthetic_start(
        &mut self,
        during_play: &[&[f32]],
        result: Result<(), String>,
    ) -> Result<(), String> {
        let shared = Arc::clone(&self.shared);
        self.start_with(move |_| {
            for block in during_play {
                shared.push(block, None);
            }
            result
        })
    }

    #[cfg(test)]
    pub(crate) fn synthetic_push(&self, data: &[f32], delay: Option<f64>) {
        self.shared.push(data, delay);
    }
    #[cfg(test)]
    pub(crate) fn synthetic_push_with_qpc(&self, data: &[f32], delay: Option<f64>, capture_nanos: u128, callback_nanos: u128) {
        self.shared.push_with_qpc(data, delay,
            diagnose_wasapi_qpc(self.shared.capture_clock_supported, capture_nanos, callback_nanos));
    }
    pub fn fault(&self) -> Option<InputFault> {
        InputFault::from_u8(self.shared.fault.load(Ordering::Acquire))
    }
    pub fn backend_faults(&self) -> u32 {
        self.shared.backend_faults()
    }

    pub fn diagnostic(&self) -> Option<cpal::capture_integrity::CaptureDiagnostic> {
        self.shared
            .integrity
            .get()
            .and_then(|handle| handle.diagnostic())
    }
    /// Checked packet prefix: WASAPI-confirmed release or validated dyblue
    /// packets accepted into the queue. ASIO returns None.
    pub fn clean_through_frames(&self) -> Option<u64> {
        self.shared.stable_clean_prefix(|| self.shared.clean_prefix())
    }
    /// Backend capability only; this does not validate any prefix or fault.
    pub(crate) fn supports_clean_prefix(&self) -> bool {
        self.shared.supports_clean_prefix(|| self.shared.clean_prefix())
    }
    /// A scheduling denial is a performance warning, not evidence of lost
    /// samples. Actual xrun and integrity faults remain terminal.
    pub fn realtime_denied(&self) -> bool {
        self.shared.realtime_denied.load(Ordering::Acquire)
            || self.shared.integrity.get().is_some_and(|handle| {
                handle.warnings() & cpal::capture_integrity::REALTIME_PRIORITY_UNAVAILABLE != 0
            })
    }

    pub fn check_timeout(&self, timeout: Duration) -> Option<InputFault> {
        // dyblue enforces its fixed absolute stall budget in the wire reader.
        if self.started && self.shared.dyblue_clean_prefix.is_none() && !timeout.is_zero() {
            let timeout_ns = u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX);
            loop {
                let last = self.shared.last_callback_ns.load(Ordering::Acquire);
                if last & TIMEOUT_FLAG != 0
                    || elapsed_ns(self.shared.origin).saturating_sub(last) < timeout_ns
                {
                    break;
                }
                if self
                    .shared
                    .last_callback_ns
                    .compare_exchange(
                        last,
                        last | TIMEOUT_FLAG,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                {
                    self.shared.fail(InputFault::InputTimeout);
                    break;
                }
            }
        }
        self.fault()
    }

    /// Request native stream shutdown and wait for data and device-event
    /// callbacks to retire. The valid queued prefix remains accessible after
    /// return, including when native teardown is still pending.
    pub fn stop(&mut self, timeout: Duration) -> StopReport {
        if let Some(report) = &self.stop_report {
            let mut report = report.clone();
            if report.native_closed {
                report.quiescent = self.shared.check_callback_quiescence(report.quiescent);
            }
            report.fault = report.fault.or_else(|| self.fault());
            report.backend_faults |= self.backend_faults();
            return report;
        }
        self.shared.request_stop();
        if self.stop_wait.is_none() {
            let Some(stream) = self.stream.take() else {
                let report = StopReport {
                    quiescent: false,
                    native_closed: false,
                    pending: false,
                    backend_faults: self.backend_faults(),
                    fault: self.fault(),
                    pause_error: Some("stream missing".into()),
                    diagnostic: self.diagnostic(),
                };
                self.stop_report = Some(report.clone());
                return report;
            };
            let handle = self.shared.integrity.get().cloned();
            let started = self.started;
            let closing = match stream {
                NativeInputStream::Asio(stream) => Ok(StopReceiver::Native(NativeStopReceiver::Asio(stream.close()))),
                NativeInputStream::Dyblue(stream) => launch_teardown(stream, DyblueStream::finish,
                    |task| std::thread::Builder::new().name("dyblue-stop".into()).spawn(task).map(|_| ()))
                    .map(StopReceiver::Dyblue)
                    .map_err(|(stream, error)| (NativeInputStream::Dyblue(stream), error)),
                NativeInputStream::Wasapi(stream) => {
                    let teardown_lease = self.process_lease.clone();
                    launch_teardown(stream,
                        move |stream| {
                            let pause_error = if started {
                                stream.pause().err().map(|e| e.to_string())
                            } else {
                                None
                            };
                            drop(stream);
                            // Retain the lease even if the caller abandons
                            // a timed-out native stream destructor.
                            drop(teardown_lease);
                            pause_error
                        },
                        |task| std::thread::Builder::new().name("cpal-stop".into())
                            .spawn(task).map(|_| ()))
                        .map(|receiver| StopReceiver::Native(NativeStopReceiver::Wasapi(receiver)))
                        .map_err(|(stream, error)| (NativeInputStream::Wasapi(stream), error))
                }
            };
            let receiver = match closing {
                Ok(receiver) => receiver,
                Err((stream, error)) => {
                    self.stream = Some(stream);
                    return StopReport {
                        quiescent: false,
                        native_closed: false,
                        pending: false,
                        backend_faults: self.backend_faults(),
                        fault: self.fault(),
                        pause_error: Some(format!("cannot start audio teardown thread: {error}")),
                        diagnostic: self.diagnostic(),
                    };
                }
            };
            if matches!(receiver, StopReceiver::Dyblue(_)) {
                // The pending sockets/reader hold their own copy until exit.
                self.process_lease = None;
            }
            self.started = false;
            self.stop_wait = Some(StopWait::new(receiver, handle));
        }
        let stop = self.stop_wait.as_mut().expect("teardown state exists");
        let (native_quiescent, mut pause_error, terminal) = stop.wait(timeout);
        let native_retained = stop.native_retained();
        let quiescent = if native_retained {
            // The ASIO owner deliberately retains the unclosed driver. The
            // hardware lease stays held, but admitted PCM can still be saved.
            self.shared.accepted_prefix_sealed()
        } else {
            self.shared.check_callback_quiescence(native_quiescent)
        };
        if native_quiescent && !quiescent && pause_error.is_none() {
            pause_error = Some("application input callbacks did not retire".into());
        }
        let report = StopReport {
            quiescent,
            native_closed: native_quiescent,
            pending: !quiescent && (!terminal || native_retained),
            backend_faults: self.backend_faults(),
            fault: self.fault(),
            pause_error,
            diagnostic: self.diagnostic(),
        };
        if quiescent || (terminal && !native_retained) {
            self.stop_wait = None;
            self.stop_report = Some(report.clone());
        }
        if quiescent && native_quiescent {
            self.process_lease = None;
        }
        report
    }

    /// Whether `stop` can still obtain a teardown result. A refused ASIO
    /// close is terminal even when the driver and its lease stay retained.
    pub(crate) fn stop_waiting(&self) -> bool {
        self.stop_report.is_none()
            && (self.stream.is_some()
                || self.stop_wait.as_ref().is_some_and(|wait| !wait.native_retained()))
    }

    pub(crate) fn application_prefix_sealed(&self) -> bool {
        self.shared.accepted_prefix_sealed()
    }
}

fn format_rank(format: SampleFormat) -> Option<u8> {
    match format {
        SampleFormat::F32 => Some(0),
        SampleFormat::F64 => Some(1),
        SampleFormat::I32 => Some(2),
        SampleFormat::I24 => Some(3),
        SampleFormat::I16 => Some(4),
        SampleFormat::U16 => Some(5),
        SampleFormat::U24 => Some(6),
        SampleFormat::U32 => Some(7),
        SampleFormat::I8 => Some(8),
        SampleFormat::U8 => Some(9),
        _ => None,
    }
}

fn build<T: SizedSample>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    shared: Arc<Shared>,
    driver: &Arc<AudioProcessLease>,
    receiver: Option<LiveMonitorReceiver>,
) -> Result<cpal::Stream, String>
where
    f64: FromSample<T>,
{
    let data_shared = shared.clone();
    let data_lease = Arc::clone(driver);
    let error_lease = Arc::clone(driver);
    let data_callback = move |data: &cpal::Data, info: &cpal::InputCallbackInfo| {
        let _lease = &data_lease;
        // Register before inspecting samples or timestamps. The native
        // backends must still serialize deliveries into this callback.
        let Some(mut guard) = data_shared.enter_callback(|| {}) else {
            return;
        };
        let Some(data) = data.as_slice::<T>() else {
            data_shared.fail(InputFault::InvalidCallback);
            guard.completed = true;
            return;
        };
        let timestamp = info.timestamp();
        let delay = timestamp
            .callback
            .checked_duration_since(timestamp.capture)
            .map(|value| value.as_secs_f64());
        let packet_qpc = diagnose_wasapi_qpc(
            data_shared.capture_clock_supported,
            timestamp.capture.as_nanos(),
            timestamp.callback.as_nanos(),
        );
        data_shared.accept_callback(data, delay, packet_qpc, || {});
        guard.completed = true;
    };
    let error_callback = move |error: cpal::Error| {
        let _lease = &error_lease;
        if error.kind() == cpal::ErrorKind::RealtimeDenied {
            shared.realtime_denied.store(true, Ordering::Release);
            return;
        }
        let fault = if error.kind() == cpal::ErrorKind::Xrun {
            InputFault::Xrun
        } else {
            InputFault::DeviceError
        };
        shared.fail(fault);
    };

    #[cfg(feature = "asio")]
    if let Some(mut receiver) = receiver {
        let cpal::platform::DeviceInner::Asio(device) = device.as_inner() else {
            return Err("录音输入缺少原生 ASIO 驱动".into());
        };
        // The native builder keeps the exact same input format and owns
        // any safe input-only downgrade. Do not reopen on an unknown state.
        return device
            .build_duplex_capture_stream_raw(
                config,
                T::FORMAT,
                data_callback,
                error_callback,
                move |output: &mut [f32]| {
                    receiver.fill(output, 1);
                },
            )
            .map(|stream| cpal::Stream::from(cpal::platform::StreamInner::Asio(stream)))
            .map_err(|error| error.to_string());
    }
    #[cfg(not(feature = "asio"))]
    let _ = receiver;

    device
        .build_input_stream_raw(config, T::FORMAT, data_callback, error_callback, None)
        .map_err(|error| error.to_string())
}

fn diagnose_wasapi_qpc(is_wasapi: bool, capture_nanos: u128, callback_nanos: u128) -> Option<WasapiQpcDiagnostic> {
    if !is_wasapi {
        return None;
    }
    let validity = if capture_nanos == 0 {
        WasapiQpcValidity::CaptureZero
    } else if capture_nanos > callback_nanos {
        WasapiQpcValidity::CaptureAfterCallback
    } else if capture_nanos % 100 != 0 {
        WasapiQpcValidity::CaptureNotOn100nsGrid
    } else if u64::try_from(capture_nanos / 100).is_err() {
        WasapiQpcValidity::CaptureOutOfRange
    } else if callback_nanos % 100 != 0 {
        WasapiQpcValidity::CallbackNotOn100nsGrid
    } else if u64::try_from(callback_nanos / 100).is_err() {
        WasapiQpcValidity::CallbackOutOfRange
    } else {
        WasapiQpcValidity::Valid
    };
    Some(WasapiQpcDiagnostic { capture_nanos, callback_nanos, validity })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_callbacks_scale_each_channel_and_fault_atomically() {
        for host in [HostKind::Wasapi, HostKind::Asio] {
            let mut config = InputConfig { host, device_id: "synthetic".into(), sample_rate: 48_000,
                channels: 2, max_callback_frames: 4, queue_capacity: 2, dyblue: None, channel_scales_v: vec![2.5, 10.0] };
            let input = InputStream::synthetic(&config).unwrap();
            input.synthetic_push(&[0.5, -0.5, -1.0, 0.25], None);
            assert_eq!(input.try_recv().unwrap().as_audio_block().data, &[1.25, -5.0, -2.5, 2.5]);
            input.synthetic_push(&[0.5, f32::NAN], None);
            assert_eq!(input.fault(), Some(InputFault::InvalidCallback));
            assert!(input.try_recv().is_none());
            assert_eq!(input.accepted_through(), 2);
            config.channel_scales_v[1] = f64::MAX;
            let input = InputStream::synthetic(&config).unwrap();
            input.synthetic_push(&[0.5, 0.5], None);
            assert_eq!(input.fault(), Some(InputFault::InvalidCallback));
            assert_eq!(input.accepted_through(), 0);
            for invalid in [vec![1.0], vec![1.0, 0.0], vec![f64::INFINITY, 1.0]] {
                config.channel_scales_v = invalid;
                assert!(config.validate_buffers().is_err());
            }
        }
    }

    #[test]
    fn dyblue_callback_prefix_only_moves_for_blocks_the_queue_accepted() {
        let config = InputConfig { host: HostKind::Dyblue, device_id: "dyblue:synthetic".into(),
            sample_rate: 51_200, channels: 1, channel_scales_v: vec![1.0; 1], max_callback_frames: 4, queue_capacity: 2, dyblue: None };
        let input = InputStream::synthetic(&config).unwrap();
        assert_eq!(input.clean_through_frames(), Some(0));
        assert!(input.shared.accept_dyblue_callback(&[0.0, 0.5]));
        assert_eq!(input.clean_through_frames(), Some(2));
        assert!(input.shared.accept_dyblue_callback(&[-0.5]));
        assert_eq!(input.clean_through_frames(), Some(3));
        assert!(!input.shared.accept_dyblue_callback(&[0.0]));
        assert_eq!(input.fault(), Some(InputFault::QueueFull));
        assert_eq!(input.accepted_through(), 3);
        assert_eq!(input.shared.clean_prefix(), Some(3));
        assert_eq!(input.clean_through_frames(), None);
    }

    #[test]
    fn cursor_observer_is_source_weak_and_rejects_a_stopped_gate() {
        let config = InputConfig {
            host: HostKind::Wasapi,
            device_id: "synthetic".into(),
            sample_rate: 48_000,
            channels: 2,
            channel_scales_v: vec![1.0; 2],
            max_callback_frames: 4,
            queue_capacity: 2,
            dyblue: None,
        };
        let input = InputStream::synthetic(&config).unwrap();
        let observer = input.cursor_observer();
        assert_eq!(observer.observe().unwrap().cursor, 0);
        input.synthetic_push(&[0.25, -0.25, 0.5, -0.5], None);
        let first = observer.observe().unwrap();
        assert_eq!(first.cursor, 2);
        assert!(first.monotonic_seconds >= 0.0);
        assert!(first.observation_begin <= first.observation_end);
        assert!(first.observation_end <= Instant::now());
        input.shared.stop_requested.store(true, Ordering::SeqCst);
        assert!(observer.observe().is_none());
        drop(input);
        assert!(observer.observe().is_none());
    }

    #[test]
    fn retained_chunk_preserves_samples_after_the_input_releases_its_driver() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let name = format!(r"Local\JingChen.Acoustic.InputPool.Test.{}.{nonce}", std::process::id());
        let mut input = InputStream::synthetic(&InputConfig {
            host: HostKind::Wasapi,
            device_id: "synthetic".into(),
            sample_rate: 48_000,
            channels: 1,
            channel_scales_v: vec![1.0; 1],
            max_callback_frames: 4,
            queue_capacity: 2,
            dyblue: None,
        }).unwrap();
        input.process_lease = Some(Arc::new(AudioProcessLease::try_acquire_named(&name).unwrap()));
        input.synthetic_push(&[0.25, -0.5], None);
        let chunk = input.try_recv().unwrap();
        assert!(AudioProcessLease::try_acquire_named(&name).is_err());
        drop(input);
        let _replacement = AudioProcessLease::try_acquire_named(&name).unwrap();
        assert_eq!(chunk.as_audio_block().data, &[0.25, -0.5]);
    }

    fn shared() -> Arc<Shared> {
        let shared = Arc::new(
            Shared::new(&InputConfig {
                host: HostKind::Wasapi,
                device_id: "test".into(),
                sample_rate: 48_000,
                channels: 2,
                channel_scales_v: vec![1.0; 2],
                max_callback_frames: 4,
                queue_capacity: 2,
                dyblue: None,
            })
            .unwrap(),
        );
        shared.started_capture.store(true, Ordering::Release);
        shared
    }

    #[test]
    fn native_samples_are_converted_into_ordered_interleaved_float_frames() {
        let shared = shared();
        shared.push(&[i16::MIN, 0, i16::MAX, 0], Some(0.01));
        let chunk = InputChunk {
            chunk: shared.ready.pop(),
            shared: shared.clone(),
        };
        let block = chunk.as_audio_block();
        assert_eq!(block.sample_start, 0);
        assert_eq!(block.capture_delay_seconds, Some(0.01));
        assert_eq!(block.data[0], -1.0);
        assert_eq!(block.data[1], 0.0);
        assert!(block.data[2] > 0.99 && block.data[2] < 1.0);
        drop(chunk);
        assert_eq!(shared.free.len(), 2);
        shared.push(&[1.0_f32, 2.0], Some(0.02));
        assert_eq!(shared.ready.pop().unwrap().sample_start, 2);
    }

    #[test]
    fn bounded_queue_full_is_explicit_and_preserves_previous_blocks() {
        let shared = shared();
        shared.push(&[1.0_f32; 4], Some(0.0));
        shared.push(&[2.0_f32; 4], Some(0.0));
        shared.push(&[3.0_f32; 4], Some(0.0));
        assert_eq!(
            InputFault::from_u8(shared.fault.load(Ordering::Acquire)),
            Some(InputFault::QueueFull)
        );
        let first = shared.ready.pop().unwrap();
        let second = shared.ready.pop().unwrap();
        assert_eq!((first.sample_start, second.sample_start), (0, 2));
        assert_eq!(&first.samples[..first.length], &[1.0; 4]);
        assert_eq!(&second.samples[..second.length], &[2.0; 4]);
        assert_eq!(shared.next_sample.load(Ordering::Acquire), 4);
    }

    #[test]
    fn concurrent_callback_blocks_cutoff_even_before_the_conflict_fault_is_written() {
        let shared = shared();
        shared.push(&[0.0_f32, 0.0], Some(0.0));
        let (first_entered_tx, first_entered_rx) = std::sync::mpsc::channel();
        let (first_release_tx, first_release_rx) = std::sync::mpsc::channel();
        let first_shared = Arc::clone(&shared);
        let first = std::thread::spawn(move || first_shared.push_with_hooks(&[1.0_f32, 1.0], None, None,
            || { first_entered_tx.send(()).unwrap(); let _ = first_release_rx.recv_timeout(Duration::from_secs(3)); },
            || {}, || {}));
        first_entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let (second_entered_tx, second_entered_rx) = std::sync::mpsc::channel();
        let (second_release_tx, second_release_rx) = std::sync::mpsc::channel();
        let second_shared = Arc::clone(&shared);
        let second = std::thread::spawn(move || second_shared.push_with_hooks(&[9.0_f32, 9.0], None, None,
            || {}, || {}, || { second_entered_tx.send(()).unwrap(); let _ = second_release_rx.recv_timeout(Duration::from_secs(3)); }));
        second_entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(shared.callback_active.load(Ordering::SeqCst), 2);
        assert_eq!(InputFault::from_u8(shared.fault.load(Ordering::Acquire)), None);
        assert_eq!(shared.stable_clean_prefix(|| Some(123)), None);
        second_release_tx.send(()).unwrap();
        second.join().unwrap();
        first_release_tx.send(()).unwrap();
        first.join().unwrap();
        assert_eq!(shared.callback_active.load(Ordering::SeqCst), 0);
        assert_eq!(InputFault::from_u8(shared.fault.load(Ordering::Acquire)), Some(InputFault::ConcurrentCallback));
        assert_eq!(shared.next_sample.load(Ordering::Acquire), 1);
        let first = shared.ready.pop().unwrap();
        assert_eq!((first.sample_start, first.length), (0, 2));
        assert_eq!(&first.samples[..first.length], &[0.0, 0.0]);
        assert!(shared.ready.is_empty());
        shared.push(&[2.0_f32, 2.0], None);
        assert!(shared.ready.is_empty());
        assert_eq!(shared.stable_clean_prefix(|| Some(123)), None);
    }

    #[test]
    fn concurrent_fault_after_last_data_check_never_creates_duplicate_sample_numbers() {
        let shared = shared();
        shared.push(&[0.0_f32, 0.0], Some(0.0));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let first_shared = Arc::clone(&shared);
        let first = std::thread::spawn(move || first_shared.push_with_hooks(&[1.0_f32, 1.0], None, None,
            || {}, || { entered_tx.send(()).unwrap(); let _ = release_rx.recv_timeout(Duration::from_secs(3)); }, || {}));
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        shared.push(&[9.0_f32, 9.0], None);
        assert_eq!(InputFault::from_u8(shared.fault.load(Ordering::Acquire)), Some(InputFault::ConcurrentCallback));
        release_tx.send(()).unwrap();
        first.join().unwrap();
        let prior = shared.ready.pop().unwrap();
        let accepted = shared.ready.pop().unwrap();
        assert_eq!((prior.sample_start, accepted.sample_start), (0, 1));
        assert_eq!(&accepted.samples[..accepted.length], &[1.0, 1.0]);
        assert_eq!(shared.next_sample.load(Ordering::Acquire), 2);
        assert!(shared.ready.is_empty());
        assert_eq!(shared.stable_clean_prefix(|| Some(2)), None);
    }

    #[test]
    fn clean_prefix_rechecks_activity_and_fault_after_native_read() {
        let shared = shared();
        assert_eq!(shared.stable_clean_prefix(|| Some(42)), Some(42));
        let mut in_flight = None;
        let prefix = shared.stable_clean_prefix(|| {
            in_flight = shared.enter_callback(|| {});
            Some(42)
        });
        assert_eq!(prefix, None);
        let mut guard = in_flight.take().unwrap();
        guard.completed = true;
        drop(guard);
        assert_eq!(shared.stable_clean_prefix(|| Some(42)), Some(42));
        assert_eq!(shared.stable_clean_prefix(|| {
            shared.fail(InputFault::DeviceError);
            Some(42)
        }), None);
    }

    #[test]
    fn prefix_capability_is_not_a_runtime_frame_certificate() {
        let shared = shared();
        let mut guard = shared.enter_callback(|| {}).unwrap();
        assert!(shared.supports_clean_prefix(|| Some(42)));
        assert_eq!(shared.stable_clean_prefix(|| Some(42)), None);
        assert!(!shared.supports_clean_prefix(|| None));
        guard.completed = true;
        drop(guard);
        assert_eq!(shared.stable_clean_prefix(|| Some(42)), Some(42));
        shared.fail(InputFault::DeviceError);
        assert!(shared.supports_clean_prefix(|| Some(42)));
        assert_eq!(shared.stable_clean_prefix(|| Some(42)), None);
    }

    #[test]
    fn saturated_or_panicking_callback_never_restores_a_clean_prefix() {
        let saturated = shared();
        saturated.callback_active.store(usize::MAX - 1, Ordering::SeqCst);
        saturated.push(&[1.0_f32, 1.0], None);
        assert_eq!(saturated.callback_active.load(Ordering::SeqCst), usize::MAX);
        let guard = CallbackGuard { shared:&saturated, completed:true };
        drop(guard);
        assert_eq!(saturated.callback_active.load(Ordering::SeqCst), usize::MAX);
        assert_eq!(saturated.stable_clean_prefix(|| Some(42)), None);
        assert_eq!(InputFault::from_u8(saturated.fault.load(Ordering::Acquire)), Some(InputFault::ConcurrentCallback));

        let panicked = shared();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            panicked.push_with_hooks(&[1.0_f32, 1.0], None, None, || panic!("injected callback panic"), || {}, || {});
        }));
        assert!(result.is_err());
        assert_eq!(panicked.callback_active.load(Ordering::SeqCst), 0);
        assert_eq!(InputFault::from_u8(panicked.fault.load(Ordering::Acquire)), Some(InputFault::InvalidCallback));
        assert_eq!(panicked.stable_clean_prefix(|| Some(42)), None);
    }

    #[test]
    fn non_wasapi_host_with_clean_prefix_supports_and_verifies_prefix() {
        let config = InputConfig {
            dyblue: None,
            host: HostKind::Asio,
            device_id: "asio-test".into(),
            sample_rate: 48_000,
            channels: 2,
            channel_scales_v: vec![1.0; 2],
            max_callback_frames: 4,
            queue_capacity: 2,
        };
        let shared = Shared::new(&config).unwrap();
        assert!(!shared.capture_clock_supported);
        assert!(!shared.supports_clean_prefix(|| None));
        assert!(shared.supports_clean_prefix(|| Some(0)));
        assert_eq!(shared.stable_clean_prefix(|| Some(64)), Some(64));
        shared.fail(InputFault::DeviceError);
        assert_eq!(shared.stable_clean_prefix(|| Some(64)), None);
    }

    #[test]
    fn cached_stop_does_not_claim_quiescence_while_application_callback_is_active() {
        let config = InputConfig { host:HostKind::Wasapi, device_id:"synthetic".into(), sample_rate:48_000,
            channels:2, channel_scales_v: vec![1.0; 2], max_callback_frames:4, queue_capacity:2, dyblue:None };
        let mut stream = InputStream::synthetic(&config).unwrap();
        let shared = Arc::clone(&stream.shared);
        let mut guard = shared.enter_callback(|| {}).unwrap();
        let first = stream.stop(Duration::ZERO);
        assert!(!first.quiescent);
        assert_eq!(first.fault, Some(InputFault::InvalidCallback));
        guard.completed = true;
        drop(guard);
        let second = stream.stop(Duration::ZERO);
        assert!(second.quiescent);
        assert_eq!(second.fault, Some(InputFault::InvalidCallback));
        assert!(!second.clean());
    }

    #[test]
    fn prestart_native_close_contradiction_stays_unconfirmed_after_callback_exits() {
        let config = InputConfig { host:HostKind::Wasapi, device_id:"synthetic".into(), sample_rate:48_000,
            channels:2, channel_scales_v: vec![1.0; 2], max_callback_frames:4, queue_capacity:2, dyblue:None };
        let mut stream = InputStream::synthetic_unstarted(&config).unwrap();
        let shared = Arc::clone(&stream.shared);
        let mut guard = shared.enter_callback(|| {}).unwrap();
        let first = stream.stop_unstarted(Duration::ZERO);
        assert!(first.native_closed && !first.quiescent);
        assert!(!stream.closed_and_quiescent(&first));
        assert!(stream.retirement_close_invalid());
        guard.completed = true;
        drop(guard);
        let second = stream.stop_unstarted(Duration::ZERO);
        assert!(second.native_closed && second.quiescent);
        assert!(!stream.closed_and_quiescent(&second));
        assert!(stream.retirement_close_invalid());
    }

    #[test]
    fn callback_and_pool_limits_are_checked_without_allocating_the_pool() {
        let mut config = InputConfig { host:HostKind::Wasapi, device_id:"test".into(), sample_rate:48_000,
            channels:1, channel_scales_v: vec![1.0; 1], max_callback_frames:MAX_PREALLOCATED_CALLBACK_BYTES / 4, queue_capacity:2, dyblue:None };
        assert_eq!(input_buffer_sample_count(&config).unwrap() * 4, MAX_PREALLOCATED_CALLBACK_BYTES);
        config.max_callback_frames += 1;
        assert!(input_buffer_sample_count(&config).unwrap_err().contains("4 MiB"));
        config.max_callback_frames -= 1;
        config.queue_capacity = 128;
        assert_eq!(input_buffer_sample_count(&config).unwrap() * 4 * config.queue_capacity, MAX_INPUT_POOL_BYTES);
        config.queue_capacity = 129;
        assert!(input_buffer_sample_count(&config).unwrap_err().contains("512 MiB"));
        config.channels = 2;
        config.channel_scales_v = vec![1.0; 2];
        config.max_callback_frames = usize::MAX;
        assert!(input_buffer_sample_count(&config).is_err());
    }

    #[test]
    fn oversized_actual_callback_faults_without_truncating_prior_queue() {
        let config = InputConfig { host:HostKind::Wasapi, device_id:"test".into(), sample_rate:48_000,
            channels:1, channel_scales_v: vec![1.0; 1], max_callback_frames:MAX_PREALLOCATED_CALLBACK_BYTES / 4, queue_capacity:2, dyblue:None };
        let shared = Arc::new(Shared::new(&config).unwrap());
        shared.started_capture.store(true, Ordering::Release);
        shared.push(&[1.0_f32, 2.0], Some(0.01));
        let oversized = vec![7.0_f32; config.max_callback_frames + 1];
        shared.push(&oversized, Some(0.01));
        assert_eq!(InputFault::from_u8(shared.fault.load(Ordering::Acquire)), Some(InputFault::CallbackTooLarge));
        assert_eq!(shared.next_sample.load(Ordering::Acquire), 2);
        let first = shared.ready.pop().unwrap();
        assert_eq!(first.sample_start, 0);
        assert_eq!(&first.samples[..first.length], &[1.0, 2.0]);
        assert!(shared.ready.is_empty());
        shared.push(&[3.0_f32], None);
        assert!(shared.ready.is_empty());
    }

    #[test]
    fn invalid_callback_and_backend_error_are_terminal() {
        let shared = shared();
        shared.push(&[1.0_f32], Some(0.0));
        assert_eq!(
            InputFault::from_u8(shared.fault.load(Ordering::Acquire)),
            Some(InputFault::InvalidCallback)
        );
        shared.push(&[2.0_f32; 4], Some(0.0));
        assert!(shared.ready.is_empty());
    }

    #[test]
    fn float64_is_preferred_to_16_bit_integer() {
        assert!(format_rank(SampleFormat::F64) < format_rank(SampleFormat::I16));
    }

    #[test]
    fn callbacks_are_not_accepted_before_explicit_start() {
        let shared = shared();
        shared.started_capture.store(false, Ordering::Release);
        shared.push(&[1.0_f32; 4], Some(0.0));
        assert!(shared.ready.is_empty());
        assert_eq!(shared.next_sample.load(Ordering::Acquire), 0);
        shared.started_capture.store(true, Ordering::Release);
        shared.push(&[2.0_f32; 4], Some(0.0));
        assert_eq!(shared.ready.pop().unwrap().sample_start, 0);
    }

    #[test]
    fn asio_synthesized_timestamp_never_claims_a_trusted_capture_clock() {
        let mut config = InputConfig { host:HostKind::Asio, device_id:"test".into(), sample_rate:48_000,
            channels:2, channel_scales_v: vec![1.0; 2], max_callback_frames:4, queue_capacity:2, dyblue:None };
        let shared = Arc::new(Shared::new(&config).unwrap());
        shared.started_capture.store(true, Ordering::Release);
        shared.push(&[1.0_f32; 4], Some(0.01));
        let chunk = InputChunk { chunk:shared.ready.pop(), shared:shared.clone() };
        assert_eq!(chunk.as_audio_block().capture_delay_seconds,None);
        config.host = HostKind::Wasapi;
        let wasapi = Arc::new(Shared::new(&config).unwrap());
        wasapi.started_capture.store(true, Ordering::Release);
        wasapi.push(&[1.0_f32; 4], Some(0.01));
        let chunk = InputChunk { chunk:wasapi.ready.pop(), shared:wasapi.clone() };
        assert_eq!(chunk.as_audio_block().capture_delay_seconds,Some(0.01));
    }

    #[test]
    fn raw_wasapi_packet_qpc_is_checked_and_asio_never_exposes_it() {
        let overflow = (u64::MAX as u128 + 1) * 100;
        let cases = [
            (123_400, 124_000, WasapiQpcValidity::Valid, Some(1234)),
            (0, 124_000, WasapiQpcValidity::CaptureZero, None),
            (124_000, 123_400, WasapiQpcValidity::CaptureAfterCallback, None),
            (123_401, 124_000, WasapiQpcValidity::CaptureNotOn100nsGrid, None),
            (overflow, overflow, WasapiQpcValidity::CaptureOutOfRange, None),
            (123_400, 124_001, WasapiQpcValidity::CallbackNotOn100nsGrid, None),
            (123_400, overflow, WasapiQpcValidity::CallbackOutOfRange, None),
        ];
        assert_eq!(diagnose_wasapi_qpc(false, 123_400, 124_000), None);
        let shared = shared();
        for (capture, callback, validity, expected) in cases {
            let diagnostic = WasapiQpcDiagnostic { capture_nanos: capture, callback_nanos: callback, validity };
            assert_eq!(diagnose_wasapi_qpc(true, capture, callback), Some(diagnostic));
            shared.push_with_qpc(&[1.0_f32; 4], Some(0.01), Some(diagnostic));
            let chunk = InputChunk { chunk: shared.ready.pop(), shared: shared.clone() };
            assert_eq!(chunk.wasapi_qpc_diagnostic(), Some(diagnostic));
            assert_eq!(chunk.wasapi_capture_qpc_100ns(), expected);
            assert!(!chunk.as_audio_block().capture_clock_verified);
        }

        let config = InputConfig { host:HostKind::Asio, device_id:"test".into(), sample_rate:48_000,
            channels:2, channel_scales_v: vec![1.0; 2], max_callback_frames:4, queue_capacity:2, dyblue:None };
        let asio = Arc::new(Shared::new(&config).unwrap());
        asio.started_capture.store(true, Ordering::Release);
        asio.push_with_qpc(&[2.0_f32; 4], Some(0.01), diagnose_wasapi_qpc(true, 123_400, 124_000));
        let chunk = InputChunk { chunk: asio.ready.pop(), shared: asio.clone() };
        assert_eq!(chunk.wasapi_capture_qpc_100ns(), None);
        assert_eq!(chunk.wasapi_qpc_diagnostic(), None);
        assert!(!chunk.as_audio_block().capture_clock_verified);
    }

    #[test]
    fn diagnostic_does_not_relax_existing_wasapi_timestamp_validation() {
        let overflow = (u64::MAX as u128 + 1) * 100;
        let values = [0, 1, 99, 100, 101, 123_400, 124_000, overflow - 100, overflow, overflow + 1];
        for capture in values {
            for callback in values {
                let old_result = if capture == 0 || capture > callback {
                    None
                } else {
                    crate::qpc_alignment::wasapi_qpc_100ns_from_nanos(capture).ok()
                        .filter(|_| crate::qpc_alignment::wasapi_qpc_100ns_from_nanos(callback).is_ok())
                };
                let current = diagnose_wasapi_qpc(true, capture, callback).unwrap();
                assert_eq!(current.capture_qpc_100ns(), old_result, "capture={capture}, callback={callback}");
                assert_eq!((current.capture_nanos, current.callback_nanos), (capture, callback));
            }
        }
    }

    #[test]
    fn recycled_input_slots_do_not_reuse_an_old_packet_timestamp() {
        let shared = shared();
        shared.push_with_qpc(&[1.0_f32; 4], Some(0.01), diagnose_wasapi_qpc(true, 10_000, 11_000));
        shared.push_with_qpc(&[2.0_f32; 4], Some(0.01), diagnose_wasapi_qpc(true, 20_000, 21_000));
        let first = InputChunk { chunk: shared.ready.pop(), shared: shared.clone() };
        let second = InputChunk { chunk: shared.ready.pop(), shared: shared.clone() };
        assert_eq!(first.wasapi_capture_qpc_100ns(), Some(100));
        assert_eq!(second.wasapi_capture_qpc_100ns(), Some(200));
        drop(first);
        drop(second);
        shared.push_with_qpc(&[3.0_f32; 4], None, None);
        let reused = InputChunk { chunk: shared.ready.pop(), shared: shared.clone() };
        assert_eq!(reused.wasapi_capture_qpc_100ns(), None);
        assert_eq!(reused.wasapi_qpc_diagnostic(), None);
    }

    #[test]
    fn queued_triggers_preserve_the_original_clock_and_reject_invalid_times() {
        let origin = Instant::now();
        let ready = origin + Duration::from_millis(10);
        let trigger = origin + Duration::from_millis(20);
        let now = origin + Duration::from_millis(500);
        assert_eq!(trigger_in_stream_clock(origin, Some(ready), now, trigger).unwrap(), 0.02);
        assert!(trigger_in_stream_clock(origin, None, now, trigger).is_err());
        assert!(trigger_in_stream_clock(origin, Some(ready), now, origin).is_err());
        assert!(trigger_in_stream_clock(origin, Some(ready), now, now + Duration::from_millis(1)).is_err());
    }

    #[test]
    fn stop_timeout_can_be_retried_after_teardown_really_finishes() {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let mut wait = StopWait::new(
            StopReceiver::Native(NativeStopReceiver::Wasapi(receiver)),
            Some(cpal::capture_integrity::CaptureIntegrityHandle::default()),
        );
        let first = wait.wait(Duration::from_millis(1));
        assert!(!first.0);
        assert!(!first.2);
        sender.send(None).unwrap();
        let second = wait.wait(Duration::from_secs(1));
        assert!(second.0);
        assert!(second.1.is_none());
    }

    #[test]
    fn failed_teardown_spawn_retains_blocking_resource_for_retry() {
        use std::sync::mpsc;
        struct BlockingDrop { entered: mpsc::Sender<()>, release: mpsc::Receiver<()> }
        impl Drop for BlockingDrop {
            fn drop(&mut self) {
                let _ = self.entered.send(());
                let _ = self.release.recv();
            }
        }
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let resource = BlockingDrop { entered: entered_tx, release: release_rx };
        let (result_tx, result_rx) = mpsc::channel();
        let probe = std::thread::spawn(move || {
            let result = launch_teardown(resource, |resource| { drop(resource); None::<String> }, |task| {
                drop(task);
                Err(std::io::Error::other("injected spawn failure"))
            });
            let _ = result_tx.send(result);
        });
        let result = match result_rx.recv_timeout(Duration::from_secs(1)) {
            Ok(result) => result,
            Err(error) => {
                let _ = release_tx.send(());
                let _ = probe.join();
                panic!("failed spawn blocked on resource drop: {error}");
            }
        };
        probe.join().unwrap();
        let (resource, _) = match result { Err(error) => error, Ok(_) => panic!("spawn should fail") };
        assert!(entered_rx.try_recv().is_err(), "resource was dropped on failed spawn");
        let receiver = match launch_teardown(resource, |resource| { drop(resource); None::<String> }, |task| {
            std::thread::Builder::new().spawn(task).map(|_| ())
        }) { Ok(receiver) => receiver, Err(_) => panic!("retry should start") };
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(matches!(receiver.recv_timeout(Duration::from_millis(5)), Err(mpsc::RecvTimeoutError::Timeout)));
        release_tx.send(()).unwrap();
        assert!(receiver.recv_timeout(Duration::from_secs(1)).unwrap().is_none());
    }
}
