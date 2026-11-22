//! Isolated Windows worker for one offline DSP calculation.
//!
//! This is a resource and lifecycle boundary for our own trusted executable,
//! not a security sandbox for arbitrary programs. The caller must supply a
//! read-only, identity-pinned WAV owner and a process-wide, exclusive heavy
//! computation lease. Both are moved to a background supervisor. The caller
//! must also provide a sticky cancellation predicate: once a capture is
//! admitted or the owner is revoked it must stay true for this particular job.
//!
//! The child gets a new read-only file cursor made by `ReOpenFile`; duplicating
//! an existing handle alone would share its file position with the parent. Its
//! only other inherited handles are the three standard streams. The parent
//! never gives the child a recording pathname or a Job Object handle here.
//!
//! A job's process/job memory limits are *commit* limits, not working-set
//! limits or reservations. They do not include the parent or other programs.
//! Windows does not promise a bounded termination time. Consequently, if
//! termination, job drain, or pipe shutdown cannot be confirmed, this module
//! keeps the WAV pin and heavy-job lease on the background thread indefinitely;
//! capture is never made to wait for that thread.

use std::ffi::OsStr;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::mem::{size_of, size_of_val};
use std::os::windows::{
    ffi::OsStrExt,
    io::{AsRawHandle, FromRawHandle, OwnedHandle},
};
use std::ptr::{null, null_mut};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, TryRecvError},
    Arc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::restart_lease::{AdmissionError, RestartLease};
use windows_sys::Win32::{
    Foundation::{
        DuplicateHandle, SetHandleInformation, DUPLICATE_SAME_ACCESS, GENERIC_READ, HANDLE,
        HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Security::SECURITY_ATTRIBUTES,
    Storage::FileSystem::{GetFileType, ReOpenFile, FILE_SHARE_READ, FILE_TYPE_DISK},
    System::{
        JobObjects::{
            CreateJobObjectW, IsProcessInJob, JobObjectBasicAccountingInformation,
            JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
            TerminateJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
            JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOB_OBJECT_LIMIT_PRIORITY_CLASS, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
        },
        Pipes::CreatePipe,
        Threading::{
            CreateProcessW, DeleteProcThreadAttributeList, GetCurrentProcess, GetExitCodeProcess,
            InitializeProcThreadAttributeList, ResumeThread, TerminateProcess,
            UpdateProcThreadAttribute, WaitForSingleObject, CREATE_NO_WINDOW, CREATE_SUSPENDED,
            CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT, IDLE_PRIORITY_CLASS,
            LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
            PROC_THREAD_ATTRIBUTE_JOB_LIST, STARTF_USESTDHANDLES, STARTUPINFOEXW,
        },
        IO::CancelSynchronousIo,
    },
};

/// Includes the final newline. Protocol decoding applies its own typed checks.
pub const MAX_REQUEST_BYTES: usize = 64 * 1024;
pub const MAX_RESPONSE_BYTES: usize = 64 * 1024;
pub const MAX_COMMIT_BYTES: usize = 768 * 1024 * 1024;
const MAX_RUNTIME: Duration = Duration::from_secs(60 * 60);
const POLL: Duration = Duration::from_millis(10);
const PIPE_GRACE: Duration = Duration::from_millis(250);
const STOP_CODE: u32 = 1;
const MAX_COMMAND_UNITS: usize = 32_767;

/// The two hard commit caps are independent; either one can be more stringent.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub process_commit_bytes: usize,
    pub job_commit_bytes: usize,
    pub timeout: Duration,
}

impl Limits {
    fn validate(self) -> io::Result<()> {
        if self.process_commit_bytes == 0
            || self.process_commit_bytes > MAX_COMMIT_BYTES
            || self.job_commit_bytes == 0
            || self.job_commit_bytes > MAX_COMMIT_BYTES
            || self.timeout.is_zero()
            || self.timeout > MAX_RUNTIME
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "offline DSP commit limit or deadline is outside its allowed range",
            ));
        }
        Ok(())
    }
}

