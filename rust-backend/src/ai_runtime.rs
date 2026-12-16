//! Windows supervision for the legacy local AI toolchain protocol.
//!
//! The caller owns configuration, authorization and result interpretation.
//! A supervisor is called by one optional-analysis worker and keeps at most
//! one idle resident for the same frozen command identity.

mod stdio;
mod windows;

use self::stdio::Process;
pub(crate) use self::windows::{command_line, executable_path, split_entrypoint};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::TryRecvError;
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_SHARE_READ, FILE_SHARE_WRITE,
};

const MAX_JSON_BYTES: usize = 1024 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(5);
const RESULT_FENCE: Duration = Duration::from_millis(20);

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub(crate) enum ExecutionMode {
    #[serde(rename = "oneshot_process")]
    Oneshot,
    #[serde(rename = "resident_process")]
    Resident,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct CommandSpec {
    pub entrypoint: String,
    pub package_dir: PathBuf,
    pub mode: ExecutionMode,
    pub identity: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RunError {
    Cancelled,
    Timeout,
    Process(String),
    Protocol(String),
    InvalidOutput(String),
}

impl RunError {
    pub(crate) fn status(&self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::Timeout => "timeout",
            Self::Process(_) => "process_error",
            Self::Protocol(_) => "protocol_error",
            Self::InvalidOutput(_) => "invalid_output",
        }
    }
}

impl fmt::Display for RunError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::Cancelled => "AI 判定已取消",
            Self::Timeout => "AI 判定超时",
            Self::Process(message) | Self::Protocol(message) | Self::InvalidOutput(message) => {
                message
            }
        })
    }
}

impl std::error::Error for RunError {}

#[derive(Debug)]
pub(crate) enum ArchiveRuntimeError {
    LaunchFailed(String),
    Runtime(RunError),
}

impl From<RunError> for ArchiveRuntimeError {
    fn from(error: RunError) -> Self {
        Self::Runtime(error)
    }
}

#[derive(Debug)]
pub(crate) struct RunOutcome {
    pub shutdown_confirmed: bool,
    pub response: Result<Value, RunError>,
    pub duration_ms: u64,
    pub exit_code: Option<i32>,
    pub stdout_excerpt: String,
    pub stderr_excerpt: String,
}

const MAX_RESIDENT_TOOLCHAINS: usize = 6;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResponsePolicy {
    Legacy,
    Archive(usize),
}

impl ResponsePolicy {
    fn max_bytes(self) -> usize {
        match self {
            Self::Legacy => MAX_JSON_BYTES,
            Self::Archive(max_bytes) => max_bytes,
        }
    }
}

#[derive(Default)]
pub(crate) struct Supervisor {
    residents: Vec<(CommandSpec, ResponsePolicy, Process)>,
    closing: Vec<Process>,
}

impl Supervisor {
    pub(crate) fn has_resident(&self, spec: &CommandSpec) -> bool {
        self.residents.iter().any(|(existing, policy, process)| {
            existing == spec && *policy == ResponsePolicy::Legacy && idle_ready(process)
        })
    }

    pub(crate) fn has_resident_bounded(
        &self,
        spec: &CommandSpec,
        max_response_bytes: usize,
    ) -> bool {
        self.residents.iter().any(|(existing, policy, process)| {
            existing == spec
                && *policy == ResponsePolicy::Archive(max_response_bytes)
                && idle_ready(process)
        })
    }

    pub(crate) fn run_bounded(
        &mut self,
        spec: &CommandSpec,
        work_dir: &Path,
        request: &Value,
        timeout: Duration,
        max_response_bytes: usize,
        cancelled: impl Fn() -> bool + Send + Sync,
    ) -> RunOutcome {
        self.run_observed(
            spec,
            work_dir,
            request,
            timeout,
            ResponsePolicy::Archive(max_response_bytes),
            &cancelled,
        )
    }

    pub(crate) fn run(
        &mut self,
        spec: &CommandSpec,
        work_dir: &Path,
        request: &Value,
        timeout: Duration,
        cancelled: impl Fn() -> bool + Send + Sync,
    ) -> RunOutcome {
        self.run_observed(
            spec,
            work_dir,
            request,
            timeout,
            ResponsePolicy::Legacy,
            &cancelled,
        )
    }

