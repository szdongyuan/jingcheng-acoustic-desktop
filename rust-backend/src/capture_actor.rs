//! Isolated capture control prototype; intentionally not wired to production RPC.
//!
//! The actor constructs and exclusively owns its driver on one thread. Control
//! commands and remembered runs are bounded, and input is pumped between
//! commands. This is not a hard real-time scheduling guarantee. A submitted
//! command whose reply times out has an *unknown* outcome; query the same
//! run_id or retry the identical request, never allocate a new run for it.
//!
//! Idempotency is limited to this actor's lifetime. A production integration
//! additionally needs a durable, globally unique run_id reservation before the
//! trigger and recovery scanning after a restart. Audio durability is separate
//! from trigger validation, analysis and database/business completion.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread;
use std::time::{Duration, Instant};
use sha2::{Digest, Sha256};

use crate::audio::{CaptureId, CaptureSnapshot};
use crate::capture_manifest::{CaptureManifest, MANIFEST_VERSION};
use crate::capture_worker::{CaptureEvent, ShutdownReport};
use crate::wav_store::{WavOutcome, WavReport};

#[cfg(windows)]
use crate::capture_worker::{HistoryRecovery, LiveRecovery, LiveRecoveryBlock, RecoveryInventory, RecoveryMetadata};
#[cfg(windows)]
use crate::recovery_spool::{PersistedRecovery, RawCommitState, RawObservation, RecoveryDescriptor, RecoveryKind, SavedOwner,
    MAX_RECOVERY_METADATA_BYTES, MAX_RECOVERY_SAMPLES};
#[cfg(windows)]
use std::sync::atomic::{AtomicUsize, Ordering};

const MAX_MANIFEST_BYTES: usize = 128 * 1024;
const MAX_MANIFEST_DEPTH: usize = 64;
const MAX_DIAGNOSTIC_CHARS: usize = 1024;
const MAX_COMMANDS: usize = 64;
const MAX_RUNS: usize = 256;
const MAX_ACTIVE_SESSIONS: usize = 8;
const MAX_DRIVER_SHUTDOWN: Duration = Duration::from_secs(5);
#[cfg(windows)]
const MAX_RAW_PAGE_BYTES: usize = 4 * 1024 * 1024;
#[cfg(windows)]
const MAX_OUTSTANDING_RAW_BYTES: usize = 16 * 1024 * 1024;
#[cfg(windows)]
const MAX_OUTSTANDING_RECOVERY_PAGES: usize = 2;
#[cfg(windows)]
const MAX_OUTSTANDING_METADATA_BYTES: usize = 4 * 1024 * 1024;
#[cfg(windows)]
static OUTSTANDING_RAW_BYTES: AtomicUsize = AtomicUsize::new(0);
#[cfg(windows)]
static OUTSTANDING_PAGE_COUNT: AtomicUsize = AtomicUsize::new(0);
#[cfg(windows)]
static OUTSTANDING_METADATA_BYTES: AtomicUsize = AtomicUsize::new(0);

#[cfg(windows)]
struct RawPageLease(usize);
#[cfg(windows)]
impl Drop for RawPageLease {
    fn drop(&mut self) { OUTSTANDING_RAW_BYTES.fetch_sub(self.0, Ordering::AcqRel); }
}

#[cfg(windows)]
struct RecoveryPageLease { metadata_bytes: usize }
#[cfg(windows)]
impl Drop for RecoveryPageLease {
    fn drop(&mut self) {
        OUTSTANDING_METADATA_BYTES.fetch_sub(self.metadata_bytes, Ordering::AcqRel);
        OUTSTANDING_PAGE_COUNT.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(windows)]
enum RecoverySamples {
    History(HistoryRecovery),
    Live(LiveRecoveryBlock),
    Raw { samples: Box<[f32]>, _lease: RawPageLease },
}

/// A bounded raw page or shared immutable history/live block. Only the caller's
/// spool worker may perform file I/O; dropping this page never acknowledges it.
#[cfg(windows)]
pub struct RecoveryPage {
    descriptor: RecoveryDescriptor,
    samples: RecoverySamples,
    _lease: RecoveryPageLease,
}
#[cfg(windows)]
impl RecoveryPage {
    pub fn descriptor(&self) -> &RecoveryDescriptor { &self.descriptor }
    pub fn samples(&self) -> &[f32] {
        match &self.samples {
            RecoverySamples::History(data) => data.samples(),
            RecoverySamples::Live(data) => data.samples(),
            RecoverySamples::Raw { samples, .. } => samples,
        }
    }
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryTarget { History(CaptureId), Live(CaptureId), Raw }

#[cfg(windows)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryConfirmationStatus { Pending, Cancelled, Committing, Confirmed, Rejected(String), OutcomeUnknown }


fn diagnostic(message: &str) -> String {
    message.chars().take(MAX_DIAGNOSTIC_CHARS).collect()
}

#[derive(Debug, Clone)]
pub struct ActorOptions {
    pub command_capacity: usize,
    pub max_runs: usize,
    /// Limit concurrent source windows/writers, independently of run history.
    pub max_active_sessions: usize,
    /// The actor polls its input even while no command is pending. A small
    /// interval does not prove that OS scheduling will meet this deadline.
    pub poll_interval: Duration,
}

impl Default for ActorOptions {
    fn default() -> Self {
        Self {
            command_capacity: 16,
            max_runs: 128,
            max_active_sessions: 4,
            poll_interval: Duration::from_millis(2),
        }
    }
}

impl ActorOptions {
    fn validate(&self) -> Result<(), String> {
        if self.command_capacity == 0
            || self.command_capacity > MAX_COMMANDS
            || self.max_runs == 0
            || self.max_runs > MAX_RUNS
            || self.max_active_sessions == 0
            || self.max_active_sessions > MAX_ACTIVE_SESSIONS
            || self.poll_interval.is_zero()
            || self.poll_interval > Duration::from_millis(10)
        {
            return Err("invalid actor capacity or poll interval".into());
        }
        Ok(())
    }
}

/// The exact same value, including the original trigger Instant, must be used
/// for retries. Construct the Instant at the trigger, before any queueing.
#[derive(Debug, Clone, PartialEq)]
pub struct StartRequest {
    pub duration: Duration,
    pub channels: Vec<usize>,
    pub directory: PathBuf,
    pub trigger: Instant,
    pub manifest: CaptureManifest,
}

impl StartRequest {
    fn validate(&self) -> Result<[u8; 32], String> {
        if self.manifest.version != MANIFEST_VERSION {
            return Err("unsupported manifest version for single-window recording".into());
        }
        let id = &self.manifest.run_id;
        let audio_id = &self.manifest.audio_data_id;
        if id.is_empty()
            || id.len() > 128
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            || audio_id.is_empty()
            || id.eq_ignore_ascii_case(audio_id)
            || audio_id.len() > 128
            || !audio_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            || self.duration.is_zero()
            || self.trigger > Instant::now()
            || self.channels.is_empty()
            || self.channels.len() > 1024
            || !self.directory.is_absolute()
            || self.manifest.wav_path.parent() != Some(self.directory.as_path())
        {
            return Err("invalid capture request".into());
        }
        let mut channels = Vec::new();
        channels.try_reserve_exact(self.channels.len()).map_err(|_| "cannot validate capture channels")?;
        channels.extend_from_slice(&self.channels);
        channels.sort_unstable();
        if channels.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err("capture channels contain duplicates".into());
        }
        #[cfg(windows)]
        crate::capture_worker::validate_capture_path(&self.manifest.wav_path)
            .map_err(|_| "recording path has an unsafe Windows form")?;
        let mut nodes = 0usize;
        for value in [
            &self.manifest.config_snapshot,
            &self.manifest.workorder_snapshot,
            &self.manifest.calibration_snapshot,
        ] {
            validate_json_shape(value, 0, &mut nodes)?;
        }
        // Do not allocate a JSON copy of an arbitrarily large caller-owned
        // snapshot merely to check its size. Abort serialization at the limit.
        let mut digest = LimitedManifestDigest { size: 0, hash: Sha256::new() };
        serde_json::to_writer(&mut digest, &self.manifest).map_err(|_| {
            "capture manifest exceeds the actor's bounded size or is invalid".to_owned()
        })?;
        Ok(digest.hash.finalize().into())
    }
}

fn validate_json_shape(
    value: &serde_json::Value,
    depth: usize,
    nodes: &mut usize,
) -> Result<(), String> {
    if depth > MAX_MANIFEST_DEPTH || *nodes >= MAX_MANIFEST_BYTES {
        return Err("capture manifest structure exceeds the actor's bounded size".into());
    }
    *nodes += 1;
    match value {
        serde_json::Value::Array(values) => {
            for child in values {
                validate_json_shape(child, depth + 1, nodes)?;
            }
        }
        serde_json::Value::Object(values) => {
            for child in values.values() {
                validate_json_shape(child, depth + 1, nodes)?;
            }
        }
        _ => {}
    }
    Ok(())
}

struct LimitedManifestDigest {
    size: usize,
    hash: Sha256,
}
impl Write for LimitedManifestDigest {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_MANIFEST_BYTES.saturating_sub(self.size) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "manifest size limit",
            ));
        }
        self.size += bytes.len();
        self.hash.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(windows)]
type LeafKey = Vec<u16>;
#[cfg(not(windows))]
type LeafKey = std::ffi::OsString;

#[cfg(windows)]
fn leaf_key(path: &std::path::Path) -> Result<LeafKey, String> {
    use std::os::windows::ffi::OsStrExt;
    let name = path.file_name().ok_or("recording filename is missing")?;
    let value: Vec<u16> = name.encode_wide().take(256).collect();
    if value.is_empty() || value.len() > 255 { return Err("recording filename is too long".into()); }
    Ok(value)
}

#[cfg(not(windows))]
fn leaf_key(path: &std::path::Path) -> Result<LeafKey, String> {
    let name = path.file_name().ok_or("recording filename is missing")?;
    if name.len() > 255 { return Err("recording filename is too long".into()); }
    Ok(name.to_os_string())
}

#[cfg(windows)]
fn leaf_conflicts(left: &LeafKey, right: &LeafKey) -> bool {
    use windows_sys::Win32::Globalization::{CompareStringOrdinal, CSTR_GREATER_THAN, CSTR_LESS_THAN};
    // Both lengths were bounded before the command was queued. On API error,
    // fail closed rather than accepting a possible duplicate file.
    !matches!(unsafe { CompareStringOrdinal(left.as_ptr(), left.len() as i32,
        right.as_ptr(), right.len() as i32, 1) }, CSTR_LESS_THAN | CSTR_GREATER_THAN)
}

#[cfg(not(windows))]
fn leaf_conflicts(left: &LeafKey, right: &LeafKey) -> bool { left == right }

struct PreparedStart {
    request: StartRequest,
    manifest_digest: [u8; 32],
    leaf: LeafKey,
}

impl PreparedStart {
    // Expensive validation/serialization happens on the submitting thread,
    // before the immutable request clone enters the actor's bounded queue.
    fn new(request: &StartRequest) -> Result<Self, String> {
        let manifest_digest = request.validate()?;
        let leaf = leaf_key(&request.manifest.wav_path)?;
        Ok(Self { request: request.clone(), manifest_digest, leaf })
    }
}

