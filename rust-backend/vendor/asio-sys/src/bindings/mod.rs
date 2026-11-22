pub(crate) mod asio_import;
#[macro_use]
pub mod errors;

// On Windows (where ASIO actually runs), c_long is i32.
// On non-Windows platforms (for docs.rs and local testing), redefine c_long as i32 to match.
#[cfg(target_os = "windows")]
use std::os::raw::c_long;
use std::{
    ffi::{CStr, CString},
    os::raw::{c_char, c_double, c_void},
    ptr::null_mut,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, MutexGuard, OnceLock, Weak,
    },
    time::{Duration, Instant},
};

use num_traits::FromPrimitive;

use self::errors::{AsioError, AsioErrorWrapper, LoadDriverError};
#[cfg(not(target_os = "windows"))]
type c_long = i32;

// Bindings import
use self::asio_import as ai;

static DRIVER_RELEASE_FAILURE: OnceLock<AsioError> = OnceLock::new();

/// A release failure reported by an implicit destructor, such as the
/// temporary driver used by a device capability query.
pub fn driver_release_failure() -> Option<&'static AsioError> {
    DRIVER_RELEASE_FAILURE.get()
}

/// A handle to the ASIO API.
///
/// There should only be one instance of this type at any point in time.
#[derive(Debug, Default)]
pub struct Asio {
    // Keeps track of whether or not a driver is already loaded.
    //
    // This is necessary as ASIO only supports one `Driver` at a time.
    loaded_driver: Mutex<Weak<DriverInner>>,
}

/// A handle to a single ASIO driver.
///
/// Creating an instance of this type loads and initialises the driver.
///
/// Dropping all `Driver` instances will automatically dispose of any resources and de-initialise
/// the driver.
#[derive(Clone, Debug)]
pub struct Driver {
    inner: Arc<DriverInner>,
}

// Contains the state associated with a `Driver`.
//
// Multiple handles can refer to the same SDK driver. The exclusive owner
// can confirm release while the ASIO registry still refers to this object.
// Other callers rely on the last handle's destructor to release it.
#[derive(Debug)]
struct DriverInner {
    state: Mutex<DriverState>,
    // Input/output buffer state, shared across every `Driver` handle for this driver.
    streams: Arc<Mutex<AsioStreams>>,
    // The unique name associated with this driver.
    name: String,
}

/// All possible states of an ASIO `Driver` instance.
///
/// Mapped to the finite state machine in the ASIO SDK docs.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum DriverState {
    // SDK unload has completed and the driver can be dropped without SDK calls.
    Unloaded,
    Initialized,
    CreateUnconfirmed,
    Prepared,
    StartUnconfirmed,
    ResetUnconfirmed,
    Running,
}

/// Failures from exclusive stream preparation distinguish a rejected request
/// from an SDK call that may have left native buffers allocated.
#[derive(Debug)]
pub enum CapturePrepareError {
    Rejected(AsioError),
    NativeUnconfirmed(AsioError),
}

impl From<AsioError> for CapturePrepareError {
    fn from(error: AsioError) -> Self {
        Self::Rejected(error)
    }
}

fn guarded_driver_exit(
    state: &mut DriverState,
    release: impl FnOnce() -> Result<(), AsioError>,
) -> Result<(), AsioError> {
    // Even an SDK error may have changed native ownership. Only a
    // confirmed exit followed by SDK removal can advance past this state.
    *state = DriverState::ResetUnconfirmed;
    release()?;
    *state = DriverState::Unloaded;
    Ok(())
}

fn exit_current_asio_driver() -> Result<(), AsioError> {
    unsafe {
        asio_result!(ai::ASIOExit())?;
        ai::remove_current_driver();
    }
    Ok(())
}

/// Amount of input and output channels available.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Channels {
    pub ins: i32,
    pub outs: i32,
}

/// Hardware latency in frames for the input and output streams.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Latencies {
    pub input: i32,
    pub output: i32,
}

/// Hardware buffer size preferences and constraints.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum BufferPreference {
    Only(u32),
    Preferred(u32),
    Stepped { preferred: u32, step: u32 },
}

/// Minimum and maximum supported buffer sizes in frames.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct BufferSizeRange {
    pub min: i32,
    pub max: i32,
    pub preferred: BufferPreference,
}

/// Information provided to the BufferCallback.
#[derive(Debug)]
pub struct CallbackInfo {
    pub buffer_index: i32,
    /// System time at the start of this buffer period, in nanoseconds.
    pub system_time: u64,
    /// Device frame position at this callback, if the ASIO validity bit is set.
    pub sample_position: Option<u64>,
    /// The driver marked the system timestamp valid.
    pub system_time_valid: bool,
    /// ASIO time-info sample rate, when the driver marks it valid.
    pub sample_rate: Option<f64>,
    /// ASIO reported a sample-rate or clock-source change with this callback.
    pub configuration_changed: bool,
    pub callback_flag: u32,
}

/// Holds the pointer to the callbacks that come from cpal
struct BufferCallback(Box<dyn FnMut(&CallbackInfo) + Send>);

/// Input and Output streams.
///
/// There is only ever max one input and one output.
///
/// Only one is required.
#[derive(Debug)]
pub struct AsioStreams {
    pub input: Option<AsioStream>,
    pub output: Option<AsioStream>,
}

/// A stream to ASIO.
///
/// Contains the buffers.
#[derive(Debug)]
pub struct AsioStream {
    /// A Double buffer per channel
    pub buffer_infos: Vec<AsioBufferInfo>,
    /// Size of each buffer
    pub buffer_size: i32,
}

/// All the possible types from ASIO.
/// This is a direct copy of the ASIOSampleType
/// inside ASIO SDK.
#[derive(Debug, Clone, Copy, PartialEq, Eq, FromPrimitive)]
#[repr(C)]
pub enum AsioSampleType {
    ASIOSTInt16MSB = 0,
    ASIOSTInt24MSB = 1, // used for 20 bits as well
    ASIOSTInt32MSB = 2,
    ASIOSTFloat32MSB = 3, // IEEE 754 32 bit float
    ASIOSTFloat64MSB = 4, // IEEE 754 64 bit double float

    // these are used for 32 bit data buffer, with different alignment of the data inside
    // 32 bit PCI bus systems can be more easily used with these
    ASIOSTInt32MSB16 = 8,  // 32 bit data with 16 bit alignment
    ASIOSTInt32MSB18 = 9,  // 32 bit data with 18 bit alignment
    ASIOSTInt32MSB20 = 10, // 32 bit data with 20 bit alignment
    ASIOSTInt32MSB24 = 11, // 32 bit data with 24 bit alignment

    ASIOSTInt16LSB = 16,
    ASIOSTInt24LSB = 17, // used for 20 bits as well
    ASIOSTInt32LSB = 18,
    ASIOSTFloat32LSB = 19, // IEEE 754 32 bit float, as found on Intel x86 architecture
    ASIOSTFloat64LSB = 20, // IEEE 754 64 bit double float, as found on Intel x86 architecture

    // these are used for 32 bit data buffer, with different alignment of the data inside
    // 32 bit PCI bus systems can more easily used with these
    ASIOSTInt32LSB16 = 24, // 32 bit data with 18 bit alignment
    ASIOSTInt32LSB18 = 25, // 32 bit data with 18 bit alignment
    ASIOSTInt32LSB20 = 26, // 32 bit data with 20 bit alignment
    ASIOSTInt32LSB24 = 27, // 32 bit data with 24 bit alignment

    //	ASIO DSD format.
    ASIOSTDSDInt8LSB1 = 32, // DSD 1 bit data, 8 samples per byte. First sample in Least significant bit.
    ASIOSTDSDInt8MSB1 = 33, // DSD 1 bit data, 8 samples per byte. First sample in Most significant bit.
    ASIOSTDSDInt8NER8 = 40, // DSD 8 bit data, 1 sample per byte. No Endianness required.

    ASIOSTLastEntry,
}

/// Gives information about buffers
/// Receives pointers to buffers
#[derive(Debug, Copy, Clone)]
#[repr(C, packed(4))]
pub struct AsioBufferInfo {
    /// 0 for output 1 for input
    pub is_input: i32,
    /// Which channel. Starts at 0
    pub channel_num: i32,
    /// Pointer to each half of the double buffer.
    pub buffers: [*mut c_void; 2],
}

