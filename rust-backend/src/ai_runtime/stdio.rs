//! Drain child pipes outside the supervisor thread. In particular, a plugin
//! that never reads stdin cannot block the deadline or prevent tree teardown.

use super::{windows, ResponsePolicy, RunError, POLL_INTERVAL};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::io::AsRawHandle;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, SyncSender},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows_sys::Win32::System::{
    Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN, THREAD_PRIORITY_LOWEST,
    },
    IO::CancelSynchronousIo,
};

const EXCERPT_BYTES: usize = 8_000;
const EXCERPT_CHARS: usize = 2_000;
const MAX_STREAM_BYTES: usize = 64 * 1024 * 1024;
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

pub(super) struct Process {
    tree: windows::ChildTree,
    writer: Option<SyncSender<Input>>,
    pub(super) stdout: Receiver<Vec<u8>>,
    state: Arc<PipeState>,
    workers: Vec<JoinHandle<()>>,
}

struct Input {
    data: Vec<u8>,
    written: SyncSender<io::Result<()>>,
}

#[derive(Default)]
struct PipeState {
    stdout: Mutex<Excerpt>,
    stderr: Mutex<Excerpt>,
    failure: Mutex<Option<RunError>>,
    stdout_ended: AtomicBool,
    partial_line: AtomicBool,
    decoding_line: AtomicBool,
}

impl PipeState {
    fn fail(&self, error: RunError) {
        self.failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get_or_insert(error);
    }
}

impl Process {
    pub(super) fn new(
        child: windows::Launched,
        resident: bool,
        policy: ResponsePolicy,
    ) -> Result<Self, (Self, RunError)> {
        let windows::Launched {
            tree,
            stdin,
            stdout,
            stderr,
        } = child;
        let (output, output_rx) = mpsc::sync_channel(3);
        let state = Arc::new(PipeState::default());
        let mut process = Self {
            tree,
            writer: None,
            stdout: output_rx,
            state,
            workers: Vec::new(),
        };

        // Archive residents keep bounded excerpts and JSONL frames, but neither
        // pipe has a lifetime byte cap across otherwise valid requests.
        let cap_total = !resident || policy == ResponsePolicy::Legacy;
        let drain_state = Arc::clone(&process.state);
        let job = Arc::downgrade(&process.tree.job);
        let spawn_drain = |input, stream| {
            let state = Arc::clone(&drain_state);
            let job = job.clone();
            spawn(
                match &stream {
                    Stream::Stderr => "ai-stderr",
                    _ => "ai-stdout",
                },
                move || {
                    if let Err(error) = drain(input, &stream, &state, cap_total) {
                        state.fail(error);
                        if let Some(job) = job.upgrade() {
                            windows::terminate(&job);
                        }
                    }
                },
            )
        };
        // Spawn immediately and transfer each owned handle only once. If a
        // spawn fails, Process::drop still terminates the contained child.
        let setup = (|| {
            let kind = if resident {
                Stream::JsonLines(output, policy)
            } else {
                Stream::Stdout
            };
            process.workers.push(spawn_drain(stdout, kind)?);
            process.workers.push(spawn_drain(stderr, Stream::Stderr)?);
            if resident {
                let (input, receive) = mpsc::sync_channel::<Input>(1);
                process.writer = Some(input);
                process.workers.push(spawn("ai-stdin", move || {
                    let mut stdin = stdin;
                    while let Ok(input) = receive.recv() {
                        let result = stdin.write_all(&input.data);
                        let failed = result.is_err();
                        let _ = input.written.try_send(result);
                        if failed {
                            return;
                        }
                    }
                })?);
            }
            Ok(())
        })();
        match setup {
            Ok(()) => Ok(process),
            Err(error) => Err((process, error)),
        }
    }

    pub(super) fn send(&self, data: Vec<u8>) -> Result<Receiver<io::Result<()>>, RunError> {
        let writer = self
            .writer
            .as_ref()
            .ok_or_else(|| RunError::Process("AI 子进程没有输入管道".into()))?;
        let (written, receipt) = mpsc::sync_channel(1);
        writer
            .try_send(Input { data, written })
            .map_err(|_| RunError::Process("AI 子进程的输入管道不可用".into()))?;
        Ok(receipt)
    }

    pub(super) fn exit_code(&self) -> Result<Option<i32>, RunError> {
        self.tree
            .try_exit()
            .map_err(|error| RunError::Process(format!("无法检查 AI 进程：{error}")))
    }

    pub(super) fn stdout_ended(&self) -> bool {
        self.state.stdout_ended.load(Ordering::Acquire)
    }

    pub(super) fn partial_line(&self) -> bool {
        self.state.partial_line.load(Ordering::Acquire)
    }

    pub(super) fn decoding_line(&self) -> bool {
        self.state.decoding_line.load(Ordering::Acquire)
    }