/// Submission and completion are distinct. `OutcomeUnknown` means the command
/// was accepted by the queue, so a caller must not infer that it failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallError {
    Invalid(String),
    QueueFull,
    ActorUnavailable,
    OutcomeUnknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartResult {
    Accepted {
        capture_id: CaptureId,
        existing: bool,
    },
    Rejected {
        reason: String,
        existing: bool,
    },
    /// A driver violated its capture-ID contract after it may have started a
    /// session. Never interpret this as permission to start another recording.
    OutcomeUnknown {
        reason: String,
        existing: bool,
    },
    Conflict,
    CapacityReached,
    ShuttingDown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunPhase {
    Pending,
    Capturing,
    AudioReceived,
    AudioDurable,
    Partial,
    Failed,
    Rejected,
}

#[derive(Debug, Clone)]
pub struct RunStatus {
    pub run_id: String,
    pub capture_id: Option<CaptureId>,
    pub phase: RunPhase,
    pub received_frames: u64,
    pub durable_frames: u64,
    pub manifest_path: PathBuf,
    /// The reserved destination, which may or may not exist after a failure.
    pub wav_path: PathBuf,
    pub report: Option<WavReport>,
    pub snapshot: Option<CaptureSnapshot>,
    pub failure: Option<String>,
    pub source_failure: Option<String>,
    pub writer_retired: bool,
    pub start_uncertain: bool,
    /// This actor never validates trigger quality or commits business metadata.
    pub business_complete: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActorPhase {
    Running,
    Stopping,
    Stopped,
}

#[derive(Debug, Clone)]
pub struct ActorStatus {
    pub phase: ActorPhase,
    pub source_failure: Option<String>,
    pub driver_error: Option<String>,
    pub realtime_priority_denied: bool,
    pub runs: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShutdownStatus {
    pub source_quiescent: Option<bool>,
    pub writers_settled: bool,
    pub complete: bool,
}

enum Command {
    Start(PreparedStart, mpsc::Sender<StartResult>),
    RunStatus(String, mpsc::Sender<Option<RunStatus>>),
    Status(mpsc::Sender<ActorStatus>),
    Shutdown(Duration, mpsc::Sender<ShutdownStatus>),
    #[cfg(windows)]
    RecoveryInventory(mpsc::Sender<Result<RecoveryInventory, String>>),
    #[cfg(windows)]
    RecoveryPage(RecoveryTarget, u64, u64, mpsc::Sender<Result<Option<RecoveryPage>, String>>),
}

#[cfg(windows)]
pub enum RecoverySubmitError {
    NotSubmitted { error: CallError, receipts: Vec<PersistedRecovery> },
    /// The operation was cancelled before the actor could commit; originals
    /// remain held. The queued receipt handles are released when drained.
    Cancelled,
    /// The actor crossed its commit point; query this operation ID, never
    /// submit the same recovery again merely because the reply timed out.
    OutcomeUnknown,
}

/// A handle may be shared behind an Arc. Dropping it does not confirm safe
/// shutdown: explicitly call shutdown until it reports complete first.
pub struct CaptureActor {
    commands: SyncSender<Command>,
    // Dropping this handle detaches the control thread. On channel disconnect
    // the thread itself keeps retrying shutdown instead of claiming success.
    _thread: thread::JoinHandle<()>,
}

impl CaptureActor {
    fn spawn_with_factory<F>(options: ActorOptions, factory: F) -> Result<Self, String>
    where
        F: FnOnce() -> Result<Box<dyn CaptureDriver>, String> + Send + 'static,
    {
        options.validate()?;
        let (commands, receiver) = mpsc::sync_channel(options.command_capacity);
        let thread = thread::Builder::new()
            .name("capture-control".into())
            .spawn(move || {
                let driver = std::panic::catch_unwind(std::panic::AssertUnwindSafe(factory))
                    .unwrap_or_else(|_| Err("capture driver factory panicked".into()));
                actor_loop(options, receiver, driver);
            })
            .map_err(|error| format!("cannot create capture actor: {error}"))?;
        Ok(Self {
            commands,
            _thread: thread,
        })
    }

    /// The CPAL stream is opened and started on the actor's own thread. This
    /// method does not imply initialization succeeded; inspect `status`.
    #[cfg(windows)]
    pub fn spawn_cpal(
        options: ActorOptions,
        config: crate::cpal_input::InputConfig,
        writer_queue_capacity: usize,
        keep_wasapi_open: bool,
    ) -> Result<Self, String> {
        Self::spawn_with_factory(options, move || {
            let worker =
                crate::capture_worker::CpalCaptureWorker::open(&config, writer_queue_capacity)?;
            Ok(Box::new(CpalDriver {
                worker,
                keep_wasapi_open,
                sample_rate: config.sample_rate,
                input_channels: usize::from(config.channels),
            }))
        })
    }

    /// The caller must durably reserve a new nonzero generation for every
    /// source reopen; this API does not infer uniqueness from randomness.
    #[cfg(windows)]
    pub fn spawn_cpal_with_generation(
        options: ActorOptions,
        config: crate::cpal_input::InputConfig,
        writer_queue_capacity: usize,
        keep_wasapi_open: bool,
        generation: u64,
    ) -> Result<Self, String> {
        if generation == 0 { return Err("stream generation must be nonzero".into()); }
        Self::spawn_with_factory(options, move || {
            let mut worker = crate::capture_worker::CpalCaptureWorker::open(&config, writer_queue_capacity)?;
            worker.set_stream_generation(generation)?;
            Ok(Box::new(CpalDriver { worker, keep_wasapi_open, sample_rate:config.sample_rate,
                input_channels:usize::from(config.channels) }))
        })
    }

    fn call<T>(
        &self,
        command: impl FnOnce(mpsc::Sender<T>) -> Command,
        timeout: Duration,
    ) -> Result<T, CallError> {
        let (tx, rx) = mpsc::channel();
        match self.commands.try_send(command(tx)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => return Err(CallError::QueueFull),
            Err(TrySendError::Disconnected(_)) => return Err(CallError::ActorUnavailable),
        }
        rx.recv_timeout(timeout)
            .map_err(|_| CallError::OutcomeUnknown)
    }

    pub fn start(
        &self,
        request: &StartRequest,
        timeout: Duration,
    ) -> Result<StartResult, CallError> {
        let prepared = PreparedStart::new(request).map_err(CallError::Invalid)?;
        self.call(|reply| Command::Start(prepared, reply), timeout)
    }

    pub fn run_status(
        &self,
        run_id: &str,
        timeout: Duration,
    ) -> Result<Option<RunStatus>, CallError> {
        if run_id.len() > 128 {
            return Err(CallError::Invalid("run_id is too long".into()));
        }
        self.call(
            |reply| Command::RunStatus(run_id.to_owned(), reply),
            timeout,
        )
    }

    pub fn status(&self, timeout: Duration) -> Result<ActorStatus, CallError> {
        self.call(Command::Status, timeout)
    }

    /// `driver_timeout` limits this attempt; `reply_timeout` limits the caller's
    /// wait. If the latter expires, the attempt may still be running.
    pub fn shutdown(
        &self,
        driver_timeout: Duration,
        reply_timeout: Duration,
    ) -> Result<ShutdownStatus, CallError> {
        if driver_timeout > MAX_DRIVER_SHUTDOWN {
            return Err(CallError::Invalid(
                "shutdown attempt exceeds the bounded wait".into(),
            ));
        }
        self.call(
            |reply| Command::Shutdown(driver_timeout, reply),
            reply_timeout,
        )
    }

    #[cfg(windows)]
    /// Internal library inventory. Responses can be cloned/held by callers;
    /// do not expose this directly to RPC without pagination and a separate
    /// bound on outstanding inventory responses. `committed_input_start` is
    /// forwarded unchanged, but actor recovery pages cannot yet read or
    /// acknowledge such a block: shutdown remains pending in that case.
    pub fn recovery_inventory(&self, timeout: Duration) -> Result<Result<RecoveryInventory, String>, CallError> {
        self.call(Command::RecoveryInventory, timeout)
    }

    /// Raw starts/counts are absolute input frames; all channels are kept and
    /// count 0 requests the largest page up to 4 MiB. Each raw page is a
    /// standalone snapshot: normal stopped-source draining can consume the
    /// held block between calls, so cross-page coverage is not guaranteed.
    /// History/live ranges are session-relative and require one whole block.
    #[cfg(windows)]
    pub fn recovery_page(&self, target: RecoveryTarget, start: u64, frames: u64, timeout: Duration)
        -> Result<Result<Option<RecoveryPage>, String>, CallError>
    {
        self.call(|reply| Command::RecoveryPage(target, start, frames, reply), timeout)
    }

    /// This first phase deliberately leaves confirmation disabled until the
    /// caller/actor receipt and timeout protocol is independently verified.
    /// All input receipts are returned intact and worker-owned audio is held.
    #[cfg(windows)]
    pub fn confirm_recovery(&self, _operation_id: String, _target: RecoveryTarget,
        receipts: Vec<PersistedRecovery>, _timeout: Duration)
        -> Result<RecoveryConfirmationStatus, RecoverySubmitError>
    {
        Err(RecoverySubmitError::NotSubmitted { error: CallError::Invalid("recovery confirmation is not enabled".into()), receipts })
    }
}

enum DriverRequestError {
    /// The driver has proven no capture owner, file or queued work was created.
    NotSubmitted(String),
    /// Side effects or the driver's continued invariants are not proven.
    OutcomeUnknown(String),
}

trait CaptureDriver {
    fn initialize(&mut self) -> Result<(), String>;
    fn request(&mut self, request: &StartRequest) -> Result<CaptureId, DriverRequestError>;
    fn pump(&mut self) -> Vec<CaptureEvent>;
    fn retire(&mut self, id: CaptureId) -> Result<CaptureSnapshot, String>;
    fn shutdown(&mut self, timeout: Duration) -> ShutdownReport;
    #[cfg(windows)]
    fn source_recovery_ready(&self) -> bool { false }
    #[cfg(windows)]
    fn recovery_inventory(&mut self) -> Result<RecoveryInventory, String> { Err("recovery unavailable".into()) }
    #[cfg(windows)]
    fn history_recovery(&mut self, _: CaptureId) -> Result<HistoryRecovery, String> { Err("recovery unavailable".into()) }
    #[cfg(windows)]
    fn live_recovery(&mut self, _: CaptureId) -> Result<LiveRecovery, String> { Err("recovery unavailable".into()) }
    #[cfg(windows)]
    fn raw_snapshot(&mut self) -> Result<Option<RawSnapshot>, String> { Err("recovery unavailable".into()) }
    #[cfg(windows)]
    fn copy_raw(&mut self, _: &RawSnapshot, _: u64, _: u64, _: &mut [f32]) -> Result<(), String> { Err("recovery unavailable".into()) }
}

#[cfg(windows)]
fn inventory_if_source_ready(driver: &mut dyn CaptureDriver) -> Result<RecoveryInventory, String> {
    if !driver.source_recovery_ready() { return Err("source callbacks have not quiesced; recovery is not ready".into()); }
    driver.recovery_inventory()
}

#[cfg(windows)]
#[derive(Clone)]
struct RawSnapshot {
    start: u64,
    frames: u64,
    sample_rate: u32,
    generation: Option<u64>,
    channels: usize,
    observation: RawObservation,
    owners: Vec<(CaptureId, RecoveryMetadata)>,
}

#[cfg(windows)]
#[derive(Clone)]
struct RawFrozen { source: RawSnapshot, owners: Vec<SavedOwner> }

#[cfg(windows)]
struct LimitedDigest { bytes: usize, hash: Sha256 }
#[cfg(windows)]
impl Write for LimitedDigest {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.bytes = self.bytes.checked_add(bytes.len()).filter(|size| *size <= MAX_RECOVERY_METADATA_BYTES)
            .ok_or_else(|| io::Error::other("recovery metadata exceeds limit"))?;
        self.hash.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}

#[cfg(windows)]
fn metadata_digest<T: serde::Serialize>(value: &T) -> Result<(usize, [u8; 32]), String> {
    let mut output = LimitedDigest { bytes: 0, hash: Sha256::new() };
    serde_json::to_writer(&mut output, value).map_err(|error| format!("invalid recovery metadata: {error}"))?;
    Ok((output.bytes, output.hash.finalize().into()))
}

#[cfg(windows)]
fn reserve_page(descriptor: &RecoveryDescriptor) -> Result<RecoveryPageLease, String> {
    let (metadata_bytes, _) = metadata_digest(descriptor)?;
    OUTSTANDING_PAGE_COUNT.fetch_update(Ordering::AcqRel, Ordering::Acquire, |count|
        count.checked_add(1).filter(|next| *next <= MAX_OUTSTANDING_RECOVERY_PAGES))
        .map_err(|_| "too many outstanding recovery pages")?;
    if OUTSTANDING_METADATA_BYTES.fetch_update(Ordering::AcqRel, Ordering::Acquire, |used|
        used.checked_add(metadata_bytes).filter(|next| *next <= MAX_OUTSTANDING_METADATA_BYTES)).is_err() {
        OUTSTANDING_PAGE_COUNT.fetch_sub(1, Ordering::AcqRel);
        return Err("recovery page metadata budget exhausted".into());
    }
    Ok(RecoveryPageLease { metadata_bytes })
}

#[cfg(windows)]
fn allocate_raw_page(count: usize) -> Result<(Box<[f32]>, RawPageLease), String> {
    let bytes = count.checked_mul(std::mem::size_of::<f32>()).ok_or("raw recovery page size overflow")?;
    if bytes == 0 || bytes > MAX_RAW_PAGE_BYTES { return Err("raw recovery page exceeds limit".into()); }
    OUTSTANDING_RAW_BYTES.fetch_update(Ordering::AcqRel, Ordering::Acquire, |used|
        used.checked_add(bytes).filter(|next| *next <= MAX_OUTSTANDING_RAW_BYTES))
        .map_err(|_| "raw recovery page budget exhausted")?;
    let lease = RawPageLease(bytes);
    let layout = std::alloc::Layout::array::<f32>(count).map_err(|_| "raw recovery allocation overflow")?;
    // SAFETY: valid nonzero f32 layout; null is rejected; zeroed bytes form
    // valid f32 samples, and the Box deallocates the same requested layout.
    let pointer = unsafe { std::alloc::alloc_zeroed(layout).cast::<f32>() };
    if pointer.is_null() { return Err("cannot allocate raw recovery page".into()); }
    Ok((unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(pointer, count)) }, lease))
}

#[cfg(windows)]
fn input_fault_name(fault: crate::cpal_input::InputFault) -> &'static str {
    use crate::cpal_input::InputFault::*;
    match fault { Xrun => "xrun", DeviceError => "device_error", QueueFull => "queue_full",
        InvalidCallback => "invalid_callback", CallbackTooLarge => "callback_too_large",
        SampleIndexOverflow => "sample_index_overflow", InputTimeout => "input_timeout",
        ConcurrentCallback => "concurrent_callback" }
}

#[cfg(windows)]
fn qpc_validity_name(value: crate::cpal_input::WasapiQpcValidity) -> &'static str {
    use crate::cpal_input::WasapiQpcValidity::*;
    match value { Valid => "valid", CaptureZero => "capture_zero", CaptureAfterCallback => "capture_after_callback",
        CaptureNotOn100nsGrid => "capture_not_on_100ns_grid", CaptureOutOfRange => "capture_out_of_range",
        CallbackNotOn100nsGrid => "callback_not_on_100ns_grid", CallbackOutOfRange => "callback_out_of_range" }
}

#[cfg(windows)]
struct CpalDriver {
    worker: crate::capture_worker::CpalCaptureWorker,
    keep_wasapi_open: bool,
    sample_rate: u32,
    input_channels: usize,
}

#[cfg(windows)]
fn validate_cpal_request(request: &StartRequest, sample_rate: u32, input_channels: usize) -> Result<(), String> {
    if request.trigger > Instant::now() {
        return Err("capture trigger cannot be in the future".into());
    }
    if request.channels.iter().any(|channel| *channel >= input_channels)
        || request.manifest.sample_rate != sample_rate
        || request.manifest.phase != crate::capture_manifest::ManifestPhase::Prepared {
        return Err("capture channels, rate or manifest phase do not match the active input".into());
    }
    let frames = crate::audio::frames_for_duration(sample_rate, request.duration.as_secs_f64())
        .map_err(|error| error.to_string())?;
    if frames == 0 || request.manifest.expected_frames != frames
        || !request.channels.iter().copied().eq(request.manifest.source_channels.iter().copied().map(usize::from)) {
        return Err("capture duration or channel mapping does not match the manifest".into());
    }
    Ok(())
}