    fn run_observed(
        &mut self,
        spec: &CommandSpec,
        work_dir: &Path,
        request: &Value,
        timeout: Duration,
        policy: ResponsePolicy,
        cancelled: &dyn Fn() -> bool,
    ) -> RunOutcome {
        let started = Instant::now();
        let deadline = Deadline {
            started,
            timeout,
            cancelled,
        };
        let mut observed = Observation::default();
        let request_limit = match policy {
            ResponsePolicy::Legacy => None,
            ResponsePolicy::Archive(limit) => Some(limit),
        };
        let mut response = self
            .execute_limited(
                spec,
                work_dir,
                request,
                &deadline,
                policy,
                request_limit,
                &mut observed,
            )
            .map_err(|error| match error {
                ArchiveRuntimeError::Runtime(RunError::InvalidOutput(message))
                    if policy != ResponsePolicy::Legacy =>
                {
                    RunError::Protocol(message)
                }
                ArchiveRuntimeError::Runtime(error) => error,
                ArchiveRuntimeError::LaunchFailed(message) => RunError::Process(message),
            });
        let shutdown_confirmed = if matches!(response, Err(RunError::Cancelled | RunError::Timeout))
        {
            self.shutdown()
        } else {
            self.closing.is_empty()
        };
        if !shutdown_confirmed
            && policy == ResponsePolicy::Legacy
            && matches!(response, Err(RunError::Cancelled | RunError::Timeout))
        {
            response = Err(RunError::Process("AI 进程关闭尚未确认".into()));
        }
        RunOutcome {
            shutdown_confirmed,
            response,
            duration_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
            exit_code: observed.exit_code,
            stdout_excerpt: observed.stdout,
            stderr_excerpt: observed.stderr,
        }
    }

    pub(crate) fn preflight_command(command: &CommandSpec) -> Result<(), ArchiveRuntimeError> {
        windows::preflight(&command.package_dir, &command.entrypoint).map_err(|error| {
            ArchiveRuntimeError::LaunchFailed(format!("无法启动 AI 工具链：{error}"))
        })
    }

    pub(crate) fn run_with_response_limit(
        &mut self,
        spec: &CommandSpec,
        work_dir: &Path,
        request: &Value,
        timeout: Duration,
        max_response_bytes: usize,
        cancelled: impl Fn() -> bool + Send + Sync,
    ) -> Result<Value, ArchiveRuntimeError> {
        let deadline = Deadline {
            started: Instant::now(),
            timeout,
            cancelled: &cancelled,
        };
        let response = self.execute_limited(
            spec,
            work_dir,
            request,
            &deadline,
            ResponsePolicy::Archive(max_response_bytes),
            None,
            &mut Observation::default(),
        );
        if matches!(
            response,
            Err(ArchiveRuntimeError::Runtime(
                RunError::Cancelled | RunError::Timeout
            ))
        ) {
            self.shutdown();
        }
        response
    }

    fn drain_closing(&mut self) -> bool {
        let pending = std::mem::take(&mut self.closing);
        let mut all_closed = true;
        for process in pending {
            if !self.close(process).0 {
                all_closed = false;
            }
        }
        all_closed
    }