#[derive(Debug)]
pub enum Failure {
    Cancelled,
    TimedOut,
    Setup(io::Error),
    Transport(io::Error),
    Protocol(&'static str),
    ChildExit(u32),
    SupervisorStopped,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("分析已取消"),
            Self::TimedOut => f.write_str("分析超过进程时间限制"),
            Self::Setup(error) => write!(f, "无法创建进程或打开只读输入（{error}）"),
            Self::Transport(error) => write!(f, "进程管道读写失败（{error}）"),
            Self::Protocol(detail) => write!(f, "进程管道消息不合法（{detail}）"),
            Self::ChildExit(code) => write!(f, "分析子进程异常退出（0x{code:08X}）"),
            Self::SupervisorStopped => f.write_str("分析监督线程提前退出"),
        }
    }
}

/// A completion is published only after the child, its job and IPC workers
/// have been confirmed finished, and the supplied pin and lease were dropped.
pub struct Running {
    cancel: Arc<AtomicBool>,
    result: Receiver<Result<Vec<u8>, Failure>>,
    delivered: bool,
}

impl Running {
    /// This never waits for the child, job, pipe or supervisor thread.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    /// Poll once. `None` means there is no confirmed completion yet.
    /// A result is returned at most once.
    pub fn try_result(&mut self) -> Option<Result<Vec<u8>, Failure>> {
        if self.delivered {
            return None;
        }
        let result = match self.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err(Failure::SupervisorStopped),
        };
        self.delivered = true;
        Some(result)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Start one job on a dedicated supervisor thread and immediately return.
///
/// `pin` must own the already validated, write/delete-denying original WAV
/// handle and its pinned directory chain. `lease` must be the exclusive heavy
/// calculation lease; pass a value whose `Drop` releases that lease. The
/// original source cursor must not be accessed via the child: `ReOpenFile`
/// obtains its own file object and cursor. `encode` receives the inherited
/// read-only handle value and returns exactly one newline-terminated request.
/// The typed protocol, result identity, and sample geometry are checked by the
/// caller and child, not by this transport.
///
/// If a caller drops `Running`, cancellation is requested without joining.
/// Setup failures occurring after thread creation arrive through `try_result`.
pub fn spawn<P, L, F, C>(
    pin: P,
    lease: L,
    limits: Limits,
    encode: F,
    cancelled: C,
) -> io::Result<Running>
where
    P: AsRawHandle + Send + 'static,
    L: Send + 'static,
    F: FnOnce(u64) -> io::Result<Vec<u8>> + Send + 'static,
    C: Fn() -> bool + Send + 'static,
{
    limits.validate()?;
    let (send, result) = mpsc::sync_channel(1);
    let local_cancel = Arc::new(AtomicBool::new(false));
    let thread_cancel = Arc::clone(&local_cancel);
    thread::Builder::new()
        .name("offline-dsp-supervisor".into())
        .spawn(move || {
            let stop = || thread_cancel.load(Ordering::Acquire) || cancelled();
            // The pin/lease are outside catch_unwind. Every post-launch unwind
            // first runs Child's blocking fail-closed Drop on this thread.
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                supervise(&pin, limits, encode, &stop)
            }))
            .unwrap_or(Err(Failure::SupervisorStopped));
            drop(pin);
            drop(lease);
            let _ = send.try_send(outcome);
        })?;
    Ok(Running {
        cancel: local_cancel,
        result,
        delivered: false,
    })
}