#[cfg(windows)]
impl CaptureDriver for CpalDriver {
    fn initialize(&mut self) -> Result<(), String> {
        self.worker.set_keep_stream_open(self.keep_wasapi_open)?;
        self.worker.start()
    }
    fn request(&mut self, request: &StartRequest) -> Result<CaptureId, DriverRequestError> {
        validate_cpal_request(request, self.sample_rate, self.input_channels)
            .map_err(DriverRequestError::NotSubmitted)?;
        self.worker.request_journaled_at(
            request.duration.as_secs_f64(),
            request.channels.clone(),
            request.directory.clone(),
            request.trigger,
            request.manifest.clone(),
        ).map_err(DriverRequestError::OutcomeUnknown)
    }
    fn pump(&mut self) -> Vec<CaptureEvent> {
        self.worker.pump()
    }
    fn retire(&mut self, id: CaptureId) -> Result<CaptureSnapshot, String> {
        self.worker.retire(id)
    }
    fn shutdown(&mut self, timeout: Duration) -> ShutdownReport {
        self.worker.shutdown(timeout)
    }
    fn source_recovery_ready(&self) -> bool { self.worker.source_recovery_ready() }
    fn recovery_inventory(&mut self) -> Result<RecoveryInventory, String> { self.worker.recovery_inventory() }
    fn history_recovery(&mut self, id: CaptureId) -> Result<HistoryRecovery, String> { self.worker.history_recovery(id) }
    fn live_recovery(&mut self, id: CaptureId) -> Result<LiveRecovery, String> { self.worker.live_recovery(id) }
    fn raw_snapshot(&mut self) -> Result<Option<RawSnapshot>, String> {
        let raw = match self.worker.raw_input_peek()? {
            Some(raw) => (raw.sample_start, raw.frames, raw.sample_rate, raw.stream_generation, raw.channels,
                raw.callback_monotonic_seconds.to_bits(), raw.capture_delay_seconds.map(f64::to_bits),
                raw.capture_clock_verified, raw.wasapi_qpc, raw.engine_commit_state),
            None => return Ok(None),
        };
        if raw.9 != crate::capture_worker::InputCommitState::NotCommitted {
            return Err("raw peek does not identify an uncommitted source block".into());
        }
        let status = self.worker.source_recovery_status();
        let owners = self.worker.raw_input_peek_metadata()?;
        let observation = RawObservation { block_start: raw.0, block_frames: raw.1,
            engine_commit_state: Some(RawCommitState::NotCommitted),
            callback_seconds_bits: raw.5, capture_delay_seconds_bits: raw.6, capture_clock_verified: raw.7,
            wasapi_capture_nanos: raw.8.map(|value| value.capture_nanos.to_string()),
            wasapi_callback_nanos: raw.8.map(|value| value.callback_nanos.to_string()),
            wasapi_validity: raw.8.map(|value| qpc_validity_name(value.validity).to_owned()),
            first_unprojected_sample: status.first_unprojected_sample.or(Some(raw.0)),
            first_software_rejected_sample: status.first_software_rejected_sample,
            backend_faults: status.backend_faults, input_fault: status.input_fault.map(|fault| input_fault_name(fault).to_owned()) };
        Ok(Some(RawSnapshot { start: raw.0, frames: raw.1, sample_rate: raw.2,
            generation: raw.3, channels: raw.4, observation, owners }))
    }
    fn copy_raw(&mut self, source: &RawSnapshot, frame_offset: u64, frames: u64, output: &mut [f32]) -> Result<(), String> {
        let raw = self.worker.raw_input_peek()?.ok_or("raw recovery block disappeared")?;
        let qpc = raw.wasapi_qpc;
        let observation = &source.observation;
        if raw.sample_start != source.start || raw.frames != source.frames || raw.sample_rate != source.sample_rate
            || raw.stream_generation != source.generation || raw.channels != source.channels
            || raw.engine_commit_state != crate::capture_worker::InputCommitState::NotCommitted
            || raw.callback_monotonic_seconds.to_bits() != observation.callback_seconds_bits
            || raw.capture_delay_seconds.map(f64::to_bits) != observation.capture_delay_seconds_bits
            || raw.capture_clock_verified != observation.capture_clock_verified
            || qpc.map(|value| value.capture_nanos.to_string()) != observation.wasapi_capture_nanos
            || qpc.map(|value| value.callback_nanos.to_string()) != observation.wasapi_callback_nanos
            || qpc.map(|value| qpc_validity_name(value.validity).to_owned()) != observation.wasapi_validity
            || frame_offset.checked_add(frames).is_none_or(|end| end > raw.frames) {
            return Err("raw recovery range changed".into());
        }
        let start = usize::try_from(frame_offset).ok().and_then(|n| n.checked_mul(raw.channels)).ok_or("raw offset overflow")?;
        let length = usize::try_from(frames).ok().and_then(|n| n.checked_mul(raw.channels)).ok_or("raw length overflow")?;
        if output.len() != length { return Err("raw output size mismatch".into()); }
        let end = start.checked_add(length).filter(|end| *end <= raw.samples.len()).ok_or("raw sample range overflow")?;
        output.copy_from_slice(&raw.samples[start..end]);
        Ok(())
    }
}

struct Run {
    request: StartRequest,
    manifest_digest: [u8; 32],
    leaf: LeafKey,
    status: RunStatus,
}

struct ActorState {
    driver: Option<Box<dyn CaptureDriver>>,
    driver_error: Option<String>,
    driver_tainted: bool,
    source_failure: Option<String>,
    realtime_priority_denied: bool,
    phase: ActorPhase,
    shutdown_status: ShutdownStatus,
    runs: BTreeMap<String, Run>,
    by_capture: BTreeMap<CaptureId, String>,
    max_runs: usize,
    max_active_sessions: usize,
    retire_cursor: Option<CaptureId>,
    #[cfg(windows)]
    raw_recovery: Option<RawFrozen>,
}

