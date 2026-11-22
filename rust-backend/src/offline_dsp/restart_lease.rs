//! Per-Windows-user cross-process admission for isolated offline DSP.
//!
//! A `Global\\` named event serializes cooperating supervisors for the same
//! process-token SID across installations and Windows sessions. A persistent
//! value in that user's registry hive records the PID and creation FILETIME of
//! any child that may have been resumed. The creating supervisor **must**
//! create the process suspended, call `record`, and only then resume it. It
//! calls `clear` only after independently confirming process exit and draining
//! its Job and IPC workers. Dropping this lease never clears the record.
//!
//! This protects previously admitted computations, not every possible
//! suspended process created by an interrupted CreateProcess call. It is a
//! cooperative protocol: older installations and other Windows users do not
//! participate. Registry/profile rollback, deletion, or hostile modification
//! outside the protocol is not an ownership or integrity proof. Access denial,
//! corrupt state and ambiguous process observations fail closed for DSP; audio
//! capture must never wait on this lease.

use std::cell::Cell;
use std::fmt;
use std::io;
use std::mem::{offset_of, size_of};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use std::thread;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use windows_sys::Win32::{
    Foundation::{
        GetLastError, LocalFree, SetLastError, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND,
        ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER, ERROR_MORE_DATA, ERROR_NO_MORE_FILES,
        ERROR_SUCCESS, FILETIME, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Security::{
        Authorization::ConvertSidToStringSidW, GetTokenInformation, IsValidSid, TokenUser,
        TOKEN_QUERY, TOKEN_USER,
    },
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        },
        Registry::{
            RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
            RegSetValueExW, HKEY, HKEY_USERS, KEY_CREATE_SUB_KEY, KEY_QUERY_VALUE, KEY_SET_VALUE,
            KEY_WOW64_64KEY, REG_BINARY, REG_OPTION_NON_VOLATILE,
        },
        Threading::{
            CreateEventW, GetCurrentProcess, GetCurrentProcessId, GetProcessId, GetProcessTimes,
            OpenProcess, OpenProcessToken, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
            PROCESS_SYNCHRONIZE,
        },
    },
};

const EVENT_PREFIX: &str = r"Global\JingChen.Acoustic.OfflineDsp.v1.";
const REGISTRY_PATH: &str = r"Software\JingChen\OfflineDsp";
const REGISTRY_VALUE: &str = "ActiveWorkerV1";
const RECORD_MAGIC: &[u8; 8] = b"JCDSP\x01\0\0";
const RECORD_BYTES: usize = 8 + 4 + 8 + 32;
const MAX_TOKEN_BYTES: usize = 64 * 1024;
const POLL: Duration = Duration::from_millis(10);

#[derive(Debug)]
pub(super) enum AdmissionError {
    Cancelled,
    TimedOut,
    Os(io::Error),
}

impl fmt::Display for AdmissionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("整窗分析已取消"),
            Self::TimedOut => f.write_str("等待其他整窗分析进程超时"),
            Self::Os(error) => write!(f, "无法核对整窗分析进程（{error}）"),
        }
    }
}

impl std::error::Error for AdmissionError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Identity {
    pid: u32,
    creation: u64,
}

/// Exclusive for the same Windows account until dropped. The registry value
/// remains until `clear` is called after the owner's verified cleanup.
pub(super) struct RestartLease {
    _event: OwnedHandle,
    key: RegistryKey,
    recorded: Cell<Option<Identity>>,
}