fn supervise<P: AsRawHandle>(
    pin: &P,
    limits: Limits,
    encode: impl FnOnce(u64) -> io::Result<Vec<u8>>,
    cancelled: &impl Fn() -> bool,
) -> Result<Vec<u8>, Failure> {
    let started = Instant::now();
    if cancelled() {
        return Err(Failure::Cancelled);
    }
    // This guard is held only by the background supervisor. The current
    // sidecar may have inherited an old worker's record from an interrupted
    // sidecar. A new worker may run once that process is confirmed gone.
    let restart = RestartLease::acquire(started + limits.timeout, cancelled).map_err(|error| {
        match error {
            AdmissionError::Cancelled => Failure::Cancelled,
            AdmissionError::TimedOut => Failure::TimedOut,
            AdmissionError::Os(error) => Failure::Setup(error),
        }
    })?;
    let mut child = Child::new(limits).map_err(Failure::Setup)?;
    child.restart = Some(restart);
    let (request_pipe, child_stdin) = pipe(true).map_err(Failure::Setup)?;
    let (response_pipe, child_stdout) = pipe(false).map_err(Failure::Setup)?;
    let nul = OpenOptions::new()
        .write(true)
        .open(r"\\.\NUL")
        .map_err(Failure::Setup)?;
    let child_stderr = duplicate_inheritable(&nul).map_err(Failure::Setup)?;
    if unsafe { GetFileType(pin.as_raw_handle()) } != FILE_TYPE_DISK {
        return Err(Failure::Protocol("WAV pin is not a disk file"));
    }
    // Reopening by handle preserves the opened file's identity and obtains a
    // distinct synchronous cursor; it does not resolve a caller path.
    let cursor =
        owned_file(unsafe { ReOpenFile(pin.as_raw_handle(), GENERIC_READ, FILE_SHARE_READ, 0) })
            .map_err(Failure::Setup)?;
    if unsafe { GetFileType(cursor.as_raw_handle()) } != FILE_TYPE_DISK {
        return Err(Failure::Protocol("reopened WAV is not a disk file"));
    }
    let child_wav = duplicate_inheritable(&cursor).map_err(Failure::Setup)?;
    let request = encode(child_wav.as_raw_handle() as usize as u64).map_err(Failure::Setup)?;
    validate_line(&request, MAX_REQUEST_BYTES).map_err(Failure::Protocol)?;
    if cancelled() {
        return Err(Failure::Cancelled);
    }
    if started.elapsed() >= limits.timeout {
        return Err(Failure::TimedOut);
    }

    let inherited = [
        child_stdin.as_raw_handle(),
        child_stdout.as_raw_handle(),
        child_stderr.as_raw_handle(),
        child_wav.as_raw_handle(),
    ];
    child.create(&inherited).map_err(Failure::Setup)?;
    // Only the child retains these inheritable handles after creation.
    drop(child_stdin);
    drop(child_stdout);
    drop(child_stderr);
    drop(child_wav);
    drop(cursor);
    drop(nul);

    let (write_tx, write_rx) = mpsc::sync_channel(1);
    child.workers.push(
        thread::Builder::new()
            .name("offline-dsp-stdin".into())
            .spawn(move || {
                let mut request_pipe = request_pipe;
                let answer = request_pipe.write_all(&request);
                drop(request_pipe);
                let _ = write_tx.try_send(answer);
            })
            .map_err(Failure::Setup)?,
    );
    let (read_tx, read_rx) = mpsc::sync_channel(1);
    child.workers.push(
        thread::Builder::new()
            .name("offline-dsp-stdout".into())
            .spawn(move || {
                let _ = read_tx.try_send(read_response(response_pipe));
            })
            .map_err(Failure::Setup)?,
    );
    if cancelled() {
        return Err(Failure::Cancelled);
    }
    if started.elapsed() >= limits.timeout {
        return Err(Failure::TimedOut);
    }
    child.resume(cancelled)?;

    let mut written = false;
    let mut response = None;
    let exit = loop {
        if cancelled() {
            return Err(Failure::Cancelled);
        }
        if started.elapsed() >= limits.timeout {
            return Err(Failure::TimedOut);
        }
        if !written {
            match write_rx.try_recv() {
                Ok(Ok(())) => written = true,
                Ok(Err(error)) => return Err(Failure::Transport(error)),
                Err(TryRecvError::Disconnected) => return Err(Failure::SupervisorStopped),
                Err(TryRecvError::Empty) => {}
            }
        }
        if response.is_none() {
            match read_rx.try_recv() {
                Ok(Ok(value)) => response = Some(value),
                Ok(Err(error)) => return Err(Failure::Transport(error)),
                Err(TryRecvError::Disconnected) => return Err(Failure::SupervisorStopped),
                Err(TryRecvError::Empty) => {}
            }
        }
        match child.try_exit().map_err(Failure::Transport)? {
            Some(code) => break code,
            None => thread::sleep(POLL),
        }
    };

    // Process signaled is not enough: first close the process/thread handles,
    // then wait for the private job's ActiveProcesses to drain, and finally
    // finish the pipe workers. `Drop` repeats this on every early return.
    child.settle();
    if cancelled() {
        return Err(Failure::Cancelled);
    }
    if started.elapsed() >= limits.timeout {
        return Err(Failure::TimedOut);
    }
    if !written {
        match write_rx.try_recv() {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(Failure::Transport(error)),
            Err(_) => return Err(Failure::SupervisorStopped),
        }
    }
    if exit != 0 {
        return Err(Failure::ChildExit(exit));
    }
    let response = match response {
        Some(value) => value,
        None => match read_rx.try_recv() {
            Ok(Ok(value)) => value,
            Ok(Err(error)) => return Err(Failure::Transport(error)),
            Err(_) => return Err(Failure::SupervisorStopped),
        },
    };
    validate_line(&response, MAX_RESPONSE_BYTES).map_err(Failure::Protocol)?;
    Ok(response)
}

