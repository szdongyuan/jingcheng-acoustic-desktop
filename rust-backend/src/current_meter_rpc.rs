//! Optional read-only current telemetry. A recording and its finalizer never
//! wait for the meter thread, its socket, or its sample buffer.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use jingchen_backend::audio::CaptureBounds;
use serde_json::{json, Value};

use crate::current_meter_io::{MeterPlan, ModbusDialer};

const MAX_STORED: usize = 4096;
const MAX_POINTS: usize = 512;
const RAW_TAIL: usize = 256;
const LIVE_SECONDS: f64 = 4.0;
const MAX_DETACHED_SAMPLERS: usize = 16;
static ACTIVE_DETACHED_SAMPLERS: AtomicUsize = AtomicUsize::new(0);
// The capacity assertion reserves every slot; isolate it from the separate
// resident-capture fixture, not from the meters running concurrently within it.
#[cfg(test)]
pub(super) static DETACHED_POOL_TEST: Mutex<()> = Mutex::new(());

#[derive(Default)]
pub(crate) struct CurrentView {
    // Mirrors the committed stop bit for lock-free socket cancellation checks.
    stopping: AtomicBool,
    clock: OnceLock<Timeline>,
    sampler: OnceLock<Thread>,
    retained_frames: AtomicU64,
    trace: Mutex<Option<Trace>>,
    committed: Mutex<CommitState>,
    #[cfg(test)]
    compacting: OnceLock<Box<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub(super) frames_advanced: OnceLock<Box<dyn Fn(u64) + Send + Sync>>,
    #[cfg(test)]
    pub(super) sample_observed: OnceLock<Box<dyn Fn(Instant) + Send + Sync>>,
}

#[derive(Default)]
struct CommitState {
    stopped: bool,
    latest: Option<Arc<Trace>>,
}

#[derive(Clone)]
struct Trace {
    unit: Option<&'static str>,
    detail: Option<String>,
    samples: Vec<Sample>,
}

#[derive(Clone, Copy)]
struct Sample {
    observed: Instant,
    value: Option<f64>,
}

struct Timeline {
    first_frame: Instant,
    sample_rate: u32,
    target_frames: u64,
}

impl Timeline {
    fn from_bounds(origin: Instant, sample_rate: u32, bounds: CaptureBounds) -> Option<Self> {
        if sample_rate == 0 {
            return None;
        }
        let warmup = bounds.retained_start.checked_sub(bounds.attach_sample)?;
        let seconds = bounds.attach_monotonic_seconds + warmup as f64 / f64::from(sample_rate);
        let first_frame = origin.checked_add(Duration::try_from_secs_f64(seconds).ok()?)?;
        Some(Self {
            first_frame,
            sample_rate,
            target_frames: bounds.target_frames,
        })
    }

    fn from_develop(first_frame: Instant, sample_rate: u32, target_frames: u64) -> Option<Self> {
        (sample_rate != 0 && target_frames != 0).then_some(Self {
            first_frame,
            sample_rate,
            target_frames,
        })
    }

    fn position(&self, observed: Instant, retained_frames: u64, inclusive_end: bool) -> Option<f64> {
        let elapsed = observed.checked_duration_since(self.first_frame)?;
        // Compare exact bounds before converting to floating point. Only the
        // sealed develop trace includes a reading exactly at the end.
        let position = elapsed.as_nanos() * u128::from(self.sample_rate);
        let end = u128::from(retained_frames.min(self.target_frames)) * 1_000_000_000;
        (position < end || (inclusive_end && position == end)).then(|| elapsed.as_secs_f64())
    }
}

impl CurrentView {
    pub(crate) fn start(
        self: &Arc<Self>,
        plan: Result<Option<MeterPlan>, String>,
        worker: Option<&Submitter>,
    ) -> bool {
        self.start_with(plan, |task| {
            worker.is_some_and(|worker| worker.0.try_send(task).is_ok())
        })
    }

