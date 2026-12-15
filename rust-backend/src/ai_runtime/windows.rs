//! Windows launch without a shell, with a job assigned before user code runs.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::mem::{size_of, size_of_val};
use std::os::windows::{
    ffi::{OsStrExt, OsStringExt},
    io::{AsRawHandle, FromRawHandle, OwnedHandle},
};
use std::path::{Component, Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::Arc;

use windows_sys::Win32::{
    Foundation::{
        LocalFree, SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Security::SECURITY_ATTRIBUTES,
    System::{
        JobObjects::{
            CreateJobObjectW, IsProcessInJob, JobObjectBasicAccountingInformation,
            JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
            TerminateJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOB_OBJECT_LIMIT_PRIORITY_CLASS,
        },
        Pipes::CreatePipe,
        Threading::{
            CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess,
            InitializeProcThreadAttributeList, ResumeThread, UpdateProcThreadAttribute,
            WaitForSingleObject, CREATE_NO_WINDOW, CREATE_SUSPENDED, EXTENDED_STARTUPINFO_PRESENT,
            IDLE_PRIORITY_CLASS, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST,
            STARTF_USESTDHANDLES, STARTUPINFOEXW,
        },
    },
    UI::Shell::CommandLineToArgvW,
};

const MAX_COMMAND_UNITS: usize = 32_767;
const STOP_EXIT_CODE: u32 = 1;
const PREFLIGHT_REAP_MS: u32 = 1_000;

pub(super) struct ChildTree {
    pub(super) job: Arc<OwnedHandle>,
    process: OwnedHandle,
}

impl ChildTree {
    pub(super) fn try_exit(&self) -> io::Result<Option<i32>> {
        // A signalled process can itself return 259 as a real exit code.
        match unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) } {
            WAIT_TIMEOUT => Ok(None),
            WAIT_OBJECT_0 => {
                let mut code = 0;
                checked(unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &mut code) })?;
                Ok(Some(code as i32))
            }
            _ => Err(io::Error::last_os_error()),
        }
    }

    pub(super) fn is_empty(&self) -> io::Result<bool> {
        let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        checked(unsafe {
            QueryInformationJobObject(
                self.job.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&mut accounting as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                size_of_val(&accounting) as u32,
                null_mut(),
            )
        })?;
        Ok(accounting.ActiveProcesses == 0)
    }

    pub(super) fn terminate(&self) {
        terminate(&self.job);
    }
}

pub(super) fn terminate(job: &OwnedHandle) {
    // The unnamed job has no inherited handle. Closing its last handle also
    // terminates the tree if the explicit termination cannot be confirmed.
    unsafe { TerminateJobObject(job.as_raw_handle(), STOP_EXIT_CODE) };
}

pub(super) struct Launched {
    pub(super) tree: ChildTree,
    pub(super) stdin: File,
    pub(super) stdout: File,
    pub(super) stderr: File,
}

pub(super) fn preflight(cwd: &Path, entrypoint: &str) -> io::Result<()> {
    let (probe, _) = create_suspended(cwd, entrypoint, &[])?;
    // Do not resume the primary thread. Close the job as a backstop to explicit
    // termination, then give Windows a bounded period to release the image.
    let ChildTree { job, process } = probe.tree;
    terminate(&job);
    drop(job);
    match unsafe { WaitForSingleObject(process.as_raw_handle(), PREFLIGHT_REAP_MS) } {
        WAIT_OBJECT_0 => Ok(()),
        WAIT_TIMEOUT => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "AI 启动预检进程关闭尚未确认",
        )),
        _ => Err(io::Error::last_os_error()),
    }
}

pub(super) fn launch(cwd: &Path, entrypoint: &str, args: &[OsString]) -> io::Result<Launched> {
    let (child, thread) = create_suspended(cwd, entrypoint, args)?;
    if unsafe { ResumeThread(thread.as_raw_handle()) } != 1 {
        return Err(io::Error::other("无法恢复 AI 进程的主线程"));
    }
    Ok(child)
}