fn validate_line(bytes: &[u8], maximum: usize) -> Result<(), &'static str> {
    if bytes.len() < 2 || bytes.len() > maximum || bytes.last() != Some(&b'\n') {
        return Err("offline DSP message must be one bounded newline-terminated line");
    }
    if bytes[..bytes.len() - 1]
        .iter()
        .any(|byte| matches!(byte, b'\n' | b'\r'))
        || std::str::from_utf8(bytes).is_err()
    {
        return Err("offline DSP message contains invalid framing or UTF-8");
    }
    Ok(())
}

fn read_response(mut file: File) -> io::Result<Vec<u8>> {
    let mut result = Vec::new();
    result
        .try_reserve_exact(MAX_RESPONSE_BYTES)
        .map_err(|_| io::Error::other("cannot allocate bounded offline DSP response"))?;
    let mut block = [0_u8; 4096];
    loop {
        match file.read(&mut block) {
            Ok(0) => return Ok(result),
            Ok(count) if count <= MAX_RESPONSE_BYTES - result.len() => {
                result.extend_from_slice(&block[..count]);
            }
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "offline DSP response exceeds its bound",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => return Ok(result),
            Err(error) => return Err(error),
        }
    }
}

/// The guard is made before CreateProcess. Drop cannot release the owner's
/// stack until the one admitted child and its job are confirmed quiescent.
struct Child {
    job: OwnedHandle,
    process: Option<OwnedHandle>,
    primary_thread: Option<OwnedHandle>,
    creation_attempted: bool,
    missing_process_handle: bool,
    restart: Option<RestartLease>,
    registered_process: bool,
    settled: bool,
    workers: Vec<JoinHandle<()>>,
}