/// Callbacks that ASIO calls
#[repr(C, packed(4))]
struct AsioCallbacks {
    buffer_switch: extern "C" fn(double_buffer_index: c_long, direct_process: c_long) -> (),
    sample_rate_did_change: extern "C" fn(s_rate: c_double) -> (),
    asio_message: extern "C" fn(
        selector: c_long,
        value: c_long,
        message: *mut (),
        opt: *mut c_double,
    ) -> c_long,
    buffer_switch_time_info: extern "C" fn(
        params: *mut ai::ASIOTime,
        double_buffer_index: c_long,
        direct_process: c_long,
    ) -> *mut ai::ASIOTime,
}

static ASIO_CALLBACKS: AsioCallbacks = AsioCallbacks {
    buffer_switch,
    sample_rate_did_change,
    asio_message,
    buffer_switch_time_info,
};

/// All the possible types from ASIO.
/// This is a direct copy of the asioMessage selectors
/// inside ASIO SDK.
#[rustfmt::skip]
#[derive(Clone, Copy, Debug, FromPrimitive)]
#[repr(C)]
pub enum AsioMessageSelectors {
    kAsioSelectorSupported = 1, // selector in <value>, returns 1L if supported,
                                // 0 otherwise
    kAsioEngineVersion,         // returns engine (host) asio implementation version,
                                // 2 or higher
    kAsioResetRequest,          // request driver reset. if accepted, this
                                // will close the driver (ASIO_Exit() ) and
                                // re-open it again (ASIO_Init() etc). some
                                // drivers need to reconfigure for instance
                                // when the sample rate changes, or some basic
                                // changes have been made in ASIO_ControlPanel().
                                // returns 1L; note the request is merely passed
                                // to the application, there is no way to determine
                                // if it gets accepted at this time (but it usually
                                // will be).
    kAsioBufferSizeChange,      // not yet supported, will currently always return 0L.
                                // for now, use kAsioResetRequest instead.
                                // once implemented, the new buffer size is expected
                                // in <value>, and on success returns 1L
    kAsioResyncRequest,         // the driver went out of sync, such that
                                // the timestamp is no longer valid. this
                                // is a request to re-start the engine and
                                // slave devices (sequencer). returns 1 for ok,
                                // 0 if not supported.
    kAsioLatenciesChanged,      // the drivers latencies have changed. The engine
                                // will refetch the latencies.
    kAsioSupportsTimeInfo,      // if host returns true here, it will expect the
                                // callback bufferSwitchTimeInfo to be called instead
                                // of bufferSwitch
    kAsioSupportsTimeCode,      //
    kAsioMMCCommand,            // unused - value: number of commands, message points to mmc commands
    kAsioSupportsInputMonitor,  // kAsioSupportsXXX return 1 if host supports this
    kAsioSupportsInputGain,     // unused and undefined
    kAsioSupportsInputMeter,    // unused and undefined
    kAsioSupportsOutputGain,    // unused and undefined
    kAsioSupportsOutputMeter,   // unused and undefined
    kAsioOverload,              // driver detected an overload
    kAsioNumMessageSelectors,   // sentinel value equal to the number of defined selectors
}

/// Events dispatched to registered driver event callbacks.
#[derive(Clone, Copy, Debug)]
pub enum AsioDriverEvent {
    /// A message from the ASIO driver's `asioMessage` callback.
    ///
    /// `selector` identifies the message type; `value` is the raw payload passed by the driver.
    /// For [`AsioMessageSelectors::kAsioSelectorSupported`] queries, `value` is the selector being
    /// queried. Return `true` to advertise support for it, `false` to decline. For other selectors,
    /// the return value is ignored.
    Message {
        selector: AsioMessageSelectors,
        value: i32,
    },

    /// The ASIO driver reported a sample rate change.
    ///
    /// Only dispatched when the reported rate differs from the last known rate, so spurious
    /// `sampleRateDidChange` calls (e.g. on AES/EBU sync status changes where the rate has not
    /// actually changed) are suppressed.
    SampleRateChanged(f64),
}

/// A rust-usable version of the `ASIOTime` type that does not contain a binary blob for fields.
#[repr(C, packed(4))]
pub struct AsioTime {
    /// Must be `0`.
    reserved: [i32; 4],
    /// Required.
    pub time_info: AsioTimeInfo,
    /// Optional, evaluated if (time_code.flags & ktcValid).
    pub time_code: AsioTimeCode,
}

/// A rust-compatible version of the `ASIOTimeInfo` type that does not contain a binary blob for
/// fields.
#[repr(C, packed(4))]
pub struct AsioTimeInfo {
    /// Absolute speed (1. = nominal).
    pub speed: c_double,
    /// System time related to sample_position, in nanoseconds.
    ///
    /// On Windows, must be derived from timeGetTime().
    pub system_time: ai::ASIOTimeStamp,
    /// Sample position since `ASIOStart()`.
    pub sample_position: ai::ASIOSamples,
    /// Current rate, unsigned.
    pub sample_rate: AsioSampleRate,
    /// See `AsioTimeInfoFlags`.
    pub flags: i32,
    /// Must be `0`.
    reserved: [c_char; 12],
}

/// A rust-compatible version of the `ASIOTimeCode` type that does not use a binary blob for its
/// fields.
#[repr(C, packed(4))]
pub struct AsioTimeCode {
    /// Speed relation (fraction of nominal speed) optional.
    ///
    /// Set to 0. or 1. if not supported.
    pub speed: c_double,
    /// Time in samples unsigned.
    pub time_code_samples: ai::ASIOSamples,
    /// See `ASIOTimeCodeFlags`.
    pub flags: i32,
    /// Set to `0`.
    future: [c_char; 64],
}

/// A rust-compatible version of the `ASIOSampleRate` type that does not use a binary blob for its
/// fields.
pub type AsioSampleRate = f64;

// A helper type to simplify retrieval of available buffer sizes.
#[derive(Default)]
struct BufferSizes {
    min: c_long,
    max: c_long,
    pref: c_long,
    grans: c_long,
}

/// Identifies a buffer callback registered via [`Driver::add_callback`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BufferCallbackId(usize);

/// A global way to access all the callbacks.
///
/// This is required because of how ASIO calls the `buffer_switch` function with no data
/// parameters.
static BUFFER_CALLBACK: Mutex<Vec<(BufferCallbackId, BufferCallback)>> = Mutex::new(Vec::new());

// A skipped buffer or driver event can invalidate every capture sharing this
// ASIO driver. Never silently wait on the callback registries in a driver
// callback: record loss and return. Saturation remains permanently faulted.
static DISPATCH_FAULT_GENERATION: AtomicU64 = AtomicU64::new(0);
static DISPATCH_CALLBACKS_ACTIVE: AtomicUsize = AtomicUsize::new(0);
static RESET_REQUEST_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Monotonic process-wide generation of skipped ASIO callback dispatches.
pub fn dispatch_fault_generation() -> u64 {
    DISPATCH_FAULT_GENERATION.load(Ordering::Acquire)
}

/// Monotonic native RESET generation, including requests received before
/// any host callback is registered. Saturation remains permanently invalid.
pub fn reset_request_generation() -> u64 {
    RESET_REQUEST_GENERATION.load(Ordering::SeqCst)
}

/// Number of ASIO buffer/event dispatches currently in flight. A consumer
/// must wait for zero after unregistering its callbacks before final review.
pub fn dispatch_callbacks_active() -> usize {
    DISPATCH_CALLBACKS_ACTIVE.load(Ordering::Acquire)
}

/// Wait on the owner thread after a successful stop. Callback threads only
/// signal their retirement through the atomic dispatch count.
pub fn wait_for_dispatch_idle(timeout: Duration) -> bool {
    let started = Instant::now();
    while dispatch_callbacks_active() != 0 {
        if started.elapsed() >= timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    true
}

fn mark_dispatch_fault() {
    let _ = DISPATCH_FAULT_GENERATION.fetch_update(Ordering::AcqRel, Ordering::Acquire,
        |generation| Some(generation.saturating_add(1)));
}

struct DispatchGuard;
impl DispatchGuard {
    fn enter() -> Self {
        DISPATCH_CALLBACKS_ACTIVE.fetch_add(1, Ordering::AcqRel);
        Self
    }
}
impl Drop for DispatchGuard {
    fn drop(&mut self) { DISPATCH_CALLBACKS_ACTIVE.fetch_sub(1, Ordering::AcqRel); }
}

fn try_buffer_callbacks() -> Option<MutexGuard<'static, Vec<(BufferCallbackId, BufferCallback)>>> {
    match BUFFER_CALLBACK.try_lock() {
        Ok(callbacks) => Some(callbacks),
        Err(_) => { mark_dispatch_fault(); None }
    }
}

/// Used to identify when to clear buffers.
static CALLBACK_FLAG: AtomicU32 = AtomicU32::new(0);