    /// Stop the retained process trees and confirm that no member or pipe
    /// worker remains. Unresolved trees are retained for another check.
    pub(crate) fn shutdown(&mut self) -> bool {
        let mut all_closed = self.drain_closing();
        for (_, _, process) in std::mem::take(&mut self.residents) {
            if !self.close(process).0 {
                all_closed = false;
            }
        }
        all_closed
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_limited(
        &mut self,
        spec: &CommandSpec,
        work_dir: &Path,
        request: &Value,
        deadline: &Deadline<'_>,
        policy: ResponsePolicy,
        request_limit: Option<usize>,
        observed: &mut Observation,
    ) -> Result<Value, ArchiveRuntimeError> {
        deadline.check()?;
        if !self.drain_closing() {
            return Err(RunError::Process("上一次 AI 进程关闭尚未确认".into()).into());
        }
        let request_id = request_id(request)?;
        let files = RunFiles::prepare(work_dir, request, request_limit)?;
        let resident = spec.mode == ExecutionMode::Resident;
        let input = if resident {
            let mut wire = encode_request(
                &AnalyzeMessage {
                    message_type: "analyze",
                    request_id,
                    request,
                    artifacts_dir: &files.artifacts,
                },
                request_limit.map(|limit| limit.saturating_sub(1)),
            )?;
            wire.push(b'\n');
            Some(wire)
        } else {
            None
        };

        let existing = self
            .residents
            .iter()
            .position(|(previous, _, _)| previous == spec)
            .map(|index| self.residents.remove(index));
        let reused = match existing {
            Some((_, previous_policy, process))
                if resident && previous_policy == policy && idle_ready(&process) =>
            {
                process.clear_excerpts();
                Some(process)
            }
            Some((_, _, process)) => {
                if !self.close(process).0 {
                    return Err(RunError::Process("上一个驻留 AI 进程关闭尚未确认".into()).into());
                }
                None
            }
            None => None,
        };
        if reused.is_none() && resident {
            while self.residents.len() >= MAX_RESIDENT_TOOLCHAINS {
                let (_, _, oldest) = self.residents.remove(0);
                if !self.close(oldest).0 {
                    return Err(RunError::Process("上一个驻留 AI 进程关闭尚未确认".into()).into());
                }
            }
        }

        let process = match reused {
            Some(process) => process,
            None => {
                deadline.check()?;
                let args = if resident { Vec::new() } else { files.args() };
                let child = windows::launch(&spec.package_dir, &spec.entrypoint, &args).map_err(
                    |error| {
                        ArchiveRuntimeError::LaunchFailed(format!("无法启动 AI 工具链：{error}"))
                    },
                )?;
                match Process::new(child, resident, policy) {
                    Ok(process) => process,
                    Err((process, error)) => {
                        let message = if self.close(process).0 {
                            error.to_string()
                        } else {
                            format!("{error}，AI 进程关闭尚未确认")
                        };
                        return Err(ArchiveRuntimeError::LaunchFailed(message));
                    }
                }
            }
        };

        match input {
            Some(input) => {
                let mut response = resident_result(
                    &process,
                    input,
                    request_id,
                    deadline,
                    request_limit.is_some(),
                );
                observed.exit_code = process.exit_code().ok().flatten();
                if response.is_ok() && (deadline.cancelled)() {
                    response = Err(RunError::Cancelled);
                }
                if response.is_ok() && idle_ready(&process) {
                    (observed.stdout, observed.stderr) = process.excerpts();
                    while self.residents.len() >= MAX_RESIDENT_TOOLCHAINS {
                        let (_, _, oldest) = self.residents.remove(0);
                        let _ = self.close(oldest);
                    }
                    self.residents.push((spec.clone(), policy, process));
                    return response.map_err(Into::into);
                }
                let (closed, failure, stdout, stderr) = self.close(process);
                observed.stdout = stdout;
                observed.stderr = stderr;
                if !closed {
                    return Err(RunError::Process("驻留 AI 进程关闭尚未确认".into()).into());
                }
                match (response, failure) {
                    (Ok(_), Some(error)) => Err(error.into()),
                    (response, _) => response.map_err(Into::into),
                }
            }
            None => {
                let result = wait_exit(&process, deadline);
                observed.exit_code = result
                    .as_ref()
                    .ok()
                    .copied()
                    .or_else(|| process.exit_code().ok().flatten());
                // A descendant may still be writing response.json even
                // when the root process has exited. Require the whole tree
                // to be gone before reading the file.
                let (closed, failure, stdout, stderr) = self.close(process);
                observed.stdout = stdout;
                observed.stderr = stderr;
                if !closed {
                    return Err(RunError::Process("AI 进程关闭尚未确认".into()).into());
                }
                let code = result?;
                if let Some(error) = failure {
                    return Err(error.into());
                }
                if code != 0 {
                    return Err(RunError::Process(format!("AI 进程退出码为 {code}")).into());
                }
                if (deadline.cancelled)() {
                    return Err(RunError::Cancelled.into());
                }
                read_response(&files.response, request_id, policy.max_bytes()).map_err(Into::into)
            }
        }
    }

    fn close(&mut self, mut process: Process) -> (bool, Option<RunError>, String, String) {
        let closed = process.stop();
        let failure = process.failure();
        let (stdout, stderr) = process.excerpts();
        if !closed {
            self.closing.push(process);
        }
        (closed, failure, stdout, stderr)
    }
}

#[derive(Default)]
struct Observation {
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
}

struct Deadline<'a> {
    started: Instant,
    timeout: Duration,
    cancelled: &'a dyn Fn() -> bool,
}

impl Deadline<'_> {
    fn check(&self) -> Result<(), RunError> {
        if (self.cancelled)() {
            return Err(RunError::Cancelled);
        }
        if self.started.elapsed() >= self.timeout {
            return Err(RunError::Timeout);
        }
        Ok(())
    }

    fn pause(&self) {
        thread::sleep(POLL_INTERVAL.min(self.timeout.saturating_sub(self.started.elapsed())));
    }
}

struct RunFiles {
    _directory: File,
    request: PathBuf,
    response: PathBuf,
    artifacts: PathBuf,
}