impl Child {
    fn new(limits: Limits) -> io::Result<Self> {
        let job = owned(unsafe { CreateJobObjectW(null(), null()) })?;
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            | JOB_OBJECT_LIMIT_PRIORITY_CLASS
            | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
            | JOB_OBJECT_LIMIT_PROCESS_MEMORY
            | JOB_OBJECT_LIMIT_JOB_MEMORY;
        info.BasicLimitInformation.PriorityClass = IDLE_PRIORITY_CLASS;
        info.BasicLimitInformation.ActiveProcessLimit = 1;
        info.ProcessMemoryLimit = limits.process_commit_bytes;
        info.JobMemoryLimit = limits.job_commit_bytes;
        checked(unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of_val(&info) as u32,
            )
        })?;
        Ok(Self {
            job,
            process: None,
            primary_thread: None,
            creation_attempted: false,
            missing_process_handle: false,
            restart: None,
            registered_process: false,
            settled: false,
            workers: Vec::new(),
        })
    }

    fn create(&mut self, inherited: &[HANDLE; 4]) -> io::Result<()> {
        let executable = std::env::current_exe()?;
        let application = wide_z(executable.as_os_str())?;
        let mut command = command_line(executable.as_os_str())?;
        let jobs = [self.job.as_raw_handle()];
        let attributes = Attributes::new(inherited, &jobs)?;
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        [
            startup.StartupInfo.hStdInput,
            startup.StartupInfo.hStdOutput,
            startup.StartupInfo.hStdError,
        ] = [inherited[0], inherited[1], inherited[2]];
        startup.lpAttributeList = attributes.as_ptr();
        let mut information = PROCESS_INFORMATION::default();
        // No secrets or arbitrary runtime options are inherited through the
        // environment. The trusted child receives only its bounded request.
        let mut environment = [0_u16, 0_u16];
        // A failed CreateProcess does not give us a usable process handle.
        // Still drain the private job before releasing the lease in case an
        // association was attempted during the failed creation.
        self.creation_attempted = true;
        checked(unsafe {
            CreateProcessW(
                application.as_ptr(),
                command.as_mut_ptr(),
                null(),
                null(),
                1,
                EXTENDED_STARTUPINFO_PRESENT
                    | CREATE_SUSPENDED
                    | CREATE_NO_WINDOW
                    | CREATE_UNICODE_ENVIRONMENT
                    | IDLE_PRIORITY_CLASS,
                environment.as_mut_ptr().cast(),
                null(),
                &startup.StartupInfo,
                &mut information,
            )
        })?;
        // Successful CreateProcess documents both handles as valid. Should
        // that invariant ever fail, retain the lease indefinitely instead of
        // pretending that a process without a wait handle has terminated.
        if invalid_handle(information.hProcess) {
            self.missing_process_handle = true;
            return Err(io::Error::other("created DSP process has no wait handle"));
        }
        self.process = Some(unsafe { OwnedHandle::from_raw_handle(information.hProcess) });
        if invalid_handle(information.hThread) {
            return Err(io::Error::other(
                "created DSP process has no primary thread handle",
            ));
        }
        self.primary_thread = Some(unsafe { OwnedHandle::from_raw_handle(information.hThread) });
        // The job and both handle arrays outlive the attribute list.
        drop(attributes);
        let mut associated = 0;
        checked(unsafe {
            IsProcessInJob(
                self.process.as_ref().unwrap().as_raw_handle(),
                self.job.as_raw_handle(),
                &mut associated,
            )
        })?;
        if associated == 0 {
            return Err(io::Error::other(
                "DSP process is not attached to its private job",
            ));
        }
        Ok(())
    }

    fn resume(&mut self, cancelled: &impl Fn() -> bool) -> Result<(), Failure> {
        let thread = self
            .primary_thread
            .as_ref()
            .ok_or_else(|| Failure::Protocol("missing DSP primary thread"))?;
        if let Some(restart) = &self.restart {
            let process = self
                .process
                .as_ref()
                .ok_or(Failure::Protocol("missing DSP process handle"))?;
            restart.record(process).map_err(Failure::Setup)?;
            self.registered_process = true;
        }
        if cancelled() {
            return Err(Failure::Cancelled);
        }
        if unsafe { ResumeThread(thread.as_raw_handle()) } != 1 {
            return Err(Failure::Setup(io::Error::other(
                "cannot resume suspended DSP process",
            )));
        }
        // Do not keep an extra reference to the child process through its
        // primary thread when later waiting for job accounting to reach zero.
        self.primary_thread.take();
        Ok(())
    }

    fn try_exit(&mut self) -> io::Result<Option<u32>> {
        let Some(process) = &self.process else {
            return Ok(None);
        };
        match unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } {
            WAIT_TIMEOUT => Ok(None),
            WAIT_OBJECT_0 => {
                let mut exit = 0;
                checked(unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut exit) })?;
                self.primary_thread.take();
                self.process.take();
                Ok(Some(exit))
            }
            _ => Err(io::Error::last_os_error()),
        }
    }

    fn terminate(&self) {
        unsafe {
            // Also terminate the individually retained process: if the
            // association check failed, it may still be outside this job.
            TerminateJobObject(self.job.as_raw_handle(), STOP_CODE);
            if let Some(process) = &self.process {
                TerminateProcess(process.as_raw_handle(), STOP_CODE);
            }
        }
    }

    fn job_empty(&self) -> bool {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        let ok = unsafe {
            QueryInformationJobObject(
                self.job.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                size_of_val(&info) as u32,
                null_mut(),
            )
        };
        ok != 0 && info.ActiveProcesses == 0
    }

    fn settle(&mut self) {
        if self.settled {
            return;
        }
        if self.creation_attempted {
            self.terminate();
            while self.missing_process_handle {
                // No independently waitable process identity means there is
                // no proof of exit. Fail closed on this background thread.
                thread::sleep(Duration::from_secs(1));
            }
            while let Some(process) = &self.process {
                if unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } == WAIT_OBJECT_0 {
                    self.primary_thread.take();
                    self.process.take();
                } else {
                    self.terminate();
                    thread::sleep(POLL);
                }
            }
            self.primary_thread.take();
            while !self.job_empty() {
                self.terminate();
                thread::sleep(POLL);
            }
        }
        let started = Instant::now();
        while self.workers.iter().any(|worker| !worker.is_finished()) {
            if started.elapsed() >= PIPE_GRACE {
                for worker in self.workers.iter().filter(|worker| !worker.is_finished()) {
                    // Best effort. If Windows cannot finish an I/O request,
                    // keep the lease instead of joining or releasing early.
                    unsafe { CancelSynchronousIo(worker.as_raw_handle()) };
                }
            }
            thread::sleep(POLL);
        }
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
        if self.registered_process {
            if let Some(restart) = &self.restart {
                // If cleanup fails, the retained identity still describes
                // this exited process. The next supervisor verifies it.
                let _ = restart.clear();
            }
        }
        self.settled = true;
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        self.settle();
    }
}