/// Indicates that ASIOOutputReady should be called
static CALL_OUTPUT_READY: AtomicBool = AtomicBool::new(false);
static CURRENT_SAMPLE_RATE: AtomicU64 = AtomicU64::new(0);

/// Identifies a driver event callback registered via [`Driver::add_event_callback`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DriverEventCallbackId(usize);

struct DriverEventCallback(Arc<dyn Fn(AsioDriverEvent) -> bool + Send + Sync>);

/// A global registry for ASIO driver event callbacks.
static DRIVER_EVENT_CALLBACKS: Mutex<Vec<(DriverEventCallbackId, DriverEventCallback)>> =
    Mutex::new(Vec::new());

impl Asio {
    /// Initialise the ASIO API.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the name for each available driver.
    ///
    /// This is used at the start to allow the user to choose which driver they want.
    pub fn driver_names(&self) -> Vec<String> {
        // The most drivers we can take
        const MAX_DRIVERS: usize = 100;
        // Max length for divers name
        const MAX_DRIVER_NAME_LEN: usize = 32;

        // 2D array of driver names set to 0.
        let mut driver_names: [[c_char; MAX_DRIVER_NAME_LEN]; MAX_DRIVERS] =
            [[0; MAX_DRIVER_NAME_LEN]; MAX_DRIVERS];
        // Pointer to each driver name.
        let mut driver_name_ptrs: [*mut c_char; MAX_DRIVERS] = [null_mut(); MAX_DRIVERS];
        for (ptr, name) in driver_name_ptrs.iter_mut().zip(&mut driver_names[..]) {
            *ptr = (*name).as_mut_ptr();
        }

        unsafe {
            let num_drivers =
                ai::get_driver_names(driver_name_ptrs.as_mut_ptr(), MAX_DRIVERS as i32);
            (0..num_drivers)
                .map(|i| driver_name_to_utf8(&driver_names[i as usize]).to_string())
                .collect()
        }
    }

    /// If a driver has already been loaded, this will return that driver.
    ///
    /// Returns `None` if no driver is currently loaded.
    ///
    /// This can be useful to check before calling `load_driver` as ASIO only supports loading a
    /// single driver at a time.
    pub fn loaded_driver(&self) -> Option<Driver> {
        self.loaded_driver
            .lock()
            .expect("failed to acquire loaded driver lock")
            .upgrade()
            .map(|inner| Driver { inner })
    }

    /// Load a driver from the given name.
    ///
    /// Driver names compatible with this method can be produced via the `asio.driver_names()`
    /// method.
    ///
    /// NOTE: Despite many requests from users, ASIO only supports loading a single driver at a
    /// time. Calling this method while a previously loaded `Driver` instance exists will result in
    /// an error. That said, if this method is called with the name of a driver that has already
    /// been loaded, that driver will be returned successfully.
    pub fn load_driver(&self, driver_name: &str) -> Result<Driver, LoadDriverError> {
        // Hold the lock for the entire operation to prevent a TOCTOU race where two threads
        // both pass the "no driver loaded" check and then both call load_asio_driver.
        let mut loaded = self
            .loaded_driver
            .lock()
            .expect("failed to acquire loaded driver lock");
        if let Some(error) = driver_release_failure() {
            return Err(LoadDriverError::PreviousDriverReleaseFailed(error.clone()));
        }

        // Check whether or not a driver is already loaded.
        if let Some(inner) = loaded.upgrade() {
            let driver = Driver { inner };
            if driver.name() == driver_name {
                return Ok(driver);
            } else {
                return Err(LoadDriverError::DriverAlreadyExists);
            }
        }

        // Make owned CString to send to load driver
        let driver_name_cstring =
            CString::new(driver_name).map_err(|_| LoadDriverError::LoadDriverFailed)?;

        unsafe {
            match ai::load_asio_driver(driver_name_cstring.as_ptr() as *mut c_char) {
                false => Err(LoadDriverError::LoadDriverFailed),
                true => {
                    initialize_loaded_driver()?;
                    let mut rate: c_double = 0.0;
                    let _ = asio_result!(ai::get_sample_rate(&mut rate));
                    if rate > 0.0 {
                        CURRENT_SAMPLE_RATE.store(rate.to_bits(), Ordering::Release);
                    }
                    let state = Mutex::new(DriverState::Initialized);
                    let streams = Arc::new(Mutex::new(AsioStreams {
                        input: None,
                        output: None,
                    }));
                    let name = driver_name.to_string();
                    let inner = Arc::new(DriverInner {
                        name,
                        state,
                        streams,
                    });
                    *loaded = Arc::downgrade(&inner);
                    let driver = Driver { inner };
                    Ok(driver)
                }
            }
        }
    }

    /// Confirm native release on the original driver after its callbacks
    /// have retired. An error leaves the same driver handle and registry
    /// entry in the owner's custody.
    pub fn release_exclusive_driver(&self, driver: &mut Driver) -> Result<(), AsioError> {
        let mut loaded = self.loaded_driver.lock().map_err(|_| AsioError::BadMode)?;
        // Keep new loads outside the weak-reference check and SDK exit.
        if !std::ptr::eq(loaded.as_ptr(), Arc::as_ptr(&driver.inner))
            || Arc::strong_count(&driver.inner) != 1
        {
            return Err(AsioError::BadMode);
        }
        driver.inner.destroy_inner()?;
        *loaded = Weak::new();
        Ok(())
    }
}

impl BufferCallback {
    /// Calls the inner callback.
    fn run(&mut self, callback_info: &CallbackInfo) {
        let cb = &mut self.0;
        cb(callback_info);
    }
}

impl Driver {
    /// The name used to uniquely identify this driver.
    pub fn name(&self) -> &str {
        &self.inner.name
    }

    /// The shared input/output buffer state for this driver.
    pub fn streams(&self) -> Arc<Mutex<AsioStreams>> {
        self.inner.streams.clone()
    }

    /// Returns the number of input and output channels available on the driver.
    pub fn channels(&self) -> Result<Channels, AsioError> {
        let _guard = self.inner.lock_state();
        let mut ins: c_long = 0;
        let mut outs: c_long = 0;
        unsafe {
            asio_result!(ai::ASIOGetChannels(&mut ins, &mut outs))?;
        }
        Ok(Channels { ins, outs })
    }

    /// Get the input and output hardware latency in frames.
    pub fn latencies(&self) -> Result<Latencies, AsioError> {
        let _guard = self.inner.lock_state();
        let mut input_latency: c_long = 0;
        let mut output_latency: c_long = 0;
        unsafe {
            asio_result!(ai::ASIOGetLatencies(
                &mut input_latency,
                &mut output_latency
            ))?;
        }
        Ok(Latencies {
            input: input_latency,
            output: output_latency,
        })
    }

    /// Get the min and max supported buffersize of the driver.
    pub fn buffersize_range(&self) -> Result<BufferSizeRange, AsioError> {
        let _guard = self.inner.lock_state();
        let buffer_sizes = asio_get_buffer_sizes()?;
        Ok(BufferSizeRange {
            min: buffer_sizes.min,
            max: buffer_sizes.max,
            preferred: match buffer_sizes.grans {
                -1 => BufferPreference::Only(buffer_sizes.pref as u32),
                0 => BufferPreference::Preferred(buffer_sizes.pref as u32),
                granularity => BufferPreference::Stepped {
                    preferred: buffer_sizes.pref as u32,
                    step: granularity as u32,
                },
            },
        })
    }

    /// Get current sample rate of the driver.
    pub fn sample_rate(&self) -> Result<f64, AsioError> {
        let _guard = self.inner.state.lock().map_err(|_| AsioError::BadMode)?;
        let mut rate: c_double = 0.0;
        unsafe {
            asio_result!(ai::get_sample_rate(&mut rate))?;
        }
        Ok(rate)
    }

    /// Can the driver accept the given sample rate.
    pub fn can_sample_rate(&self, sample_rate: f64) -> Result<bool, AsioError> {
        let _guard = self.inner.lock_state();
        unsafe {
            match asio_result!(ai::can_sample_rate(sample_rate)) {
                Ok(()) => Ok(true),
                Err(AsioError::NoRate) => Ok(false),
                Err(err) => Err(err),
            }
        }
    }