impl RunFiles {
    fn prepare(
        dir: &Path,
        request: &Value,
        request_limit: Option<usize>,
    ) -> Result<Self, RunError> {
        if !dir.is_absolute() {
            return Err(RunError::Process("AI 工作目录须为绝对路径".into()));
        }
        // The caller supplies a fresh trusted directory. Keep its own leaf
        // pinned against rename, reparse points and deletion while in use.
        let directory = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(dir)
            .map_err(file_error)?;
        let metadata = directory.metadata().map_err(file_error)?;
        if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(RunError::Process("AI 工作目录不是真实目录".into()));
        }
        let files = Self {
            _directory: directory,
            request: dir.join("request.json"),
            response: dir.join("response.json"),
            artifacts: dir.join("artifacts"),
        };
        match fs::symlink_metadata(&files.response) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(file_error(error)),
            Ok(_) => return Err(RunError::Process("AI 工作目录已有旧响应文件".into())),
        }
        let request = encode_request(request, request_limit)?;
        fs::create_dir(&files.artifacts).map_err(file_error)?;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&files.request)
            .and_then(|mut file| file.write_all(&request))
            .map_err(file_error)?;
        Ok(files)
    }

    fn args(&self) -> Vec<OsString> {
        vec![
            "--request".into(),
            self.request.as_os_str().to_owned(),
            "--response".into(),
            self.response.as_os_str().to_owned(),
            "--artifacts-dir".into(),
            self.artifacts.as_os_str().to_owned(),
        ]
    }
}

fn file_error(error: io::Error) -> RunError {
    RunError::Process(format!("无法处理 AI 工作文件：{error}"))
}

fn request_id(request: &Value) -> Result<&str, RunError> {
    if request["protocol_version"].as_u64() != Some(1) {
        return Err(RunError::Protocol("AI 请求协议版本必须为 1".into()));
    }
    request["request_id"]
        .as_str()
        .filter(|value| !value.is_empty() && value.len() <= 256 && !value.contains('\0'))
        .ok_or_else(|| RunError::Protocol("AI 请求编号无效".into()))
}

#[derive(Serialize)]
struct AnalyzeMessage<'a> {
    message_type: &'static str,
    request_id: &'a str,
    request: &'a Value,
    artifacts_dir: &'a Path,
}

fn idle_ready(process: &Process) -> bool {
    matches!(process.exit_code(), Ok(None))
        && !process.stdout_ended()
        && !process.partial_line()
        && !process.decoding_line()
        && process.failure().is_none()
        && matches!(process.stdout.try_recv(), Err(TryRecvError::Empty))
}

fn wait_exit(process: &Process, deadline: &Deadline<'_>) -> Result<i32, RunError> {
    loop {
        deadline.check()?;
        if let Some(error) = process.failure() {
            return Err(error);
        }
        if let Some(exit) = process.exit_code()? {
            return Ok(exit);
        }
        deadline.pause();
    }
}

fn resident_result(
    process: &Process,
    input: Vec<u8>,
    request_id: &str,
    deadline: &Deadline<'_>,
    bounded: bool,
) -> Result<Value, RunError> {
    deadline.check()?;
    if !idle_ready(process) {
        return Err(RunError::Protocol(
            "驻留 AI 在接收请求前已输出数据或关闭".into(),
        ));
    }
    let receipt = process.send(input)?;
    let mut flushed = false;
    let mut result: Option<(Value, Instant)> = None;
    loop {
        if (deadline.cancelled)() {
            return Err(RunError::Cancelled);
        }
        if let Some(error) = process.failure() {
            return Err(error);
        }
        if !flushed {
            match receipt.try_recv() {
                Ok(Ok(())) => flushed = true,
                Err(TryRecvError::Empty) => {}
                _ => return Err(RunError::Process("驻留 AI 未接收请求".into())),
            }
        }
        let eof = match process.stdout.try_recv() {
            Ok(line) => {
                if result.is_some() {
                    return Err(RunError::Protocol(
                        "驻留 AI 在同一次请求中返回多条消息".into(),
                    ));
                }
                deadline.check()?;
                result = Some((decode_resident(&line, request_id, bounded)?, Instant::now()));
                continue;
            }
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) if result.is_some() => true,
            Err(TryRecvError::Disconnected) => {
                return Err(process
                    .failure()
                    .unwrap_or_else(|| RunError::Process("驻留 AI 未返回结果即关闭输出".into())));
            }
        };
        if let Some((_, observed)) = &result {
            if flushed
                && !process.decoding_line()
                && (eof
                    || observed.elapsed() >= RESULT_FENCE
                    || deadline.started.elapsed() >= deadline.timeout)
            {
                if process.partial_line() {
                    return Err(RunError::Protocol(
                        "驻留 AI 在结果后返回未完成的消息".into(),
                    ));
                }
                if process.exit_code()?.is_some_and(|code| code != 0) {
                    return Err(RunError::Process("驻留 AI 返回结果后异常退出".into()));
                }
                return Ok(result.expect("response was available").0);
            }
        }
        deadline.check()?;
        deadline.pause();
    }
}