impl RestartLease {
    /// This may wait only on an offline background thread, never on capture.
    pub(super) fn acquire(
        deadline: Instant,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Self, AdmissionError> {
        check(deadline, cancelled)?;
        let scope = Scope::current().map_err(AdmissionError::Os)?;
        Self::acquire_in(&scope, deadline, cancelled)
    }

    fn acquire_in(
        scope: &Scope,
        deadline: Instant,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Self, AdmissionError> {
        let event = acquire_event(&scope.event, deadline, cancelled)?;
        let key = RegistryKey::open(scope).map_err(AdmissionError::Os)?;
        if let Some(previous) = key.read().map_err(AdmissionError::Os)? {
            await_previous(previous, deadline, cancelled)?;
            check(deadline, cancelled)?;
            // A changed/malformed value is not permission to erase another
            // process's evidence, even though cooperating owners serialize.
            key.delete_matching(previous).map_err(AdmissionError::Os)?;
        }
        check(deadline, cancelled)?;
        Ok(Self {
            _event: event,
            key,
            recorded: Cell::new(None),
        })
    }

    /// Persist the exact new child identity before it can be resumed. Caller
    /// must keep the child suspended on every failure. A failed write or
    /// readback can leave evidence in the hive and is never silently erased.
    pub(super) fn record(&self, process: &impl AsRawHandle) -> io::Result<()> {
        if self.recorded.get().is_some() || self.key.read()?.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "offline DSP worker evidence already exists",
            ));
        }
        match unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } {
            WAIT_TIMEOUT => {}
            WAIT_OBJECT_0 => {
                return Err(io::Error::other("DSP process already terminated"));
            }
            _ => return Err(io::Error::last_os_error()),
        }
        let identity = process_identity(process.as_raw_handle())?;
        // If the API reports a write failure after touching the value, the
        // owner can still clear the same identity after proving child exit.
        self.recorded.set(Some(identity));
        self.key.write(identity)?;
        if self.key.read()? != Some(identity) {
            return Err(io::Error::other("DSP worker evidence readback mismatch"));
        }
        Ok(())
    }

    /// Caller must first prove its child process is signaled and that its
    /// original Job and I/O workers have drained. This does not itself wait
    /// or infer those conditions. A different or malformed value is retained.
    pub(super) fn clear(&self) -> io::Result<()> {
        let observed = self.key.read()?;
        match (self.recorded.get(), observed) {
            (None, None) => Ok(()),
            (Some(_), None) => {
                self.recorded.set(None);
                Ok(())
            }
            (Some(expected), Some(actual)) if expected == actual => {
                self.key.delete_matching(expected)?;
                self.recorded.set(None);
                Ok(())
            }
            _ => Err(io::Error::other(
                "DSP worker evidence changed before cleanup",
            )),
        }
    }
}

fn check(deadline: Instant, cancelled: &impl Fn() -> bool) -> Result<(), AdmissionError> {
    if cancelled() {
        Err(AdmissionError::Cancelled)
    } else if Instant::now() >= deadline {
        Err(AdmissionError::TimedOut)
    } else {
        Ok(())
    }
}

fn pause(deadline: Instant, cancelled: &impl Fn() -> bool) -> Result<(), AdmissionError> {
    check(deadline, cancelled)?;
    thread::sleep(POLL.min(deadline.saturating_duration_since(Instant::now())));
    check(deadline, cancelled)
}

fn acquire_event(
    name: &[u16],
    deadline: Instant,
    cancelled: &impl Fn() -> bool,
) -> Result<OwnedHandle, AdmissionError> {
    loop {
        check(deadline, cancelled)?;
        unsafe { SetLastError(ERROR_SUCCESS) };
        let raw = unsafe { CreateEventW(null(), 1, 0, name.as_ptr()) };
        let error = unsafe { GetLastError() };
        if raw.is_null() {
            return Err(AdmissionError::Os(io::Error::from_raw_os_error(
                error as i32,
            )));
        }
        let event = unsafe { OwnedHandle::from_raw_handle(raw) };
        if error != ERROR_ALREADY_EXISTS {
            return Ok(event);
        }
        // Never keep an existing event alive while waiting for its owner.
        drop(event);
        pause(deadline, cancelled)?;
    }
}