    /// Apply and verify a rate before preparing any native buffers. Drivers
    /// that require a running buffer cycle report NoRate through this path.
    pub fn set_sample_rate_immediate(&self, sample_rate: f64) -> Result<(), AsioError> {
        if !sample_rate.is_finite() || sample_rate <= 0.0 {
            return Err(AsioError::NoRate);
        }
        let state = self.inner.lock_state();
        if *state != DriverState::Initialized {
            return Err(AsioError::BadMode);
        }
        let mut actual = 0.0;
        unsafe {
            asio_result!(ai::set_sample_rate(sample_rate))?;
            asio_result!(ai::get_sample_rate(&mut actual))?;
        }
        if !actual.is_finite() || (actual - sample_rate).abs() >= 1.0 {
            return Err(AsioError::NoRate);
        }
        CURRENT_SAMPLE_RATE.store(actual.to_bits(), Ordering::Release);
        Ok(())
    }

    /// Set the sample rate for the driver.
    pub fn set_sample_rate(&self, sample_rate: f64) -> Result<(), AsioError> {
        self.set_sample_rate_with_cycle(sample_rate, false).map_err(|error| match error {
            CapturePrepareError::Rejected(error) | CapturePrepareError::NativeUnconfirmed(error) => error,
        })
    }

    /// The legacy deferred clock cycle under exclusive capture custody. Use
    /// one silent input lane for the dummy period, then retire all its native
    /// resources before allowing the real input-only stream to be prepared.
    pub fn set_capture_fallback_rate(&self, sample_rate: f64) -> Result<(), CapturePrepareError> {
        if !sample_rate.is_finite() || sample_rate <= 0.0 {
            return Err(AsioError::NoRate.into());
        }
        self.set_sample_rate_with_cycle(sample_rate, true)
    }

    /// Honor a native RESET at a proven idle boundary. The owner must have
    /// stopped, disposed and retired every callback before calling this.
    pub fn reset_exclusive_capture(&self) -> Result<(), AsioError> {
        let mut state = self.inner.state.lock().map_err(|_| AsioError::BadMode)?;
        if *state != DriverState::Initialized || dispatch_callbacks_active() != 0 {
            return Err(AsioError::BadMode);
        }
        let name = CString::new(self.inner.name.as_str()).map_err(|_| AsioError::InvalidInput)?;
        guarded_driver_exit(&mut state, exit_current_asio_driver)?;
        unsafe {
            if !ai::load_asio_driver(name.as_ptr() as *mut c_char) {
                return Err(AsioError::NoDrivers);
            }
            initialize_loaded_driver()?;
        }
        *state = DriverState::Initialized;
        let mut rate = 0.0_f64;
        let _ = unsafe { asio_result!(ai::get_sample_rate(&mut rate)) };
        CURRENT_SAMPLE_RATE.store(rate.to_bits(), Ordering::Release);
        Ok(())
    }

    fn set_sample_rate_with_cycle(
        &self,
        sample_rate: f64,
        guarded_capture: bool,
    ) -> Result<(), CapturePrepareError> {
        let native_error = |error| if guarded_capture {
            CapturePrepareError::NativeUnconfirmed(error)
        } else {
            CapturePrepareError::Rejected(error)
        };
        let actual = {
            let state = self.inner.state.lock().map_err(|_| native_error(AsioError::BadMode))?;
            if guarded_capture && *state != DriverState::Initialized {
                return Err(native_error(AsioError::BadMode));
            }
            unsafe { asio_result!(ai::set_sample_rate(sample_rate))? };
            let mut actual: c_double = 0.0;
            unsafe { asio_result!(ai::get_sample_rate(&mut actual))? };
            actual
        };

        // Check whether the driver applied the rate immediately.
        if (actual - sample_rate).abs() < 1.0 {
            CURRENT_SAMPLE_RATE.store(actual.to_bits(), Ordering::Release);
            return Ok(());
        }

        // Some ASIO drivers (e.g. Steinberg) do not apply a rate change until after a
        // complete buffer-creation cycle (CreateBuffers -> Start -> Stop -> DisposeBuffers),
        // followed by a full driver teardown and reload.
        let mut dummy_infos = prepare_buffer_infos(guarded_capture, 1);
        let buffer_size = self.create_buffers_with_custody(&mut dummy_infos, None, guarded_capture)?;

        // Start briefly so the driver reconfigures its hardware clock.
        if guarded_capture {
            self.start_exclusive().map_err(native_error)?;
        } else {
            self.start()?;
        }

        // Wait for one full buffer to be processed: this guarantees the driver has
        // applied the rate change to the hardware clock before we stop it.
        let buffer_duration = Duration::from_secs_f64(buffer_size as f64 / sample_rate);
        std::thread::sleep(buffer_duration);

        self.stop().map_err(native_error)?;
        if guarded_capture && !wait_for_dispatch_idle(Duration::from_secs(3)) {
            return Err(native_error(AsioError::HardwareStuck));
        }
        self.dispose_buffers().map_err(native_error)?;

        // Full teardown so the driver is reset to a clean state. Some drivers
        // (e.g. Steinberg) return errors from ASIOGetChannels after DisposeBuffers
        // unless the driver is fully exited and reloaded.
        {
            let mut state = self.inner.lock_state();
            if guarded_capture {
                guarded_driver_exit(&mut state, exit_current_asio_driver)
                    .map_err(CapturePrepareError::NativeUnconfirmed)?;
            } else {
                unsafe {
                    let _ = asio_result!(ai::ASIOExit());
                    ai::remove_current_driver();
                }
            }
            std::thread::sleep(buffer_duration);

            // Safety: the name was validated as null-free when the driver was first loaded.
            let name_cstring = CString::new(self.inner.name.as_str())
                .expect("driver name already stored must not contain null bytes");
            unsafe {
                if !ai::load_asio_driver(name_cstring.as_ptr() as *mut c_char) {
                    return Err(AsioError::NoDrivers.into());
                }
                initialize_loaded_driver()?;
            }
            *state = DriverState::Initialized;

            // Set the rate again on the freshly initialized driver.
            unsafe { asio_result!(ai::set_sample_rate(sample_rate))? };

            let mut actual: c_double = 0.0;
            unsafe { asio_result!(ai::get_sample_rate(&mut actual))? };
            if (actual - sample_rate).abs() >= 1.0 {
                return Err(AsioError::NoRate.into());
            }

            CURRENT_SAMPLE_RATE.store(actual.to_bits(), Ordering::Release);
        }
        Ok(())
    }

    /// Get the current data type of the driver's input stream.
    ///
    /// This queries a single channel's type assuming all channels have the same sample type.
    pub fn input_data_type(&self) -> Result<AsioSampleType, AsioError> {
        let _guard = self.inner.lock_state();
        stream_data_type(0, true)
    }

    /// Query a specific native input channel, without assuming a common type.
    pub fn input_channel_data_type(&self, channel: u16) -> Result<AsioSampleType, AsioError> {
        let _guard = self.inner.lock_state();
        stream_data_type(i32::from(channel), true)
    }

    /// Get the current data type of the driver's output stream.
    ///
    /// This queries a single channel's type assuming all channels have the same sample type.
    pub fn output_data_type(&self) -> Result<AsioSampleType, AsioError> {
        let _guard = self.inner.lock_state();
        stream_data_type(0, false)
    }

    /// Ask ASIO to allocate the buffers and give the callback pointers.
    ///
    /// This will destroy any already allocated buffers.
    ///
    /// If buffersize is None then the preferred buffer size from ASIO is used,
    /// otherwise the desired buffersize is used if the requested size is within
    /// the range of accepted buffersizes for the device.
    fn create_buffers(
        &self,
        buffer_infos: &mut [AsioBufferInfo],
        buffer_size: Option<i32>,
    ) -> Result<c_long, AsioError> {
        self.create_buffers_with_custody(buffer_infos, buffer_size, false)
            .map_err(|error| match error {
                CapturePrepareError::Rejected(error) | CapturePrepareError::NativeUnconfirmed(error) => error,
            })
    }