    pub(crate) fn start_detached(self: &Arc<Self>, plan: Result<Option<MeterPlan>, String>) -> bool {
        self.start_with(plan, |task| {
            let Some(slot) = DetachedSlot::acquire() else {
                return false;
            };
            thread::Builder::new()
                .name("develop-current-meter".into())
                .spawn(move || {
                    let _slot = slot;
                    lower_thread_priority();
                    run_task(&task);
                })
                .is_ok()
        })
    }

    fn start_with(
        self: &Arc<Self>,
        plan: Result<Option<MeterPlan>, String>,
        submit: impl FnOnce(Task) -> bool,
    ) -> bool {
        let plan = match plan {
            Ok(Some(plan)) => plan,
            Ok(None) => return false,
            Err(detail) => {
                self.initialize(None, Some(detail));
                return false;
            }
        };
        let unit = plan.unit();
        self.initialize(unit, None);
        if self.stopping.load(Ordering::Acquire) {
            return false;
        }
        let task = Task {
            plan,
            view: Arc::clone(self),
        };
        if submit(task) {
            true
        } else {
            self.initialize(unit, Some("电流采样线程当前不可用".into()));
            false
        }
    }

    fn initialize(&self, unit: Option<&'static str>, detail: Option<String>) {
        let initial = Trace {
            unit,
            detail: detail.map(bounded_detail),
            samples: Vec::new(),
        };
        *self.trace.lock().unwrap_or_else(|error| error.into_inner()) = Some(initial.clone());
        self.commit_trace(Arc::new(initial));
    }

    fn commit_trace(&self, next: Arc<Trace>) {
        let previous = {
            let mut state = self.committed.lock().unwrap_or_else(|error| error.into_inner());
            if state.stopped {
                return;
            }
            state.latest.replace(next)
        };
        drop(previous);
    }

    fn committed_trace(&self) -> Option<(bool, Arc<Trace>)> {
        let state = self.committed.lock().unwrap_or_else(|error| error.into_inner());
        Some((state.stopped, state.latest.clone()?))
    }

    pub(crate) fn observe_capture(
        &self,
        origin: Instant,
        sample_rate: u32,
        bounds: CaptureBounds,
        frames: u64,
    ) {
        if self.clock.get().is_none() {
            if let Some(clock) = Timeline::from_bounds(origin, sample_rate, bounds) {
                // The capture owner is the only writer of the timeline.
                let _ = self.clock.set(clock);
            }
        }
        self.retained_frames.store(frames, Ordering::Release);
    }

    pub(crate) fn stop(&self) {
        let was_stopping = {
            let mut state = self.committed.lock().unwrap_or_else(|error| error.into_inner());
            state.stopped = true;
            self.stopping.swap(true, Ordering::AcqRel)
        };
        if !was_stopping {
            if let Some(thread) = self.sampler.get() {
                thread.unpark();
            }
        }
    }

    /// The capture owner hands off before finalization, so the final bound
    /// replaces live progress and cannot be advanced again by that owner.
    pub(crate) fn seal(&self, durable_frames: u64) {
        self.stop();
        self.retained_frames
            .store(durable_frames, Ordering::Release);
    }