fn decode_resident(line: &[u8], expected: &str, bounded: bool) -> Result<Value, RunError> {
    let mut value: Value = serde_json::from_slice(line)
        .map_err(|_| RunError::Protocol("驻留 AI 响应不是有效的 JSONL".into()))?;
    let envelope = value
        .as_object_mut()
        .ok_or_else(|| RunError::Protocol("驻留 AI 响应须为 JSON 对象".into()))?;
    if envelope.get("request_id").and_then(Value::as_str) != Some(expected) {
        return Err(RunError::Protocol("驻留 AI 响应编号不匹配".into()));
    }
    match envelope.get("message_type").and_then(Value::as_str) {
        Some("result") => {
            let result = envelope
                .remove("response")
                .filter(Value::is_object)
                .ok_or_else(|| RunError::Protocol("驻留 AI 响应缺少 response 对象".into()))?;
            check_response(result, expected)
        }
        Some("error") => Err(RunError::Process(
            envelope
                .get("error")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                // Preserve the useful part of a bounded model error before this
                // transport excerpt is shortened again for the saved result.
                .map(|value| if bounded { value.trim() } else { value })
                .unwrap_or("驻留 AI 返回错误")
                .chars()
                .take(2_000)
                .collect(),
        )),
        _ => Err(RunError::Protocol("驻留 AI 响应类型无效".into())),
    }
}

fn check_response(value: Value, request_id: &str) -> Result<Value, RunError> {
    if !value.is_object() {
        return Err(RunError::InvalidOutput("AI 响应须为 JSON 对象".into()));
    }
    if value["protocol_version"].as_u64() != Some(1)
        || value["request_id"].as_str() != Some(request_id)
    {
        return Err(RunError::Protocol(
            "AI 响应的协议版本或请求编号不匹配".into(),
        ));
    }
    Ok(value)
}