    fn create_buffers_with_custody(
        &self,
        buffer_infos: &mut [AsioBufferInfo],
        buffer_size: Option<i32>,
        exclusive_capture: bool,
    ) -> Result<c_long, CapturePrepareError> {
        let num_channels = buffer_infos.len();
        let mut state = self.inner.state.lock().map_err(|_| {
            CapturePrepareError::NativeUnconfirmed(AsioError::BadMode)
        })?;
        if matches!(*state, DriverState::CreateUnconfirmed | DriverState::StartUnconfirmed | DriverState::ResetUnconfirmed) {
            return Err(CapturePrepareError::NativeUnconfirmed(AsioError::BadMode));
        }
        if exclusive_capture && *state != DriverState::Initialized {
            return Err(AsioError::BadMode.into());
        }

        // Retrieve the available buffer sizes.
        let buffer_sizes = asio_get_buffer_sizes()?;
        if buffer_sizes.pref <= 0 {
            return Err(AsioError::InvalidBufferSize.into());
        }

        let buffer_size = match buffer_size {
            Some(v) => {
                if v <= buffer_sizes.max {
                    v
                } else {
                    return Err(AsioError::InvalidBufferSize.into());
                }
            }
            None => buffer_sizes.pref,
        };

        let wants_output = !exclusive_capture || buffer_infos.iter().any(|info| info.is_input == 0);
        CALL_OUTPUT_READY.store(
            wants_output && asio_result!(unsafe { ai::ASIOOutputReady() }).is_ok(),
            Ordering::Release,
        );

        // Ensure the driver is in the `Initialized` state.
        if let DriverState::Running = *state {
            state.stop()?;
        }
        if let DriverState::Prepared = *state {
            state.dispose_buffers()?;
        }
        if exclusive_capture {
            *state = DriverState::CreateUnconfirmed;
        }
        let created = unsafe {
            asio_result!(ai::ASIOCreateBuffers(
                buffer_infos.as_mut_ptr() as *mut _,
                num_channels as i32,
                buffer_size,
                &ASIO_CALLBACKS as *const _ as *mut _,
            ))
        };
        created.map_err(|error| if exclusive_capture {
            CapturePrepareError::NativeUnconfirmed(error)
        } else {
            CapturePrepareError::Rejected(error)
        })?;
        *state = DriverState::Prepared;

        Ok(buffer_size)
    }

    /// Creates the streams.
    ///
    /// `buffer_size` sets the desired buffer_size. If None is passed in, then the
    /// default buffersize for the device is used.
    ///
    /// Both input and output streams need to be created together as a single slice of
    /// `ASIOBufferInfo`.
    fn create_streams(
        &self,
        mut input_buffer_infos: Vec<AsioBufferInfo>,
        mut output_buffer_infos: Vec<AsioBufferInfo>,
        buffer_size: Option<i32>,
    ) -> Result<AsioStreams, AsioError> {
        let (input, output) = match (
            input_buffer_infos.is_empty(),
            output_buffer_infos.is_empty(),
        ) {
            // Both stream exist.
            (false, false) => {
                // Create one continuous slice of buffers.
                let split_point = input_buffer_infos.len();
                let mut all_buffer_infos = input_buffer_infos;
                all_buffer_infos.append(&mut output_buffer_infos);
                // Create the buffers. On success, split the output and input again.
                let buffer_size = self.create_buffers(&mut all_buffer_infos, buffer_size)?;
                let output_buffer_infos = all_buffer_infos.split_off(split_point);
                let input_buffer_infos = all_buffer_infos;
                let input = Some(AsioStream {
                    buffer_infos: input_buffer_infos,
                    buffer_size,
                });
                let output = Some(AsioStream {
                    buffer_infos: output_buffer_infos,
                    buffer_size,
                });
                (input, output)
            }
            // Just input
            (false, true) => {
                let buffer_size = self.create_buffers(&mut input_buffer_infos, buffer_size)?;
                let input = Some(AsioStream {
                    buffer_infos: input_buffer_infos,
                    buffer_size,
                });
                let output = None;
                (input, output)
            }
            // Just output
            (true, false) => {
                let buffer_size = self.create_buffers(&mut output_buffer_infos, buffer_size)?;
                let input = None;
                let output = Some(AsioStream {
                    buffer_infos: output_buffer_infos,
                    buffer_size,
                });
                (input, output)
            }
            // Impossible
            (true, true) => unreachable!("Trying to create streams without preparing"),
        };
        Ok(AsioStreams { input, output })
    }

    /// Prepare the input stream.
    ///
    /// Because only the latest call to ASIOCreateBuffers is relevant this call will destroy all
    /// past active buffers and recreate them.
    ///
    /// For this reason we take the output stream if it exists.
    ///
    /// `num_channels` is the desired number of input channels.
    ///
    /// `buffer_size` sets the desired buffer_size. If None is passed in, then the
    /// default buffersize for the device is used.
    ///
    /// This returns a full AsioStreams with both input and output if output was active.
    pub fn prepare_input_stream(
        &self,
        output: Option<AsioStream>,
        num_channels: usize,
        buffer_size: Option<i32>,
    ) -> Result<AsioStreams, AsioError> {
        let input_buffer_infos = prepare_buffer_infos(true, num_channels);
        let output_buffer_infos = output.map(|output| output.buffer_infos).unwrap_or_default();
        self.create_streams(input_buffer_infos, output_buffer_infos, buffer_size)
    }

    /// Prepare the output stream.
    ///
    /// Because only the latest call to ASIOCreateBuffers is relevant this call will destroy all
    /// past active buffers and recreate them.
    ///
    /// For this reason we take the input stream if it exists.
    ///
    /// `num_channels` is the desired number of output channels.
    ///
    /// `buffer_size` sets the desired buffer_size. If None is passed in, then the
    /// default buffersize for the device is used.
    ///
    /// This returns a full AsioStreams with both input and output if input was active.
    pub fn prepare_output_stream(
        &self,
        input: Option<AsioStream>,
        num_channels: usize,
        buffer_size: Option<i32>,
    ) -> Result<AsioStreams, AsioError> {
        let input_buffer_infos = input.map(|input| input.buffer_infos).unwrap_or_default();
        let output_buffer_infos = prepare_buffer_infos(false, num_channels);
        self.create_streams(input_buffer_infos, output_buffer_infos, buffer_size)
    }

    /// Prepare an exclusive capture in one ASIOCreateBuffers call. With a mono
    /// monitor, its first output channel is allocated alongside every input.
    /// A native failure requires explicit disposal before retry or release.
    pub fn prepare_exclusive_capture(
        &self,
        input_channels: u16,
        mono_monitor: bool,
        buffer_size: i32,
    ) -> Result<AsioStreams, CapturePrepareError> {
        if input_channels == 0 || buffer_size <= 0 {
            return Err(AsioError::InvalidInput.into());
        }
        let inputs = usize::from(input_channels);
        let mut infos = prepare_buffer_infos(true, inputs);
        if mono_monitor {
            infos.extend(prepare_buffer_infos(false, 1));
        }
        let buffer_size = self.create_buffers_with_custody(&mut infos, Some(buffer_size), true)?;
        let output = mono_monitor.then(|| AsioStream {
            buffer_infos: infos.split_off(inputs),
            buffer_size,
        });
        Ok(AsioStreams {
            input: Some(AsioStream { buffer_infos: infos, buffer_size }),
            output,
        })
    }

    /// Check for a clean SDK buffer state before changing a standalone
    /// output clock. The caller must also hold the shared slots lock and
    /// external owner arbitration through preparation.
    pub fn exclusive_output_available(&self) -> Result<bool, AsioError> {
        let state = self.inner.state.lock().map_err(|_| AsioError::BadMode)?;
        Ok(*state == DriverState::Initialized)
    }

    /// Create only output buffers under exclusive native custody. A native
    /// CreateBuffers error remains unconfirmed until explicit disposal; no
    /// input stream is manufactured or replaced by this operation.
    pub fn prepare_exclusive_output(
        &self,
        output_channels: u16,
        buffer_size: i32,
    ) -> Result<AsioStreams, CapturePrepareError> {
        if output_channels == 0 || buffer_size <= 0 {
            return Err(AsioError::InvalidInput.into());
        }
        let mut infos = prepare_buffer_infos(false, usize::from(output_channels));
        let buffer_size = self.create_buffers_with_custody(&mut infos, Some(buffer_size), true)?;
        Ok(AsioStreams {
            input: None,
            output: Some(AsioStream { buffer_infos: infos, buffer_size }),
        })
    }

    /// Releases buffers allocations.
    ///
    /// This will `stop` the stream if the driver is `Running`.
    ///
    /// No-op if no buffers are allocated.
    pub fn dispose_buffers(&self) -> Result<(), AsioError> {
        self.inner.dispose_buffers_inner()
    }

    /// Starts ASIO streams playing.
    ///
    /// The driver must be in the `Prepared` state
    ///
    /// If called successfully, the driver will be in the `Running` state.
    ///
    /// No-op if already `Running`.
    pub fn start(&self) -> Result<(), AsioError> {
        let mut state = self.inner.lock_state();
        if let DriverState::Running = *state {
            return Ok(());
        }
        if matches!(*state, DriverState::CreateUnconfirmed | DriverState::StartUnconfirmed | DriverState::ResetUnconfirmed) {
            return Err(AsioError::BadMode);
        }
        unsafe {
            asio_result!(ai::ASIOStart())?;
        }
        *state = DriverState::Running;
        Ok(())
    }