    fn observe(&self, observed: Instant, result: Result<f64, String>) {
        if self.stopping.load(Ordering::Acquire) {
            return;
        }
        let mut current = self.trace.lock().unwrap_or_else(|error| error.into_inner());
        if self.stopping.load(Ordering::Acquire) {
            return;
        }
        let Some(trace) = current.as_mut() else {
            return;
        };
        let value = match result {
            Ok(value) if value.is_finite() => {
                trace.detail = None;
                Some(value)
            }
            Ok(_) => {
                trace.detail = Some("电流读数无效".into());
                None
            }
            Err(detail) => {
                trace.detail = Some(bounded_detail(detail));
                None
            }
        };
        if !trace.samples.last().is_some_and(|last| {
            last.observed >= observed || (last.value.is_none() && value.is_none())
        }) {
            if trace.samples.len() == MAX_STORED {
                let (history, tail) = trace.samples.split_at(MAX_STORED - RAW_TAIL);
                #[cfg(test)]
                if let Some(compacting) = self.compacting.get() {
                    compacting();
                }
                let mut compact = reduce(
                    history,
                    MAX_STORED / 2 - RAW_TAIL,
                    self.clock.get().map(|clock| (clock, clock.target_frames)),
                );
                compact.extend_from_slice(tail);
                trace.samples = compact;
            }
            trace.samples.push(Sample { observed, value });
        }
        let next = Arc::new(trace.clone());
        drop(current);
        self.commit_trace(next);
        #[cfg(test)]
        if let Some(sample_observed) = self.sample_observed.get() {
            sample_observed(observed);
        }
    }

    pub(crate) fn observe_develop_start(
        &self,
        first_frame: Instant,
        sample_rate: u32,
        target_frames: u64,
    ) {
        if let Some(clock) = Timeline::from_develop(first_frame, sample_rate, target_frames) {
            let _ = self.clock.set(clock);
        }
    }

    pub(crate) fn advance_frames(&self, frames: u64) {
        self.retained_frames.fetch_max(frames, Ordering::Release);
        #[cfg(test)]
        if let Some(advanced) = self.frames_advanced.get() {
            advanced(self.retained_frames.load(Ordering::Acquire));
        }
    }

    pub(crate) fn live_full_snapshot(&self) -> Option<Value> {
        self.project(false)
    }

    pub(crate) fn run_current_trace_v1(&self) -> Option<Value> {
        let (_, trace) = self.committed_trace()?;
        let clock = self.clock.get()?;
        let frames = self.retained_frames.load(Ordering::Acquire);
        let mut samples: Vec<[f64; 2]> = Vec::new();
        for sample in &trace.samples {
            let Some(value) = sample.value else { continue };
            let Some(time) = clock.position(sample.observed, frames, true) else {
                continue;
            };
            if samples.last().is_none_or(|last| time > last[0]) {
                samples.push([time, value]);
            }
        }
        (!samples.is_empty()).then(|| {
            json!({"schema":"run-current-trace/v1","unit":trace.unit,"samples":samples})
        })
    }

    pub(crate) fn snapshot(&self) -> Option<Value> {
        self.project(false)
    }

    pub(crate) fn live_snapshot(&self) -> Option<Value> {
        self.project(true)
    }

    fn project(&self, live: bool) -> Option<Value> {
        let (stopped, trace) = self.committed_trace()?;
        let frames = self.retained_frames.load(Ordering::Acquire);
        let mut samples = trace.samples.clone();
        let points: Vec<Value> = if let Some(clock) = self.clock.get() {
            let frames = frames.min(clock.target_frames);
            let start = if live {
                (frames as f64 / f64::from(clock.sample_rate) - LIVE_SECONDS).max(0.0)
            } else {
                0.0
            };
            samples.retain(|sample| {
                clock
                    .position(sample.observed, frames, false)
                    .is_some_and(|time| time >= start)
            });
            reduce(&samples, MAX_POINTS, (!live).then_some((clock, frames)))
                .iter()
                .filter_map(|sample| {
                    clock
                        .position(sample.observed, frames, false)
                        .map(|time_sec| json!({"time_sec":time_sec,"value":sample.value}))
                })
                .collect()
        } else {
            Vec::new()
        };
        let has_reading =
            self.clock.get().is_some() && samples.iter().any(|sample| sample.value.is_some());
        let (phase, detail) = match (stopped, has_reading, trace.detail.clone()) {
            (true, true, detail) => ("finished", detail),
            (true, false, detail) => (
                "unavailable",
                detail.or_else(|| Some("录音区间内无可用电流读数".into())),
            ),
            (false, _, Some(detail)) => ("unavailable", Some(detail)),
            (false, true, None) => ("sampling", None),
            (false, false, None) => ("waiting", None),
        };
        Some(
            json!({"phase":phase,"unit":trace.unit,"time_quality":"estimated","detail":detail,"points":points}),
        )
    }
}