    pub(super) fn failure(&self) -> Option<RunError> {
        self.state
            .failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(super) fn excerpts(&self) -> (String, String) {
        let extract = |excerpt: &Mutex<Excerpt>| {
            excerpt
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .text()
        };
        (extract(&self.state.stdout), extract(&self.state.stderr))
    }

    pub(super) fn clear_excerpts(&self) {
        for snippet in [&self.state.stdout, &self.state.stderr] {
            snippet
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0
                .clear();
        }
    }

    pub(super) fn stop(&mut self) -> bool {
        self.writer = None;
        self.tree.terminate();
        let started = Instant::now();
        loop {
            let empty = self.tree.is_empty().unwrap_or(false);
            // Job accounting can reach zero before Windows signals the root
            // process handle. A caller may publish terminal teardown as soon
            // as this returns, so also confirm the exact root has exited.
            if empty
                && self.workers.iter().all(JoinHandle::is_finished)
                && self.tree.try_exit().is_ok_and(|exit| exit.is_some())
            {
                for worker in self.workers.drain(..) {
                    let _ = worker.join();
                }
                return true;
            }
            if started.elapsed() >= CLOSE_TIMEOUT {
                return false;
            }
            // Once descendants are gone each pipe should close. If a
            // synchronous transfer is still pending, also request cancel.
            if empty && started.elapsed() >= Duration::from_millis(100) {
                for worker in self.workers.iter().filter(|worker| !worker.is_finished()) {
                    unsafe { CancelSynchronousIo(worker.as_raw_handle()) };
                }
            }
            thread::sleep(POLL_INTERVAL);
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.writer = None;
        self.tree.terminate();
    }
}

fn spawn(name: &str, callback: impl FnOnce() + Send + 'static) -> Result<JoinHandle<()>, RunError> {
    thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            // This affects only this IO helper and never the capture callback.
            unsafe {
                let current = GetCurrentThread();
                if SetThreadPriority(current, THREAD_MODE_BACKGROUND_BEGIN) == 0 {
                    SetThreadPriority(current, THREAD_PRIORITY_LOWEST);
                }
            }
            callback();
        })
        .map_err(|error| RunError::Process(format!("无法启动 AI 管道处理：{error}")))
}

enum Stream {
    Stdout,
    Stderr,
    JsonLines(SyncSender<Vec<u8>>, ResponsePolicy),
}

fn drain(
    mut file: File,
    stream: &Stream,
    state: &PipeState,
    cap_total: bool,
) -> Result<(), RunError> {
    let excerpt = if matches!(stream, Stream::Stderr) {
        &state.stderr
    } else {
        &state.stdout
    };
    let mut buffer = [0u8; 8192];
    let mut total = 0usize;
    let mut lines = Lines::default();
    loop {
        let count = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(RunError::Process(format!(
                    "无法读取 AI 子进程输出：{error}"
                )))
            }
        };
        let bytes = &buffer[..count];
        excerpt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .append(bytes);
        if cap_total {
            total += count;
            if total > MAX_STREAM_BYTES {
                return Err(RunError::InvalidOutput("AI 子进程输出超出处理范围".into()));
            }
        }
        if let Stream::JsonLines(sender, policy) = stream {
            state.decoding_line.store(true, Ordering::Release);
            lines.push(bytes, policy.max_bytes(), |line| {
                sender
                    .try_send(line)
                    .map_err(|_| RunError::Protocol("驻留 AI 返回了多余的消息".into()))
            })?;
            state
                .partial_line
                .store(!lines.pending.is_empty(), Ordering::Release);
            state.decoding_line.store(false, Ordering::Release);
        }
    }
    if !matches!(stream, Stream::Stderr) {
        state.stdout_ended.store(true, Ordering::Release);
    }
    if !lines.pending.is_empty() {
        return Err(RunError::Protocol("驻留 AI 响应缺少 JSONL 结束换行".into()));
    }
    Ok(())
}

#[derive(Default)]
struct Excerpt(Vec<u8>);

impl Excerpt {
    fn append(&mut self, chunk: &[u8]) {
        let count = (EXCERPT_BYTES - self.0.len()).min(chunk.len());
        self.0.extend_from_slice(&chunk[..count]);
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0)
            .chars()
            .take(EXCERPT_CHARS)
            .collect()
    }
}

#[derive(Default)]
struct Lines {
    pending: Vec<u8>,
}

impl Lines {
    fn push(
        &mut self,
        bytes: &[u8],
        max_response_bytes: usize,
        mut send: impl FnMut(Vec<u8>) -> Result<(), RunError>,
    ) -> Result<(), RunError> {
        for part in bytes.split_inclusive(|&byte| byte == b'\n') {
            let complete = part.last() == Some(&b'\n');
            let data = &part[..part.len() - usize::from(complete)];
            if self.pending.len().saturating_add(data.len()) > max_response_bytes {
                return Err(RunError::InvalidOutput("驻留 AI JSONL 消息过长".into()));
            }
            self.pending.extend_from_slice(data);
            if complete {
                send(std::mem::take(&mut self.pending))?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::MAX_JSON_BYTES;
    use super::*;

    #[test]
    fn line_framing_preserves_distinct_messages_and_bounds_partial_data() {
        let mut lines = Lines::default();
        let mut result = Vec::new();
        lines
            .push(b"one\r", MAX_JSON_BYTES, |line| {
                result.push(line);
                Ok(())
            })
            .unwrap();
        lines
            .push(b"\ntwo\nthree", MAX_JSON_BYTES, |line| {
                result.push(line);
                Ok(())
            })
            .unwrap();
        assert_eq!(result, [b"one\r".to_vec(), b"two".to_vec()]);
        assert_eq!(lines.pending, b"three");
        assert!(lines
            .push(&vec![b'x'; MAX_JSON_BYTES], MAX_JSON_BYTES, |_| Ok(()))
            .is_err());
    }
}