impl ActorState {
    fn new(
        driver: Result<Box<dyn CaptureDriver>, String>,
        max_runs: usize,
        max_active_sessions: usize,
    ) -> Self {
        let (mut driver, mut error) = match driver {
            Ok(driver) => (Some(driver), None),
            Err(error) => (None, Some(diagnostic(&error))),
        };
        let mut driver_tainted = false;
        if let Some(driver) = &mut driver {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| driver.initialize())) {
                Ok(Ok(())) => {}
                Ok(Err(failure)) => error = Some(diagnostic(&failure)),
                Err(_) => {
                    driver_tainted = true;
                    error = Some("capture driver panicked during initialization".into());
                }
            }
        }
        Self {
            driver,
            driver_error: error,
            driver_tainted,
            source_failure: None,
            realtime_priority_denied: false,
            phase: if driver_tainted { ActorPhase::Stopping } else { ActorPhase::Running },
            shutdown_status: ShutdownStatus {
                source_quiescent: None,
                writers_settled: false,
                complete: false,
            },
            runs: BTreeMap::new(),
            by_capture: BTreeMap::new(),
            max_runs,
            max_active_sessions,
            retire_cursor: None,
            #[cfg(windows)]
            raw_recovery: None,
        }
    }

    fn status(&self) -> ActorStatus {
        ActorStatus {
            phase: self.phase,
            source_failure: self.source_failure.clone(),
            driver_error: self.driver_error.clone(),
            realtime_priority_denied: self.realtime_priority_denied,
            runs: self.runs.len(),
        }
    }

    fn taint_driver(&mut self, operation: &str) {
        self.quarantine_driver(format!("capture driver panicked during {operation}; retained for inspection"));
    }

    fn quarantine_driver(&mut self, reason: String) {
        self.driver_tainted = true;
        self.driver_error = Some(reason.clone());
        self.source_failure.get_or_insert_with(|| reason.clone());
        self.phase = ActorPhase::Stopping;
        self.shutdown_status = ShutdownStatus { source_quiescent:None, writers_settled:false, complete:false };
        for run in self.runs.values_mut() {
            if !run.status.writer_retired {
                run.status.phase = RunPhase::Failed;
                run.status.failure.get_or_insert_with(|| reason.clone());
                run.status.source_failure.get_or_insert_with(|| reason.clone());
            }
        }
    }

    #[cfg(windows)]
    fn saved_owner(&self, id: CaptureId, metadata: &RecoveryMetadata) -> Result<SavedOwner, String> {
        let run_id = self.by_capture.get(&id).ok_or("unknown recovery capture")?;
        let run = self.runs.get(run_id).ok_or("recovery run is unavailable")?;
        let original = metadata.manifest_snapshot.as_ref().ok_or("original recovery manifest is unavailable")?;
        if metadata.stream_generation.is_none() || metadata.stream_generation == Some(0)
            || metadata.run_id.as_deref() != Some(run.request.manifest.run_id.as_str())
            || metadata.audio_data_id.as_deref() != Some(run.request.manifest.audio_data_id.as_str())
            || metadata.planned_wav_path.as_ref() != Some(&run.request.manifest.wav_path)
            || metadata.sample_rate != run.request.manifest.sample_rate
            || metadata.channels != run.request.channels
            || !metadata.channels.iter().copied().eq(original.source_channels.iter().copied().map(usize::from))
            || metadata.target_frames != Some(run.request.manifest.expected_frames)
            || metadata.requested_monotonic_seconds.is_none() || metadata.warmup_frames.is_none()
            || metadata.durable_frames > run.request.manifest.expected_frames
            || metadata_digest(original)?.1 != metadata_digest(&run.request.manifest)?.1
        {
            return Err("recovery identity, generation or original request is incomplete or changed".into());
        }
        Ok(SavedOwner { capture_id: id, run_id: metadata.run_id.clone(), audio_data_id: metadata.audio_data_id.clone(),
            planned_wav_path: metadata.planned_wav_path.clone(), actual_wav_path: metadata.actual_wav_path.clone(),
            channels: metadata.channels.clone(), bounds: metadata.bounds,
            requested_seconds_bits: metadata.requested_monotonic_seconds.map(f64::to_bits),
            warmup_frames: metadata.warmup_frames, target_frames: metadata.target_frames,
            durable_frames: metadata.durable_frames, original_manifest: Some(original.clone()) })
    }

    #[cfg(windows)]
    fn recovery_page(&mut self, target: RecoveryTarget, start: u64, frames: u64) -> Result<Option<RecoveryPage>, String> {
        if self.driver_tainted { return Err("capture driver is quarantined for inspection".into()); }
        if self.phase == ActorPhase::Running { return Err("stop capture before reading recovery".into()); }
        if !self.driver.as_ref().is_some_and(|driver| driver.source_recovery_ready()) {
            return Err("source callbacks have not quiesced; recovery is not ready".into());
        }
        match target {
            RecoveryTarget::History(id) => {
                let data = self.driver.as_mut().ok_or("capture driver unavailable")?.history_recovery(id)?;
                if start != 0 || frames != data.frames || frames == 0 { return Err("history requires its complete frame range".into()); }
                if data.channels != data.metadata.channels
                    || metadata_digest(&data.metadata.bounds)?.1 != metadata_digest(&Some(data.bounds))?.1
                    || data.frames > data.bounds.target_frames
                    || data.bounds.retained_start.checked_add(data.frames).is_none_or(|end| end > data.bounds.retained_end) {
                    return Err("history window or channel metadata disagrees".into());
                }
                let owner = self.saved_owner(id, &data.metadata)?;
                let count = u64::try_from(data.samples().len()).map_err(|_| "history sample count overflow")?;
                if count > MAX_RECOVERY_SAMPLES || frames.checked_mul(data.channels.len() as u64) != Some(count) {
                    return Err("history exceeds recovery file limits".into());
                }
                let descriptor = RecoveryDescriptor { version:1, kind:RecoveryKind::History,
                    stream_generation:data.metadata.stream_generation, sample_rate:data.metadata.sample_rate,
                    source_channels:data.channels.clone(), start_frame:0, frames, raw_observation:None, owners:vec![owner] };
                let lease = reserve_page(&descriptor)?;
                Ok(Some(RecoveryPage { descriptor, samples:RecoverySamples::History(data), _lease:lease }))
            }
            RecoveryTarget::Live(id) => {
                let data = self.driver.as_mut().ok_or("capture driver unavailable")?.live_recovery(id)?;
                let owner = self.saved_owner(id, &data.metadata)?;
                let block = data.blocks.into_iter().find(|block| block.start == start && block.end.checked_sub(block.start) == Some(frames))
                    .ok_or("live recovery requires an exact retained block range")?;
                let count = u64::try_from(block.samples().len()).map_err(|_| "live sample count overflow")?;
                if frames == 0 || count > MAX_RECOVERY_SAMPLES || frames.checked_mul(data.metadata.channels.len() as u64) != Some(count) {
                    return Err("live block exceeds recovery file limits".into());
                }
                let descriptor = RecoveryDescriptor { version:1, kind:RecoveryKind::Live,
                    stream_generation:data.metadata.stream_generation, sample_rate:data.metadata.sample_rate,
                    source_channels:data.metadata.channels.clone(), start_frame:start, frames, raw_observation:None, owners:vec![owner] };
                let lease = reserve_page(&descriptor)?;
                Ok(Some(RecoveryPage { descriptor, samples:RecoverySamples::Live(block), _lease:lease }))
            }
            RecoveryTarget::Raw => {
                let Some(source) = self.driver.as_mut().ok_or("capture driver unavailable")?.raw_snapshot()? else {
                    self.raw_recovery = None;
                    return Ok(None);
                };
                if source.generation.is_none() || source.generation == Some(0) || source.channels == 0 {
                    return Err("raw source identity is incomplete".into());
                }
                if source.observation.block_start != source.start || source.observation.block_frames != source.frames
                    || source.observation.engine_commit_state != Some(RawCommitState::NotCommitted) {
                    return Err("raw source range or engine commitment state is inconsistent".into());
                }
                if source.owners.len() > self.max_active_sessions {
                    return Err("raw owner count exceeds the actor limit".into());
                }
                let mut owners = Vec::new();
                owners.try_reserve_exact(source.owners.len()).map_err(|_| "cannot allocate raw owner snapshots")?;
                for (id, metadata) in &source.owners {
                    if metadata.sample_rate != source.sample_rate || metadata.stream_generation != source.generation {
                        return Err("raw owner belongs to a different stream generation or rate".into());
                    }
                    if metadata.channels.iter().any(|channel| *channel >= source.channels) {
                        return Err("raw owner channel does not exist in the source".into());
                    }
                    owners.push(self.saved_owner(*id, metadata)?);
                }
                owners.sort_unstable_by_key(|owner| owner.capture_id);
                if owners.windows(2).any(|pair| pair[0].capture_id == pair[1].capture_id) {
                    return Err("duplicate raw owner".into());
                }
                let owner_digest = metadata_digest(&owners)?.1;
                let stale = match &self.raw_recovery {
                    Some(frozen) => source.start != frozen.source.start || source.frames != frozen.source.frames
                        || source.sample_rate != frozen.source.sample_rate || source.generation != frozen.source.generation
                        || source.channels != frozen.source.channels || source.observation != frozen.source.observation
                        || metadata_digest(&frozen.owners)?.1 != owner_digest,
                    None => false,
                };
                if stale { self.raw_recovery = None; }
                let frozen = if let Some(frozen) = &self.raw_recovery {
                    frozen.clone()
                } else {
                    RawFrozen { source, owners }
                };
                let source = &frozen.source;
                let end = source.start.checked_add(source.frames).ok_or("raw block range overflow")?;
                if start < source.start || start >= end { return Err("raw page start is outside the held block".into()); }
                let frame_bytes = source.channels.checked_mul(4).ok_or("raw frame size overflow")?;
                let maximum = MAX_RAW_PAGE_BYTES / frame_bytes;
                if maximum == 0 { return Err("raw frame exceeds page limit".into()); }
                let frames = if frames == 0 { (end - start).min(maximum as u64) } else { frames };
                if frames == 0 || frames > maximum as u64 || start.checked_add(frames).is_none_or(|next| next > end) {
                    return Err("raw page exceeds the held block or page limit".into());
                }
                let count = usize::try_from(frames).ok().and_then(|n| n.checked_mul(source.channels)).ok_or("raw page size overflow")?;
                let mut source_channels = Vec::new();
                source_channels.try_reserve_exact(source.channels).map_err(|_| "cannot allocate raw channel map")?;
                source_channels.extend(0..source.channels);
                let descriptor = RecoveryDescriptor { version:2, kind:RecoveryKind::RawInput,
                    stream_generation:source.generation, sample_rate:source.sample_rate,
                    source_channels, start_frame:start, frames,
                    raw_observation:Some(source.observation.clone()), owners:frozen.owners.clone() };
                let lease = reserve_page(&descriptor)?;
                let (mut samples, raw_lease) = allocate_raw_page(count)?;
                self.driver.as_mut().ok_or("capture driver unavailable")?.copy_raw(source, start - source.start, frames, &mut samples)?;
                if self.raw_recovery.is_none() { self.raw_recovery = Some(frozen); }
                Ok(Some(RecoveryPage { descriptor, samples:RecoverySamples::Raw { samples, _lease:raw_lease }, _lease:lease }))
            }
        }
    }

    #[cfg(test)]
    fn start(&mut self, request: StartRequest) -> StartResult {
        self.start_prepared(PreparedStart::new(&request).expect("valid test request"))
    }

    fn start_prepared(&mut self, prepared: PreparedStart) -> StartResult {
        let request = &prepared.request;
        let run_id = request.manifest.run_id.clone();
        if let Some(run) = self.runs.get(&run_id) {
            if run.manifest_digest != prepared.manifest_digest
                || run.request.duration != request.duration || run.request.channels != request.channels
                || run.request.directory != request.directory || run.request.trigger != request.trigger {
                return StartResult::Conflict;
            }
            return match run.status.capture_id {
                Some(capture_id) => StartResult::Accepted {
                    capture_id,
                    existing: true,
                },
                None if run.status.start_uncertain => StartResult::OutcomeUnknown {
                    reason: run.status.failure.clone().unwrap_or_default(),
                    existing: true,
                },
                None => StartResult::Rejected {
                    reason: run.status.failure.clone().unwrap_or_default(),
                    existing: true,
                },
            };
        }
        if self.runs.values().any(|run| {
            let old = &run.request.manifest;
            old.run_id.eq_ignore_ascii_case(&request.manifest.run_id)
                || old.run_id.eq_ignore_ascii_case(&request.manifest.audio_data_id)
                || old.audio_data_id.eq_ignore_ascii_case(&request.manifest.run_id)
                || old.audio_data_id.eq_ignore_ascii_case(&request.manifest.audio_data_id)
                || leaf_conflicts(&run.leaf, &prepared.leaf)
        }) {
            return StartResult::Conflict;
        }
        if self.phase != ActorPhase::Running {
            return StartResult::ShuttingDown;
        }
        if self.runs.len() >= self.max_runs {
            return StartResult::CapacityReached;
        }
        if self
            .runs
            .values()
            .filter(|run| !run.status.writer_retired)
            .count()
            >= self.max_active_sessions
        {
            return StartResult::CapacityReached;
        }
        let status = RunStatus {
            run_id: run_id.clone(),
            capture_id: None,
            phase: RunPhase::Pending,
            received_frames: 0,
            durable_frames: 0,
            manifest_path: request
                .directory
                .join(format!("{}.capture.json", request.manifest.audio_data_id)),
            wav_path: request.manifest.wav_path.clone(),
            report: None,
            snapshot: None,
            failure: None,
            source_failure: None,
            writer_retired: false,
            start_uncertain: true,
            business_complete: false,
        };
        // Retain the immutable request before entering a driver method: a
        // panic or indeterminate error cannot make a retry start another run.
        self.runs.insert(run_id.clone(), Run { request: prepared.request, manifest_digest: prepared.manifest_digest,
            leaf: prepared.leaf, status });
        enum Attempt { NotSubmitted(String), Returned(Result<CaptureId, DriverRequestError>), Panicked }
        let result = if let Some(error) = &self.driver_error {
            Attempt::NotSubmitted(error.clone())
        } else if let Some(driver) = &mut self.driver {
            let request = &self.runs.get(&run_id).expect("pending run retained").request;
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| driver.request(request))) {
                Ok(result) => Attempt::Returned(result),
                Err(_) => Attempt::Panicked,
            }
        } else {
            Attempt::NotSubmitted("capture driver is unavailable".into())
        };
        let (capture_id, phase, failure, response) = match result {
            Attempt::Returned(Ok(id)) if !self.by_capture.contains_key(&id) => {
                self.by_capture.insert(id, run_id.clone());
                (Some(id), RunPhase::Capturing, None, StartResult::Accepted { capture_id:id, existing:false })
            }
            Attempt::NotSubmitted(reason) => {
                (None, RunPhase::Rejected, Some(reason.clone()), StartResult::Rejected { reason, existing:false })
            }
            Attempt::Returned(Err(DriverRequestError::NotSubmitted(reason))) => {
                let reason = diagnostic(&reason);
                (None, RunPhase::Rejected, Some(reason.clone()), StartResult::Rejected { reason, existing:false })
            }
            other => {
                let reason = match other {
                    Attempt::Returned(Ok(_)) => {
                        let reason = "capture driver reused a live capture ID".to_owned();
                        self.quarantine_driver(reason.clone());
                        reason
                    }
                    Attempt::Returned(Err(DriverRequestError::OutcomeUnknown(error))) => {
                        let reason = format!("capture admission outcome unknown: {}", diagnostic(&error));
                        self.quarantine_driver(reason.clone());
                        reason
                    }
                    Attempt::Panicked => {
                        self.taint_driver("request");
                        "capture driver panicked; admission outcome unknown".to_owned()
                    }
                    Attempt::NotSubmitted(_) | Attempt::Returned(Err(DriverRequestError::NotSubmitted(_))) => unreachable!(),
                };
                self.driver_error.get_or_insert_with(|| reason.clone());
                self.phase = ActorPhase::Stopping;
                (None, RunPhase::Failed, Some(reason.clone()), StartResult::OutcomeUnknown { reason, existing:false })
            }
        };
        let run = self.runs.get_mut(&run_id).expect("pending run retained");
        run.status.capture_id = capture_id;
        run.status.phase = phase;
        run.status.failure = failure;
        run.status.start_uncertain = matches!(response, StartResult::OutcomeUnknown { .. });
        run.status.writer_retired = capture_id.is_none() && !run.status.start_uncertain;
        response
    }

    fn events(&mut self, events: Vec<CaptureEvent>) {
        for event in events {
            match event {
                CaptureEvent::SourceFailed { reason } => {
                    let reason = diagnostic(&reason);
                    if self.source_failure.is_none() {
                        self.source_failure = Some(reason.clone());
                    }
                    if self.phase == ActorPhase::Running {
                        self.phase = ActorPhase::Stopping;
                    }
                    for run in self.runs.values_mut() {
                        if matches!(
                            run.status.phase,
                            RunPhase::Capturing | RunPhase::AudioReceived
                        ) {
                            run.status
                                .source_failure
                                .get_or_insert_with(|| reason.clone());
                        }
                    }
                }
                CaptureEvent::RealtimePriorityDenied => {
                    self.realtime_priority_denied = true;
                }
                CaptureEvent::AudioReceived { id, frames }
                | CaptureEvent::PartialReceived { id, frames } => {
                    if let Some(run) = self.run_by_id(id) {
                        if frames < run.status.received_frames
                            || frames > run.request.manifest.expected_frames
                        {
                            run.status.failure = Some("invalid received-frame count".into());
                            run.status.phase = RunPhase::Failed;
                        } else {
                            run.status.received_frames = frames;
                            if run.status.phase == RunPhase::Capturing {
                                run.status.phase = RunPhase::AudioReceived;
                            }
                        }
                    }
                }
                CaptureEvent::JournaledProgress {
                    id,
                    frames,
                    manifest_path,
                } => {
                    if let Some(run) = self.run_by_id(id) {
                        if run.status.manifest_path == manifest_path
                            && frames >= run.status.durable_frames
                            && frames <= run.request.manifest.expected_frames
                        {
                            run.status.durable_frames = frames;
                        } else {
                            run.status.failure = Some("invalid journal progress".into());
                            run.status.phase = RunPhase::Failed;
                        }
                    }
                }
                CaptureEvent::JournaledDurable {
                    id,
                    report,
                    manifest_path,
                    ..
                } => {
                    if let Some(run) = self.run_by_id(id) {
                        let expected = run.request.manifest.expected_frames;
                        let valid = run.status.manifest_path == manifest_path
                            && report.path == run.request.manifest.wav_path
                            && report.outcome == WavOutcome::Complete
                            && report.error.is_none()
                            && report.header_durable
                            && report.expected_frames == expected
                            && report.received_frames == expected
                            && report.written_frames == expected
                            && report.durable_frames == expected;
                        run.status.durable_frames = report.durable_frames;
                        run.status.report = Some(report);
                        if valid && run.status.failure.is_none() {
                            run.status.phase = RunPhase::AudioDurable;
                        } else {
                            run.status.phase = RunPhase::Failed;
                            run.status
                                .failure
                                .get_or_insert_with(|| "invalid durable recording report".into());
                        }
                    }
                }
                CaptureEvent::JournaledPartial {
                    id,
                    report,
                    manifest_path,
                } => {
                    if let Some(run) = self.run_by_id(id) {
                        let valid = run.status.manifest_path == manifest_path
                            && report.path == run.request.manifest.wav_path
                            && report.outcome == WavOutcome::Partial
                            && report.expected_frames == run.request.manifest.expected_frames
                            && report.durable_frames <= report.written_frames
                            && report.written_frames <= report.received_frames
                            && report.received_frames <= report.expected_frames;
                        if let Some(error) = &report.error {
                            run.status.failure.get_or_insert_with(|| diagnostic(error));
                        }
                        run.status.durable_frames = report.durable_frames;
                        run.status.report = Some(report);
                        if valid {
                            run.status.phase = RunPhase::Partial;
                        } else {
                            run.status.phase = RunPhase::Failed;
                            run.status.failure = Some("unexpected partial recording path".into());
                        }
                    }
                }
                CaptureEvent::StoreFailed { id, error } => {
                    if let Some(run) = self.run_by_id(id) {
                        run.status.failure = Some(diagnostic(&error.to_string()));
                        run.status.phase = RunPhase::Failed;
                    }
                }
                // This actor never starts candidate-envelope sessions. An
                // envelope event is a protocol violation, not a legacy
                // recording result, even when its WAV was fully synchronized.
                CaptureEvent::EnvelopeReceived { id, .. }
                | CaptureEvent::EnvelopePartialReceived { id, .. }
                | CaptureEvent::EnvelopeProgress { id, .. }
                | CaptureEvent::EnvelopeDurable { id, .. }
                | CaptureEvent::EnvelopePartial { id, .. } => {
                    let reason = "unexpected candidate-envelope event in legacy capture actor".to_owned();
                    self.driver_error.get_or_insert_with(|| reason.clone());
                    self.source_failure.get_or_insert_with(|| reason.clone());
                    if self.phase == ActorPhase::Running { self.phase = ActorPhase::Stopping; }
                    for run in self.runs.values_mut() {
                        if matches!(run.status.phase, RunPhase::Capturing | RunPhase::AudioReceived) {
                            run.status.source_failure.get_or_insert_with(|| reason.clone());
                        }
                    }
                    if let Some(run) = self.run_by_id(id) {
                        run.status.phase = RunPhase::Failed;
                        run.status.failure = Some(reason);
                    }
                }
                // This actor creates only journaled requests. An unexpected
                // bare WAV event cannot prove a durable journal.
                CaptureEvent::AudioDurable { id, .. }
                | CaptureEvent::AudioDurableEarly { id, .. }
                | CaptureEvent::Partial { id, .. }
                | CaptureEvent::DurableProgress { id, .. } => {
                    if let Some(run) = self.run_by_id(id) {
                        run.status.phase = RunPhase::Failed;
                        run.status.failure = Some("unexpected non-journaled writer event".into());
                    }
                }
            }
        }
    }

    fn run_by_id(&mut self, id: CaptureId) -> Option<&mut Run> {
        let run_id = self.by_capture.get(&id)?;
        self.runs.get_mut(run_id)
    }

    fn poll(&mut self) {
        if self.driver_tainted { return; }
        if self.phase != ActorPhase::Stopped {
            if let Some(driver) = &mut self.driver {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| driver.pump())) {
                    Ok(events) => self.events(events),
                    Err(_) => { self.taint_driver("input pump"); return; }
                }
            }
        }
        // Every event has already been taken from the worker. Retire can still
        // fail until the writer really exits; retry without blocking capture.
        // Limit retire work per input pump; repeated O(sessions) worker polls
        // across many slow writers must not monopolize the capture thread.
        let eligible = |id: &CaptureId, run_id: &String| {
            self.runs.get(run_id).is_some_and(|run| {
                !run.status.writer_retired
                    && run.status.capture_id == Some(*id)
                    && matches!(
                        run.status.phase,
                        RunPhase::AudioDurable | RunPhase::Partial | RunPhase::Failed
                    )
            })
        };
        let id = self
            .by_capture
            .iter()
            .filter(|(id, run)| {
                self.retire_cursor.is_none_or(|cursor| **id > cursor) && eligible(id, run)
            })
            .map(|(&id, _)| id)
            .next()
            .or_else(|| {
                self.by_capture
                    .iter()
                    .find(|(id, run)| eligible(id, run))
                    .map(|(&id, _)| id)
            });
        if let Some(id) = id {
            self.retire_cursor = Some(id);
            let result = match self.driver.as_mut() {
                Some(driver) => match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| driver.retire(id))) {
                    Ok(result) => result.ok(),
                    Err(_) => { self.taint_driver("writer retirement"); return; }
                },
                None => None,
            };
            if let Some(snapshot) = result {
                if let Some(run) = self.run_by_id(id) {
                    if run.status.phase == RunPhase::AudioDurable
                        && (!snapshot.complete
                            || snapshot.bounds.is_none()
                            || snapshot.id != id
                            || snapshot.target_frames != run.request.manifest.expected_frames
                            || snapshot.retained_frames != run.request.manifest.expected_frames)
                    {
                        run.status.phase = RunPhase::Failed;
                        run.status.failure =
                            Some("durable report disagrees with capture snapshot".into());
                    }
                    run.status.snapshot = Some(snapshot);
                    run.status.writer_retired = true;
                }
            }
        }
    }

    fn shutdown(&mut self, timeout: Duration) -> ShutdownStatus {
        if self.phase == ActorPhase::Stopped {
            return self.shutdown_status;
        }
        if self.driver_tainted { return self.shutdown_status; }
        self.phase = ActorPhase::Stopping;
        if let Some(driver) = &mut self.driver {
            let report = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| driver.shutdown(timeout))) {
                Ok(report) => report,
                Err(_) => { self.taint_driver("shutdown"); return self.shutdown_status; }
            };
            self.events(report.events);
            let unresolved = self.runs.values().any(|run| run.status.start_uncertain);
            let writers_settled = report.writers_settled && !unresolved;
            let complete = report.source_quiescent == Some(true) && writers_settled;
            self.shutdown_status = ShutdownStatus {
                source_quiescent: report.source_quiescent,
                writers_settled,
                complete,
            };
            if complete {
                // A teardown report is a resource-lifetime proof, not a
                // substitute for each recording's journal terminal event.
                for run in self.runs.values_mut() {
                    if matches!(
                        run.status.phase,
                        RunPhase::Capturing | RunPhase::AudioReceived
                    ) {
                        run.status.phase = RunPhase::Failed;
                        run.status.failure =
                            Some("writer settled without a journal terminal report".into());
                    }
                }
                self.phase = ActorPhase::Stopped;
            }
        }
        self.shutdown_status
    }
}