fn create_suspended(
    cwd: &Path,
    entrypoint: &str,
    args: &[OsString],
) -> io::Result<(Launched, OwnedHandle)> {
    let mut argv = resolve_entrypoint(cwd, entrypoint)?;
    argv.extend_from_slice(args);
    let mut command = command_line(&argv)?;
    let application = wide_z(&argv[0])?;
    let directory = wide_z(cwd.as_os_str())?;

    let job = owned(unsafe { CreateJobObjectW(null(), null()) })?;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_PRIORITY_CLASS;
    limits.BasicLimitInformation.PriorityClass = IDLE_PRIORITY_CLASS;
    checked(unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of_val(&limits) as u32,
        )
    })?;

    let (stdin, child_stdin) = pipe(true)?;
    let (stdout, child_stdout) = pipe(false)?;
    let (stderr, child_stderr) = pipe(false)?;
    let inherited = [
        child_stdin.as_raw_handle(),
        child_stdout.as_raw_handle(),
        child_stderr.as_raw_handle(),
    ];
    let jobs = [job.as_raw_handle()];
    let attributes = Attributes::new(&inherited, &jobs)?;
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    [
        startup.StartupInfo.hStdInput,
        startup.StartupInfo.hStdOutput,
        startup.StartupInfo.hStdError,
    ] = inherited;
    startup.lpAttributeList = attributes.as_ptr();
    let mut child = PROCESS_INFORMATION::default();
    // JOB_LIST assigns at creation, and the primary thread remains suspended
    // while we verify the job association. No breakaway flag is enabled.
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
                | IDLE_PRIORITY_CLASS,
            null(),
            directory.as_ptr(),
            &startup.StartupInfo,
            &mut child,
        )
    })?;
    let process = owned(child.hProcess)?;
    let thread = owned(child.hThread)?;
    let mut in_job = 0;
    if unsafe { IsProcessInJob(process.as_raw_handle(), job.as_raw_handle(), &mut in_job) } == 0
        || in_job == 0
    {
        // On this exceptional path JOB_LIST cannot be credited. The
        // still-suspended process owns no application-created children.
        unsafe {
            windows_sys::Win32::System::Threading::TerminateProcess(
                process.as_raw_handle(),
                STOP_EXIT_CODE,
            )
        };
        return Err(io::Error::other("Windows 未确认 AI 进程的 Job Object 归属"));
    }
    Ok((
        Launched {
            tree: ChildTree {
                job: Arc::new(job),
                process,
            },
            stdin,
            stdout,
            stderr,
        },
        thread,
    ))
}

fn checked(result: i32) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: this is a fresh handle returned by a successful creation call.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn pipe(child_reads: bool) -> io::Result<(File, OwnedHandle)> {
    let inherit = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 1,
    };
    let (mut read, mut write) = (null_mut(), null_mut());
    checked(unsafe { CreatePipe(&mut read, &mut write, &inherit, 0) })?;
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
    _handles: std::marker::PhantomData<&'a [HANDLE]>,
}

impl<'a> Attributes<'a> {
    fn new(inherited: &'a [HANDLE], jobs: &'a [HANDLE]) -> io::Result<Self> {
        let mut bytes = 0;
        // The first call reports the size and does not initialize a list.
        unsafe { InitializeProcThreadAttributeList(null_mut(), 2, 0, &mut bytes) };
        if bytes == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        checked(unsafe {
            InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), 2, 0, &mut bytes)
        })?;
        let list = Self {
            storage,
            _handles: std::marker::PhantomData,
        };
        for (attribute, handles) in [
            (PROC_THREAD_ATTRIBUTE_HANDLE_LIST, inherited),
            (PROC_THREAD_ATTRIBUTE_JOB_LIST, jobs),
        ] {
            checked(unsafe {
                UpdateProcThreadAttribute(
                    list.as_ptr(),
                    0,
                    attribute as usize,
                    handles.as_ptr().cast(),
                    size_of_val(handles),
                    null_mut(),
                    null(),
                )
            })?;
        }
        Ok(list)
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
    let mut units: Vec<_> = value.encode_wide().take(MAX_COMMAND_UNITS).collect();
    if units.len() >= MAX_COMMAND_UNITS || units.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "AI 入口或路径超出 Windows 命令行范围",
        ));
    }
    units.push(0);
    Ok(units)
}