// Fixed-duration buckets preserve early coverage when a long recording's
// history is compacted multiple times. Keep both ends and explicit gaps.
fn reduce(samples: &[Sample], limit: usize, bounds: Option<(&Timeline, u64)>) -> Vec<Sample> {
    if samples.len() <= limit {
        return samples.to_vec();
    }
    let mut points = Vec::with_capacity(limit);
    points.push(samples[0]);
    let middle = &samples[1..samples.len() - 1];
    // Up to two readings and one preceding break for each reading per
    // bucket, plus the endpoints and a possible break before the last one.
    let buckets = ((limit - 3) / 4) as u128;
    let (origin, nanos) = bounds.map_or_else(
        || {
            let origin = samples[0].observed;
            (
                origin,
                samples[samples.len() - 1]
                    .observed
                    .duration_since(origin)
                    .as_nanos(),
            )
        },
        |(clock, frames)| {
            (
                clock.first_frame,
                u128::from(frames) * 1_000_000_000 / u128::from(clock.sample_rate),
            )
        },
    );
    let bucket = |sample: &Sample| {
        let elapsed = sample.observed.saturating_duration_since(origin).as_nanos();
        (elapsed.saturating_mul(buckets) / nanos.max(1)).min(buckets - 1)
    };
    let mut gap = None;
    for group in middle.chunk_by(|left, right| bucket(left) == bucket(right)) {
        let readings = group
            .iter()
            .enumerate()
            .filter_map(|(index, sample)| sample.value.map(|value| (index, value)));
        let low = readings
            .clone()
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(index, _)| index);
        let high = readings
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(index, _)| index);
        for (index, sample) in group.iter().copied().enumerate() {
            if sample.value.is_none() {
                gap.get_or_insert(sample);
            } else if low == Some(index) || high == Some(index) {
                append_with_gap(&mut points, &mut gap, sample);
            }
        }
    }
    append_with_gap(&mut points, &mut gap, samples[samples.len() - 1]);
    points
}

fn append_with_gap(points: &mut Vec<Sample>, gap: &mut Option<Sample>, sample: Sample) {
    if let Some(break_point) = gap.take() {
        if points.last().is_some_and(|point| point.value.is_some()) {
            points.push(break_point);
        }
    }
    points.push(sample);
}

fn bounded_detail(detail: String) -> String {
    detail.chars().take(512).collect()
}

struct Task {
    plan: MeterPlan,
    view: Arc<CurrentView>,
}

struct DetachedSlot;

impl DetachedSlot {
    fn acquire() -> Option<Self> {
        ACTIVE_DETACHED_SAMPLERS
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |active| {
                (active < MAX_DETACHED_SAMPLERS).then_some(active + 1)
            })
            .ok()
            .map(|_| Self)
    }
}

impl Drop for DetachedSlot {
    fn drop(&mut self) {
        ACTIVE_DETACHED_SAMPLERS.fetch_sub(1, Ordering::Release);
    }
}

#[derive(Clone)]
pub(crate) struct Submitter(mpsc::SyncSender<Task>);

impl Submitter {
    pub(crate) fn spawn() -> io::Result<Self> {
        let (sender, tasks) = mpsc::sync_channel::<Task>(1);
        thread::Builder::new()
            .name("current-meter".into())
            .spawn(move || {
                lower_thread_priority();
                for task in tasks {
                    run_task(&task);
                }
            })?;
        // Dropping the sender eventually closes the worker. Optional socket
        // teardown is independent of every recording owner and of shutdown.
        Ok(Self(sender))
    }
}

