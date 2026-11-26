//! Cross-process ownership tokens for the audio driver and recording storage.
//!
//! This is a cooperative exclusion mechanism: all participating processes must
//! acquire the same named event before accessing the driver and retain the
//! token until all source, output and device worker threads have exited.
//! Programs that do not use the token are not excluded. The event is never set
//! or waited on; it exists only while at least one process holds a handle.
//! The separate recording-storage token protects shared recording files across
//! configured databases. Acquire it outside audio callbacks and retain it until
//! participating recording-file operations and their workers have stopped.

use std::collections::BTreeSet;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::ptr;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, OnceLock, Weak,
};

use windows_sys::Win32::Foundation::{GetLastError, SetLastError, ERROR_ALREADY_EXISTS};
use windows_sys::Win32::System::Threading::CreateEventW;

const AUDIO_DRIVER_EVENT_NAME: &str = r"Global\JingChen.Acoustic.AudioDriver.v1";
const RECORDING_STORAGE_EVENT_NAME: &str = r"Global\JingChen.Acoustic.RecordingStorage.v1";
static DRIVER_QUARANTINE: OnceLock<String> = OnceLock::new();
static DRIVER_ADMISSION: Mutex<DriverAdmission> = Mutex::new(DriverAdmission {
    active: 0,
    closed: false,
});
type CaptureRegistry = Mutex<Weak<CaptureDriver>>;
static CAPTURE_DRIVER: OnceLock<Arc<CaptureRegistry>> = OnceLock::new();
const MAX_RESIDENT_INPUTS: usize = 6;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioLeaseError {
    Busy,
    ShuttingDown,
    Unavailable(String),
    Quarantined(String),
}

impl std::fmt::Display for AudioLeaseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => formatter
                .write_str("音频设备正被其他任务或程序占用，请先停止其他录音、播放或关闭其他实例"),
            Self::ShuttingDown => formatter.write_str("应用正在关闭，无法打开音频设备"),
            Self::Unavailable(message) => {
                write!(formatter, "无法获取音频设备跨进程保护：{message}")
            }
            Self::Quarantined(message) => {
                write!(formatter, "音频驱动未确认关闭，请重新启动应用：{message}")
            }
        }
    }
}

impl std::error::Error for AudioLeaseError {}

#[derive(Debug, PartialEq, Eq)]
pub enum AudioShutdownError {
    Pending,
    Quarantined(String),
}

struct DriverAdmission {
    active: usize,
    closed: bool,
}

/// Counts this process's device ownership, including asynchronous native
/// owners and shared monitor permits. It never inspects another process's
/// named event to decide whether this process can shut down.
#[derive(Debug)]
struct DriverActivity;

impl DriverActivity {
    fn begin() -> Result<Self, AudioLeaseError> {
        let mut admission = DRIVER_ADMISSION.lock().unwrap_or_else(|error| error.into_inner());
        if admission.closed {
            return Err(AudioLeaseError::ShuttingDown);
        }
        admission.active += 1;
        Ok(Self)
    }
}

impl Drop for DriverActivity {
    fn drop(&mut self) {
        let mut admission = DRIVER_ADMISSION.lock().unwrap_or_else(|error| error.into_inner());
        admission.active -= 1;
    }
}

/// One non-clonable ownership token. Moving it to another thread also moves
/// the lifetime; closing the last token handle releases the named object.
#[derive(Debug)]
#[must_use = "retain the audio process lease until all driver activity has stopped"]
pub struct AudioProcessLease {
    ownership: DriverOwnership,
}

#[derive(Debug)]
enum DriverOwnership {
    Exclusive { _event: OwnedHandle, _activity: DriverActivity },
    Capture(Option<Arc<CaptureDriver>>),
    WasapiOutput(Option<Arc<CaptureDriver>>),
    Resident { driver: Option<Arc<CaptureDriver>>, endpoint: ResidentKey },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ResidentHost {
    Wasapi,
    Dyblue,
}

type ResidentKey = (ResidentHost, String);

#[derive(Debug)]
struct CaptureDriver {
    _event: OwnedHandle,
    registry: Arc<CaptureRegistry>,
    input_active: AtomicBool,
    resident_inputs: Mutex<BTreeSet<ResidentKey>>,
    output_active: AtomicBool,
    _activity: DriverActivity,
}

impl CaptureDriver {
    // Callers keep the registry locked through their slot acquisition.
    fn upgrade_or_create(
        name: &str,
        registry: &Arc<CaptureRegistry>,
        current: &mut Weak<Self>,
    ) -> Result<Arc<Self>, AudioLeaseError> {
        if let Some(owner) = current.upgrade() {
            return Ok(owner);
        }
        let activity = DriverActivity::begin()?;
        let owner = Arc::new(Self {
            _event: acquire_audio_event(name)?,
            registry: Arc::clone(registry),
            input_active: AtomicBool::new(false),
            resident_inputs: Mutex::new(BTreeSet::new()),
            output_active: AtomicBool::new(false),
            _activity: activity,
        });
        *current = Arc::downgrade(&owner);
        Ok(owner)
    }

