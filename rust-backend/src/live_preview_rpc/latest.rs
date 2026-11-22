//! One in-flight preview task and one replaceable pending task per worker.

use std::sync::{Arc, Condvar, Mutex};
use std::thread;

struct Pending<T> {
    task: Option<T>,
    closed: bool,
}

struct Inbox<T> {
    pending: Mutex<Pending<T>>,
    ready: Condvar,
}

impl<T> Inbox<T> {
    fn new() -> Self {
        Self {
            pending: Mutex::new(Pending {
                task: None,
                closed: false,
            }),
            ready: Condvar::new(),
        }
    }

    fn receive(&self) -> Option<T> {
        let state = self
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.ready
            .wait_while(state, |state| state.task.is_none() && !state.closed)
            .unwrap_or_else(|error| error.into_inner())
            .task
            .take()
    }

    fn offer(&self, task: T) -> bool {
        // The tap drain never waits on a preview worker or its queue.
        if let Ok(mut pending) = self.pending.try_lock() {
            let previous = pending.task.replace(task);
            drop(pending);
            self.ready.notify_one();
            drop(previous);
            return true;
        }
        false
    }
}

pub(super) struct Worker<T>(Arc<Inbox<T>>);

impl<T: Send + 'static> Worker<T> {
    pub(super) fn start(
        name: &str,
        mut process: impl FnMut(T) + Send + 'static,
    ) -> std::io::Result<Self> {
        let inbox = Arc::new(Inbox::new());
        let receive = Arc::clone(&inbox);
        thread::Builder::new().name(name.into()).spawn(move || {
            use windows_sys::Win32::System::Threading::{
                GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST,
            };
            // SAFETY: the pseudo-handle names the calling worker thread.
            unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST);
            }
            while let Some(task) = receive.receive() {
                process(task);
            }
        })?;
        Ok(Self(inbox))
    }

    pub(super) fn offer(&self, task: T) -> bool {
        self.0.offer(task)
    }
}

impl<T> Drop for Worker<T> {
    fn drop(&mut self) {
        let mut pending = self
            .0
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        pending.closed = true;
        let task = pending.task.take();
        drop(pending);
        self.0.ready.notify_one();
        // In-flight work owns only private preview data. Capture teardown
        // does not join these optional workers.
        drop(task);
    }
}

#[cfg(test)]
mod tests {
    use super::Inbox;
    use crate::live_preview_rpc::{loudness_preview, settings_for, LiveView, RollingInput};
    use crate::test_run_plan::ChannelPlan;
    use serde_json::Value;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    #[test]
    fn a_slow_consumer_gets_only_the_latest_pending_task() {
        let inbox = Inbox::new();
        inbox.offer(1);
        assert_eq!(inbox.receive(), Some(1));
        for id in 2..=10 {
            inbox.offer(id);
        }
        assert_eq!(inbox.receive(), Some(10));
        assert!(inbox.pending.lock().unwrap().task.is_none());

        // A simultaneous take is no reason to stall the preview subscriber.
        let held = inbox.pending.lock().unwrap();
        inbox.offer(11);
        assert!(held.task.is_none());
    }

    #[test]
    fn a_contended_slot_retries_the_same_latest_loudness_window() {
        let inbox = Inbox::new();
        let view = Arc::new(LiveView::default());
        let settings = settings_for(
            &Value::Null,
            &[ChannelPlan {
                physical_index: 5,
                output_column: 0,
                sensitivity_pa_per_v: 1.0,
            }],
        );
        let mut loudness =
            loudness_preview::Plan::configure(48_000, &settings, &view, true).unwrap();
        let mut rolling = RollingInput::new(48_000, settings, 4096, loudness.frames());
        let now = Instant::now();
        rolling.push(0, &vec![0.0; loudness.frames()], now);
        view.read_at("capture", 9, true, None, now);

        let held = inbox.pending.lock().unwrap();
        loudness.submit_due(&view, &rolling, now, |task| {
            assert!(!inbox.offer(task));
            false
        });
        assert!(held.task.is_none());
        drop(held);

        let retry = now + Duration::from_millis(5);
        loudness.submit_due(&view, &rolling, retry, |task| inbox.offer(task));
        assert!(inbox.pending.lock().unwrap().task.take().is_some());
        let next_poll = retry + Duration::from_millis(250);
        view.read_at("capture", 9, true, None, next_poll);
        loudness.submit_due(&view, &rolling, next_poll, |_| {
            panic!("same window already submitted")
        });
    }
}