fn await_previous(
    previous: Identity,
    deadline: Instant,
    cancelled: &impl Fn() -> bool,
) -> Result<(), AdmissionError> {
    loop {
        check(deadline, cancelled)?;
        let raw = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                previous.pid,
            )
        };
        if raw.is_null() {
            let error = unsafe { GetLastError() };
            if error != ERROR_INVALID_PARAMETER {
                return Err(AdmissionError::Os(io::Error::from_raw_os_error(
                    error as i32,
                )));
            }
            // OpenProcess alone documents no general nonzero-PID error
            // taxonomy. A complete system-wide snapshot is additional evidence
            // that this PID is absent; enumeration errors fail closed.
            if !snapshot_contains(previous.pid, deadline, cancelled)? {
                return Ok(());
            }
            pause(deadline, cancelled)?;
            continue;
        }
        let process = unsafe { OwnedHandle::from_raw_handle(raw) };
        let observed = process_identity(process.as_raw_handle()).map_err(AdmissionError::Os)?;
        if observed.pid != previous.pid {
            return Err(AdmissionError::Os(io::Error::other(
                "opened process identifier changed",
            )));
        }
        if observed.creation != previous.creation {
            // IDs are unique during a process lifetime. A different creation
            // time means this is a reused ID, never a process to terminate.
            return Ok(());
        }
        loop {
            check(deadline, cancelled)?;
            match unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } {
                WAIT_OBJECT_0 => return Ok(()),
                WAIT_TIMEOUT => pause(deadline, cancelled)?,
                _ => return Err(AdmissionError::Os(io::Error::last_os_error())),
            }
        }
    }
}

fn snapshot_contains(
    pid: u32,
    deadline: Instant,
    cancelled: &impl Fn() -> bool,
) -> Result<bool, AdmissionError> {
    check(deadline, cancelled)?;
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return Err(AdmissionError::Os(io::Error::last_os_error()));
    }
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut entry = PROCESSENTRY32W::default();
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    if unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) } == 0 {
        // A successful all-process snapshot must contain at least this
        // process; an empty/no-information snapshot is not absence proof.
        return Err(AdmissionError::Os(io::Error::last_os_error()));
    }
    let own_pid = unsafe { GetCurrentProcessId() };
    let mut saw_self = false;
    let mut saw_target = false;
    loop {
        check(deadline, cancelled)?;
        let required = offset_of!(PROCESSENTRY32W, th32ProcessID) + size_of::<u32>();
        if (entry.dwSize as usize) < required {
            return Err(AdmissionError::Os(io::Error::other(
                "incomplete process snapshot entry",
            )));
        }
        saw_self |= entry.th32ProcessID == own_pid;
        saw_target |= entry.th32ProcessID == pid;
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        if unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) } == 0 {
            let error = unsafe { GetLastError() };
            if error != ERROR_NO_MORE_FILES {
                return Err(AdmissionError::Os(io::Error::from_raw_os_error(
                    error as i32,
                )));
            }
            break;
        }
    }
    if !saw_self {
        return Err(AdmissionError::Os(io::Error::other(
            "process snapshot did not include its caller",
        )));
    }
    Ok(saw_target)
}