fn read_response(
    path: &Path,
    request_id: &str,
    max_response_bytes: usize,
) -> Result<Value, RunError> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                RunError::Protocol("AI 工具链未生成 response.json".into())
            } else {
                file_error(error)
            }
        })?;
    let metadata = file.metadata().map_err(file_error)?;
    if !metadata.is_file()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || metadata.len() > max_response_bytes as u64
    {
        return Err(RunError::InvalidOutput("AI 响应文件类型或长度无效".into()));
    }
    let mut bytes = Vec::new();
    file.take((max_response_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(file_error)?;
    if bytes.len() > max_response_bytes {
        return Err(RunError::InvalidOutput("AI 响应文件过长".into()));
    }
    let response = serde_json::from_slice(&bytes)
        .map_err(|_| RunError::InvalidOutput("AI 响应文件不是有效的 UTF-8 JSON".into()))?;
    check_response(response, request_id)
}

fn encode_request(value: &impl Serialize, limit: Option<usize>) -> Result<Vec<u8>, RunError> {
    let mut writer = BoundedJson {
        bytes: Vec::new(),
        limit: limit.unwrap_or(MAX_JSON_BYTES),
    };
    serde_json::to_writer(&mut writer, value).map_err(|error| {
        let message = format!("无法编码 AI 请求：{error}");
        if limit.is_some() {
            RunError::Protocol(message)
        } else {
            RunError::Process(message)
        }
    })?;
    Ok(writer.bytes)
}

struct BoundedJson {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for BoundedJson {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > self.limit - self.bytes.len() {
            return Err(io::Error::other("AI 请求超出 JSON 大小限制"));
        }
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resident_checks_both_request_ids_and_preserves_the_inner_response() {
        let good = br#"{"message_type":"result","request_id":"r1","response":{"protocol_version":1,"request_id":"r1","ai_result":{"ai_label":"ok"}}}"#;
        assert_eq!(
            decode_resident(good, "r1", false).unwrap()["ai_result"]["ai_label"],
            "ok"
        );
        assert!(matches!(
            decode_resident(good, "r2", false),
            Err(RunError::Protocol(_))
        ));
        let stale = br#"{"message_type":"result","request_id":"r2","response":{"protocol_version":1,"request_id":"r1"}}"#;
        assert!(matches!(
            decode_resident(stale, "r2", false),
            Err(RunError::Protocol(_))
        ));
    }

    #[test]
    fn develop_archive_ai_preflight_and_launch_classify_resolution_failures() {
        let dir = tempfile::tempdir().unwrap();
        let comspec = std::env::var_os("ComSpec").unwrap();
        fs::create_dir(dir.path().join("tools")).unwrap();
        fs::copy(&comspec, dir.path().join("tools/cmd.exe")).unwrap();
        for entrypoint in [
            "cmd.exe".to_owned(),
            r".\tools\cmd.exe".into(),
            format!("\"{}\"", Path::new(&comspec).display()),
        ] {
            let spec = CommandSpec {
                entrypoint,
                package_dir: dir.path().to_owned(),
                mode: ExecutionMode::Oneshot,
                identity: "test".into(),
            };
            Supervisor::preflight_command(&spec).unwrap();
        }
        let spec = CommandSpec {
            entrypoint: "missing-jc-archive-tool.exe".into(),
            package_dir: dir.path().to_owned(),
            mode: ExecutionMode::Oneshot,
            identity: "test".into(),
        };
        assert!(matches!(
            Supervisor::preflight_command(&spec),
            Err(ArchiveRuntimeError::LaunchFailed(_))
        ));
        let work = dir.path().join("work");
        fs::create_dir(&work).unwrap();
        let request = serde_json::json!({"protocol_version":1,"request_id":"row"});
        assert!(matches!(
            Supervisor::default().run_with_response_limit(
                &spec,
                &work,
                &request,
                Duration::from_secs(3),
                256 * 1024,
                || false
            ),
            Err(ArchiveRuntimeError::LaunchFailed(_))
        ));
    }

    #[test]
    fn develop_archive_ai_keeps_the_legacy_response_limit_with_a_shared_supervisor() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("large.py"), r#"
import json, sys
for line in sys.stdin:
    request_id = json.loads(line)['request_id']
    reply = dict(protocol_version=1, request_id=request_id, payload='x' * (256 * 1024))
    print(json.dumps(dict(message_type='result', request_id=request_id, response=reply)), flush=True)
"#).unwrap();
        let spec = CommandSpec {
            entrypoint: "python.exe -I large.py".into(),
            package_dir: dir.path().to_owned(),
            mode: ExecutionMode::Resident,
            identity: "test".into(),
        };
        let mut supervisor = Supervisor::default();
        let timeout = Duration::from_secs(5);
        let request = serde_json::json!({"protocol_version":1,"request_id":"row"});
        for i in 0..3 {
            let work = dir.path().join(i.to_string());
            fs::create_dir(&work).unwrap();
            if i == 1 {
                assert!(matches!(
                    supervisor.run_with_response_limit(
                        &spec,
                        &work,
                        &request,
                        timeout,
                        256 * 1024,
                        || false
                    ),
                    Err(ArchiveRuntimeError::Runtime(RunError::InvalidOutput(_)))
                ));
            } else {
                assert_eq!(
                    supervisor
                        .run(&spec, &work, &request, timeout, || false)
                        .response
                        .unwrap()["payload"]
                        .as_str()
                        .unwrap()
                        .len(),
                    256 * 1024
                );
            }
        }
        assert!(supervisor.shutdown());
    }

    #[test]
    fn develop_archive_ai_resident_frames_outlive_legacy_stream_budget() {
        use serde_json::json;
        const LEGACY_STREAM_BYTES: usize = 64 * 1024 * 1024;
        const ARCHIVE_FRAME_BYTES: usize = 256 * 1024;
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("frames.py"), r#"
import json, sys
for count, line in enumerate(sys.stdin, 1):
    msg = json.loads(line)
    request_id = msg['request_id']
    payload = 'x' * msg['request']['size']
    reply = dict(protocol_version=1, request_id=request_id, count=count, payload=payload)
    print(json.dumps(dict(message_type='result', request_id=request_id, response=reply)), flush=True)
"#).unwrap();
        let spec = CommandSpec {
            entrypoint: "python.exe -I frames.py".into(),
            package_dir: dir.path().to_owned(),
            mode: ExecutionMode::Resident,
            identity: "long-stream".into(),
        };
        let work = |group: &str, i: usize| {
            let dir = dir.path().join(format!("{group}-{i}"));
            fs::create_dir(&dir).unwrap();
            dir
        };
        let request = |size| json!({"protocol_version":1,"request_id":"row","size":size});
        let timeout = Duration::from_secs(5);
        let mut supervisor = Supervisor::default();
        let archive_payload = 255 * 1024;
        for i in 0..=LEGACY_STREAM_BYTES / archive_payload {
            let response = supervisor
                .run_with_response_limit(
                    &spec,
                    &work("archive", i),
                    &request(archive_payload),
                    timeout,
                    ARCHIVE_FRAME_BYTES,
                    || false,
                )
                .unwrap_or_else(|error| panic!("valid frame {}: {error:?}", i + 1));
            assert_eq!(response["count"], i + 1);
            assert_eq!(response["payload"].as_str().unwrap().len(), archive_payload);
        }
        assert!(
            matches!(supervisor.run_with_response_limit(&spec, &work("oversized", 0),
            &request(ARCHIVE_FRAME_BYTES), timeout, ARCHIVE_FRAME_BYTES, || false),
            Err(ArchiveRuntimeError::Runtime(RunError::InvalidOutput(message))) if message.contains("JSONL"))
        );

        // An archive resident with the same frame limit must not be reused by legacy run().
        assert_eq!(
            supervisor
                .run_with_response_limit(
                    &spec,
                    &work("archive-legacy-size", 0),
                    &request(1),
                    timeout,
                    MAX_JSON_BYTES,
                    || false
                )
                .unwrap()["count"],
            1
        );
        let legacy_payload = 1000 * 1024;
        for i in 0..=LEGACY_STREAM_BYTES / legacy_payload {
            let response = supervisor
                .run(
                    &spec,
                    &work("legacy", i),
                    &request(legacy_payload),
                    timeout,
                    || false,
                )
                .response;
            if (i + 1) * legacy_payload > LEGACY_STREAM_BYTES {
                assert!(
                    matches!(response, Err(RunError::InvalidOutput(message)) if message.contains("超出处理范围"))
                );
            } else {
                assert_eq!(response.unwrap()["count"], i + 1);
            }
        }
        assert!(supervisor.shutdown());
    }

    #[test]
    fn develop_archive_ai_resident_stderr_outlives_legacy_stream_budget() {
        use serde_json::json;
        const LOGS_PER_RUN: usize = 4 * 1024 * 1024;
        const LEGACY_STREAM_BYTES: usize = 64 * 1024 * 1024;
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("logs.py"), r#"
import json, sys
for count, line in enumerate(sys.stdin, 1):
    msg = json.loads(line)
    sys.stderr.buffer.write(b'x' * msg['request']['size'])
    sys.stderr.buffer.flush()
    request_id = msg['request_id']
    reply = dict(protocol_version=1, request_id=request_id, count=count)
    print(json.dumps(dict(message_type='result', request_id=request_id, response=reply)), flush=True)
"#).unwrap();
        let spec = CommandSpec {
            entrypoint: "python.exe -I logs.py".into(),
            package_dir: dir.path().to_owned(),
            mode: ExecutionMode::Resident,
            identity: "long-stderr".into(),
        };
        let request = json!({"protocol_version":1,"request_id":"row","size":LOGS_PER_RUN});
        let timeout = Duration::from_secs(5);
        let mut supervisor = Supervisor::default();
        for archive in [true, false] {
            for i in 0..=LEGACY_STREAM_BYTES / LOGS_PER_RUN {
                let work = dir.path().join(format!("{archive}-{i}"));
                fs::create_dir(&work).unwrap();
                let response = if archive {
                    supervisor.run_with_response_limit(
                        &spec,
                        &work,
                        &request,
                        timeout,
                        256 * 1024,
                        || false,
                    )
                } else {
                    let outcome = supervisor.run(&spec, &work, &request, timeout, || false);
                    assert_eq!(outcome.stderr_excerpt, "x".repeat(2_000));
                    outcome.response.map_err(ArchiveRuntimeError::Runtime)
                };
                if !archive && (i + 1) * LOGS_PER_RUN > LEGACY_STREAM_BYTES {
                    assert!(
                        matches!(response, Err(ArchiveRuntimeError::Runtime(RunError::InvalidOutput(message))) if message.contains("超出处理范围"))
                    );
                } else {
                    let reply = response.unwrap_or_else(|error| {
                        panic!("archive={archive}, run {}: {error:?}", i + 1)
                    });
                    assert_eq!(reply["count"], i + 1);
                }
            }
        }
        assert!(supervisor.shutdown());
    }

    #[test]
    fn develop_archive_ai_probe_does_not_execute_entrypoint_code() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("probe.py"),
            "from pathlib import Path\nPath('probe-ran').touch()\n",
        )
        .unwrap();
        let spec = CommandSpec {
            entrypoint: "python.exe -I probe.py".into(),
            package_dir: dir.path().to_owned(),
            mode: ExecutionMode::Oneshot,
            identity: "probe".into(),
        };
        Supervisor::preflight_command(&spec).unwrap();
        assert!(!dir.path().join("probe-ran").exists());
    }

    #[test]
    fn multi_ai_bounded_supervision_caps_wire_and_responses_and_preserves_observations() {
        use serde_json::json;
        const LIMIT: usize = 256 * 1024;
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("bounded.py"), r#"
import json, sys
from pathlib import Path
Path('launched').touch()
def reply(r):
    print('observed', file=sys.stderr, flush=True)
    return dict(protocol_version=1, request_id=r['request_id'], payload='x'*r['size'])
if '--request' in sys.argv:
    r = json.loads(Path(sys.argv[2]).read_bytes())
    Path(sys.argv[4]).write_text(json.dumps(reply(r)))
else:
    for line in sys.stdin:
        r = json.loads(line)['request']
        print(json.dumps(dict(message_type='result', request_id=r['request_id'], response=reply(r))), flush=True)
"#).unwrap();
        let mut supervisor = Supervisor::default();
        let run = |sup: &mut Supervisor, name: &str, mode, size, fill| {
            let spec = CommandSpec {
                entrypoint: "python.exe -I bounded.py".into(),
                package_dir: root.path().to_owned(),
                mode,
                identity: "bounded".into(),
            };
            let dir = root.path().join(name);
            fs::create_dir(&dir).unwrap();
            let request =
                json!({"protocol_version":1,"request_id":"id","size":size,"fill":"y".repeat(fill)});
            assert!(request.to_string().len() <= LIMIT);
            let result =
                sup.run_bounded(&spec, &dir, &request, Duration::from_secs(5), LIMIT, || {
                    false
                });
            assert!(result.shutdown_confirmed);
            (spec, result)
        };
        let (_, wire) = run(
            &mut supervisor,
            "wire",
            ExecutionMode::Resident,
            0,
            LIMIT - 80,
        );
        assert!(matches!(wire.response, Err(RunError::Protocol(_))));
        assert!(!root.path().join("launched").exists());
        let (spec, ok) = run(&mut supervisor, "valid", ExecutionMode::Resident, 1, 0);
        assert_eq!(ok.response.unwrap()["payload"], "x");
        assert!(supervisor.has_resident_bounded(&spec, LIMIT));
        assert!(!supervisor.has_resident_bounded(&spec, LIMIT + 1));
        assert!(!supervisor.has_resident(&spec));
        for mode in [ExecutionMode::Resident, ExecutionMode::Oneshot] {
            let (_, result) = run(&mut supervisor, &format!("{mode:?}"), mode, LIMIT, 0);
            assert!(matches!(result.response, Err(RunError::Protocol(_))));
            assert!(result.stderr_excerpt.contains("observed"));
            if mode == ExecutionMode::Oneshot {
                assert_eq!(result.exit_code, Some(0));
            }
        }
        assert!(supervisor.shutdown());
    }

    #[test]
    fn multi_ai_request_limit_does_not_change_archive_response_only_contract() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("reply.py"), r#"