    /// Start an exclusive stream. Even a failed SDK Start requires a real
    /// Stop attempt before the owner can assert that native callbacks ended.
    pub fn start_exclusive(&self) -> Result<(), AsioError> {
        let mut state = self.inner.state.lock().map_err(|_| AsioError::BadMode)?;
        if *state != DriverState::Prepared {
            return Err(AsioError::BadMode);
        }
        *state = DriverState::StartUnconfirmed;
        unsafe { asio_result!(ai::ASIOStart())?; }
        *state = DriverState::Running;
        Ok(())
    }

    /// Stops ASIO streams playing.
    ///
    /// Attempts native Stop for a running stream or an unconfirmed Start.
    ///
    /// If the state was `Running` and the stream is stopped successfully, the driver will be in
    /// the `Prepared` state.
    pub fn stop(&self) -> Result<(), AsioError> {
        self.inner.stop_inner()
    }

    /// Adds a callback to the list of active callbacks.
    ///
    /// The given function receives the index of the buffer currently ready for processing.
    ///
    /// Returns an ID uniquely associated with the given callback so that it may be removed later.
    pub fn add_callback<F>(&self, callback: F) -> BufferCallbackId
    where
        F: 'static + FnMut(&CallbackInfo) + Send,
    {
        let mut bc = BUFFER_CALLBACK.lock().unwrap();
        let id = bc
            .last()
            .map(|&(id, _)| BufferCallbackId(id.0.checked_add(1).expect("stream ID overflowed")))
            .unwrap_or(BufferCallbackId(0));
        let cb = BufferCallback(Box::new(callback));
        bc.push((id, cb));
        id
    }

    /// Remove the callback with the given ID.
    pub fn remove_callback(&self, rem_id: BufferCallbackId) {
        let mut bc = BUFFER_CALLBACK.lock().unwrap();
        bc.retain(|&(id, _)| id != rem_id);
    }

    /// Consumes and destroys the `Driver`, stopping the streams if they are running and releasing
    /// any associated resources.
    ///
    /// Returns `Ok(true)` if the driver was successfully destroyed.
    ///
    /// Returns `Ok(false)` if the driver was not destroyed because another handle to the driver
    /// still exists.
    ///
    /// Returns `Err` if some switching driver states failed or if ASIO returned an error on exit.
    pub fn destroy(self) -> Result<bool, AsioError> {
        let Driver { inner } = self;
        match Arc::try_unwrap(inner) {
            Err(_) => Ok(false),
            Ok(inner) => {
                inner.destroy_inner()?;
                Ok(true)
            }
        }
    }

    /// Register a callback to receive ASIO driver events.
    ///
    /// The callback receives an [`AsioDriverEvent`] and returns a `bool`. The return value is
    /// meaningful only for [`AsioDriverEvent::Message`] with selector
    /// [`AsioMessageSelectors::kAsioSelectorSupported`]: return `true` to advertise support for
    /// the queried selector, `false` to decline. For all other events the return value is ignored.
    ///
    /// Returns an ID uniquely associated with the given callback so that it may be removed later.
    pub fn add_event_callback<F>(&self, callback: F) -> DriverEventCallbackId
    where
        F: Fn(AsioDriverEvent) -> bool + Send + Sync + 'static,
    {
        let mut dcb = DRIVER_EVENT_CALLBACKS.lock().unwrap();
        let id = dcb
            .last()
            .map(|&(id, _)| {
                DriverEventCallbackId(
                    id.0.checked_add(1)
                        .expect("DriverEventCallbackId overflowed"),
                )
            })
            .unwrap_or(DriverEventCallbackId(0));

        let cb = DriverEventCallback(Arc::new(callback));
        dcb.push((id, cb));
        id
    }

    /// Remove the event callback with the given ID.
    pub fn remove_event_callback(&self, rem_id: DriverEventCallbackId) {
        let mut dcb = DRIVER_EVENT_CALLBACKS.lock().unwrap();
        dcb.retain(|&(id, _)| id != rem_id);
    }
}

impl DriverState {
    fn stop(&mut self) -> Result<(), AsioError> {
        if *self == DriverState::ResetUnconfirmed {
            return Err(AsioError::BadMode);
        }
        if matches!(*self, DriverState::StartUnconfirmed | DriverState::Running) {
            unsafe {
                asio_result!(ai::ASIOStop())?;
            }
            *self = DriverState::Prepared;
        }
        Ok(())
    }

    fn dispose_buffers(&mut self) -> Result<(), AsioError> {
        if matches!(*self, DriverState::Initialized | DriverState::Unloaded) {
            return Ok(());
        }
        self.stop()?;
        unsafe {
            asio_result!(ai::ASIODisposeBuffers())?;
        }
        *self = DriverState::Initialized;
        Ok(())
    }

    fn destroy(&mut self) -> Result<bool, AsioError> {
        if *self == DriverState::Unloaded {
            return Ok(false);
        }
        self.dispose_buffers()?;
        guarded_driver_exit(self, exit_current_asio_driver)?;
        Ok(true)
    }
}

impl DriverInner {
    fn lock_state(&self) -> MutexGuard<'_, DriverState> {
        self.state.lock().expect("failed to lock `DriverState`")
    }

    fn stop_inner(&self) -> Result<(), AsioError> {
        let mut state = self.state.lock().map_err(|_| AsioError::BadMode)?;
        state.stop()
    }

    fn dispose_buffers_inner(&self) -> Result<(), AsioError> {
        let mut state = self.state.lock().map_err(|_| AsioError::BadMode)?;
        state.dispose_buffers()
    }

    fn destroy_inner(&self) -> Result<(), AsioError> {
        let mut state = self.state.lock().map_err(|_| AsioError::BadMode)?;
        if state.destroy()? {
            // Clear any existing stream callbacks.
            if let Ok(mut bcs) = BUFFER_CALLBACK.lock() {
                bcs.clear();
            }
        }
        Ok(())
    }
}

impl Drop for DriverInner {
    fn drop(&mut self) {
        if let Err(error) = self.destroy_inner() {
            let _ = DRIVER_RELEASE_FAILURE.set(error);
        }
    }
}

unsafe impl Send for AsioStream {}

/// Used by the input and output stream creation process.
fn prepare_buffer_infos(is_input: bool, n_channels: usize) -> Vec<AsioBufferInfo> {
    let is_input = if is_input { 1 } else { 0 };
    (0..n_channels)
        .map(|ch| AsioBufferInfo {
            is_input,
            channel_num: ch as i32,
            // To be filled by ASIOCreateBuffers.
            buffers: [std::ptr::null_mut(); 2],
        })
        .collect()
}

/// Retrieve the minimum, maximum and preferred buffer sizes along with the available
/// buffer size granularity.
fn asio_get_buffer_sizes() -> Result<BufferSizes, AsioError> {
    let mut b = BufferSizes::default();
    unsafe {
        let res = ai::ASIOGetBufferSize(&mut b.min, &mut b.max, &mut b.pref, &mut b.grans);
        asio_result!(res)?;
    }
    Ok(b)
}

/// Initialize the driver most recently loaded by the SDK. Callers serialize
/// the SDK's process-wide state and run this on its owning thread.
unsafe fn initialize_loaded_driver() -> Result<(), AsioError> {
    #[cfg(windows)]
    let window = {
        #[link(name = "user32")]
        extern "system" {
            fn GetDesktopWindow() -> *mut c_void;
        }
        // This host is headless. Drivers needing a HWND can use the desktop
        // window without borrowing a window from another app thread.
        unsafe { GetDesktopWindow() }
    };
    #[cfg(not(windows))]
    let window = null_mut();
    let mut info = ai::ASIODriverInfo {
        asioVersion: 2,
        driverVersion: 0,
        name: [0; 32],
        errorMessage: [0; 124],
        sysRef: window,
    };
    let result = unsafe { asio_result!(ai::ASIOInit(&mut info)) };
    if result.is_err() {
        // The SDK clears the active pointer after a failed init but still
        // owns the COM driver instance. Unload it before another attempt.
        unsafe { ai::remove_current_driver() };
    }
    result
}

/// Retrieve the `ASIOChannelInfo` associated with the channel at the given index on either the
/// input or output stream (`true` for input).
fn asio_channel_info(channel: c_long, is_input: bool) -> Result<ai::ASIOChannelInfo, AsioError> {
    let mut channel_info = ai::ASIOChannelInfo {
        // Which channel we are querying
        channel,
        // Was it input or output
        isInput: if is_input { 1 } else { 0 },
        // Was it active
        isActive: 0,
        channelGroup: 0,
        // The sample type
        type_: 0,
        name: [0 as c_char; 32],
    };
    unsafe {
        asio_result!(ai::ASIOGetChannelInfo(&mut channel_info))?;
        Ok(channel_info)
    }
}