fn process_identity(process: HANDLE) -> io::Result<Identity> {
    let pid = unsafe { GetProcessId(process) };
    if pid == 0 {
        return Err(io::Error::last_os_error());
    }
    let (mut creation, mut exit, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    if unsafe { GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let creation = (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime);
    if creation == 0 {
        return Err(io::Error::other("invalid process creation time"));
    }
    Ok(Identity { pid, creation })
}

struct Scope {
    sid: Vec<u16>,
    event: Vec<u16>,
    key: Vec<u16>,
}

impl Scope {
    fn current() -> io::Result<Self> {
        let sid = current_sid()?;
        Ok(Self {
            sid: wide_z(&sid)?,
            event: wide_z(&format!("{EVENT_PREFIX}{sid}"))?,
            key: wide_z(REGISTRY_PATH)?,
        })
    }
}

fn current_sid() -> io::Result<String> {
    let mut raw = null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::other("invalid process token handle"));
    }
    let token = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut bytes = 0_u32;
    if unsafe { GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut bytes) }
        != 0
        || unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER
        || bytes as usize > MAX_TOKEN_BYTES
        || (bytes as usize) < size_of::<TOKEN_USER>()
    {
        return Err(io::Error::other("cannot size process token user SID"));
    }
    // usize backing provides TOKEN_USER's pointer alignment.
    let words = (bytes as usize).div_ceil(size_of::<usize>());
    let mut storage = Vec::<usize>::new();
    storage
        .try_reserve_exact(words)
        .map_err(|_| io::Error::other("cannot allocate process token user SID"))?;
    storage.resize(words, 0);
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            storage.as_mut_ptr().cast(),
            bytes,
            &mut bytes,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let user = unsafe { &*storage.as_ptr().cast::<TOKEN_USER>() };
    if user.User.Sid.is_null() || unsafe { IsValidSid(user.User.Sid) } == 0 {
        return Err(io::Error::other("invalid process token SID"));
    }
    let mut text = null_mut();
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if text.is_null() {
        return Err(io::Error::other("missing SID text"));
    }
    struct LocalString(*mut u16);
    impl Drop for LocalString {
        fn drop(&mut self) {
            unsafe { LocalFree(self.0.cast()) };
        }
    }
    let text = LocalString(text);
    let mut length = 0;
    // ConvertSidToStringSidW returns one allocated NUL-terminated string.
    while unsafe { *text.0.add(length) } != 0 {
        length += 1;
    }
    let sid = String::from_utf16(unsafe { std::slice::from_raw_parts(text.0, length) })
        .map_err(|_| io::Error::other("invalid SID string"))?;
    if !sid.starts_with("S-") || sid.len() > 184 || sid.contains('\\') {
        return Err(io::Error::other("unexpected SID string"));
    }
    Ok(sid)
}

fn wide_z(value: &str) -> io::Result<Vec<u16>> {
    if value.is_empty() || value.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid lease name",
        ));
    }
    Ok(value.encode_utf16().chain(Some(0)).collect())
}

/// HKEY is a process-wide handle and can be transferred to one owner thread.
/// No concurrent access is exposed; the enclosing lease is not Sync.
struct RegistryKey(HKEY);
unsafe impl Send for RegistryKey {}

impl RegistryKey {
    fn open(scope: &Scope) -> io::Result<Self> {
        let mut user = null_mut();
        reg_result(unsafe {
            RegOpenKeyExW(
                HKEY_USERS,
                scope.sid.as_ptr(),
                0,
                KEY_CREATE_SUB_KEY | KEY_WOW64_64KEY,
                &mut user,
            )
        })?;
        let user = Self(user);
        let mut key = null_mut();
        reg_result(unsafe {
            RegCreateKeyExW(
                user.0,
                scope.key.as_ptr(),
                0,
                null(),
                REG_OPTION_NON_VOLATILE,
                KEY_QUERY_VALUE | KEY_SET_VALUE | KEY_WOW64_64KEY,
                null(),
                &mut key,
                null_mut(),
            )
        })?;
        Ok(Self(key))
    }

    fn read(&self) -> io::Result<Option<Identity>> {
        let name = wide_z(REGISTRY_VALUE)?;
        let mut bytes = [0_u8; RECORD_BYTES];
        let mut length = bytes.len() as u32;
        let mut value_type = 0;
        let status = unsafe {
            RegQueryValueExW(
                self.0,
                name.as_ptr(),
                null(),
                &mut value_type,
                bytes.as_mut_ptr(),
                &mut length,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if status == ERROR_MORE_DATA || status == ERROR_SUCCESS && length as usize != RECORD_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid DSP worker record size",
            ));
        }
        reg_result(status)?;
        if value_type != REG_BINARY {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid DSP worker record type",
            ));
        }
        decode_record(&bytes).map(Some)
    }

    fn write(&self, identity: Identity) -> io::Result<()> {
        let name = wide_z(REGISTRY_VALUE)?;
        let bytes = encode_record(identity);
        reg_result(unsafe {
            RegSetValueExW(
                self.0,
                name.as_ptr(),
                0,
                REG_BINARY,
                bytes.as_ptr(),
                bytes.len() as u32,
            )
        })
    }

    fn delete_matching(&self, expected: Identity) -> io::Result<()> {
        if self.read()? != Some(expected) {
            return Err(io::Error::other("DSP worker record changed before removal"));
        }
        let name = wide_z(REGISTRY_VALUE)?;
        reg_result(unsafe { RegDeleteValueW(self.0, name.as_ptr()) })?;
        if self.read()?.is_some() {
            return Err(io::Error::other(
                "DSP worker record removal was not confirmed",
            ));
        }
        Ok(())
    }
}