fn lower_thread_priority() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
    };
    // SAFETY: this pseudo-handle is for the calling thread only.
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

fn run_task(task: &Task) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(task))).is_err() {
        task.view.observe(Instant::now(), Err("电流采样异常退出".into()));
    }
}

fn run(task: &Task) {
    let view = &task.view;
    let _ = view.sampler.set(thread::current());
    let mut dialer = ModbusDialer::default();
    let mut connection = None;
    while !view.stopping.load(Ordering::Acquire) {
        let failed = observe_once(view, || {
            if connection.is_none() {
                connection = Some(task.plan.connect(&mut dialer, &view.stopping)?);
            }
            task.plan.sample(
                connection.as_mut().expect("connected meter"),
                &view.stopping,
            )
        });
        if failed {
            connection = None;
        }
        let interval = if failed {
            task.plan.poll_interval().max(Duration::from_secs(1))
        } else {
            task.plan.poll_interval()
        };
        let until = Instant::now() + interval;
        while !view.stopping.load(Ordering::Acquire) {
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            thread::park_timeout(remaining);
        }
    }
}

fn observe_once(view: &CurrentView, read: impl FnOnce() -> Result<f64, String>) -> bool {
    let result = read();
    let failed = result.is_err();
    view.observe(Instant::now(), result);
    failed
}

#[cfg(test)]
mod tests {
    use super::*;
    use jingchen_backend::audio::TimingQuality;

    fn clock(view: &CurrentView, frames: u64) -> Instant {
        let origin = Instant::now();
        let bounds = CaptureBounds {
            requested_monotonic_seconds: 0.01,
            attach_sample: 0,
            attach_monotonic_seconds: 0.1,
            timing_quality: TimingQuality::FreshSourceStart,
            warmup_frames: 50,
            target_frames: frames,
            retained_start: 50,
            retained_end: 50 + frames,
        };
        view.observe_capture(origin, 1000, bounds, frames);
        origin + Duration::from_millis(150)
    }

    #[test]
    fn develop_clock_streams_the_full_window_and_persists_only_readings_including_the_end() {
        let view = CurrentView::default();
        let start = Instant::now();
        view.initialize(Some("A"), None);
        view.observe_develop_start(start, 1000, 6000);
        view.observe(start - Duration::from_millis(1), Ok(99.0));
        view.observe(start, Ok(2.0));
        view.observe(start + Duration::from_millis(1), Err("timeout".into()));
        view.observe(start + Duration::from_millis(2), Ok(3.0));
        view.observe(start + Duration::from_secs(5), Ok(4.0));
        view.observe(start + Duration::from_millis(5001), Ok(99.0));
        view.advance_frames(5000);
        view.advance_frames(1000);
        assert_eq!(view.live_full_snapshot().unwrap()["points"], json!([
            {"time_sec":0.0,"value":2.0}, {"time_sec":0.001,"value":null},
            {"time_sec":0.002,"value":3.0},
        ]));
        assert_eq!(view.live_snapshot().unwrap()["points"], json!([]));
        view.seal(5000);
        assert_eq!(view.run_current_trace_v1().unwrap(), json!({
            "schema":"run-current-trace/v1", "unit":"A", "samples":[[0.0,2.0],[0.002,3.0],[5.0,4.0]],
        }));
    }