fn actor_loop(
    options: ActorOptions,
    receiver: Receiver<Command>,
    driver: Result<Box<dyn CaptureDriver>, String>,
) {
    let mut state = ActorState::new(driver, options.max_runs, options.max_active_sessions);
    loop {
        state.poll();
        let command = match receiver.recv_timeout(options.poll_interval) {
            Ok(command) => command,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // No caller can acknowledge shutdown now, but keep the driver
                // alive and retry teardown rather than abandoning its writers.
                while state.driver.is_some() && !state.shutdown(Duration::from_millis(10)).complete
                {
                    thread::sleep(options.poll_interval);
                }
                return;
            }
        };
        match command {
            Command::Start(request, reply) => {
                let _ = reply.send(state.start_prepared(request));
            }
            Command::RunStatus(id, reply) => {
                let _ = reply.send(state.runs.get(&id).map(|run| run.status.clone()));
            }
            Command::Status(reply) => {
                let _ = reply.send(state.status());
            }
            Command::Shutdown(timeout, reply) => {
                let _ = reply.send(state.shutdown(timeout));
            }
            #[cfg(windows)]
            Command::RecoveryInventory(reply) => {
                let result = if state.driver_tainted { Err("capture driver is quarantined for inspection".to_owned()) }
                    else { match std::panic::catch_unwind(std::panic::AssertUnwindSafe(||
                        state.driver.as_mut().ok_or_else(|| "capture driver unavailable".to_owned())
                            .and_then(|driver| inventory_if_source_ready(driver.as_mut())))) {
                        Ok(result) => result,
                        Err(_) => { state.taint_driver("recovery inventory"); Err("capture recovery is unavailable after a panic".into()) }
                    }};
                let _ = reply.send(result);
            }
            #[cfg(windows)]
            Command::RecoveryPage(target, start, frames, reply) => {
                let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| state.recovery_page(target, start, frames))) {
                    Ok(result) => result,
                    Err(_) => { state.taint_driver("recovery page"); Err("capture recovery is unavailable after a panic".into()) }
                };
                let _ = reply.send(result);
            }
        }
        // Only one command per pump: a flooded control queue cannot starve
        // input merely by remaining nonempty. Driver/OS stalls can still occur.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture_manifest::LegacyMetadata;
    use serde_json::json;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};

    #[derive(Default)]
    struct FakeState {
        starts: usize,
        pumps: usize,
        events: VecDeque<CaptureEvent>,
        may_retire: bool,
        shutdown_attempts: usize,
        shutdown_results: VecDeque<bool>,
    }

    struct FakeDriver {
        state: Arc<Mutex<FakeState>>,
        initialize_fails: bool,
        request_gate: Option<Arc<(Mutex<bool>, Condvar)>>,
        request_entered: Option<mpsc::Sender<()>>,
        shutdown_gate: Option<Arc<(Mutex<bool>, Condvar)>>,
        shutdown_entered: Option<mpsc::Sender<()>>,
    }
    impl CaptureDriver for FakeDriver {
        fn initialize(&mut self) -> Result<(), String> {
            if self.initialize_fails {
                Err("injected initialization failure".into())
            } else {
                Ok(())
            }
        }
        fn request(&mut self, _: &StartRequest) -> Result<CaptureId, DriverRequestError> {
            if let Some(gate) = self.request_gate.take() {
                if let Some(signal) = self.request_entered.take() {
                    let _ = signal.send(());
                }
                let (lock, wake) = &*gate;
                let mut ready = lock.lock().unwrap();
                while !*ready {
                    ready = wake.wait(ready).unwrap();
                }
            }
            let mut state = self.state.lock().unwrap();
            state.starts += 1;
            Ok(state.starts as u64)
        }
        fn pump(&mut self) -> Vec<CaptureEvent> {
            let mut state = self.state.lock().unwrap();
            state.pumps += 1;
            state.events.drain(..).collect()
        }
        fn retire(&mut self, id: CaptureId) -> Result<CaptureSnapshot, String> {
            if !self.state.lock().unwrap().may_retire {
                return Err("writer still running".into());
            }
            Ok(CaptureSnapshot {
                id,
                bounds: Some(crate::audio::CaptureBounds {
                    requested_monotonic_seconds: 1.0,
                    attach_monotonic_seconds: 1.0,
                    attach_sample: 0,
                    timing_quality: crate::audio::TimingQuality::UnverifiedCaptureClock,
                    warmup_frames: 2400,
                    target_frames: 48_000,
                    retained_start: 2400,
                    retained_end: 50_400,
                }),
                retained_frames: 48_000,
                target_frames: 48_000,
                frozen: false,
                complete: true,
            })
        }
        fn shutdown(&mut self, _: Duration) -> ShutdownReport {
            if let Some(gate) = self.shutdown_gate.take() {
                if let Some(signal) = self.shutdown_entered.take() {
                    let _ = signal.send(());
                }
                let (lock, wake) = &*gate;
                let mut ready = lock.lock().unwrap();
                while !*ready {
                    ready = wake.wait(ready).unwrap();
                }
            }
            let mut state = self.state.lock().unwrap();
            state.shutdown_attempts += 1;
            let completed = state.shutdown_results.pop_front().unwrap_or(true);
            ShutdownReport {
                source_quiescent: Some(completed),
                writers_settled: completed,
                events: state.events.drain(..).collect(),
            }
        }
    }

    #[derive(Clone, Copy)]
    enum PanicPoint { Initialize, Request, RequestError, NotSubmitted, Pump, Shutdown }
    #[derive(Default)]
    struct PanicCounts {
        starts: AtomicUsize,
        pumps: AtomicUsize,
        shutdowns: AtomicUsize,
        drops: AtomicUsize,
    }
    struct PanicDriver { point: PanicPoint, counts: Arc<PanicCounts> }
    impl Drop for PanicDriver {
        fn drop(&mut self) { self.counts.drops.fetch_add(1, Ordering::AcqRel); }
    }
    impl CaptureDriver for PanicDriver {
        fn initialize(&mut self) -> Result<(), String> {
            if matches!(self.point, PanicPoint::Initialize) { panic!("injected initialize panic"); }
            Ok(())
        }
        fn request(&mut self, _: &StartRequest) -> Result<CaptureId, DriverRequestError> {
            if matches!(self.point, PanicPoint::NotSubmitted) {
                return Err(DriverRequestError::NotSubmitted("injected proven rejection".into()));
            }
            self.counts.starts.fetch_add(1, Ordering::AcqRel); // observable side effect first
            if matches!(self.point, PanicPoint::Request) { panic!("injected request panic"); }
            if matches!(self.point, PanicPoint::RequestError) {
                return Err(DriverRequestError::OutcomeUnknown("injected uncertain admission".into()));
            }
            Ok(1)
        }
        fn pump(&mut self) -> Vec<CaptureEvent> {
            self.counts.pumps.fetch_add(1, Ordering::AcqRel);
            if matches!(self.point, PanicPoint::Pump) { panic!("injected pump panic"); }
            Vec::new()
        }
        fn retire(&mut self, _: CaptureId) -> Result<CaptureSnapshot, String> { Err("not retired".into()) }
        fn shutdown(&mut self, _: Duration) -> ShutdownReport {
            self.counts.shutdowns.fetch_add(1, Ordering::AcqRel);
            if matches!(self.point, PanicPoint::Shutdown) { panic!("injected shutdown panic"); }
            ShutdownReport { source_quiescent:Some(true), writers_settled:true, events:Vec::new() }
        }
    }

    #[test]
    fn request_panic_preserves_pending_run_and_retains_driver_on_disconnect() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let counts = Arc::new(PanicCounts::default());
        let driver_counts = Arc::clone(&counts);
        let actor = CaptureActor::spawn_with_factory(ActorOptions::default(), move ||
            Ok(Box::new(PanicDriver { point:PanicPoint::Request, counts:driver_counts }))).unwrap();
        let request = request(&directory, "panic");
        assert!(matches!(actor.start(&request, Duration::from_secs(1)).unwrap(),
            StartResult::OutcomeUnknown { existing:false, .. }));
        assert!(matches!(actor.start(&request, Duration::from_secs(1)).unwrap(),
            StartResult::OutcomeUnknown { existing:true, .. }));
        let status = actor.run_status("panic", Duration::from_secs(1)).unwrap().unwrap();
        assert!(status.start_uncertain);
        assert_eq!(status.phase, RunPhase::Failed);
        assert_eq!(counts.starts.load(Ordering::Acquire), 1);
        assert!(!actor.shutdown(Duration::from_millis(10), Duration::from_secs(1)).unwrap().complete);
        drop(actor);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(counts.drops.load(Ordering::Acquire), 0);
        assert_eq!(counts.shutdowns.load(Ordering::Acquire), 0);
    }

    #[test]
    fn uncertain_driver_error_never_retries_or_reports_safe_shutdown() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let counts = Arc::new(PanicCounts::default());
        let mut actor = ActorState::new(Ok(Box::new(PanicDriver { point:PanicPoint::RequestError,
            counts:Arc::clone(&counts) })), 4, 2);
        let request = request(&directory, "uncertain");
        assert!(matches!(actor.start(request.clone()), StartResult::OutcomeUnknown { existing:false, .. }));
        assert!(matches!(actor.start(request), StartResult::OutcomeUnknown { existing:true, .. }));
        let shutdown = actor.shutdown(Duration::from_millis(10));
        assert_eq!(shutdown.source_quiescent, None);
        assert!(!shutdown.complete && !shutdown.writers_settled);
        assert_eq!(counts.starts.load(Ordering::Acquire), 1);
        assert_eq!(counts.shutdowns.load(Ordering::Acquire), 0);
    }

    #[test]
    fn proven_not_submitted_rejects_without_stopping_other_capture() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let counts = Arc::new(PanicCounts::default());
        let mut actor = ActorState::new(Ok(Box::new(PanicDriver { point:PanicPoint::NotSubmitted,
            counts:Arc::clone(&counts) })), 4, 2);
        let request = request(&directory, "rejected");
        assert!(matches!(actor.start(request.clone()), StartResult::Rejected { existing:false, .. }));
        assert!(matches!(actor.start(request), StartResult::Rejected { existing:true, .. }));
        assert_eq!(actor.phase, ActorPhase::Running);
        assert!(!actor.driver_tainted);
        actor.poll();
        assert_eq!(counts.starts.load(Ordering::Acquire), 0);
        assert_eq!(counts.pumps.load(Ordering::Acquire), 1);
    }

    #[test]
    fn envelope_event_cannot_be_mistaken_for_legacy_recording_success() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let counts = Arc::new(PanicCounts::default());
        let mut state = ActorState::new(Ok(Box::new(PanicDriver { point:PanicPoint::Shutdown,
            counts:Arc::clone(&counts) })), 4, 2);
        assert!(matches!(state.start(request(&directory, "unexpected-envelope")), StartResult::Accepted { capture_id:1, .. }));
        state.events(vec![CaptureEvent::EnvelopeReceived { id:1, frames:48_000 }]);
        let status = &state.runs["unexpected-envelope"].status;
        assert_eq!(status.phase, RunPhase::Failed);
        assert!(!status.business_complete);
        assert!(status.failure.as_deref().unwrap().contains("candidate-envelope"));
        assert_eq!(state.phase, ActorPhase::Stopping);
    }

    #[cfg(windows)]
    #[test]
    fn cpal_preflight_rejects_mismatches_before_any_driver_side_effect() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let valid = request(&directory, "preflight");
        assert!(validate_cpal_request(&valid, 48_000, 1).is_ok());
        assert!(validate_cpal_request(&valid, 44_100, 1).is_err());
        assert!(validate_cpal_request(&valid, 48_000, 0).is_err());
        let mut bad = valid.clone();
        bad.manifest.expected_frames -= 1;
        assert!(validate_cpal_request(&bad, 48_000, 1).is_err());
        bad = valid.clone();
        bad.manifest.source_channels = vec![1];
        assert!(validate_cpal_request(&bad, 48_000, 1).is_err());
        bad = valid.clone();
        bad.trigger = Instant::now() + Duration::from_secs(1);
        assert!(validate_cpal_request(&bad, 48_000, 1).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_reserved_recording_name_is_rejected_before_enqueue() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let counts = Arc::new(Mutex::new(FakeState::default()));
        let actor = actor(Arc::clone(&counts), ActorOptions::default());
        for name in ["CON.wav", "COM¹.wav", "AUX.test.wav", "normal.wav."] {
            let mut invalid = request(&directory, "unsafe-path");
            invalid.manifest.wav_path = directory.join(name);
            assert!(matches!(actor.start(&invalid, Duration::from_secs(1)), Err(CallError::Invalid(_))), "{name}");
        }
        assert_eq!(counts.lock().unwrap().starts, 0);
        assert_eq!(actor.status(Duration::from_secs(1)).unwrap().runs, 0);
        assert!(actor.shutdown(Duration::from_millis(10), Duration::from_secs(1)).unwrap().complete);
    }

    #[test]
    fn driver_panics_quarantine_owner_and_do_not_claim_shutdown() {
        for point in [PanicPoint::Initialize, PanicPoint::Pump, PanicPoint::Shutdown] {
            let counts = Arc::new(PanicCounts::default());
            let mut actor = ActorState::new(Ok(Box::new(PanicDriver { point, counts:Arc::clone(&counts) })), 4, 2);
            match point {
                PanicPoint::Initialize => {}
                PanicPoint::Pump => actor.poll(),
                PanicPoint::Shutdown => { let _ = actor.shutdown(Duration::from_millis(1)); }
                _ => unreachable!(),
            }
            assert!(actor.driver_tainted);
            let pumps = counts.pumps.load(Ordering::Acquire);
            let shutdowns = counts.shutdowns.load(Ordering::Acquire);
            actor.poll();
            assert!(!actor.shutdown(Duration::from_millis(1)).complete);
            assert_eq!(counts.pumps.load(Ordering::Acquire), pumps);
            assert_eq!(counts.shutdowns.load(Ordering::Acquire), shutdowns);
            assert_eq!(counts.drops.load(Ordering::Acquire), 0);
        }
    }

    #[test]
    fn pump_or_shutdown_panic_keeps_driver_after_actor_handle_disconnects() {
        for point in [PanicPoint::Pump, PanicPoint::Shutdown] {
            let counts = Arc::new(PanicCounts::default());
            let driver_counts = Arc::clone(&counts);
            let actor = CaptureActor::spawn_with_factory(ActorOptions::default(), move ||
                Ok(Box::new(PanicDriver { point, counts:driver_counts }))).unwrap();
            if matches!(point, PanicPoint::Shutdown) {
                assert!(!actor.shutdown(Duration::from_millis(10), Duration::from_secs(1)).unwrap().complete);
            }
            let status = actor.status(Duration::from_secs(1)).unwrap();
            assert_eq!(status.phase, ActorPhase::Stopping);
            assert!(status.driver_error.unwrap().contains("panicked"));
            let shutdowns = counts.shutdowns.load(Ordering::Acquire);
            drop(actor);
            std::thread::sleep(Duration::from_millis(30));
            assert_eq!(counts.drops.load(Ordering::Acquire), 0);
            assert_eq!(counts.shutdowns.load(Ordering::Acquire), shutdowns);
        }
    }

    fn actor(state: Arc<Mutex<FakeState>>, options: ActorOptions) -> CaptureActor {
        CaptureActor::spawn_with_factory(options, move || {
            Ok(Box::new(FakeDriver {
                state,
                initialize_fails: false,
                request_gate: None,
                request_entered: None,
                shutdown_gate: None,
                shutdown_entered: None,
            }))
        })
        .unwrap()
    }

    fn request(directory: &std::path::Path, id: &str) -> StartRequest {
        StartRequest {
            duration: Duration::from_secs(1),
            channels: vec![0],
            directory: directory.to_owned(),
            trigger: Instant::now(),
            manifest: CaptureManifest::new(
                id.into(),
                format!("{id}-audio"),
                directory.join(format!("{id}.wav")),
                48_000,
                vec![0],
                48_000,
                LegacyMetadata {
                    product_model: "test".into(),
                    record_date: "2026-11-16".into(),
                    barcode: None,
                    analyse_config: None,
                },
                json!({}),
                json!({}),
                json!({}),
            )
            .unwrap(),
        }
    }

    #[cfg(windows)]
    struct FakeRecoveryDriver { raw: RawSnapshot, samples: Vec<f32>, ready: bool,
        history_reads: Arc<AtomicUsize>, history: Option<HistoryRecovery> }
    #[cfg(windows)]
    impl CaptureDriver for FakeRecoveryDriver {
        fn initialize(&mut self) -> Result<(), String> { Ok(()) }
        fn request(&mut self, _: &StartRequest) -> Result<CaptureId, DriverRequestError> { Ok(1) }
        fn pump(&mut self) -> Vec<CaptureEvent> { Vec::new() }
        fn retire(&mut self, _: CaptureId) -> Result<CaptureSnapshot, String> { Err("not retired".into()) }
        fn shutdown(&mut self, _: Duration) -> ShutdownReport {
            ShutdownReport { source_quiescent: Some(true), writers_settled: false, events: Vec::new() }
        }
        fn source_recovery_ready(&self) -> bool { self.ready }
        fn recovery_inventory(&mut self) -> Result<RecoveryInventory, String> {
            self.history_reads.fetch_add(1, Ordering::AcqRel);
            Err("inventory unavailable in fake".into())
        }
        fn history_recovery(&mut self, _: CaptureId) -> Result<HistoryRecovery, String> {
            self.history_reads.fetch_add(1, Ordering::AcqRel);
            self.history.clone().ok_or_else(|| "history unavailable".into())
        }
        fn raw_snapshot(&mut self) -> Result<Option<RawSnapshot>, String> { Ok(Some(self.raw.clone())) }
        fn copy_raw(&mut self, source:&RawSnapshot, offset:u64, frames:u64, output:&mut[f32]) -> Result<(), String> {
            if source.start != self.raw.start || source.frames != self.raw.frames || source.sample_rate != self.raw.sample_rate
                || source.generation != self.raw.generation || source.channels != self.raw.channels || source.observation != self.raw.observation
                || offset.checked_add(frames).is_none_or(|end| end > self.raw.frames) {
                return Err("invalid fake raw range".into());
            }
            let begin = offset as usize * self.raw.channels;
            let end = begin + frames as usize * self.raw.channels;
            if output.len() != end - begin { return Err("fake output size mismatch".into()); }
            output.copy_from_slice(&self.samples[begin..end]);
            Ok(())
        }
    }

    #[cfg(windows)]
    struct ChangingRawDriver {
        inner: FakeRecoveryDriver,
        current: Arc<Mutex<RawSnapshot>>,
    }

    #[cfg(windows)]
    impl CaptureDriver for ChangingRawDriver {
        fn initialize(&mut self) -> Result<(), String> { self.inner.initialize() }
        fn request(&mut self, request: &StartRequest) -> Result<CaptureId, DriverRequestError> { self.inner.request(request) }
        fn pump(&mut self) -> Vec<CaptureEvent> { self.inner.pump() }
        fn retire(&mut self, id: CaptureId) -> Result<CaptureSnapshot, String> { self.inner.retire(id) }
        fn shutdown(&mut self, timeout: Duration) -> ShutdownReport { self.inner.shutdown(timeout) }
        fn source_recovery_ready(&self) -> bool { self.inner.source_recovery_ready() }
        fn raw_snapshot(&mut self) -> Result<Option<RawSnapshot>, String> {
            Ok(Some(self.current.lock().unwrap().clone()))
        }
        fn copy_raw(&mut self, source: &RawSnapshot, offset: u64, frames: u64, output: &mut [f32]) -> Result<(), String> {
            self.inner.raw = self.current.lock().unwrap().clone();
            self.inner.copy_raw(source, offset, frames, output)
        }
    }

    #[cfg(windows)]
    #[test]
    fn raw_page_refreshes_owner_when_writer_progress_changes() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let request = request(&directory, "raw-owner-progress");
        let metadata = RecoveryMetadata { sample_rate:48_000, stream_generation:Some(7),
            run_id:Some(request.manifest.run_id.clone()), audio_data_id:Some(request.manifest.audio_data_id.clone()),
            planned_wav_path:Some(request.manifest.wav_path.clone()), actual_wav_path:None,
            channels:vec![0], bounds:None, requested_monotonic_seconds:Some(1.0),
            warmup_frames:Some(2_400), target_frames:Some(48_000), durable_frames:0,
            manifest_snapshot:Some(request.manifest.clone()) };
        let raw = RawSnapshot { start:100, frames:2, sample_rate:48_000, generation:Some(7), channels:1,
            observation:RawObservation { block_start:100, block_frames:2,
                engine_commit_state:Some(RawCommitState::NotCommitted), callback_seconds_bits:1.0_f64.to_bits(),
                capture_delay_seconds_bits:None, capture_clock_verified:false, wasapi_capture_nanos:None,
                wasapi_callback_nanos:None, wasapi_validity:None, first_unprojected_sample:Some(100),
                first_software_rejected_sample:None, backend_faults:0, input_fault:None }, owners:vec![(1, metadata)] };
        let current = Arc::new(Mutex::new(raw.clone()));
        let inner = FakeRecoveryDriver { raw, samples:vec![1.0, 2.0], ready:true,
            history_reads:Arc::new(AtomicUsize::new(0)), history:None };
        let mut state = ActorState::new(Ok(Box::new(ChangingRawDriver { inner, current:Arc::clone(&current) })), 4, 2);
        assert!(matches!(state.start(request), StartResult::Accepted { capture_id:1, .. }));
        state.phase = ActorPhase::Stopping;
        let first = state.recovery_page(RecoveryTarget::Raw, 100, 1).unwrap().unwrap();
        assert_eq!(first.descriptor().owners[0].durable_frames, 0);
        current.lock().unwrap().owners[0].1.durable_frames = 1;
        let second = state.recovery_page(RecoveryTarget::Raw, 101, 1).unwrap().unwrap();
        assert_eq!(second.descriptor().owners[0].durable_frames, 1);
        assert_eq!(first.descriptor().owners[0].durable_frames, 0);
        assert_eq!(second.samples(), &[2.0]);
    }

    #[cfg(windows)]
    #[test]
    fn stopped_raw_pages_are_bounded_immutable_and_confirmation_is_disabled() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let request = request(&directory, "raw-fixture");
        let metadata = RecoveryMetadata { sample_rate:48_000, stream_generation:Some(7),
            run_id:Some(request.manifest.run_id.clone()), audio_data_id:Some(request.manifest.audio_data_id.clone()),
            planned_wav_path:Some(request.manifest.wav_path.clone()), actual_wav_path:None,
            channels:vec![0], bounds:None, requested_monotonic_seconds:Some(-0.0),
            warmup_frames:Some(2_400), target_frames:Some(48_000), durable_frames:0,
            manifest_snapshot:Some(request.manifest.clone()) };
        let raw = RawSnapshot { start:100, frames:5, sample_rate:48_000, generation:Some(7), channels:1,
            observation:RawObservation { block_start:100, block_frames:5, engine_commit_state:Some(RawCommitState::NotCommitted), callback_seconds_bits:1.0_f64.to_bits(),
                capture_delay_seconds_bits:Some(0.1_f64.to_bits()), capture_clock_verified:false,
                wasapi_capture_nanos:None, wasapi_callback_nanos:None, wasapi_validity:None,
                first_unprojected_sample:Some(100), first_software_rejected_sample:None,
                backend_faults:0, input_fault:None }, owners:vec![(1, metadata)] };
        let input = vec![0.0, -0.0, f32::from_bits(0x7fc01234), 3.0, 4.0];
        let driver = FakeRecoveryDriver { raw, samples:input.clone(), ready:true,
            history_reads:Arc::new(AtomicUsize::new(0)), history:None };
        let mut state = ActorState::new(Ok(Box::new(driver)), 4, 2);
        assert!(matches!(state.start(request.clone()), StartResult::Accepted { capture_id:1, .. }));
        assert!(state.recovery_page(RecoveryTarget::Raw, 100, 2).is_err()); // active source
        state.phase = ActorPhase::Stopping;
        assert!(state.recovery_page(RecoveryTarget::Raw, 99, 1).is_err());
        assert!(state.raw_recovery.is_none()); // invalid request keeps no frozen snapshot
        let first = state.recovery_page(RecoveryTarget::Raw, 100, 2).unwrap().unwrap();
        assert_eq!(first.samples().iter().map(|f| f.to_bits()).collect::<Vec<_>>(), input[..2].iter().map(|f| f.to_bits()).collect::<Vec<_>>());
        assert_eq!(first.descriptor().owners[0].requested_seconds_bits, Some((-0.0_f64).to_bits()));
        assert_eq!(first.descriptor().owners[0].original_manifest.as_ref(), Some(&request.manifest));
        let second = state.recovery_page(RecoveryTarget::Raw, 102, 2).unwrap().unwrap();
        assert_eq!(second.samples().iter().map(|f| f.to_bits()).collect::<Vec<_>>(), input[2..4].iter().map(|f| f.to_bits()).collect::<Vec<_>>());
        state.raw_recovery = None; // simulate a new block while output pages occupy the budget
        assert!(state.recovery_page(RecoveryTarget::Raw, 104, 1).is_err()); // page count cap
        assert!(state.raw_recovery.is_none()); // budget rejection does not freeze metadata
        drop(second);
        let last = state.recovery_page(RecoveryTarget::Raw, 104, 0).unwrap().unwrap();
        assert_eq!(last.samples(), &[4.0]);
        state.raw_recovery.as_mut().unwrap().source.start = 999; // old block was processed
        drop(last);
        let refreshed = state.recovery_page(RecoveryTarget::Raw, 100, 1).unwrap().unwrap();
        assert_eq!(refreshed.descriptor().start_frame, 100);
        assert_eq!(state.raw_recovery.as_ref().unwrap().source.start, 100);
        drop(refreshed);
        assert!(state.recovery_page(RecoveryTarget::Raw, 99, 1).is_err());
        assert!(state.recovery_page(RecoveryTarget::Raw, 100, u64::MAX).is_err());

        let anchor = crate::anchored_wav::AnchoredDirectory::open(&directory).unwrap();
        let identity = anchor.identity().clone();
        let file = anchor.create_recovery("RAW00001.JCR", &identity).unwrap();
        let receipt = crate::recovery_spool::persist_recovery(file, first.descriptor().clone(), first.samples()).unwrap();
        let actor = actor(Arc::new(Mutex::new(FakeState::default())), ActorOptions::default());
        match actor.confirm_recovery("op-1".into(), RecoveryTarget::Raw, vec![receipt], Duration::from_millis(10)) {
            Err(RecoverySubmitError::NotSubmitted { receipts, .. }) => assert_eq!(receipts.len(), 1),
            _ => panic!("confirmation must remain disabled"),
        }
        assert_eq!(state.raw_recovery.as_ref().unwrap().source.start, 100); // original remains held
    }

    #[cfg(windows)]
    #[test]
    fn raw_page_rejects_wrong_generation_and_changed_original_manifest() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let request = request(&directory, "bad-raw");
        for wrong_generation in [false, true] {
            let mut manifest = request.manifest.clone();
            if !wrong_generation { manifest.config_snapshot = json!({"changed":true}); }
            let metadata = RecoveryMetadata { sample_rate:48_000, stream_generation:Some(if wrong_generation {8} else {7}),
                run_id:Some(request.manifest.run_id.clone()), audio_data_id:Some(request.manifest.audio_data_id.clone()),
                planned_wav_path:Some(request.manifest.wav_path.clone()), actual_wav_path:None,
                channels:vec![0], bounds:None, requested_monotonic_seconds:Some(1.0), warmup_frames:Some(2400),
                target_frames:Some(48_000), durable_frames:0, manifest_snapshot:Some(manifest) };
            let raw = RawSnapshot { start:100, frames:1, sample_rate:48_000, generation:Some(7), channels:1,
                observation:RawObservation { block_start:100, block_frames:1, engine_commit_state:Some(RawCommitState::NotCommitted), callback_seconds_bits:1.0_f64.to_bits(),
                    capture_delay_seconds_bits:None, capture_clock_verified:false, wasapi_capture_nanos:None,
                    wasapi_callback_nanos:None, wasapi_validity:None, first_unprojected_sample:Some(100),
                    first_software_rejected_sample:None, backend_faults:0, input_fault:None }, owners:vec![(1,metadata)] };
            let mut state = ActorState::new(Ok(Box::new(FakeRecoveryDriver { raw, samples:vec![1.0], ready:true,
                history_reads:Arc::new(AtomicUsize::new(0)), history:None })), 4, 2);
            assert!(matches!(state.start(request.clone()), StartResult::Accepted { .. }));
            state.phase = ActorPhase::Stopping;
            assert!(state.recovery_page(RecoveryTarget::Raw, 100, 1).is_err());
            assert!(state.raw_recovery.is_none());
        }
    }

    #[cfg(windows)]
    #[test]
    fn stopped_phase_without_quiescence_rejects_history_before_access() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let request = request(&directory, "not-quiescent");
        let reads = Arc::new(AtomicUsize::new(0));
        let raw = RawSnapshot { start:0, frames:1, sample_rate:48_000, generation:Some(7), channels:1,
            observation:RawObservation { block_start:0, block_frames:1, engine_commit_state:Some(RawCommitState::NotCommitted), callback_seconds_bits:0,
                capture_delay_seconds_bits:None, capture_clock_verified:false, wasapi_capture_nanos:None,
                wasapi_callback_nanos:None, wasapi_validity:None, first_unprojected_sample:None,
                first_software_rejected_sample:None, backend_faults:0, input_fault:None }, owners:vec![] };
        let mut state = ActorState::new(Ok(Box::new(FakeRecoveryDriver { raw, samples:vec![0.0], ready:false,
            history_reads:Arc::clone(&reads), history:None })), 4, 2);
        assert!(matches!(state.start(request), StartResult::Accepted { .. }));
        state.phase = ActorPhase::Stopping;
        assert!(state.recovery_page(RecoveryTarget::History(1), 0, 1).is_err());
        assert!(inventory_if_source_ready(state.driver.as_mut().unwrap().as_mut()).is_err());
        assert_eq!(reads.load(Ordering::Acquire), 0);
    }

    #[cfg(windows)]
    #[test]
    fn raw_page_rejects_owner_channel_outside_source() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let mut request = request(&directory, "bad-raw-channel");
        request.channels = vec![1];
        request.manifest.source_channels = vec![1];
        let metadata = RecoveryMetadata { sample_rate:48_000, stream_generation:Some(7),
            run_id:Some(request.manifest.run_id.clone()), audio_data_id:Some(request.manifest.audio_data_id.clone()),
            planned_wav_path:Some(request.manifest.wav_path.clone()), actual_wav_path:None,
            channels:vec![1], bounds:None, requested_monotonic_seconds:Some(1.0), warmup_frames:Some(2400),
            target_frames:Some(48_000), durable_frames:0, manifest_snapshot:Some(request.manifest.clone()) };
        let raw = RawSnapshot { start:100, frames:1, sample_rate:48_000, generation:Some(7), channels:1,
            observation:RawObservation { block_start:100, block_frames:1, engine_commit_state:Some(RawCommitState::NotCommitted), callback_seconds_bits:1.0_f64.to_bits(),
                capture_delay_seconds_bits:None, capture_clock_verified:false, wasapi_capture_nanos:None,
                wasapi_callback_nanos:None, wasapi_validity:None, first_unprojected_sample:None,
                first_software_rejected_sample:None, backend_faults:0, input_fault:None }, owners:vec![(1,metadata)] };
        let mut state = ActorState::new(Ok(Box::new(FakeRecoveryDriver { raw, samples:vec![1.0], ready:true,
            history_reads:Arc::new(AtomicUsize::new(0)), history:None })), 4, 2);
        assert!(matches!(state.start(request), StartResult::Accepted { .. }));
        state.phase = ActorPhase::Stopping;
        assert!(state.recovery_page(RecoveryTarget::Raw, 100, 1).is_err());
        assert!(state.raw_recovery.is_none());
    }

    #[cfg(windows)]
    #[test]
    fn raw_page_never_mislabels_a_committed_or_unknown_block() {
        for state_value in [None, Some(RawCommitState::Committed)] {
            let raw = RawSnapshot { start:100, frames:1, sample_rate:48_000, generation:Some(7), channels:1,
                observation:RawObservation { block_start:100, block_frames:1, engine_commit_state:state_value,
                    callback_seconds_bits:1.0_f64.to_bits(), capture_delay_seconds_bits:None,
                    capture_clock_verified:false, wasapi_capture_nanos:None, wasapi_callback_nanos:None,
                    wasapi_validity:None, first_unprojected_sample:None, first_software_rejected_sample:None,
                    backend_faults:0, input_fault:None }, owners:vec![] };
            let mut actor = ActorState::new(Ok(Box::new(FakeRecoveryDriver { raw, samples:vec![1.0], ready:true,
                history_reads:Arc::new(AtomicUsize::new(0)), history:None })), 4, 2);
            actor.phase = ActorPhase::Stopping;
            assert!(actor.recovery_page(RecoveryTarget::Raw, 100, 1).is_err());
            assert!(actor.raw_recovery.is_none());
        }
    }

    #[cfg(windows)]
    #[test]
    fn history_page_rejects_inconsistent_window_and_channel_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let request = request(&directory, "bad-history");
        let bounds = crate::audio::CaptureBounds { requested_monotonic_seconds:1.0, attach_sample:0,
            attach_monotonic_seconds:1.0, timing_quality:crate::audio::TimingQuality::UnverifiedCaptureClock,
            warmup_frames:2_400, target_frames:48_000, retained_start:2_400, retained_end:50_400 };
        for scenario in 0..3 {
            let metadata = RecoveryMetadata { sample_rate:48_000, stream_generation:Some(7),
                run_id:Some(request.manifest.run_id.clone()), audio_data_id:Some(request.manifest.audio_data_id.clone()),
                planned_wav_path:Some(request.manifest.wav_path.clone()), actual_wav_path:None,
                channels:vec![0], bounds:Some(bounds), requested_monotonic_seconds:Some(1.0), warmup_frames:Some(2_400),
                target_frames:Some(48_000), durable_frames:0, manifest_snapshot:Some(request.manifest.clone()) };
            let mut other_bounds = bounds;
            if scenario == 1 { other_bounds.attach_monotonic_seconds = 2.0; }
            let frames = if scenario == 2 { 48_001 } else { 4 };
            let channels = if scenario == 0 { vec![1] } else { vec![0] };
            let history = crate::capture_worker::test_history_recovery(1, other_bounds, frames, channels, metadata, &[0.0; 4]);
            let raw = RawSnapshot { start:0, frames:1, sample_rate:48_000, generation:Some(7), channels:1,
                observation:RawObservation { block_start:0, block_frames:1, engine_commit_state:Some(RawCommitState::NotCommitted), callback_seconds_bits:0,
                    capture_delay_seconds_bits:None, capture_clock_verified:false, wasapi_capture_nanos:None,
                    wasapi_callback_nanos:None, wasapi_validity:None, first_unprojected_sample:None,
                    first_software_rejected_sample:None, backend_faults:0, input_fault:None }, owners:vec![] };
            let mut state = ActorState::new(Ok(Box::new(FakeRecoveryDriver { raw, samples:vec![0.0], ready:true,
                history_reads:Arc::new(AtomicUsize::new(0)), history:Some(history) })), 4, 2);
            assert!(matches!(state.start(request.clone()), StartResult::Accepted { .. }));
            state.phase = ActorPhase::Stopping;
            assert!(state.recovery_page(RecoveryTarget::History(1), 0, frames).is_err());
        }
    }

    fn wait_status(
        actor: &CaptureActor,
        run: &str,
        predicate: impl Fn(&RunStatus) -> bool,
    ) -> RunStatus {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(status) = actor.run_status(run, Duration::from_secs(1)).unwrap() {
                if predicate(&status) {
                    return status;
                }
            }
            assert!(
                Instant::now() < deadline,
                "actor did not reach expected state"
            );
            thread::yield_now();
        }
    }

    #[test]
    fn same_run_is_idempotent_conflicting_requests_are_rejected_and_capacity_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(dir.path()).unwrap();
        let state = Arc::new(Mutex::new(FakeState::default()));
        let actor = actor(
            state.clone(),
            ActorOptions {
                max_runs: 1,
                ..ActorOptions::default()
            },
        );
        let mut first = request(&directory, "first");
        first.manifest.config_snapshot = json!({"gain": -0.0});
        assert_eq!(
            actor.start(&first, Duration::from_secs(1)).unwrap(),
            StartResult::Accepted {
                capture_id: 1,
                existing: false
            }
        );
        assert_eq!(
            actor.start(&first, Duration::from_secs(1)).unwrap(),
            StartResult::Accepted {
                capture_id: 1,
                existing: true
            }
        );
        let mut changed = first.clone();
        changed.duration = Duration::from_secs(2);
        assert_eq!(
            actor.start(&changed, Duration::from_secs(1)).unwrap(),
            StartResult::Conflict
        );
        let mut signed_zero = first.clone();
        signed_zero.manifest.config_snapshot = json!({"gain": 0.0});
        assert_eq!(actor.start(&signed_zero, Duration::from_secs(1)).unwrap(), StartResult::Conflict);
        let mut case_variant = first.clone();
        case_variant.manifest.run_id = "FIRST".into();
        assert_eq!(actor.start(&case_variant, Duration::from_secs(1)).unwrap(), StartResult::Conflict);
        let mut cross_id = request(&directory, "different");
        cross_id.manifest.audio_data_id = first.manifest.run_id.to_ascii_uppercase();
        assert_eq!(actor.start(&cross_id, Duration::from_secs(1)).unwrap(), StartResult::Conflict);
        #[cfg(windows)]
        {
            let mut leaf_alias = request(&directory, "alias");
            leaf_alias.manifest.wav_path = directory.join("FIRST.WAV");
            assert_eq!(actor.start(&leaf_alias, Duration::from_secs(1)).unwrap(), StartResult::Conflict);
        }
        assert_eq!(
            actor
                .start(&request(&directory, "second"), Duration::from_secs(1))
                .unwrap(),
            StartResult::CapacityReached
        );
        assert_eq!(state.lock().unwrap().starts, 1);
        assert!(
            actor
                .shutdown(Duration::from_millis(10), Duration::from_secs(1))
                .unwrap()
                .complete
        );
    }

    #[test]
    fn oversized_snapshot_is_rejected_before_it_can_be_queued() {
        let dir = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(dir.path()).unwrap();
        let state = Arc::new(Mutex::new(FakeState::default()));
        let actor = actor(state.clone(), ActorOptions::default());
        let mut request = request(&directory, "large");
        request.manifest.config_snapshot = json!("x".repeat(MAX_MANIFEST_BYTES + 1));
        assert!(matches!(
            actor.start(&request, Duration::from_secs(1)),
            Err(CallError::Invalid(_))
        ));
        let mut nested = serde_json::Value::Null;
        for _ in 0..=MAX_MANIFEST_DEPTH {
            nested = json!([nested]);
        }
        request.manifest.config_snapshot = nested;
        assert!(matches!(
            actor.start(&request, Duration::from_secs(1)),
            Err(CallError::Invalid(_))
        ));
        assert_eq!(state.lock().unwrap().starts, 0);
        assert_eq!(actor.status(Duration::from_secs(1)).unwrap().runs, 0);
        assert!(
            actor
                .shutdown(Duration::from_millis(10), Duration::from_secs(1))
                .unwrap()
                .complete
        );
    }

    #[test]
    fn unsupported_manifest_versions_are_rejected_before_actor_submission() {
        let dir = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(dir.path()).unwrap();
        let state = Arc::new(Mutex::new(FakeState::default()));
        let actor = actor(state.clone(), ActorOptions::default());
        let valid = request(&directory, "single-window");
        for version in [0, MANIFEST_VERSION + 1, u32::MAX] {
            let mut unsupported = valid.clone();
            unsupported.manifest.version = version;
            assert!(matches!(actor.start(&unsupported, Duration::from_secs(1)),
                Err(CallError::Invalid(message)) if message.contains("manifest version")));
        }
        let plan = crate::candidate_coverage::CandidateCoverage::new(
            crate::pretrigger_alignment::CandidateRange {
                earliest: 100, latest: 102, sample_rate: 48_000, assumed_errors: None,
                max_adjacent_error_ns: 500_000,
                trigger: crate::pretrigger_ring::GenerationTrigger { generation: 7,
                    qpc: crate::qpc_alignment::TriggerQpc::new(12, 10_000_000).unwrap() },
            }, 47_998).unwrap();
        let mut envelope = valid.clone();
        envelope.manifest = envelope.manifest.with_candidate_coverage(&plan, None).unwrap();
        assert_eq!(envelope.manifest.version, crate::capture_manifest::CANDIDATE_MANIFEST_VERSION);
        assert!(matches!(actor.start(&envelope, Duration::from_secs(1)),
            Err(CallError::Invalid(message)) if message.contains("manifest version")));
        assert_eq!(state.lock().unwrap().starts, 0);
        assert_eq!(actor.status(Duration::from_secs(1)).unwrap().runs, 0);
        assert!(matches!(actor.start(&valid, Duration::from_secs(1)),
            Ok(StartResult::Accepted { existing:false, .. })));
        assert_eq!(state.lock().unwrap().starts, 1);
        assert!(actor.shutdown(Duration::from_millis(10), Duration::from_secs(1)).unwrap().complete);
    }

    #[test]
    fn unsafe_audio_id_is_rejected_before_building_any_journal_path() {
        let dir = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(dir.path()).unwrap();
        let state = Arc::new(Mutex::new(FakeState::default()));
        let actor = actor(state.clone(), ActorOptions::default());
        let mut request = request(&directory, "valid-run");
        request.manifest.audio_data_id = "../outside".into();
        assert!(matches!(
            actor.start(&request, Duration::from_secs(1)),
            Err(CallError::Invalid(_))
        ));
        assert_eq!(state.lock().unwrap().starts, 0);
        assert!(
            actor
                .shutdown(Duration::from_millis(10), Duration::from_secs(1))
                .unwrap()
                .complete
        );
    }

    #[test]
    fn active_writer_limit_is_separate_from_retained_run_history() {
        let dir = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(dir.path()).unwrap();
        let state = Arc::new(Mutex::new(FakeState::default()));
        let actor = actor(
            state.clone(),
            ActorOptions {
                max_active_sessions: 1,
                ..ActorOptions::default()
            },
        );
        let first = request(&directory, "active");
        actor.start(&first, Duration::from_secs(1)).unwrap();
        assert_eq!(
            actor
                .start(&request(&directory, "next"), Duration::from_secs(1))
                .unwrap(),
            StartResult::CapacityReached
        );
        let report = WavReport {
            path: first.manifest.wav_path.clone(),
            expected_frames: 48_000,
            received_frames: 48_000,
            written_frames: 48_000,
            durable_frames: 48_000,
            header_durable: true,
            outcome: WavOutcome::Complete,
            error: None,
        };
        {
            let mut fake = state.lock().unwrap();
            fake.may_retire = true;
            fake.events.push_back(CaptureEvent::JournaledDurable {
                id: 1,
                report,
                manifest_path: directory.join("active-audio.capture.json"),
                early: true,
            });
        }
        wait_status(&actor, "active", |s| s.writer_retired);
        assert_eq!(
            actor
                .start(&request(&directory, "next"), Duration::from_secs(1))
                .unwrap(),
            StartResult::Accepted {
                capture_id: 2,
                existing: false
            }
        );
        assert_eq!(actor.status(Duration::from_secs(1)).unwrap().runs, 2);
        assert!(
            actor
                .shutdown(Duration::from_millis(10), Duration::from_secs(1))
                .unwrap()
                .complete
        );
    }

    #[test]
    fn timeout_after_submission_is_unknown_and_retry_does_not_duplicate_capture() {
        let dir = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(dir.path()).unwrap();
        let state = Arc::new(Mutex::new(FakeState::default()));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (entered, entered_rx) = mpsc::channel();
        let actor_state = state.clone();
        let actor_gate = gate.clone();
        let actor = CaptureActor::spawn_with_factory(ActorOptions::default(), move || {
            Ok(Box::new(FakeDriver {
                state: actor_state,
                initialize_fails: false,
                request_gate: Some(actor_gate),
                request_entered: Some(entered),
                shutdown_gate: None,
                shutdown_entered: None,
            }))
        })
        .unwrap();
        let request = request(&directory, "timeout");
        assert_eq!(
            actor
                .start(&request, Duration::from_millis(20))
                .unwrap_err(),
            CallError::OutcomeUnknown
        );
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        {
            let (lock, wake) = &*gate;
            *lock.lock().unwrap() = true;
            wake.notify_all();
        }
        assert_eq!(
            actor.start(&request, Duration::from_secs(1)).unwrap(),
            StartResult::Accepted {
                capture_id: 1,
                existing: true
            }
        );
        assert_eq!(state.lock().unwrap().starts, 1);
        assert_eq!(
            actor
                .run_status("timeout", Duration::from_secs(1))
                .unwrap()
                .unwrap()
                .capture_id,
            Some(1)
        );
        assert!(
            actor
                .shutdown(Duration::from_millis(10), Duration::from_secs(1))
                .unwrap()
                .complete
        );
    }

    #[test]
    fn full_control_queue_reports_not_submitted() {
        let dir = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(dir.path()).unwrap();
        let state = Arc::new(Mutex::new(FakeState::default()));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (entered, entered_rx) = mpsc::channel();
        let actor_state = state.clone();
        let actor_gate = gate.clone();
        let actor = CaptureActor::spawn_with_factory(
            ActorOptions {
                command_capacity: 1,
                ..ActorOptions::default()
            },
            move || {
                Ok(Box::new(FakeDriver {
                    state: actor_state,
                    initialize_fails: false,
                    request_gate: Some(actor_gate),
                    request_entered: Some(entered),
                    shutdown_gate: None,
                    shutdown_entered: None,
                }))
            },
        )
        .unwrap();
        let first = request(&directory, "first");
        assert_eq!(
            actor.start(&first, Duration::from_millis(20)).unwrap_err(),
            CallError::OutcomeUnknown
        );
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        // This status query occupies the sole queue slot while the driver is held.
        assert_eq!(
            actor.status(Duration::ZERO).unwrap_err(),
            CallError::OutcomeUnknown
        );
        assert_eq!(
            actor
                .start(&request(&directory, "not-submitted"), Duration::ZERO)
                .unwrap_err(),
            CallError::QueueFull
        );
        {
            let (lock, wake) = &*gate;
            *lock.lock().unwrap() = true;
            wake.notify_all();
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            match actor.status(Duration::from_secs(1)) {
                Ok(_) => break,
                Err(CallError::QueueFull) if Instant::now() < deadline => thread::yield_now(),
                other => panic!("actor did not drain its bounded queue: {other:?}"),
            }
        }
        assert_eq!(
            actor.start(&first, Duration::from_secs(1)).unwrap(),
            StartResult::Accepted {
                capture_id: 1,
                existing: true
            }
        );
        assert_eq!(state.lock().unwrap().starts, 1);
        assert!(
            actor
                .shutdown(Duration::from_millis(10), Duration::from_secs(1))
                .unwrap()
                .complete
        );
    }

    #[test]
    fn journal_durability_and_writer_retirement_do_not_claim_business_success() {
        let dir = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(dir.path()).unwrap();
        let state = Arc::new(Mutex::new(FakeState::default()));
        let actor = actor(state.clone(), ActorOptions::default());
        let request = request(&directory, "durable");
        actor.start(&request, Duration::from_secs(1)).unwrap();
        let report = WavReport {
            path: request.manifest.wav_path.clone(),
            expected_frames: 48_000,
            received_frames: 48_000,
            written_frames: 48_000,
            durable_frames: 48_000,
            header_durable: true,
            outcome: WavOutcome::Complete,
            error: None,
        };
        state
            .lock()
            .unwrap()
            .events
            .push_back(CaptureEvent::JournaledDurable {
                id: 1,
                report,
                manifest_path: directory.join("durable-audio.capture.json"),
                early: true,
            });
        let status = wait_status(&actor, "durable", |s| s.phase == RunPhase::AudioDurable);
        assert!(!status.business_complete);
        assert!(!status.writer_retired);
        assert_eq!(status.wav_path, request.manifest.wav_path);
        state.lock().unwrap().may_retire = true;
        let retired = wait_status(&actor, "durable", |s| s.writer_retired);
        assert!(retired.snapshot.unwrap().complete);
        assert!(!retired.business_complete);
        assert!(
            actor
                .shutdown(Duration::from_millis(10), Duration::from_secs(1))
                .unwrap()
                .complete
        );
    }

    #[test]
    fn source_failure_rejects_new_runs_and_preserves_previous_durable_and_partial_error() {
        let dir = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(dir.path()).unwrap();
        let state = Arc::new(Mutex::new(FakeState::default()));
        let actor = actor(state.clone(), ActorOptions::default());
        let early = request(&directory, "early");
        let later = request(&directory, "later");
        actor.start(&early, Duration::from_secs(1)).unwrap();
        actor.start(&later, Duration::from_secs(1)).unwrap();
        let full = WavReport {
            path: early.manifest.wav_path.clone(),
            expected_frames: 48_000,
            received_frames: 48_000,
            written_frames: 48_000,
            durable_frames: 48_000,
            header_durable: true,
            outcome: WavOutcome::Complete,
            error: None,
        };
        let partial = WavReport {
            path: later.manifest.wav_path.clone(),
            expected_frames: 48_000,
            received_frames: 4,
            written_frames: 4,
            durable_frames: 3,
            header_durable: true,
            outcome: WavOutcome::Partial,
            error: None,
        };
        {
            let mut fake = state.lock().unwrap();
            fake.events.push_back(CaptureEvent::RealtimePriorityDenied);
            // This ordering models a source fault becoming observable before
            // an already-certified earlier window's writer reports durable.
            fake.events.push_back(CaptureEvent::SourceFailed {
                reason: "device lost".into(),
            });
            fake.events.push_back(CaptureEvent::JournaledDurable {
                id: 1,
                report: full,
                manifest_path: directory.join("early-audio.capture.json"),
                early: true,
            });
            fake.events.push_back(CaptureEvent::StoreFailed {
                id: 2,
                error: crate::wav_store::WavError {
                    path: Some(later.manifest.wav_path.clone()),
                    message: "disk fault".into(),
                },
            });
            fake.events.push_back(CaptureEvent::JournaledPartial {
                id: 2,
                report: partial,
                manifest_path: directory.join("later-audio.capture.json"),
            });
        }
        let early_status = wait_status(&actor, "early", |s| s.phase == RunPhase::AudioDurable);
        let later_status = wait_status(&actor, "later", |s| s.phase == RunPhase::Partial);
        assert!(!early_status.business_complete);
        assert!(!later_status.business_complete);
        assert!(later_status.failure.unwrap().contains("disk fault"));
        assert_eq!(later_status.source_failure.as_deref(), Some("device lost"));
        let status = actor.status(Duration::from_secs(1)).unwrap();
        assert!(status.realtime_priority_denied);
        assert_eq!(status.phase, ActorPhase::Stopping);
        assert_eq!(
            actor
                .start(&request(&directory, "third"), Duration::from_secs(1))
                .unwrap(),
            StartResult::ShuttingDown
        );
        assert_eq!(
            state.lock().unwrap().starts,
            2,
            "fake driver would have accepted the third request"
        );
        assert!(
            actor
                .shutdown(Duration::from_millis(10), Duration::from_secs(1))
                .unwrap()
                .complete
        );
    }

    #[test]
    fn incomplete_shutdown_remains_queryable_and_can_be_retried() {
        let dir = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(dir.path()).unwrap();
        let state = Arc::new(Mutex::new(FakeState {
            shutdown_results: [false, true].into(),
            ..FakeState::default()
        }));
        let actor = actor(state.clone(), ActorOptions::default());
        let first = request(&directory, "during-shutdown");
        actor.start(&first, Duration::from_secs(1)).unwrap();
        assert!(
            !actor
                .shutdown(Duration::from_millis(5), Duration::from_secs(1))
                .unwrap()
                .complete
        );
        assert_eq!(
            actor.status(Duration::from_secs(1)).unwrap().phase,
            ActorPhase::Stopping
        );
        assert_eq!(
            actor
                .start(&request(&directory, "new"), Duration::from_secs(1))
                .unwrap(),
            StartResult::ShuttingDown
        );
        assert_eq!(
            actor.start(&first, Duration::from_secs(1)).unwrap(),
            StartResult::Accepted {
                capture_id: 1,
                existing: true
            }
        );
        assert!(
            actor
                .shutdown(Duration::from_millis(5), Duration::from_secs(1))
                .unwrap()
                .complete
        );
        assert_eq!(
            actor.status(Duration::from_secs(1)).unwrap().phase,
            ActorPhase::Stopped
        );
        let unfinished = actor
            .run_status("during-shutdown", Duration::from_secs(1))
            .unwrap()
            .unwrap();
        assert_eq!(unfinished.phase, RunPhase::Failed);
        assert!(!unfinished.business_complete);
        assert!(unfinished
            .failure
            .unwrap()
            .contains("without a journal terminal"));
        assert_eq!(state.lock().unwrap().shutdown_attempts, 2);
    }

    #[test]
    fn failed_initialization_never_implies_successful_teardown() {
        let state = Arc::new(Mutex::new(FakeState {
            shutdown_results: [false, true].into(),
            ..FakeState::default()
        }));
        let actor_state = state.clone();
        let actor = CaptureActor::spawn_with_factory(ActorOptions::default(), move || {
            Ok(Box::new(FakeDriver {
                state: actor_state,
                initialize_fails: true,
                request_gate: None,
                request_entered: None,
                shutdown_gate: None,
                shutdown_entered: None,
            }))
        })
        .unwrap();
        assert!(actor
            .status(Duration::from_secs(1))
            .unwrap()
            .driver_error
            .unwrap()
            .contains("initialization"));
        assert!(
            !actor
                .shutdown(Duration::from_millis(5), Duration::from_secs(1))
                .unwrap()
                .complete
        );
        assert!(
            actor
                .shutdown(Duration::from_millis(5), Duration::from_secs(1))
                .unwrap()
                .complete
        );
        assert_eq!(state.lock().unwrap().shutdown_attempts, 2);

        // Even a failed open gives no quiescence proof when no driver handle
        // was returned; an actor must not fabricate a safe-shutdown result.
        let failed_open = CaptureActor::spawn_with_factory(ActorOptions::default(), || {
            Err("device open failed".into())
        })
        .unwrap();
        let report = failed_open
            .shutdown(Duration::from_millis(5), Duration::from_secs(1))
            .unwrap();
        assert!(!report.complete);
        assert_eq!(report.source_quiescent, None);
        assert!(!report.writers_settled);
    }

    #[test]
    fn shutdown_reply_timeout_is_unknown_and_later_status_remains_available() {
        let state = Arc::new(Mutex::new(FakeState::default()));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (entered, entered_rx) = mpsc::channel();
        let actor_state = state.clone();
        let actor_gate = gate.clone();
        let actor = CaptureActor::spawn_with_factory(ActorOptions::default(), move || {
            Ok(Box::new(FakeDriver {
                state: actor_state,
                initialize_fails: false,
                request_gate: None,
                request_entered: None,
                shutdown_gate: Some(actor_gate),
                shutdown_entered: Some(entered),
            }))
        })
        .unwrap();
        assert_eq!(
            actor
                .shutdown(Duration::from_millis(10), Duration::from_millis(20))
                .unwrap_err(),
            CallError::OutcomeUnknown
        );
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        {
            let (lock, wake) = &*gate;
            *lock.lock().unwrap() = true;
            wake.notify_all();
        }
        assert!(
            actor
                .shutdown(Duration::from_millis(10), Duration::from_secs(1))
                .unwrap()
                .complete
        );
        assert_eq!(
            actor.status(Duration::from_secs(1)).unwrap().phase,
            ActorPhase::Stopped
        );
        assert_eq!(state.lock().unwrap().shutdown_attempts, 1);
    }
}