pub(crate) fn split_entrypoint(entrypoint: &str) -> io::Result<Vec<OsString>> {
    let entrypoint = entrypoint.trim();
    if entrypoint.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "AI 入口命令为空",
        ));
    }
    let wide = wide_z(OsStr::new(entrypoint))?;
    let mut count = 0;
    let args = unsafe { CommandLineToArgvW(wide.as_ptr(), &mut count) };
    if args.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: Shell32 returns count NUL-terminated UTF-16 arguments backed
    // by one allocation, which stays alive until LocalFree below.
    let argv = unsafe {
        let argv = std::slice::from_raw_parts(args, count as usize)
            .iter()
            .map(|&argument| {
                let mut end = 0;
                while *argument.add(end) != 0 {
                    end += 1;
                }
                OsString::from_wide(std::slice::from_raw_parts(argument, end))
            })
            .collect::<Vec<_>>();
        LocalFree(args.cast());
        argv
    };
    if argv.first().is_none_or(|value| value.is_empty()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "AI 入口程序为空",
        ));
    }
    Ok(argv)
}

pub(crate) fn executable_path(raw: &OsStr) -> io::Result<PathBuf> {
    let mut program = PathBuf::from(raw);
    match program.extension() {
        None => {
            program.set_extension("exe");
        }
        Some(ext) if ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("com") => {}
        Some(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "AI 入口须指定 Windows 可执行程序或解释器",
            ))
        }
    }
    Ok(program)
}

fn resolve_entrypoint(cwd: &Path, entrypoint: &str) -> io::Result<Vec<OsString>> {
    let mut argv = split_entrypoint(entrypoint)?;
    argv[0] = resolve_program(cwd, &argv[0])?.into_os_string();
    Ok(argv)
}

fn resolve_program(cwd: &Path, raw: &OsStr) -> io::Result<PathBuf> {
    let program = executable_path(raw)?;
    let candidate = if program.is_absolute() {
        Some(program)
    } else if program.has_root()
        || matches!(program.components().next(), Some(Component::Prefix(_)))
    {
        None
    } else if program.components().count() > 1 {
        Some(cwd.join(program))
    } else {
        env::var_os("PATH")
            .into_iter()
            .flat_map(|path| env::split_paths(&path).collect::<Vec<_>>())
            .filter(|directory| directory.is_absolute())
            .map(|directory| directory.join(&program))
            .find(|path| path.is_file())
            .or_else(|| Some(cwd.join(program)))
    };
    candidate
        .filter(|path| path.is_file())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "未找到 AI 入口可执行程序"))
}

pub(crate) fn command_line(args: &[OsString]) -> io::Result<Vec<u16>> {
    let mut line = Vec::new();
    for argument in args {
        if !line.is_empty() {
            line.push(b' ' as u16);
        }
        let wide = wide_z(argument)?;
        push_arg(&mut line, &wide[..wide.len() - 1]);
        if line.len() >= MAX_COMMAND_UNITS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "AI 入口参数超出 Windows 命令行范围",
            ));
        }
    }
    line.push(0);
    Ok(line)
}

fn push_arg(line: &mut Vec<u16>, arg: &[u16]) {
    const SLASH: u16 = b'\\' as u16;
    const QUOTE: u16 = b'"' as u16;
    let quoted = arg.is_empty() || arg.iter().any(|&unit| matches!(unit, 9 | 32 | QUOTE));
    if !quoted {
        line.extend_from_slice(arg);
        return;
    }
    line.push(QUOTE);
    let mut slashes = 0;
    for &unit in arg {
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
    fn windows_argv_round_trip_preserves_spaces_quotes_and_backslashes() {
        let args: Vec<_> = [
            r"C:\Program Files\Python\python.exe",
            "",
            r"C:\AI package\",
            "embedded\"quote",
            "a&b|c",
            "中文参数",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        let line = command_line(&args).unwrap();
        let text = String::from_utf16(&line[..line.len() - 1]).unwrap();
        assert_eq!(split_entrypoint(&text).unwrap(), args);
    }
}