import json, sys
for line in sys.stdin:
    req = json.loads(line)['request']
    print(json.dumps(dict(message_type='result', request_id='r',response=dict(protocol_version=1,request_id='r'))),flush=True)
"#).unwrap();
        let spec = CommandSpec {
            entrypoint: "python.exe -I reply.py".into(),
            package_dir: root.path().to_owned(),
            mode: ExecutionMode::Resident,
            identity: "test".into(),
        };
        let mut sup = Supervisor::default();
        let request =
            |n| serde_json::json!({"protocol_version":1,"request_id":"r","data":"x".repeat(n)});
        let timeout = Duration::from_secs(5);
        let dir = root.path().join("archive");
        fs::create_dir(&dir).unwrap();
        sup.run_with_response_limit(&spec, &dir, &request(500), timeout, 256, || false)
            .unwrap();
        assert!(sup.shutdown());
        let dir = root.path().join("bounded");
        fs::create_dir(&dir).unwrap();
        let result = sup.run_bounded(
            &spec,
            &dir,
            &request(MAX_JSON_BYTES),
            timeout,
            256 * 1024,
            || false,
        );
        assert!(matches!(result.response, Err(RunError::Protocol(_))));
        assert!(!dir.join("request.json").exists());
    }

    #[test]
    fn request_size_is_checked_during_serialization() {
        assert!(encode_request(&"x".repeat(MAX_JSON_BYTES), None).is_err());
        assert_eq!(encode_request(&"x".repeat(12), None).unwrap().len(), 14);
    }
}