    fn claim_output(&self) -> Result<(), AudioLeaseError> {
        self.output_active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| AudioLeaseError::Busy)?;
        Ok(())
    }
}

/// Retained by a single WASAPI monitor until its native stream and callbacks
/// exit. A subsequent production input can share the original cross-process
/// event while that output is closing.
#[derive(Debug)]
#[must_use = "retain until the native monitor and its callbacks are closed"]
pub struct WasapiMonitorPermit(Option<Arc<CaptureDriver>>);

impl WasapiMonitorPermit {
    pub(crate) fn guard_native_setup<T>(
        &self,
        panic_message: &str,
        setup: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let owner = self.0.as_ref().expect("live monitor permit retains its driver");
        catch_native_setup_panic(owner, panic_message, setup)
    }
}

impl Drop for WasapiMonitorPermit {
    fn drop(&mut self) {
        release_capture_driver(&mut self.0, |driver| {
            driver.output_active.store(false, Ordering::Release);
        });
    }
}

impl Drop for AudioProcessLease {
    fn drop(&mut self) {
        match &mut self.ownership {
            DriverOwnership::Capture(driver) => release_capture_driver(driver, |driver| {
                driver.input_active.store(false, Ordering::Release);
            }),
            DriverOwnership::WasapiOutput(driver) => release_capture_driver(driver, |driver| {
                driver.output_active.store(false, Ordering::Release);
            }),
            DriverOwnership::Resident { driver, endpoint } => release_capture_driver(driver, |driver| {
                driver.resident_inputs.lock().unwrap_or_else(|error| error.into_inner()).remove(endpoint);
            }),
            DriverOwnership::Exclusive { .. } => {},
        }
    }
}

fn release_capture_driver(
    owner: &mut Option<Arc<CaptureDriver>>,
    release_slot: impl FnOnce(&CaptureDriver),
) {
    let Some(owner) = owner.take() else {
        return;
    };
    let registry = Arc::clone(&owner.registry);
    let _registration = registry.lock().unwrap_or_else(|error| error.into_inner());
    release_slot(&owner);
    // The last strong reference reaches zero before OwnedHandle closes the
    // named event. Keep new scoped acquisitions outside that interval.
    drop(owner);
}

fn catch_native_setup_panic<T, Owner>(
    owner: &Arc<Owner>,
    panic_message: &str,
    setup: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(setup)) {
        Ok(result) => result,
        Err(_) => {
            // No stream or release outcome was returned. Keep the original
            // driver admission even if the caller drops its own reference.
            let _ = DRIVER_QUARANTINE.set(panic_message.to_owned());
            std::mem::forget(Arc::clone(owner));
            Err(panic_message.to_owned())
        }
    }
}

impl AudioProcessLease {
    /// Acquire the global event without waiting. Existing events return Busy;
    /// an OS or access error returns Unavailable, never a fabricated lease.
    pub fn try_acquire() -> Result<Self, AudioLeaseError> {
        Self::check_quarantine()?;
        Self::try_acquire_named(AUDIO_DRIVER_EVENT_NAME)
    }

    /// Reserve the shared group's single output slot, with or without inputs.
    pub fn try_acquire_wasapi_output() -> Result<Self, AudioLeaseError> {
        Self::check_quarantine()?;
        let registry = CAPTURE_DRIVER.get_or_init(Arc::default);
        Self::try_acquire_wasapi_output_named(AUDIO_DRIVER_EVENT_NAME, registry)
    }

    fn try_acquire_wasapi_output_named(
        name: &str,
        registry: &Arc<CaptureRegistry>,
    ) -> Result<Self, AudioLeaseError> {
        let mut current = registry
            .lock()
            .map_err(|_| AudioLeaseError::Unavailable("录音设备共享状态不可用".into()))?;
        let owner = CaptureDriver::upgrade_or_create(name, registry, &mut current)?;
        owner.claim_output()?;
        Ok(Self {
            ownership: DriverOwnership::WasapiOutput(Some(owner)),
        })
    }

    pub(crate) fn try_acquire_capture() -> Result<Self, AudioLeaseError> {
        Self::check_quarantine()?;
        let registry = CAPTURE_DRIVER.get_or_init(Arc::default);
        Self::try_acquire_capture_named(AUDIO_DRIVER_EVENT_NAME, registry)
    }

    fn try_acquire_capture_named(
        name: &str,
        registry: &Arc<CaptureRegistry>,
    ) -> Result<Self, AudioLeaseError> {
        Self::try_acquire_input_group(name, registry, None)
    }

    /// One stream per fixed endpoint in the shared resident pool. Single-source
    /// owners (including ASIO input) still exclude other inputs.
    pub(crate) fn try_acquire_wasapi_resident(endpoint_id: &str) -> Result<Self, AudioLeaseError> {
        Self::try_acquire_resident(ResidentHost::Wasapi, endpoint_id)
    }

    pub(crate) fn try_acquire_dyblue_resident(device_id: &str) -> Result<Self, AudioLeaseError> {
        Self::try_acquire_resident(ResidentHost::Dyblue, device_id)
    }