    #[test]
    fn detached_stations_sample_independently_and_release_workers_on_stop() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let _pool = DETACHED_POOL_TEST.lock().unwrap();
        let (dial_entered, dial_waiting) = mpsc::sync_channel(1);
        let (release_dial, dial_resume) = mpsc::channel();
        let dial_resume = Arc::new(Mutex::new(dial_resume));
        let meters = [0, 1].map(|station| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let port = listener.local_addr().unwrap().port();
            let conn = rusqlite::Connection::open_in_memory().unwrap();
            let mut plan = MeterPlan::load(&conn, &json!({"current_meter":{
                "enabled":true,"source":"modbus_tcp","host":"127.0.0.1","port":port,"unit_id":1,
                "register_type":"input","register_address":0,"register_count":1,"data_type":"uint16",
                "byte_order":"big","word_order":"big","scale":1.0,"offset":0.0,
                "poll_interval_ms":60000,"timeout_ms":60000
            }})).unwrap().unwrap();
            if station == 0 {
                let entered = dial_entered.clone();
                // Pause inside the real dial thread, before the TCP handshake.
                let resume = Arc::clone(&dial_resume);
                plan.before_dial = Some(Arc::new(move || {
                    entered.send(()).unwrap();
                    let _ = resume.lock().unwrap().recv_timeout(Duration::from_secs(10));
                }));
            }
            let view = Arc::new(CurrentView::default());
            view.observe_develop_start(Instant::now(), 1000, 60_000);
            view.advance_frames(60_000);
            assert!(view.start_detached(Ok(Some(plan.clone()))));
            if station == 0 {
                dial_waiting.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            (view, listener, plan)
        });
        let wait_for = |stage: &str, ready: &mut dyn FnMut() -> bool| {
            let until = Instant::now() + Duration::from_secs(5);
            while !ready() {
                assert!(Instant::now() < until, "meter operation timed out: {stage}");
                thread::sleep(Duration::from_millis(2));
            }
        };
        let read_request = |listener: &TcpListener| {
            let mut accepted = None;
            wait_for("TCP accept", &mut || match listener.accept() {
                Ok((stream, _)) => { accepted = Some(stream); true }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => false,
                Err(error) => panic!("{error}"),
            });
            let mut stream = accepted.unwrap();
            stream.set_nonblocking(false).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut request = [0; 12];
            stream.read_exact(&mut request).unwrap();
            (stream, request)
        };
        let (mut stream, request) = read_request(&meters[1].1);
        stream.write_all(&[request[0], request[1], 0, 0, 0, 5, 1, 4, 2, 0, 42]).unwrap();
        wait_for("second station reading", &mut || {
            meters[1].0.live_full_snapshot().unwrap()["points"]
                .as_array().unwrap().iter().any(|point| point["value"] == 42.0)
        });
        assert_eq!(meters[0].0.snapshot().unwrap()["phase"], "waiting");
        assert_eq!(meters[0].1.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock);