/// Retrieve the data type of either the input or output stream.
///
/// If `is_input` is true, this will be queried on the input stream.
fn stream_data_type(channel: c_long, is_input: bool) -> Result<AsioSampleType, AsioError> {
    let channel_info = asio_channel_info(channel, is_input)?;
    if channel_info.channel != channel || (channel_info.isInput != 0) != is_input {
        return Err(AsioError::BadMode);
    }
    FromPrimitive::from_i32(channel_info.type_).ok_or(AsioError::BadMode)
}

/// ASIO uses null terminated c strings for driver names.
///
/// This converts to utf8.
fn driver_name_to_utf8(bytes: &[c_char]) -> std::borrow::Cow<'_, str> {
    unsafe { CStr::from_ptr(bytes.as_ptr()).to_string_lossy() }
}

/// Convert an `ASIOTimeStamp` (high and low 32-bit halves) to a `u64` nanosecond value.
#[inline]
fn asio_timestamp_to_nanos(ts: ai::ASIOTimeStamp) -> u64 {
    (ts.hi as u64) << 32 | ts.lo as u64
}

fn asio_samples_to_frames(samples: ai::ASIOSamples) -> u64 {
    (samples.hi as u64) << 32 | samples.lo as u64
}

fn callback_info_from_time(asio_time: &AsioTime, buffer_index: i32, callback_flag: u32) -> CallbackInfo {
    let time_flags = asio_time.time_info.flags as u32;
    CallbackInfo {
        buffer_index,
        system_time: asio_timestamp_to_nanos(asio_time.time_info.system_time),
        sample_position: (time_flags & ai::AsioTimeInfoFlags::kSamplePositionValid.0 as u32 != 0)
            .then(|| asio_samples_to_frames(asio_time.time_info.sample_position)),
        system_time_valid: time_flags & ai::AsioTimeInfoFlags::kSystemTimeValid.0 as u32 != 0,
        sample_rate: (time_flags & ai::AsioTimeInfoFlags::kSampleRateValid.0 as u32 != 0)
            .then(|| asio_time.time_info.sample_rate),
        configuration_changed: time_flags & (ai::AsioTimeInfoFlags::kSampleRateChanged.0 as u32
            | ai::AsioTimeInfoFlags::kClockSourceChanged.0 as u32) != 0,
        callback_flag,
    }
}

/// Indicates the stream sample rate has changed.
extern "C" fn sample_rate_did_change(s_rate: c_double) {
    let active = DispatchGuard::enter();
    let old_bits = CURRENT_SAMPLE_RATE.load(Ordering::Acquire);
    if s_rate.to_bits() != old_bits {
        CURRENT_SAMPLE_RATE.store(s_rate.to_bits(), Ordering::Release);
        dispatch_event(&active, AsioDriverEvent::SampleRateChanged(s_rate));
    }
}

const ASIO_VERSION: c_long = 2;

/// Dispatch `event` to all registered driver event callbacks.
///
/// Returns `true` if any callback returns `true`. All callbacks are always called so that
/// notification side-effects (e.g. stream invalidation) reach every registered listener.
fn dispatch_event(_active: &DispatchGuard, event: AsioDriverEvent) -> bool {
    let callbacks: Vec<_> = {
        let lock = match DRIVER_EVENT_CALLBACKS.try_lock() {
            Ok(lock) => lock,
            Err(_) => { mark_dispatch_fault(); return false; }
        };
        lock.iter().map(|(_, cb)| cb.0.clone()).collect()
    };
    callbacks
        .iter()
        .fold(false, |handled, cb| cb(event) || handled)
}

/// Message callback for ASIO to notify of certain events.
extern "C" fn asio_message(
    selector: c_long,
    value: c_long,
    _message: *mut (),
    _opt: *mut c_double,
) -> c_long {
    // Register the native entry before reading callback state or publishing
    // RESET, so teardown sees this notification throughout dispatch.
    let active = DispatchGuard::enter();
    match AsioMessageSelectors::from_i64(selector as i64) {
        Some(AsioMessageSelectors::kAsioSelectorSupported) => {
            // For selectors that asio-sys itself always handles, advertise support
            // unconditionally. For all others, delegate to registered callbacks so
            // each host can opt-in.
            match AsioMessageSelectors::from_i64(value as i64) {
                Some(AsioMessageSelectors::kAsioSelectorSupported)
                | Some(AsioMessageSelectors::kAsioResetRequest)
                | Some(AsioMessageSelectors::kAsioEngineVersion)
                | Some(AsioMessageSelectors::kAsioResyncRequest)
                | Some(AsioMessageSelectors::kAsioLatenciesChanged)
                | Some(AsioMessageSelectors::kAsioSupportsTimeInfo) => true as c_long,
                _ => dispatch_event(&active, AsioDriverEvent::Message {
                    selector: AsioMessageSelectors::kAsioSelectorSupported,
                    value,
                }) as c_long,
            }
        }

        Some(AsioMessageSelectors::kAsioResetRequest) => {
            // The driver requests a full teardown and reinitialisation. Cannot be performed
            // here as this callback is invoked from within the driver; notify the host to
            // defer the reset to a safe point.
            let _ = RESET_REQUEST_GENERATION.fetch_update(Ordering::SeqCst, Ordering::SeqCst,
                |generation| Some(generation.saturating_add(1)));
            dispatch_event(&active, AsioDriverEvent::Message {
                selector: AsioMessageSelectors::kAsioResetRequest,
                value,
            });
            true as c_long
        }

        Some(AsioMessageSelectors::kAsioResyncRequest) => {
            // The driver encountered non-fatal data loss (e.g. a timestamp discontinuity).
            // Notify the host so it can handle the gap appropriately.
            dispatch_event(&active, AsioDriverEvent::Message {
                selector: AsioMessageSelectors::kAsioResyncRequest,
                value,
            });
            true as c_long
        }

        Some(AsioMessageSelectors::kAsioLatenciesChanged) => {
            // The driver latencies have changed; have them re-queried.
            dispatch_event(&active, AsioDriverEvent::Message {
                selector: AsioMessageSelectors::kAsioLatenciesChanged,
                value,
            });
            true as c_long
        }

        Some(AsioMessageSelectors::kAsioEngineVersion) => {
            // Return the supported ASIO version of the host application. If a host application
            // does not implement this selector, ASIO 1.0 is assumed by the driver.
            ASIO_VERSION
        }

        Some(AsioMessageSelectors::kAsioSupportsTimeInfo) => {
            // Informs the driver whether the asioCallbacks.bufferSwitchTimeInfo() callback is
            // supported. For compatibility with ASIO 1.0 drivers the host application should
            // always support the "old" bufferSwitch method, too, which we do.
            true as c_long
        }

        // For all other selectors, delegate to registered callbacks.
        Some(other) => dispatch_event(&active, AsioDriverEvent::Message {
            selector: other,
            value,
        }) as c_long,

        None => false as c_long, // Unrecognised selector.
    }
}

/// Similar to buffer switch but with time info.
///
/// If only `buffer_switch` is called by the driver instead, the `buffer_switch` callback will
/// create the necessary timing info and call this function.
///
/// TODO: Provide some access to `ai::ASIOTime` once CPAL gains support for time stamps.
extern "C" fn buffer_switch_time_info(
    time: *mut ai::ASIOTime,
    double_buffer_index: c_long,
    _direct_process: c_long,
) -> *mut ai::ASIOTime {
    let _active = DispatchGuard::enter();
    dispatch_buffer_switch(time, double_buffer_index)
}

fn dispatch_buffer_switch(
    time: *mut ai::ASIOTime,
    double_buffer_index: c_long,
) -> *mut ai::ASIOTime {
    if time.is_null() || !(0..=1).contains(&double_buffer_index) {
        mark_dispatch_fault();
        return time;
    }
    let Some(mut bcs) = try_buffer_callbacks() else {
        if CALL_OUTPUT_READY.load(Ordering::Acquire) { unsafe { ai::ASIOOutputReady() }; }
        return time;
    };
    let asio_time: &mut AsioTime = unsafe { &mut *(time as *mut AsioTime) };
    // Alternates: 0, 1, 0, 1, ...
    let callback_flag = CALLBACK_FLAG.fetch_xor(1, Ordering::Relaxed);

    let callback_info = callback_info_from_time(asio_time, double_buffer_index, callback_flag);
    for &mut (_, ref mut bc) in bcs.iter_mut() {
        bc.run(&callback_info);
    }

    if CALL_OUTPUT_READY.load(Ordering::Acquire) {
        unsafe { ai::ASIOOutputReady() };
    }

    time
}