    fn try_acquire_resident(host: ResidentHost, endpoint_id: &str) -> Result<Self, AudioLeaseError> {
        Self::check_quarantine()?;
        let registry = CAPTURE_DRIVER.get_or_init(Arc::default);
        Self::try_acquire_input_group(AUDIO_DRIVER_EVENT_NAME, registry, Some((host, endpoint_id)))
    }

    fn try_acquire_input_group(
        name: &str,
        registry: &Arc<CaptureRegistry>,
        resident_endpoint: Option<(ResidentHost, &str)>,
    ) -> Result<Self, AudioLeaseError> {
        if resident_endpoint.is_some_and(|(_, id)| id.is_empty() || id.contains('\0')) {
            return Err(AudioLeaseError::Unavailable("驻留输入设备标识无效".into()));
        }
        let mut current = registry
            .lock()
            .map_err(|_| AudioLeaseError::Unavailable("录音设备共享状态不可用".into()))?;
        let owner = CaptureDriver::upgrade_or_create(name, registry, &mut current)?;
        let mut residents = owner.resident_inputs.lock()
            .map_err(|_| AudioLeaseError::Unavailable("驻留输入状态不可用".into()))?;
        if let Some((host, id)) = resident_endpoint {
            let endpoint = (host, match host {
                ResidentHost::Wasapi => id.to_ascii_lowercase(),
                ResidentHost::Dyblue => id.to_owned(),
            });
            if owner.input_active.load(Ordering::Acquire)
                || residents.len() >= MAX_RESIDENT_INPUTS
                || !residents.insert(endpoint.clone())
            {
                return Err(AudioLeaseError::Busy);
            }
            drop(residents);
            Ok(Self {
                ownership: DriverOwnership::Resident {
                    driver: Some(owner),
                    endpoint,
                },
            })
        } else {
            if !residents.is_empty() {
                return Err(AudioLeaseError::Busy);
            }
            owner
                .input_active
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .map_err(|_| AudioLeaseError::Busy)?;
            drop(residents);
            Ok(Self {
                ownership: DriverOwnership::Capture(Some(owner)),
            })
        }
    }

    pub(crate) fn try_share_wasapi_monitor(&self) -> Result<WasapiMonitorPermit, AudioLeaseError> {
        Self::check_quarantine()?;
        let owner = match &self.ownership {
            DriverOwnership::Capture(Some(owner))
            | DriverOwnership::Resident {
                driver: Some(owner),
                ..
            } => owner,
            _ => {
                return Err(AudioLeaseError::Unavailable(
                    "当前输入未授权共享录音设备".into(),
                ));
            }
        };
        owner.claim_output()?;
        Ok(WasapiMonitorPermit(Some(Arc::clone(owner))))
    }

    pub fn check_quarantine() -> Result<(), AudioLeaseError> {
        match DRIVER_QUARANTINE.get() {
            Some(reason) => Err(AudioLeaseError::Quarantined(reason.clone())),
            None => Ok(()),
        }
    }

    pub(crate) fn guard_native_setup<T>(
        self: &Arc<Self>,
        panic_message: &str,
        setup: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        catch_native_setup_panic(self, panic_message, setup)
    }

    /// Seal new native opens only when all in-process ownership has retired.
    /// A pending shutdown leaves admission available for retry or cancellation.
    pub fn seal_for_shutdown() -> Result<(), AudioShutdownError> {
        let mut admission = DRIVER_ADMISSION.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(reason) = DRIVER_QUARANTINE.get() {
            return Err(AudioShutdownError::Quarantined(reason.clone()));
        }
        if admission.active != 0 {
            return Err(AudioShutdownError::Pending);
        }
        admission.closed = true;
        Ok(())
    }

    /// Publish a native teardown failure while the owner still holds the
    /// actual token. The owner also retains that token until process exit.
    pub(crate) fn quarantine(&self, reason: String) {
        let _ = DRIVER_QUARANTINE.set(reason);
    }

    pub(crate) fn try_acquire_named(name: &str) -> Result<Self, AudioLeaseError> {
        let activity = DriverActivity::begin()?;
        Ok(Self {
            ownership: DriverOwnership::Exclusive {
                _event: acquire_audio_event(name)?,
                _activity: activity,
            },
        })
    }
}

fn acquire_audio_event(name: &str) -> Result<OwnedHandle, AudioLeaseError> {
    acquire_named_event(name).map_err(|error| match error {
        NamedLeaseError::Busy => AudioLeaseError::Busy,
        NamedLeaseError::Unavailable(message) => AudioLeaseError::Unavailable(message),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordingStorageLeaseError {
    Busy,
    Unavailable(String),
}

impl std::fmt::Display for RecordingStorageLeaseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => {
                formatter.write_str("录音文件正被其他任务或程序使用，请等待其完成或关闭其他实例")
            }
            Self::Unavailable(message) => {
                write!(formatter, "无法获取录音文件跨进程保护：{message}")
            }
        }
    }
}

impl std::error::Error for RecordingStorageLeaseError {}

/// Cooperative global storage token, shared across configured databases.
/// This does not stop programs that do not participate in the protocol.
#[derive(Debug)]
#[must_use = "retain the storage lease until all protected recording operations have stopped"]
pub struct RecordingStorageLease {
    _event: OwnedHandle,
}