impl Drop for RegistryKey {
    fn drop(&mut self) {
        unsafe { RegCloseKey(self.0) };
    }
}

fn reg_result(status: u32) -> io::Result<()> {
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(status as i32))
    }
}

fn encode_record(identity: Identity) -> [u8; RECORD_BYTES] {
    let mut bytes = [0_u8; RECORD_BYTES];
    bytes[..8].copy_from_slice(RECORD_MAGIC);
    bytes[8..12].copy_from_slice(&identity.pid.to_le_bytes());
    bytes[12..20].copy_from_slice(&identity.creation.to_le_bytes());
    let digest = Sha256::digest(&bytes[..20]);
    bytes[20..].copy_from_slice(&digest);
    bytes
}

fn decode_record(bytes: &[u8; RECORD_BYTES]) -> io::Result<Identity> {
    if &bytes[..8] != RECORD_MAGIC || Sha256::digest(&bytes[..20]).as_slice() != &bytes[20..] {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid DSP worker record",
        ));
    }
    let pid = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    let creation = u64::from_le_bytes(bytes[12..20].try_into().unwrap());
    if pid == 0 || creation == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid DSP worker identity",
        ));
    }
    Ok(Identity { pid, creation })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_SCOPE: AtomicU64 = AtomicU64::new(1);

    fn test_scope() -> (Scope, String) {
        let sid = current_sid().unwrap();
        let suffix = format!(
            "{}_{}",
            std::process::id(),
            NEXT_SCOPE.fetch_add(1, Ordering::Relaxed)
        );
        let key = format!(r"{REGISTRY_PATH}\Tests\{suffix}");
        (
            Scope {
                sid: wide_z(&sid).unwrap(),
                event: wide_z(&format!("{EVENT_PREFIX}{sid}.test.{suffix}")).unwrap(),
                key: wide_z(&key).unwrap(),
            },
            format!(r"{sid}\{key}"),
        )
    }

    fn cleanup_test_key(path: &str) {
        use windows_sys::Win32::System::Registry::RegDeleteKeyW;
        let path = wide_z(path).unwrap();
        assert_eq!(
            unsafe { RegDeleteKeyW(HKEY_USERS, path.as_ptr()) },
            ERROR_SUCCESS
        );
    }

    #[test]
    fn worker_record_is_versioned_exact_and_detects_mutation() {
        let identity = Identity {
            pid: 123,
            creation: 456,
        };
        let bytes = encode_record(identity);
        assert_eq!(decode_record(&bytes).unwrap(), identity);
        for index in 0..bytes.len() {
            let mut changed = bytes;
            changed[index] ^= 1;
            assert!(decode_record(&changed).is_err(), "byte {index}");
        }
        assert!(decode_record(&encode_record(Identity {
            pid: 0,
            creation: 456
        }))
        .is_err());
        assert!(decode_record(&encode_record(Identity {
            pid: 123,
            creation: 0
        }))
        .is_err());
    }

    #[test]
    fn current_process_identity_is_live_and_snapshot_includes_it() {
        let current = unsafe { GetCurrentProcess() };
        let identity = process_identity(current).unwrap();
        assert_eq!(identity.pid, unsafe { GetCurrentProcessId() });
        assert!(snapshot_contains(
            identity.pid,
            Instant::now() + Duration::from_secs(2),
            &|| false
        )
        .unwrap());
        assert!(matches!(
            await_previous(identity, Instant::now(), &|| false),
            Err(AdmissionError::TimedOut)
        ));
        assert!(matches!(
            await_previous(identity, Instant::now() + Duration::from_secs(2), &|| true),
            Err(AdmissionError::Cancelled)
        ));
        // A reused PID must never cause an unrelated process to be killed or
        // waited on as if it had the previous creation identity.
        let reused = Identity {
            pid: identity.pid,
            creation: identity.creation.checked_add(1).unwrap(),
        };
        await_previous(reused, Instant::now() + Duration::from_secs(2), &|| false).unwrap();
    }

    #[test]
    fn invalid_pid_requires_a_complete_system_snapshot() {
        let missing = u32::MAX;
        assert!(
            !snapshot_contains(missing, Instant::now() + Duration::from_secs(2), &|| false)
                .unwrap()
        );
        await_previous(
            Identity {
                pid: missing,
                creation: 1,
            },
            Instant::now() + Duration::from_secs(2),
            &|| false,
        )
        .unwrap();
    }

    #[test]
    fn private_event_excludes_another_owner_and_releases_on_drop() {
        let (scope, path) = test_scope();
        let lease =
            RestartLease::acquire_in(&scope, Instant::now() + Duration::from_secs(2), &|| false)
                .unwrap();
        assert!(matches!(
            RestartLease::acquire_in(&scope, Instant::now() + Duration::from_millis(100), &|| {
                false
            }),
            Err(AdmissionError::TimedOut)
        ));
        lease.clear().unwrap();
        drop(lease);
        let next =
            RestartLease::acquire_in(&scope, Instant::now() + Duration::from_secs(2), &|| false)
                .unwrap();
        next.clear().unwrap();
        drop(next);
        cleanup_test_key(&path);
    }

    #[test]
    fn clear_refuses_other_identity_and_leaves_the_record() {
        let (scope, path) = test_scope();
        let lease =
            RestartLease::acquire_in(&scope, Instant::now() + Duration::from_secs(2), &|| false)
                .unwrap();
        let current = process_identity(unsafe { GetCurrentProcess() }).unwrap();
        let previous = Identity {
            pid: current.pid,
            creation: current.creation.checked_add(1).unwrap(),
        };
        lease.key.write(previous).unwrap();
        assert!(lease.clear().is_err());
        assert_eq!(lease.key.read().unwrap(), Some(previous));
        drop(lease);
        let recovered =
            RestartLease::acquire_in(&scope, Instant::now() + Duration::from_secs(2), &|| false)
                .unwrap();
        assert!(recovered.key.read().unwrap().is_none());
        recovered.clear().unwrap();
        drop(recovered);
        cleanup_test_key(&path);
    }

    #[test]
    fn malformed_registry_value_is_reported_and_not_deleted() {
        let (scope, path) = test_scope();
        let key = RegistryKey::open(&scope).unwrap();
        let name = wide_z(REGISTRY_VALUE).unwrap();
        let malformed = [1_u8, 2, 3];
        reg_result(unsafe {
            RegSetValueExW(
                key.0,
                name.as_ptr(),
                0,
                REG_BINARY,
                malformed.as_ptr(),
                malformed.len() as u32,
            )
        })
        .unwrap();
        assert!(matches!(
            RestartLease::acquire_in(&scope, Instant::now() + Duration::from_secs(2), &|| false),
            Err(AdmissionError::Os(_))
        ));
        let mut observed = [0_u8; 3];
        let mut length = observed.len() as u32;
        let mut value_type = 0;
        reg_result(unsafe {
            RegQueryValueExW(
                key.0,
                name.as_ptr(),
                null(),
                &mut value_type,
                observed.as_mut_ptr(),
                &mut length,
            )
        })
        .unwrap();
        assert_eq!((value_type, length, observed), (REG_BINARY, 3, malformed));
        reg_result(unsafe { RegDeleteValueW(key.0, name.as_ptr()) }).unwrap();
        drop(key);
        cleanup_test_key(&path);
    }

    #[test]
    fn wait_helper() {
        if std::env::var_os("JINGCHEN_DSP_RESTART_TEST_CHILD").is_some() {
            thread::sleep(Duration::from_secs(10));
        }
    }

    #[test]
    fn owner_child_helper() {
        if std::env::var_os("JINGCHEN_DSP_RESTART_TEST_OWNER").is_none() {
            return;
        }
        let event = std::env::var("JINGCHEN_DSP_RESTART_TEST_EVENT").unwrap();
        let key = std::env::var("JINGCHEN_DSP_RESTART_TEST_KEY").unwrap();
        let scope = Scope {
            sid: wide_z(&current_sid().unwrap()).unwrap(),
            event: wide_z(&event).unwrap(),
            key: wide_z(&key).unwrap(),
        };
        let lease =
            RestartLease::acquire_in(&scope, Instant::now() + Duration::from_secs(2), &|| false)
                .unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "offline_dsp::restart_lease::tests::wait_helper"])
            .env("JINGCHEN_DSP_RESTART_TEST_CHILD", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        lease.record(&child).unwrap();
        // ExitProcess closes the owner's handles without running the Rust
        // lease destructor, while the separate worker still runs.
        std::process::exit(91);
    }

    #[test]
    fn real_owner_process_exit_keeps_the_next_owner_out_until_worker_exit() {
        use windows_sys::Win32::System::Threading::{TerminateProcess, PROCESS_TERMINATE};

        let (scope, path) = test_scope();
        let event = String::from_utf16(&scope.event[..scope.event.len() - 1]).unwrap();
        let key_name = String::from_utf16(&scope.key[..scope.key.len() - 1]).unwrap();
        let owner = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "offline_dsp::restart_lease::tests::owner_child_helper",
            ])
            .env("JINGCHEN_DSP_RESTART_TEST_OWNER", "1")
            .env("JINGCHEN_DSP_RESTART_TEST_EVENT", event)
            .env("JINGCHEN_DSP_RESTART_TEST_KEY", key_name)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert_eq!(owner.code(), Some(91));
        let key = RegistryKey::open(&scope).unwrap();
        let previous = key.read().unwrap().unwrap();
        drop(key);
        assert!(matches!(
            RestartLease::acquire_in(&scope, Instant::now() + Duration::from_millis(100), &|| {
                false
            }),
            Err(AdmissionError::TimedOut)
        ));

        // This process was created solely by the test helper. Reopen and
        // confirm its exact recorded identity before terminating it.
        let raw = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE,
                0,
                previous.pid,
            )
        };
        assert!(!raw.is_null());
        let process = unsafe { OwnedHandle::from_raw_handle(raw) };
        assert_eq!(process_identity(process.as_raw_handle()).unwrap(), previous);
        assert_ne!(unsafe { TerminateProcess(process.as_raw_handle(), 1) }, 0);
        assert_eq!(
            unsafe { WaitForSingleObject(process.as_raw_handle(), 5000) },
            WAIT_OBJECT_0
        );
        drop(process);

        let recovered =
            RestartLease::acquire_in(&scope, Instant::now() + Duration::from_secs(5), &|| false)
                .unwrap();
        assert!(recovered.key.read().unwrap().is_none());
        recovered.clear().unwrap();
        drop(recovered);
        cleanup_test_key(&path);
    }

    #[test]
    fn crashed_owner_preserves_record_until_the_exact_child_exits() {
        let (scope, path) = test_scope();
        let lease =
            RestartLease::acquire_in(&scope, Instant::now() + Duration::from_secs(2), &|| false)
                .unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "offline_dsp::restart_lease::tests::wait_helper"])
            .env("JINGCHEN_DSP_RESTART_TEST_CHILD", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        lease.record(&child).unwrap();
        let saved = lease.key.read().unwrap().unwrap();
        assert_eq!(saved.pid, child.id());
        // Simulate the owning sidecar dying: only the kernel event is
        // released; its registry evidence is not cleared by Drop.
        drop(lease);
        assert!(matches!(
            RestartLease::acquire_in(&scope, Instant::now() + Duration::from_millis(100), &|| {
                false
            }),
            Err(AdmissionError::TimedOut)
        ));
        child.kill().unwrap();
        child.wait().unwrap();
        drop(child);
        let next =
            RestartLease::acquire_in(&scope, Instant::now() + Duration::from_secs(5), &|| false)
                .unwrap();
        assert!(next.key.read().unwrap().is_none());
        next.clear().unwrap();
        drop(next);
        cleanup_test_key(&path);
    }
}