        let reservations: Vec<_> = (2..MAX_DETACHED_SAMPLERS)
            .map(|_| DetachedSlot::acquire().unwrap())
            .collect();
        let rejected = Arc::new(CurrentView::default());
        assert!(!rejected.start_detached(Ok(Some(meters[0].2.clone()))));
        assert_eq!(rejected.live_full_snapshot().unwrap()["phase"], "unavailable");
        let failed_submit = Arc::new(CurrentView::default());
        assert!(!failed_submit.start_with(Ok(Some(meters[0].2.clone())), |_| false));
        assert_eq!(failed_submit.live_full_snapshot().unwrap()["phase"], "unavailable");
        drop(reservations);
        for (view, _, _) in meters {
            view.stop();
            let weak = Arc::downgrade(&view);
            drop(view);
            wait_for("detached sampler exit", &mut || weak.upgrade().is_none());
        }
        wait_for("slot release", &mut || ACTIVE_DETACHED_SAMPLERS.load(Ordering::Acquire) == 0);
        release_dial.send(()).unwrap();
    }

    #[test]
    fn seal_and_readers_do_not_wait_for_real_compaction_or_publish_its_late_sample() {
        let view = Arc::new(CurrentView::default());
        view.initialize(Some("A"), None);
        let start = clock(&view, 5000);
        for i in 0..MAX_STORED as u64 {
            view.observe(start + Duration::from_millis(i), Ok(i as f64));
        }
        let (entered, inside_compaction) = mpsc::sync_channel(1);
        let (release, resume) = mpsc::channel();
        let resume = Mutex::new(resume);
        assert!(view.compacting.set(Box::new(move || {
            entered.send(()).unwrap();
            resume.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
        })).is_ok());
        let sampler = Arc::clone(&view);
        let late = thread::spawn(move || {
            sampler.observe(start + Duration::from_millis(MAX_STORED as u64), Ok(-777.0));
        });
        inside_compaction.recv_timeout(Duration::from_secs(2)).unwrap();
        let reader = Arc::clone(&view);
        let (ready, result) = mpsc::channel();
        let worker = thread::spawn(move || {
            reader.seal(5000);
            ready.send((reader.snapshot().unwrap(), reader.run_current_trace_v1().unwrap())).unwrap();
        });
        let projection = result.recv_timeout(Duration::from_secs(2));
        release.send(()).unwrap();
        late.join().unwrap();
        worker.join().unwrap();
        let (snapshot, persisted) = projection.expect("readers waited on the compactor");
        assert_eq!(snapshot["phase"], "finished");
        assert_eq!(snapshot["points"].as_array().unwrap().last().unwrap()["value"], (MAX_STORED - 1) as f64);
        assert_eq!(persisted["samples"].as_array().unwrap().last().unwrap()[1], (MAX_STORED - 1) as f64);
        assert_eq!(view.snapshot().unwrap(), snapshot);
        assert_eq!(view.run_current_trace_v1().unwrap(), persisted);
    }

    #[test]
    fn stopped_initialization_cannot_replace_the_last_committed_trace() {
        let view = CurrentView::default();
        view.initialize(Some("A"), Some("invalid plan".into()));
        assert_eq!(view.snapshot().unwrap()["detail"], "invalid plan");
        view.stop();
        view.initialize(None, None);
        assert_eq!(view.snapshot().unwrap()["detail"], "invalid plan");
        let stopped = CurrentView::default();
        stopped.stop();
        stopped.initialize(Some("A"), None);
        assert!(stopped.committed.lock().unwrap().stopped);
        assert!(stopped.snapshot().is_none());
    }

    #[test]
    fn current_uses_estimated_frame_zero_and_a_frozen_half_open_tail() {
        let view = CurrentView::default();
        view.initialize(Some("A"), None);
        let start = clock(&view, 4);
        view.observe(start - Duration::from_millis(1), Ok(88.0));
        view.observe(start, Ok(0.0));
        view.observe(start + Duration::from_millis(1), Err("no response".into()));
        assert_eq!(view.snapshot().unwrap()["phase"], "unavailable");
        view.observe(start + Duration::from_millis(2), Ok(10.0));
        view.observe(start + Duration::from_millis(4), Ok(99.0));
        let live = view.snapshot().unwrap();
        assert_eq!(live["phase"], "sampling");
        assert_eq!(live["time_quality"], "estimated");
        assert_eq!(
            live["points"],
            json!([
                {"time_sec":0.0,"value":0.0},
                {"time_sec":0.001,"value":null},
                {"time_sec":0.002,"value":10.0},
            ])
        );
        view.seal(2);
        let final_trace = view.snapshot().unwrap();
        assert_eq!(final_trace["phase"], "finished");
        assert_eq!(
            final_trace["points"],
            json!([
                {"time_sec":0.0,"value":0.0},
                {"time_sec":0.001,"value":null},
            ])
        );
    }

    #[test]
    fn stop_and_seal_dont_wait_on_the_meter_and_reject_a_late_result() {
        let view = Arc::new(CurrentView::default());
        view.initialize(Some("mA"), None);
        let start = clock(&view, 5000);
        view.observe(start, Ok(0.0));
        let (started, wait_started) = mpsc::channel();
        let (release, wait_release) = mpsc::channel();
        let sampler = Arc::clone(&view);
        let worker = thread::spawn(move || {
            observe_once(&sampler, || {
                started.send(()).unwrap();
                wait_release.recv().unwrap();
                Ok(42.0)
            })
        });
        wait_started.recv_timeout(Duration::from_secs(1)).unwrap();
        view.stop();
        view.seal(10);
        assert!(!worker.is_finished());
        let frozen = view.snapshot().unwrap();
        assert_eq!(frozen["phase"], "finished");
        release.send(()).unwrap();
        worker.join().unwrap();
        assert_eq!(view.snapshot().unwrap(), frozen);
    }

    #[test]
    fn bounded_history_has_full_run_coverage_and_keeps_gaps() {
        let view = CurrentView::default();
        view.initialize(Some("mA"), None);
        let start = clock(&view, 30_000);
        for frame in 0..20_000 {
            let value = if frame % 1000 == 500 {
                Err("timeout".into())
            } else {
                Ok(frame as f64)
            };
            view.observe(start + Duration::from_millis(frame), value);
        }
        assert!(view.trace.lock().unwrap().as_ref().unwrap().samples.len() <= MAX_STORED);
        let snapshot = view.snapshot().unwrap();
        let points = snapshot["points"].as_array().unwrap();
        assert!(points.len() <= MAX_POINTS);
        assert_eq!(points[0]["value"], 0.0);
        assert_eq!(points.last().unwrap()["value"], 19_999.0);
        for seconds in [1.0, 5.0, 10.0, 15.0] {
            assert!(points
                .iter()
                .any(|p| (seconds..seconds + 0.5).contains(&p["time_sec"].as_f64().unwrap())));
        }
        assert!(points.iter().any(|p| p["value"].is_null()));

        view.retained_frames.store(20_000, Ordering::Release);
        let live = view.live_snapshot().unwrap();
        let recent = live["points"].as_array().unwrap();
        assert!(recent.len() > 100 && recent.len() <= MAX_POINTS);
        assert!(recent
            .iter()
            .all(|p| (16.0..20.0).contains(&p["time_sec"].as_f64().unwrap())));
        assert_eq!(recent.last().unwrap()["value"], 19_999.0);
        assert!(recent.iter().any(|p| p["value"].is_null()));
        let trace = view.trace.lock().unwrap();
        let tail =
            &trace.as_ref().unwrap().samples[trace.as_ref().unwrap().samples.len() - RAW_TAIL..];
        assert!(tail
            .windows(2)
            .all(|pair| pair[1].observed.duration_since(pair[0].observed)
                == Duration::from_millis(1)));
    }

    #[test]
    fn compacted_bucket_preserves_the_peak_between_two_breaks() {
        let start = Instant::now();
        let samples: Vec<_> = [
            Some(3.0),
            Some(1.0),
            None,
            Some(-2.0),
            Some(19.0),
            None,
            Some(3.0),
            Some(2.0),
            Some(4.0),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, value)| Sample {
            observed: start + Duration::from_millis(index as u64),
            value,
        })
        .collect();
        let compact = reduce(&samples, 7, None);
        let points: Vec<_> = compact
            .into_iter()
            .map(|sample| {
                (
                    sample.observed.duration_since(start).as_millis(),
                    sample.value,
                )
            })
            .collect();
        assert_eq!(
            points,
            [
                (0, Some(3.0)),
                (2, None),
                (3, Some(-2.0)),
                (4, Some(19.0)),
                (5, None),
                (8, Some(4.0))
            ]
        );
    }

    #[test]
    fn a_bad_optional_plan_is_visible_without_enabling_a_sampler() {
        let view = Arc::new(CurrentView::default());
        assert!(!view.start(Ok(None), None));
        assert!(view.snapshot().is_none());
        assert!(!view.start(Err("missing PLC input".into()), None));
        assert_eq!(
            view.snapshot().unwrap(),
            json!({
                "phase":"unavailable","unit":null,"detail":"missing PLC input",
                "time_quality":"estimated","points":[],
            })
        );
    }
}