fn invalid_handle(handle: HANDLE) -> bool {
    handle.is_null() || handle == INVALID_HANDLE_VALUE
}

fn checked(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if invalid_handle(handle) {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }
}

fn owned_file(handle: HANDLE) -> io::Result<File> {
    owned(handle).map(File::from)
}

fn duplicate_inheritable(source: &impl AsRawHandle) -> io::Result<OwnedHandle> {
    let current = unsafe { GetCurrentProcess() };
    let mut duplicate = null_mut();
    checked(unsafe {
        DuplicateHandle(
            current,
            source.as_raw_handle(),
            current,
            &mut duplicate,
            0,
            1,
            DUPLICATE_SAME_ACCESS,
        )
    })?;
    owned(duplicate)
}

fn pipe(child_reads: bool) -> io::Result<(File, OwnedHandle)> {
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 1,
    };
    let (mut read, mut write) = (null_mut(), null_mut());
    checked(unsafe { CreatePipe(&mut read, &mut write, &attributes, 0) })?;
    let (read, write) = (owned(read)?, owned(write)?);
    let (parent, child) = if child_reads {
        (write, read)
    } else {
        (read, write)
    };
    checked(unsafe { SetHandleInformation(parent.as_raw_handle(), HANDLE_FLAG_INHERIT, 0) })?;
    Ok((File::from(parent), child))
}

struct Attributes<'a> {
    storage: Vec<usize>,
    _values: std::marker::PhantomData<&'a [HANDLE]>,
}

impl<'a> Attributes<'a> {
    fn new(inherited: &'a [HANDLE], jobs: &'a [HANDLE]) -> io::Result<Self> {
        let mut bytes = 0;
        unsafe { InitializeProcThreadAttributeList(null_mut(), 2, 0, &mut bytes) };
        if bytes == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0_usize; bytes.div_ceil(size_of::<usize>())];
        checked(unsafe {
            InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), 2, 0, &mut bytes)
        })?;
        let attributes = Self {
            storage,
            _values: std::marker::PhantomData,
        };
        for (key, handles) in [
            (PROC_THREAD_ATTRIBUTE_HANDLE_LIST, inherited),
            (PROC_THREAD_ATTRIBUTE_JOB_LIST, jobs),
        ] {
            checked(unsafe {
                UpdateProcThreadAttribute(
                    attributes.as_ptr(),
                    0,
                    key as usize,
                    handles.as_ptr().cast(),
                    size_of_val(handles),
                    null_mut(),
                    null(),
                )
            })?;
        }
        Ok(attributes)
    }

    fn as_ptr(&self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.storage.as_ptr().cast_mut().cast()
    }
}

impl Drop for Attributes<'_> {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.as_ptr()) };
    }
}

fn wide_z(value: &OsStr) -> io::Result<Vec<u16>> {
    let mut wide: Vec<_> = value.encode_wide().take(MAX_COMMAND_UNITS).collect();
    if wide.len() >= MAX_COMMAND_UNITS || wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid executable path",
        ));
    }
    wide.push(0);
    Ok(wide)
}

fn command_line(executable: &OsStr) -> io::Result<Vec<u16>> {
    // Same Windows quote/backslash rules as the existing AI launcher. There
    // are only two arguments: the current executable and our fixed switch.
    let executable = wide_z(executable)?;
    let child_mode: Vec<_> = super::CHILD_ARGUMENT.encode_utf16().collect();
    let mut line = Vec::new();
    for argument in [&executable[..executable.len() - 1], &child_mode[..]] {
        if !line.is_empty() {
            line.push(b' ' as u16);
        }
        push_arg(&mut line, argument);
        if line.len() >= MAX_COMMAND_UNITS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "DSP command line is too long",
            ));
        }
    }
    line.push(0);
    Ok(line)
}