/// This is called by ASIO.
///
/// Here we run the callback for each stream.
///
/// `double_buffer_index` is either `0` or `1`  indicating which buffer to fill.
extern "C" fn buffer_switch(double_buffer_index: c_long, _direct_process: c_long) {
    let _active = DispatchGuard::enter();
    // Emulate the time info provided by the `buffer_switch_time_info` callback.
    // This is an attempt at matching the behaviour in `hostsample.cpp` from the SDK.
    let mut time = unsafe {
        let mut time: AsioTime = std::mem::zeroed();
        let res = ai::ASIOGetSamplePosition(
            &mut time.time_info.sample_position,
            &mut time.time_info.system_time,
        );
        if let Ok(()) = asio_result!(res) {
            time.time_info.flags = (ai::AsioTimeInfoFlags::kSystemTimeValid
                | ai::AsioTimeInfoFlags::kSamplePositionValid)
                // Context about the cast:
                //
                // Cast was required to successfully compile with MinGW-w64.
                //
                // The flags defined will not create a value that exceeds the maximum value of an i32.
                // The flags are intended to be non-negative, so the sign bit will not be used.
                // The c_uint (flags) is being cast to i32 which is safe as long as the actual value fits within the i32 range, which is true in this case.
                //
                // The actual flags in asio sdk are defined as:
                // typedef enum AsioTimeInfoFlags
                // {
                //	kSystemTimeValid        = 1,            // must always be valid
                //	kSamplePositionValid    = 1 << 1,       // must always be valid
                //	kSampleRateValid        = 1 << 2,
                //	kSpeedValid             = 1 << 3,
                //
                //	kSampleRateChanged      = 1 << 4,
                //	kClockSourceChanged     = 1 << 5
                // } AsioTimeInfoFlags;
                .0 as _;
        }
        time
    };

    // Use the same dispatch while retaining the guard across the position query.
    let asio_time_ptr = &mut time as *mut AsioTime as *mut ai::ASIOTime;
    dispatch_buffer_switch(asio_time_ptr, double_buffer_index);
}

#[test]
fn check_type_sizes() {
    assert_eq!(
        std::mem::size_of::<AsioSampleRate>(),
        std::mem::size_of::<ai::ASIOSampleRate>()
    );
    assert_eq!(
        std::mem::size_of::<AsioTimeCode>(),
        std::mem::size_of::<ai::ASIOTimeCode>()
    );
    assert_eq!(
        std::mem::size_of::<AsioTimeInfo>(),
        std::mem::size_of::<ai::AsioTimeInfo>(),
    );
    assert_eq!(
        std::mem::size_of::<AsioTime>(),
        std::mem::size_of::<ai::ASIOTime>()
    );
}

#[cfg(test)]
mod dispatch_integrity_tests {
    use super::*;
    use std::sync::mpsc;

    fn driver_in_state(state: DriverState) -> Driver {
        Driver {
            inner: Arc::new(DriverInner {
                name: "test driver".into(),
                state: Mutex::new(state),
                streams: Arc::new(Mutex::new(AsioStreams { input: None, output: None })),
            }),
        }
    }

    #[test]
    fn guarded_clock_exit_failure_keeps_the_driver_unconfirmed() {
        let mut state = DriverState::Initialized;
        assert!(matches!(
            guarded_driver_exit(&mut state, || Err(AsioError::HardwareStuck)),
            Err(AsioError::HardwareStuck)
        ));
        assert_eq!(state, DriverState::ResetUnconfirmed);
        assert!(state.stop().is_err());
        assert!(state.dispose_buffers().is_err());
    }

    #[test]
    fn proven_unloaded_driver_needs_no_second_native_exit() {
        let mut state = DriverState::Initialized;
        assert!(guarded_driver_exit(&mut state, || Ok(())).is_ok());
        assert!(state.stop().is_ok());
        assert!(state.dispose_buffers().is_ok());
        assert!(matches!(state.destroy(), Ok(false)));
        assert_eq!(state, DriverState::Unloaded);
    }

    #[test]
    fn exclusive_release_keeps_the_registered_driver_until_the_last_handle() {
        let asio = Asio::default();
        let mut driver = driver_in_state(DriverState::Unloaded);
        *asio.loaded_driver.lock().unwrap() = Arc::downgrade(&driver.inner);
        let other = asio.loaded_driver().unwrap();
        assert!(matches!(asio.release_exclusive_driver(&mut driver), Err(AsioError::BadMode)));
        assert!(asio.loaded_driver().is_some());
        drop(other);
        assert!(asio.release_exclusive_driver(&mut driver).is_ok());
        assert!(asio.loaded_driver().is_none());
    }

    #[test]
    fn implicit_driver_release_failure_prevents_another_native_load() {
        const CHILD: &str = "JINGCHEN_ASIO_TEST_IMPLICIT_RELEASE_FAILURE";
        if std::env::var_os(CHILD).is_some() {
            drop(driver_in_state(DriverState::ResetUnconfirmed));
            assert!(matches!(driver_release_failure(), Some(AsioError::BadMode)));
            assert!(matches!(
                Asio::default().load_driver("test driver"),
                Err(LoadDriverError::PreviousDriverReleaseFailed(AsioError::BadMode))
            ));
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "bindings::dispatch_integrity_tests::implicit_driver_release_failure_prevents_another_native_load"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
    }

    #[test]
    fn buffer_registry_contention_is_nonblocking_and_latches_loss() {
        let held = BUFFER_CALLBACK.lock().unwrap();
        let before = dispatch_fault_generation();
        let (send, receive) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            let _active = DispatchGuard::enter();
            send.send(try_buffer_callbacks().is_none()).unwrap();
        });
        assert!(receive.recv_timeout(Duration::from_secs(1)).unwrap());
        thread.join().unwrap();
        assert!(dispatch_fault_generation() > before);
        drop(held);
    }

    #[test]
    fn event_registry_contention_is_nonblocking_and_latches_loss() {
        let held = DRIVER_EVENT_CALLBACKS.lock().unwrap();
        let before = dispatch_fault_generation();
        let (send, receive) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            let handled = asio_message(
                AsioMessageSelectors::kAsioOverload as c_long,
                0,
                null_mut(),
                null_mut(),
            ) != 0;
            send.send(handled).unwrap();
        });
        assert!(!receive.recv_timeout(Duration::from_secs(1)).unwrap());
        thread.join().unwrap();
        assert!(dispatch_fault_generation() > before);
        drop(held);
    }

    #[test]
    fn actual_reset_advances_its_generation_without_a_listener() {
        let held = DRIVER_EVENT_CALLBACKS.lock().unwrap();
        assert!(held.is_empty());
        let before = reset_request_generation();
        let reset = AsioMessageSelectors::kAsioResetRequest as c_long;
        let selector_query = AsioMessageSelectors::kAsioSelectorSupported as c_long;
        assert_eq!(asio_message(selector_query, reset, null_mut(), null_mut()), 1);
        assert_eq!(reset_request_generation(), before);
        // Native RESET is acknowledged even if the event registry cannot be
        // consulted, such as during preparation before a listener exists.
        assert_eq!(asio_message(reset, 0, null_mut(), null_mut()), 1);
        assert_eq!(reset_request_generation(), before + 1);
        drop(held);
    }

    #[test]
    fn driver_flags_control_sample_position_and_timestamp_validity() {
        let mut time: AsioTime = unsafe { std::mem::zeroed() };
        time.time_info.sample_position = ai::ASIOSamples { hi: 1, lo: 42 };
        time.time_info.system_time = ai::ASIOTimeStamp { hi: 0, lo: 987 };
        let absent = callback_info_from_time(&time, 0, 0);
        assert_eq!(absent.sample_position, None);
        assert!(!absent.system_time_valid);
        time.time_info.flags = (ai::AsioTimeInfoFlags::kSamplePositionValid.0
            | ai::AsioTimeInfoFlags::kSystemTimeValid.0
            | ai::AsioTimeInfoFlags::kClockSourceChanged.0) as i32;
        let valid = callback_info_from_time(&time, 1, 0);
        assert_eq!(valid.sample_position, Some((1_u64 << 32) + 42));
        assert!(valid.system_time_valid);
        assert!(valid.configuration_changed);
        assert_eq!(valid.system_time, 987);
    }
}