impl RecordingStorageLease {
    /// Acquire without waiting. The token is independent of the driver token.
    pub fn try_acquire() -> Result<Self, RecordingStorageLeaseError> {
        Self::try_acquire_named(RECORDING_STORAGE_EVENT_NAME)
    }

    pub(crate) fn try_acquire_named(name: &str) -> Result<Self, RecordingStorageLeaseError> {
        let event = acquire_named_event(name).map_err(|error| match error {
            NamedLeaseError::Busy => RecordingStorageLeaseError::Busy,
            NamedLeaseError::Unavailable(message) => {
                RecordingStorageLeaseError::Unavailable(message)
            }
        })?;
        Ok(Self { _event: event })
    }
}

enum NamedLeaseError {
    Busy,
    Unavailable(String),
}

fn acquire_named_event(name: &str) -> Result<OwnedHandle, NamedLeaseError> {
    if name.is_empty() || name.contains('\0') {
        return Err(NamedLeaseError::Unavailable("invalid event name".into()));
    }
    let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    // Clear stale per-thread last-error state; capture it immediately after
    // CreateEventW, before making any other Win32 calls.
    unsafe { SetLastError(0) };
    // SAFETY: the UTF-16 name is terminated, security attributes are null
    // (so the handle is not inheritable), and BOOL arguments are valid.
    let raw = unsafe { CreateEventW(ptr::null(), 1, 0, name.as_ptr()) };
    let last_error = unsafe { GetLastError() };
    if raw.is_null() {
        return Err(NamedLeaseError::Unavailable(
            std::io::Error::from_raw_os_error(last_error as i32).to_string(),
        ));
    }
    // SAFETY: a non-null CreateEventW result is a newly owned handle.
    let event = unsafe { OwnedHandle::from_raw_handle(raw.cast()) };
    if last_error == ERROR_ALREADY_EXISTS {
        // A failed contender must not extend the owner's event lifetime.
        drop(event);
        return Err(NamedLeaseError::Busy);
    }
    Ok(event)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::{self, Receiver};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    const CHILD_NAME_ENV: &str = "JINGCHEN_AUDIO_LEASE_CHILD_TEST_NAME";
    const CHILD_DIRECT_ENV: &str = "JINGCHEN_AUDIO_LEASE_CHILD_TEST_DIRECT";
    const CHILD_STORAGE_ENV: &str = "JINGCHEN_AUDIO_LEASE_CHILD_TEST_STORAGE";
    const CHILD_QUARANTINE_ENV: &str = "JINGCHEN_AUDIO_LEASE_CHILD_TEST_QUARANTINE";
    const CHILD_SHUTDOWN_ENV: &str = "JINGCHEN_AUDIO_LEASE_CHILD_TEST_SHUTDOWN";
    const CHILD_SETUP_PANIC_ENV: &str = "JINGCHEN_AUDIO_LEASE_CHILD_TEST_SETUP_PANIC";
    static NEXT_NAME: AtomicU64 = AtomicU64::new(0);

    fn unique_name() -> String {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        format!(
            r"Global\JingChen.Acoustic.AudioDriver.Test.{}.{}.{}",
            std::process::id(),
            timestamp,
            NEXT_NAME.fetch_add(1, Ordering::Relaxed),
        )
    }

    #[test]
    fn token_can_move_and_release_on_another_thread() {
        fn require_send<T: Send>() {}
        require_send::<AudioProcessLease>();
        let name = unique_name();
        let token = AudioProcessLease::try_acquire_named(&name).unwrap();
        assert!(matches!(
            AudioProcessLease::try_acquire_named(&name),
            Err(AudioLeaseError::Busy)
        ));
        std::thread::spawn(move || drop(token)).join().unwrap();
        let _replacement = AudioProcessLease::try_acquire_named(&name).unwrap();
    }

    #[test]
    fn distinct_resident_endpoints_share_one_driver_token_and_release_independently() {
        let name = unique_name();
        let group = Arc::default();
        let acquire = |id: &str| AudioProcessLease::try_acquire_input_group(&name, &group, Some((ResidentHost::Wasapi, id)));
        let a = acquire("WASAPI:Endpoint-A").unwrap();
        let b = acquire("WASAPI:Endpoint-B").unwrap();
        assert!(matches!(acquire("wasapi:endpoint-a"), Err(AudioLeaseError::Busy)));
        assert!(matches!(AudioProcessLease::try_acquire_capture_named(&name, &group), Err(AudioLeaseError::Busy)));
        assert!(matches!(AudioProcessLease::try_acquire_named(&name), Err(AudioLeaseError::Busy)));
        let monitor = a.try_share_wasapi_monitor().unwrap();
        assert!(matches!(a.try_share_wasapi_monitor(), Err(AudioLeaseError::Busy)));
        assert!(matches!(b.try_share_wasapi_monitor(), Err(AudioLeaseError::Busy)));
        let c = acquire("WASAPI:Endpoint-C").unwrap();
        drop(c);

        drop(a);
        let a = acquire("wasapi:endpoint-a").unwrap();
        drop(b);
        let further = (0..MAX_RESIDENT_INPUTS - 1).map(|index| {
            acquire(&format!("endpoint-{index}")).unwrap()
        }).collect::<Vec<_>>();
        assert!(matches!(acquire("endpoint-over-capacity"), Err(AudioLeaseError::Busy)));
        drop(further);
        drop(a);
        assert!(matches!(AudioProcessLease::try_acquire_named(&name), Err(AudioLeaseError::Busy)));
        drop(monitor);
        let _legacy = AudioProcessLease::try_acquire_capture_named(&name, &group).unwrap();
        assert!(matches!(acquire("endpoint-a"), Err(AudioLeaseError::Busy)));
    }

    #[test]
    fn dyblue_and_wasapi_share_the_six_resident_slots_and_exclude_asio() {
        let name = unique_name();
        let registry = Arc::default();
        let acquire = |id: &str| {
            let host = if id.starts_with("dyblue:") { ResidentHost::Dyblue } else { ResidentHost::Wasapi };
            AudioProcessLease::try_acquire_input_group(&name, &registry, Some((host, id)))
        };
        let wasapi = acquire("WASAPI:Endpoint-A").unwrap();
        let dyblue = acquire("dyblue:Card-A").unwrap();
        let different_card = acquire("dyblue:Card-a").unwrap();
        assert!(matches!(acquire("dyblue:Card-A"), Err(AudioLeaseError::Busy)));
        assert!(matches!(acquire("wasapi:endpoint-a"), Err(AudioLeaseError::Busy)));
        let other = ["dyblue:Card-2", "dyblue:Card-3", "WASAPI:Endpoint-B"].map(|id| acquire(id).unwrap());
        assert!(matches!(acquire("dyblue:Card-4"), Err(AudioLeaseError::Busy)));
        assert!(matches!(AudioProcessLease::try_acquire_named(&name), Err(AudioLeaseError::Busy)));
        let monitor = dyblue.try_share_wasapi_monitor().unwrap();
        assert!(matches!(wasapi.try_share_wasapi_monitor(), Err(AudioLeaseError::Busy)));
        drop(dyblue);
        let replacement = acquire("dyblue:Card-4").unwrap();
        drop((wasapi, different_card, other, replacement, monitor));
        let _asio = AudioProcessLease::try_acquire_named(&name).unwrap();
        assert!(matches!(acquire("dyblue:Card-A"), Err(AudioLeaseError::Busy)));
    }

    #[test]
    fn wasapi_output_shares_either_resident_group_or_single_capture_but_not_another_output() {
        for output_first in [false, true] {
            for resident in [false, true] {
                let name = unique_name();
                let registry = Arc::default();
                let output = || AudioProcessLease::try_acquire_wasapi_output_named(&name, &registry);
                let mut playback = output_first.then(|| output().unwrap());
                let acquire_resident = |host, endpoint| {
                    AudioProcessLease::try_acquire_input_group(&name, &registry, Some((host, endpoint)))
                };
                let (input, dyblue) = if resident {
                    (acquire_resident(ResidentHost::Wasapi, "endpoint").unwrap(),
                     Some(acquire_resident(ResidentHost::Dyblue, "card").unwrap()))
                } else {
                    (AudioProcessLease::try_acquire_capture_named(&name, &registry).unwrap(), None)
                };
                assert!(matches!(
                    AudioProcessLease::try_acquire_capture_named(&name, &registry), Err(AudioLeaseError::Busy)
                ));
                if !resident {
                    assert!(matches!(acquire_resident(ResidentHost::Wasapi, "endpoint"), Err(AudioLeaseError::Busy)));
                }
                let playback = playback.take().unwrap_or_else(|| output().unwrap());
                assert!(matches!(output(), Err(AudioLeaseError::Busy)));
                assert!(matches!(input.try_share_wasapi_monitor(), Err(AudioLeaseError::Busy)));
                assert!(matches!(AudioProcessLease::try_acquire_named(&name), Err(AudioLeaseError::Busy)));
                drop(playback);
                let monitor = input.try_share_wasapi_monitor().unwrap();
                assert!(matches!(output(), Err(AudioLeaseError::Busy)));
                drop(monitor);
                let playback = output().unwrap();
                drop((input, dyblue));
                assert!(matches!(AudioProcessLease::try_acquire_named(&name), Err(AudioLeaseError::Busy)));
                drop(playback);
                let _exclusive = AudioProcessLease::try_acquire_named(&name).unwrap();
                assert!(matches!(output(), Err(AudioLeaseError::Busy)));
            }
        }
    }

    #[test]
    fn wasapi_output_retains_driver_activity_when_native_setup_panics() {
        const CHILD: &str = "JINGCHEN_AUDIO_LEASE_CHILD_WASAPI_OUTPUT";
        if std::env::var_os(CHILD).is_some() {
            let name = unique_name();
            let registry = Arc::default();
            let output = || AudioProcessLease::try_acquire_wasapi_output_named(&name, &registry);
            let driver = Arc::new(output().unwrap());
            assert_eq!(AudioProcessLease::seal_for_shutdown(), Err(AudioShutdownError::Pending));
            drop(driver);
            assert_eq!(DRIVER_ADMISSION.lock().unwrap().active, 0);
            let driver = Arc::new(output().unwrap());
            assert_eq!(driver.guard_native_setup::<()>("unconfirmed WASAPI setup", || panic!("injected panic")),
                Err("unconfirmed WASAPI setup".into()));
            drop(driver);
            assert_eq!(DRIVER_ADMISSION.lock().unwrap().active, 1);
            assert!(matches!(output(), Err(AudioLeaseError::Busy)));
            assert!(matches!(AudioProcessLease::try_acquire_named(&name), Err(AudioLeaseError::Busy)));
            assert_eq!(AudioProcessLease::try_acquire_wasapi_output().unwrap_err(),
                AudioLeaseError::Quarantined("unconfirmed WASAPI setup".into()));
            assert_eq!(AudioProcessLease::seal_for_shutdown(),
                Err(AudioShutdownError::Quarantined("unconfirmed WASAPI setup".into())));
            return;
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "audio_process_lease::tests::wasapi_output_retains_driver_activity_when_native_setup_panics"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
    }

    #[test]
    fn capture_can_start_again_while_a_stopped_monitor_retires() {
        let name = unique_name();
        let group = Arc::default();
        let input = Arc::new(AudioProcessLease::try_acquire_capture_named(&name, &group).unwrap());
        let native_input = Arc::clone(&input);
        let monitor = input.try_share_wasapi_monitor().unwrap();
        drop(input);
        assert!(matches!(
            AudioProcessLease::try_acquire_capture_named(&name, &group),
            Err(AudioLeaseError::Busy)
        ));
        drop(native_input);
        let second_input = AudioProcessLease::try_acquire_capture_named(&name, &group).unwrap();
        assert!(matches!(
            second_input.try_share_wasapi_monitor(),
            Err(AudioLeaseError::Busy)
        ));
        assert!(matches!(
            AudioProcessLease::try_acquire_named(&name),
            Err(AudioLeaseError::Busy)
        ));
        drop(monitor);
        let second_monitor = second_input.try_share_wasapi_monitor().unwrap();
        drop(second_input);
        assert!(matches!(
            AudioProcessLease::try_acquire_named(&name),
            Err(AudioLeaseError::Busy)
        ));
        drop(second_monitor);
        let exclusive = AudioProcessLease::try_acquire_named(&name).unwrap();
        assert!(exclusive.try_share_wasapi_monitor().is_err());
    }

    #[test]
    fn last_monitor_release_keeps_acquire_serialized_through_event_close() {
        let name = unique_name();
        let registry = Arc::default();
        let input = AudioProcessLease::try_acquire_capture_named(&name, &registry).unwrap();
        let mut monitor = input.try_share_wasapi_monitor().unwrap();
        let original = registry.lock().unwrap().clone();
        drop(input);
        assert_eq!(original.strong_count(), 1);

        let (closing, observed) = std::sync::mpsc::sync_channel(1);
        let (resume, release) = std::sync::mpsc::sync_channel(1);
        let closer = std::thread::spawn(move || {
            release_capture_driver(&mut monitor.0, |driver| {
                driver.output_active.store(false, Ordering::Release);
                closing.send(()).unwrap();
                release.recv_timeout(Duration::from_secs(2)).unwrap();
            });
        });
        observed.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(
            registry.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        ));
        assert!(matches!(
            AudioProcessLease::try_acquire_named(&name),
            Err(AudioLeaseError::Busy)
        ));

        let next_registry = Arc::clone(&registry);
        let next = std::thread::spawn(move || {
            AudioProcessLease::try_acquire_capture_named(&name, &next_registry)
        });
        resume.send(()).unwrap();
        closer.join().unwrap();
        let _next_input = next.join().unwrap().unwrap();
        assert!(original.upgrade().is_none());
    }

    #[test]
    fn malformed_name_is_unavailable_not_busy() {
        assert!(matches!(
            AudioProcessLease::try_acquire_named("bad\0name"),
            Err(AudioLeaseError::Unavailable(_))
        ));
        assert!(matches!(
            RecordingStorageLease::try_acquire_named("bad\0name"),
            Err(RecordingStorageLeaseError::Unavailable(_))
        ));
    }

    #[test]
    fn shutdown_waits_for_native_and_shared_owners_then_seals_new_audio() {
        if std::env::var_os(CHILD_SHUTDOWN_ENV).is_some() {
            let name = unique_name();
            let group = Arc::default();
            let input = Arc::new(AudioProcessLease::try_acquire_capture_named(&name, &group).unwrap());
            let native = Arc::clone(&input);
            let monitor = input.try_share_wasapi_monitor().unwrap();
            drop(input);
            assert_eq!(AudioProcessLease::seal_for_shutdown(), Err(AudioShutdownError::Pending));
            drop(native);
            assert_eq!(AudioProcessLease::seal_for_shutdown(), Err(AudioShutdownError::Pending));
            // A declined shutdown leaves normal admission open.
            drop(AudioProcessLease::try_acquire_capture_named(&name, &group).unwrap());
            drop(monitor);

            let foreign_name = unique_name();
            let _foreign_event = acquire_audio_event(&foreign_name).unwrap();
            assert_eq!(AudioProcessLease::try_acquire_named(&foreign_name).unwrap_err(), AudioLeaseError::Busy);
            assert_eq!(AudioProcessLease::seal_for_shutdown(), Ok(()));
            assert_eq!(AudioProcessLease::try_acquire_named(&name).unwrap_err(), AudioLeaseError::ShuttingDown);
            assert_eq!(AudioProcessLease::try_acquire_capture_named(&name, &group).unwrap_err(), AudioLeaseError::ShuttingDown);
            assert!(RecordingStorageLease::try_acquire_named(&unique_name()).is_ok());
            return;
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "audio_process_lease::tests::shutdown_waits_for_native_and_shared_owners_then_seals_new_audio"])
            .env(CHILD_SHUTDOWN_ENV, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
    }

    #[test]
    fn native_teardown_failure_blocks_new_audio_only_in_its_process() {
        if std::env::var_os(CHILD_QUARANTINE_ENV).is_some() {
            let driver_name = unique_name();
            let driver = AudioProcessLease::try_acquire_named(&driver_name).unwrap();
            assert!(AudioProcessLease::check_quarantine().is_ok());
            driver.quarantine("unconfirmed ASIODisposeBuffers".into());
            let error = AudioLeaseError::Quarantined("unconfirmed ASIODisposeBuffers".into());
            assert_eq!(AudioProcessLease::check_quarantine(), Err(error.clone()));
            assert_eq!(
                AudioProcessLease::seal_for_shutdown(),
                Err(AudioShutdownError::Quarantined("unconfirmed ASIODisposeBuffers".into()))
            );
            assert_eq!(AudioProcessLease::try_acquire().unwrap_err(), error);
            assert!(matches!(
                AudioProcessLease::try_acquire_named(&driver_name),
                Err(AudioLeaseError::Busy)
            ));
            assert!(RecordingStorageLease::try_acquire_named(&unique_name()).is_ok());
            return;
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("audio_process_lease::tests::native_teardown_failure_blocks_new_audio_only_in_its_process")
            .env(CHILD_QUARANTINE_ENV, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(AudioProcessLease::check_quarantine().is_ok());
    }

    #[test]
    fn native_setup_panic_retains_the_driver_but_an_ordinary_refusal_does_not() {
        if std::env::var_os(CHILD_SETUP_PANIC_ENV).is_some() {
            let name = unique_name();
            let driver = Arc::new(AudioProcessLease::try_acquire_named(&name).unwrap());
            assert_eq!(
                driver.guard_native_setup("unconfirmed setup", || Err::<(), _>("invalid format".into())),
                Err("invalid format".into())
            );
            drop(driver);
            let driver = Arc::new(AudioProcessLease::try_acquire_named(&name).unwrap());
            assert!(AudioProcessLease::check_quarantine().is_ok());
            assert_eq!(
                driver.guard_native_setup::<()>("unconfirmed setup", || panic!("injected native setup panic")),
                Err("unconfirmed setup".into())
            );
            drop(driver);
            assert_eq!(AudioProcessLease::try_acquire_named(&name).unwrap_err(), AudioLeaseError::Busy);
            assert_eq!(AudioProcessLease::seal_for_shutdown(), Err(AudioShutdownError::Quarantined("unconfirmed setup".into())));
            return;
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "audio_process_lease::tests::native_setup_panic_retains_the_driver_but_an_ordinary_refusal_does_not"])
            .env(CHILD_SETUP_PANIC_ENV, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
    }

    #[test]
    fn driver_and_recording_storage_are_independent() {
        fn require_send<T: Send>() {}
        require_send::<RecordingStorageLease>();
        assert_ne!(AUDIO_DRIVER_EVENT_NAME, RECORDING_STORAGE_EVENT_NAME);
        let driver_name = unique_name();
        let storage_name = unique_name();
        let driver = AudioProcessLease::try_acquire_named(&driver_name).unwrap();
        let storage = RecordingStorageLease::try_acquire_named(&storage_name).unwrap();
        assert!(matches!(
            AudioProcessLease::try_acquire_named(&driver_name),
            Err(AudioLeaseError::Busy)
        ));
        assert!(matches!(
            RecordingStorageLease::try_acquire_named(&storage_name),
            Err(RecordingStorageLeaseError::Busy)
        ));
        drop(storage);
        let storage = RecordingStorageLease::try_acquire_named(&storage_name).unwrap();
        assert!(matches!(
            AudioProcessLease::try_acquire_named(&driver_name),
            Err(AudioLeaseError::Busy)
        ));
        std::thread::spawn(move || drop(storage)).join().unwrap();
        let _replacement = RecordingStorageLease::try_acquire_named(&storage_name).unwrap();
        drop(driver);
    }

    fn test_acquire(name: &str, storage: bool) -> Result<Box<dyn std::any::Any>, bool> {
        if storage {
            match RecordingStorageLease::try_acquire_named(name) {
                Ok(lease) => Ok(Box::new(lease)),
                Err(RecordingStorageLeaseError::Busy) => Err(true),
                Err(RecordingStorageLeaseError::Unavailable(_)) => Err(false),
            }
        } else {
            match AudioProcessLease::try_acquire_named(name) {
                Ok(lease) => Ok(Box::new(lease)),
                Err(AudioLeaseError::Busy) => Err(true),
                Err(AudioLeaseError::Unavailable(_) | AudioLeaseError::Quarantined(_) | AudioLeaseError::ShuttingDown) => {
                    Err(false)
                }
            }
        }
    }

    #[test]
    fn process_child() {
        let Some(name) = std::env::var_os(CHILD_NAME_ENV) else {
            return;
        };
        let name = name.to_string_lossy();
        let storage = std::env::var_os(CHILD_STORAGE_ENV).is_some();
        if std::env::var_os(CHILD_DIRECT_ENV).is_some() {
            let _lease = test_acquire(&name, storage).unwrap();
            let mut output = std::io::stdout().lock();
            writeln!(output, "LEASE_CHILD_OWNS_READY").unwrap();
            output.flush().unwrap();
            let mut line = String::new();
            BufReader::new(std::io::stdin().lock())
                .read_line(&mut line)
                .unwrap();
            return;
        }
        assert!(matches!(test_acquire(&name, storage), Err(true)));
        let mut output = std::io::stdout().lock();
        writeln!(output, "LEASE_CHILD_BUSY_READY").unwrap();
        output.flush().unwrap();
        let mut input = BufReader::new(std::io::stdin().lock());
        let mut line = String::new();
        input.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "acquire");
        let lease = test_acquire(&name, storage).unwrap();
        writeln!(output, "LEASE_CHILD_OWNS_READY").unwrap();
        output.flush().unwrap();
        line.clear();
        input.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "release");
        drop(lease);
        writeln!(output, "LEASE_CHILD_RELEASED").unwrap();
        output.flush().unwrap();
    }

    struct ChildGuard(Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn expect_line(lines: &Receiver<String>, marker: &str) {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let remaining = until.saturating_duration_since(Instant::now());
            let line = lines
                .recv_timeout(remaining)
                .expect("child lease handshake timed out");
            if line.contains(marker) {
                return;
            }
        }
    }

    #[test]
    fn processes_exclude_each_other_and_release_on_exit() {
        let name = unique_name();
        let owner = test_acquire(&name, false).unwrap();
        process_roundtrip(name, owner, false);
    }

    #[test]
    fn recording_storage_excludes_other_processes() {
        let name = unique_name();
        let owner = test_acquire(&name, true).unwrap();
        process_roundtrip(name, owner, true);
    }

    fn process_roundtrip(name: String, owner: Box<dyn std::any::Any>, storage: bool) {
        let mut command = Command::new(std::env::current_exe().unwrap());
        if storage {
            command.env(CHILD_STORAGE_ENV, "1");
        } else {
            command.env_remove(CHILD_STORAGE_ENV);
        }
        let child = command
            .arg("--exact")
            .arg("audio_process_lease::tests::process_child")
            .arg("--nocapture")
            .env(CHILD_NAME_ENV, &name)
            .env_remove(CHILD_DIRECT_ENV)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut child = ChildGuard(child);
        let stdout = child.0.stdout.take().unwrap();
        let (send, lines) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(line) => {
                        if send.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        expect_line(&lines, "LEASE_CHILD_BUSY_READY");
        drop(owner);
        let stdin = child.0.stdin.as_mut().unwrap();
        writeln!(stdin, "acquire").unwrap();
        stdin.flush().unwrap();
        expect_line(&lines, "LEASE_CHILD_OWNS_READY");
        assert!(matches!(test_acquire(&name, storage), Err(true)));
        let stdin = child.0.stdin.as_mut().unwrap();
        writeln!(stdin, "release").unwrap();
        stdin.flush().unwrap();
        expect_line(&lines, "LEASE_CHILD_RELEASED");
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "child process did not exit");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(status.success());
        reader.join().unwrap();
        let _replacement = test_acquire(&name, storage).unwrap();
    }

    #[test]
    fn terminated_process_releases_its_event_handle() {
        let name = unique_name();
        let child = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("audio_process_lease::tests::process_child")
            .arg("--nocapture")
            .env(CHILD_NAME_ENV, &name)
            .env(CHILD_DIRECT_ENV, "1")
            .env_remove(CHILD_STORAGE_ENV)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut child = ChildGuard(child);
        let stdout = child.0.stdout.take().unwrap();
        let (send, lines) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(line) => {
                        if send.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        expect_line(&lines, "LEASE_CHILD_OWNS_READY");
        assert!(matches!(
            AudioProcessLease::try_acquire_named(&name),
            Err(AudioLeaseError::Busy)
        ));
        child.0.kill().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if child.0.try_wait().unwrap().is_some() {
                break;
            }
            assert!(Instant::now() < deadline, "terminated child did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
        reader.join().unwrap();
        let _replacement = AudioProcessLease::try_acquire_named(&name).unwrap();
    }
}