fn push_arg(line: &mut Vec<u16>, argument: &[u16]) {
    const SLASH: u16 = b'\\' as u16;
    const QUOTE: u16 = b'"' as u16;
    let quoted = argument.is_empty() || argument.iter().any(|&unit| matches!(unit, 9 | 32 | QUOTE));
    if !quoted {
        line.extend_from_slice(argument);
        return;
    }
    line.push(QUOTE);
    let mut slashes = 0;
    for &unit in argument {
        if unit == SLASH {
            slashes += 1;
            continue;
        }
        let copies = if unit == QUOTE {
            2 * slashes + 1
        } else {
            slashes
        };
        line.extend(std::iter::repeat_n(SLASH, copies));
        line.push(unit);
        slashes = 0;
    }
    line.extend(std::iter::repeat_n(SLASH, 2 * slashes));
    line.push(QUOTE);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_framing_is_bounded_and_exactly_one_line() {
        assert!(validate_line(b"{}\n", 3).is_ok());
        assert!(validate_line(b"{}\n", 2).is_err());
        assert!(validate_line(b"{}", 8).is_err());
        assert!(validate_line(b"{}\n{}\n", 8).is_err());
        assert!(validate_line(b"{}\r\n", 8).is_err());
        assert!(validate_line(&[0xff, b'\n'], 8).is_err());
    }

    #[test]
    fn commit_limits_and_deadlines_are_explicit_and_bounded() {
        let good = Limits {
            process_commit_bytes: MAX_COMMIT_BYTES,
            job_commit_bytes: MAX_COMMIT_BYTES / 2,
            timeout: Duration::from_secs(1),
        };
        assert!(good.validate().is_ok());
        assert!(Limits {
            process_commit_bytes: 0,
            ..good
        }
        .validate()
        .is_err());
        assert!(Limits {
            job_commit_bytes: MAX_COMMIT_BYTES + 1,
            ..good
        }
        .validate()
        .is_err());
        assert!(Limits {
            timeout: Duration::ZERO,
            ..good
        }
        .validate()
        .is_err());
        assert!(Limits {
            timeout: MAX_RUNTIME + Duration::from_secs(1),
            ..good
        }
        .validate()
        .is_err());
    }

    #[test]
    fn failed_process_creation_still_drains_its_private_job() {
        let mut child = Child::new(Limits {
            process_commit_bytes: 64 * 1024 * 1024,
            job_commit_bytes: 64 * 1024 * 1024,
            timeout: Duration::from_secs(1),
        })
        .unwrap();
        // Attribute setup is valid, but these are not inheritable handles,
        // so CreateProcess must fail rather than start a usable worker.
        let invalid = [null_mut(); 4];
        assert!(child.create(&invalid).is_err());
        assert!(child.creation_attempted);
        child.settle();
        assert!(child.settled);
        assert!(child.job_empty());
    }

    #[test]
    fn suspended_process_is_confirmed_exited_before_the_job_drains() {
        let mut child = Child::new(Limits {
            process_commit_bytes: 128 * 1024 * 1024,
            job_commit_bytes: 128 * 1024 * 1024,
            timeout: Duration::from_secs(1),
        })
        .unwrap();
        let (_parent_stdin, child_stdin) = pipe(true).unwrap();
        let (_parent_stdout, child_stdout) = pipe(false).unwrap();
        let nul = OpenOptions::new().write(true).open(r"\\.\NUL").unwrap();
        let child_stderr = duplicate_inheritable(&nul).unwrap();
        let disk = File::open(std::env::current_exe().unwrap()).unwrap();
        let child_disk = duplicate_inheritable(&disk).unwrap();
        child
            .create(&[
                child_stdin.as_raw_handle(),
                child_stdout.as_raw_handle(),
                child_stderr.as_raw_handle(),
                child_disk.as_raw_handle(),
            ])
            .unwrap();
        assert_eq!(
            unsafe { WaitForSingleObject(child.process.as_ref().unwrap().as_raw_handle(), 0) },
            WAIT_TIMEOUT
        );
        // Never resume the process: cancellation must still terminate it,
        // wait for its process handle, close that handle and drain the job.
        child.settle();
        assert!(child.process.is_none());
        assert!(child.primary_thread.is_none());
        assert!(child.job_empty());
        assert!(child.settled);
    }
}
