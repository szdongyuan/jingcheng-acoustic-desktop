//! Lossy live display for develop's resident capture. This never runs on the
//! device callback and never transfers custody of a recording buffer.
//!
//! One lowest-priority worker serves all windows. Each subscribed window has
//! four nonblocking try-lock slots, each retaining at most 256 KiB of already projected
//! PCM. A full slot, oversized packet, inactive display, or worker failure can
//! only discard preview. The original source, WAV and recovery paths do not
//! depend on this module. A/C SPL is the existing matched-z live estimate,
//! not the original offline result, a certified meter, or a pass/fail verdict.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

use jingchen_backend::develop_capture_source::ProjectedBlock;
use jingchen_backend::dsp::{DspEngine, StftWindow};
use jingchen_backend::live_spl::LiveSpl;
use jingchen_backend::loudness::LiveLoudness;
use jingchen_backend::loudness_units::LoudnessUnit;
use serde::Serialize;
use serde_json::{json, Value};

use crate::develop_capture_plan::CapturePlan;
use crate::develop_resident_actor::MAX_RECORDINGS;

const MAX_LANES: usize = 8;
const PACKET_SLOTS: usize = 4;
const MAX_PACKET_BYTES: usize = 256 * 1024;
const MAX_WAVE_FRAMES: usize = 24_576;
const MAX_WAVE_POINTS: usize = 160;
const MAX_STFT_FREQS: usize = 72;
const MAX_STFT_TIMES: usize = 480;
const MAX_STFT_NFFT: usize = 2048;
const MAX_STFT_PENDING: usize = 32_768;
const MAX_LOUDNESS_WINDOW_FRAMES: usize = 65_536;
const LOUDNESS_REFRESH: Duration = Duration::from_millis(250);
const REFRESH: Duration = Duration::from_millis(125);
const INTEREST: Duration = Duration::from_secs(2);
const MAX_AGE: Duration = Duration::from_millis(750);
const IDLE: Duration = Duration::from_millis(8);

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Unavailable {
    Uncalibrated,
    InvalidSettings,
    AwaitingSamples,
    NoSignal,
    Stale,
    CalculationFailed,
}

#[derive(Clone, Copy)]
struct SplConfig {
    weighting: &'static str,
    time_constant: f64,
    gain_pa_per_unit: f64,
}

#[derive(Clone, Copy)]
struct LoudnessSetup {
    unit: LoudnessUnit,
    gain_pa_per_unit: f64,
}

fn loudness_window_frames(rate: u32) -> Option<usize> {
    LiveLoudness::window_frames(rate).filter(|&frames| (1..=MAX_LOUDNESS_WINDOW_FRAMES).contains(&frames))
}

#[derive(Clone, Copy)]
struct StftSetup {
    nfft: usize,
    overlap: f64,
    gain_pa_per_unit: f64,
    color_scale_db: Option<[f64; 2]>,
}

struct LaneSetup {
    source: u16,
    // None is a vibration lane, not an acoustic pressure reading.
    spl: Option<Result<SplConfig, Unavailable>>,
    loudness: Option<Result<LoudnessSetup, Unavailable>>,
    stft: StftSetup,
}

struct Setup {
    sample_rate: u32,
    generation: u64,
    start: u64,
    lanes: Vec<LaneSetup>,
}

impl Setup {
    fn from_plan(plan: &CapturePlan, generation: u64, start: u64) -> Result<Self, &'static str> {
        if generation == 0 || plan.spec.sample_rate == 0
            || plan.physical_columns.is_empty() || plan.physical_columns.len() > MAX_LANES
        {
            return Err("unsupported_geometry");
        }
        let config = &plan.config_snapshot["config"];
        let rows = config["channels"].as_array();
        let vibration = config["vibration_view_channel_index"].as_u64();
        let loudness_frames = loudness_window_frames(plan.spec.sample_rate);
        let mut lanes = Vec::new();
        lanes.try_reserve_exact(plan.physical_columns.len()).map_err(|_| "memory")?;
        use jingchen_backend::develop_analysis_inputs::{managed_correction_pa_per_v, voltage_correction_pa_per_v};
        let gain_from_db = if plan.hardware.calibration.version == 2 {
            voltage_correction_pa_per_v
        } else {
            managed_correction_pa_per_v
        };
        for &source in &plan.physical_columns {
            let row = rows.and_then(|rows| rows.iter().find(|row| row["channel_index"].as_u64() == Some(u64::from(source))));
            let gain = plan.hardware.calibration.channels.get(usize::from(source))
                .filter(|channel| channel.channel_index == source && channel.trusted)
                .and_then(|channel| channel.correction_db)
                .and_then(gain_from_db);
            let weighting = row.and_then(|row| match row["spl_weighting"].as_str() {
                Some("A") => Some("A"), Some("C") => Some("C"), Some("Z") => Some("Z"), _ => None,
            });
            let time_constant = row.and_then(|row| row["spl_time_constant"].as_f64())
                .filter(|value| value.is_finite() && *value > 0.0);
            let acoustic = vibration != Some(u64::from(source));
            let spl = if !acoustic {
                None
            } else if let Some(gain_pa_per_unit) = gain {
                Some(match (weighting, time_constant) {
                    (Some(weighting), Some(time_constant)) => Ok(SplConfig { weighting, time_constant, gain_pa_per_unit }),
                    _ => Err(Unavailable::InvalidSettings),
                })
            } else {
                Some(Err(Unavailable::Uncalibrated))
            };
            let loudness = acoustic.then(|| {
                let gain_pa_per_unit = gain.ok_or(Unavailable::Uncalibrated)?;
                loudness_frames.ok_or(Unavailable::InvalidSettings)?;
                let unit = match row.and_then(|row| row.get("loudness_unit")) {
                    None | Some(Value::Null) => Some(LoudnessUnit::Sone),
                    Some(Value::String(unit)) => LoudnessUnit::parse(unit),
                    _ => None,
                }.ok_or(Unavailable::InvalidSettings)?;
                Ok(LoudnessSetup { unit, gain_pa_per_unit })
            });
            let nfft = row
                .and_then(|row| row["stft_nfft"].as_u64())
                .and_then(|value| usize::try_from(value).ok())
                .filter(|&value| value >= 256)
                .map(|value| value.min(MAX_STFT_NFFT))
                .unwrap_or(1024);
            let overlap = row
                .and_then(|row| row["stft_overlap"].as_f64())
                .filter(|value| value.is_finite() && (0.0..1.0).contains(value))
                .unwrap_or(0.5);
            let scale_enabled = row.is_some_and(|row| {
                row["stft_color_scale_enabled"].as_bool() == Some(true)
                    || row["stft_color_scale_enabled"].as_i64() == Some(1)
            });
            let color_scale_db = if scale_enabled {
                let min_db = row.and_then(|row| row["stft_color_scale_min_db"].as_f64());
                let max_db = row.and_then(|row| row["stft_color_scale_max_db"].as_f64());
                match (min_db, max_db) {
                    (Some(min), Some(max))
                        if min.is_finite()
                            && max.is_finite()
                            && (-300.0..max).contains(&min)
                            && max <= 300.0 =>
                    {
                        Some([min, max])
                    }
                    _ => None,
                }
            } else {
                None
            };
            lanes.push(LaneSetup {
                source,
                spl,
                loudness,
                stft: StftSetup {
                    nfft,
                    overlap,
                    gain_pa_per_unit: gain.filter(|v| v.is_finite() && *v != 0.0).unwrap_or(1.0),
                    color_scale_db,
                },
            });
        }
        Ok(Self { sample_rate: plan.spec.sample_rate, generation, start, lanes })
    }
}

struct Packet {
    start: u64,
    frames: u64,
    samples: Arc<[f32]>,
    at: Instant,
}

/// Per-run bounded tap. No method called by the recorder waits for a lock or
/// copies PCM. Each entry holds only an Arc to the already accepted payload.
pub(super) struct View {
    setup: OnceLock<Result<Setup, &'static str>>,
    worker_alive: OnceLock<Arc<AtomicBool>>,
    registered: AtomicBool,
    full_requested: AtomicBool,
    full_interested: AtomicBool,
    first_read_seen: AtomicBool,
    startup_until: OnceLock<Instant>,
    #[cfg(test)]
    poll_gate: OnceLock<Box<dyn Fn(PollStep) + Send + Sync>>,
    metrics_requested: AtomicBool,
    metrics_interested: AtomicBool,
    finished: AtomicBool,
    loss: AtomicU64,
    packets: Mutex<VecDeque<Packet>>,
    packet_storage_ready: bool,
    latest: Mutex<Option<Arc<Snapshot>>>,
    latest_summary: Mutex<Option<LiveSummary>>,
}

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
enum PollStep {
    BeforeSetup,
    BeforeReadPulse,
}

impl View {
    pub(super) fn new() -> Self {
        let mut packets = VecDeque::new();
        let packet_storage_ready = packets.try_reserve_exact(PACKET_SLOTS).is_ok();
        Self {
            setup: OnceLock::new(),
            worker_alive: OnceLock::new(),
            registered: AtomicBool::new(false),
            full_requested: AtomicBool::new(false),
            full_interested: AtomicBool::new(false),
            first_read_seen: AtomicBool::new(false),
            startup_until: OnceLock::new(),
            #[cfg(test)]
            poll_gate: OnceLock::new(),
            metrics_requested: AtomicBool::new(false),
            metrics_interested: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            loss: AtomicU64::new(0),
            packets: Mutex::new(packets),
            packet_storage_ready,
            latest: Mutex::new(None),
            latest_summary: Mutex::new(None),
        }
    }

    pub(super) fn configure(&self, plan: &CapturePlan, generation: u64, start: u64) {
        if self.registered.load(Ordering::Acquire) && self.setup.get().is_none() {
            let setup = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                Setup::from_plan(plan, generation, start)
            })).unwrap_or(Err("preview_panic"));
            // A worker that observes setup must also see the initial offer window.
            self.startup_until.get_or_init(|| Instant::now() + INTEREST);
            let _ = self.setup.set(setup);
        }
    }

    fn startup_active(&self, now: Instant) -> bool {
        !self.first_read_seen.load(Ordering::Acquire)
            && self.startup_until.get().is_some_and(|until| now < *until)
    }

    pub(super) fn offer(&self, block: &ProjectedBlock) {
        // The caller already owns this block. Even a preview invariant panic
        // must return it to the original capture/writer path intact.
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.offer_inner(block))).is_err() {
            self.registered.store(false, Ordering::Release);
            self.stop_offers();
        }
    }

    fn offer_inner(&self, block: &ProjectedBlock) {
        if !matches!(self.setup.get(), Some(Ok(_)))
            || !(self.startup_active(Instant::now()) || self.full_interested.load(Ordering::Acquire)
                || self.metrics_interested.load(Ordering::Relaxed))
            || self.finished.load(Ordering::Acquire)
            || !self.registered.load(Ordering::Acquire)
            || !self.worker_alive.get().is_some_and(|alive| alive.load(Ordering::Acquire))
        {
            return;
        }
        if std::mem::size_of_val(block.samples.as_ref()) > MAX_PACKET_BYTES {
            self.lost();
            return;
        }
        let packet = Packet { start: block.start_frame, frames: block.frames,
            samples: Arc::clone(&block.samples), at: Instant::now() };
        // A consumer descheduled while holding the slot lock cannot stall
        // this thread. Capacity was reserved before the capture was spawned.
        if let Ok(mut packets) = self.packets.try_lock() {
            if packets.len() < PACKET_SLOTS {
                packets.push_back(packet);
                return;
            }
        }
        self.lost();
    }

    fn take_packet(&self) -> Option<Packet> {
        self.packets.try_lock().ok()?.pop_front()
    }

    fn discard_packets(&self) -> bool {
        if let Ok(mut packets) = self.packets.try_lock() {
            packets.clear();
            true
        } else {
            false
        }
    }

    fn lost(&self) {
        // Fixed attempts: even an adversarially scheduled preview consumer
        // cannot make the recording thread spin on a statistics counter.
        let mut value = self.loss.load(Ordering::Acquire);
        for _ in 0..2 {
            if value == u64::MAX { break; }
            match self.loss.compare_exchange(value, value + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return,
                Err(actual) => value = actual,
            }
        }
        self.registered.store(false, Ordering::Release);
        self.stop_offers();
    }

    fn stop_offers(&self) {
        self.full_interested.store(false, Ordering::Release);
        self.metrics_interested.store(false, Ordering::Release);
    }

    pub(super) fn finish(&self) {
        self.finished.store(true, Ordering::Release);
        self.stop_offers();
    }

    fn available(&self) -> bool {
        self.registered.load(Ordering::Acquire)
            && self.worker_alive.get().is_some_and(|alive| alive.load(Ordering::Acquire))
            && !matches!(self.setup.get(), Some(Err(_)))
    }

    pub(super) fn read(&self, run_id: &str, config_id: i64, after: Option<u64>, active: bool) -> Value {
        if !active || self.finished.load(Ordering::Acquire) {
            return json!({"run_id":run_id,"config_id":config_id.to_string(),"phase":"ended","revision":null,"snapshot":null,"loudness":[]});
        }
        if !self.available() {
            return json!({"run_id":run_id,"config_id":config_id.to_string(),"phase":"unavailable","revision":null,"snapshot":null,"loudness":[]});
        }
        self.full_interested.store(true, Ordering::Release);
        self.full_requested.store(true, Ordering::Release);
        self.first_read_seen.store(true, Ordering::Release);
        let latest = self.latest.try_lock().ok().and_then(|value| value.clone());
        let loss = self.loss.load(Ordering::Acquire);
        let stale = latest.as_ref().is_some_and(|value| is_stale(value.loss, loss, value.at));
        let current = latest.as_deref().filter(|value| !stale && Some(value.revision) != after);
        let loudness = latest.iter()
            .flat_map(|snapshot| &snapshot.loudness)
            .map(|entry| {
                if stale && matches!(entry.reading, LoudnessReading::Measured { .. }) {
                    LoudnessEntry {
                        source_channel: entry.source_channel,
                        reading: LoudnessReading::Unavailable { reason: Unavailable::Stale },
                    }
                } else {
                    entry.clone()
                }
            })
            .collect::<Vec<_>>();
        json!({"run_id":run_id,"config_id":config_id.to_string(),"phase":"capturing",
            "measurement":"provisional_preview", "clock_verified":false,
            "revision":latest.as_ref().map(|value| value.revision.to_string()),
            "snapshot":current,"audio_stale":stale,"dropped_blocks":loss.to_string(),"loudness":loudness})
    }

    pub(super) fn read_live_summary(&self, active: bool) -> Option<Value> {
        if !active || self.finished.load(Ordering::Acquire) {
            return None;
        }
        self.metrics_interested.store(true, Ordering::Release);
        self.metrics_requested.store(true, Ordering::Release);
        if !self.available() {
            return None;
        }
        let summary = self.latest_summary.try_lock().ok()?.clone()?;
        let loss = self.loss.load(Ordering::Acquire);
        (!is_stale(summary.loss, loss, summary.at)).then(|| json!(summary))
    }
}

fn is_stale(published_loss: u64, current_loss: u64, at: Instant) -> bool {
    current_loss == u64::MAX || published_loss != current_loss || at.elapsed() > MAX_AGE
}

struct Shared {
    incoming: Mutex<VecDeque<Weak<View>>>,
    closed: AtomicBool,
    alive: Arc<AtomicBool>,
}

/// The thread owns only preview data and is never joined on the capture path.
pub(super) struct Hub { shared: Arc<Shared> }

impl Hub {
    pub(super) fn start() -> std::io::Result<Self> {
        let mut incoming = VecDeque::new();
        incoming.try_reserve_exact(MAX_RECORDINGS * 2)
            .map_err(|_| std::io::Error::other("cannot allocate preview registrations"))?;
        let shared = Arc::new(Shared { incoming: Mutex::new(incoming),
            closed: AtomicBool::new(false), alive: Arc::new(AtomicBool::new(true)) });
        let worker = Arc::clone(&shared);
        thread::Builder::new().name("develop-live-preview".into()).spawn(move || {
            #[cfg(windows)]
            unsafe {
                use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST};
                // SAFETY: this pseudo-handle belongs to the current thread.
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST);
            }
            let alive = Arc::clone(&worker.alive);
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(worker)));
            alive.store(false, Ordering::Release);
        })?;
        Ok(Self { shared })
    }

    pub(super) fn register(&self, view: &Arc<View>) {
        if view.packet_storage_ready && view.worker_alive.set(Arc::clone(&self.shared.alive)).is_ok()
            && self.shared.alive.load(Ordering::Acquire) {
            if let Ok(mut incoming) = self.shared.incoming.try_lock() {
                if incoming.len() < MAX_RECORDINGS * 2 {
                    view.registered.store(true, Ordering::Release);
                    incoming.push_back(Arc::downgrade(view));
                }
            }
        }
    }
}

impl Drop for Hub {
    fn drop(&mut self) { self.shared.closed.store(true, Ordering::Release); }
}

struct Slot {
    view: Weak<View>,
    input: Option<Rolling>,
    last_full_request: Option<Instant>,
    last_metrics_request: Option<Instant>,
    next_snapshot: Instant,
    revision: u64,
    loss: u64,
    full_dirty: bool,
    summary_dirty: bool,
}

impl Slot {
    fn new(view: Weak<View>, now: Instant) -> Self {
        Self {
            view,
            input: None,
            last_full_request: None,
            last_metrics_request: None,
            next_snapshot: now,
            revision: 0,
            loss: 0,
            full_dirty: false,
            summary_dirty: false,
        }
    }

    fn poll(&mut self, view: &View, now: Instant, dsp: &mut DspEngine) {
        #[cfg(test)]
        if let Some(gate) = view.poll_gate.get() {
            gate(PollStep::BeforeSetup);
        }
        let Some(Ok(setup)) = view.setup.get() else { return };
        // Sample startup before consuming the read pulse. A concurrent first
        // read is covered either by startup or by the pulse that renews interest.
        let startup = view.startup_active(now);
        #[cfg(test)]
        if let Some(gate) = view.poll_gate.get() {
            gate(PollStep::BeforeReadPulse);
        }
        let full_preview = update_interest(
            &view.full_requested, &view.full_interested, &mut self.last_full_request, now, startup,
        );
        let metrics = update_interest(
            &view.metrics_requested, &view.metrics_interested, &mut self.last_metrics_request, now, false,
        );
        if !full_preview {
            if let Ok(mut latest) = view.latest.try_lock() { *latest = None; }
            self.full_dirty = false;
        }
        if !full_preview && !metrics {
            view.discard_packets();
            if let Ok(mut latest) = view.latest_summary.try_lock() { *latest = None; }
            self.input = None;
            self.summary_dirty = false;
            return;
        }
        if self.input.is_none() {
            self.input = Rolling::new(setup);
        }
        let Some(input) = &mut self.input else {
            view.registered.store(false, Ordering::Release);
            return;
        };
        if !full_preview { input.pause_stft(); }
        let loss = view.loss.load(Ordering::Acquire);
        if loss != self.loss || loss == u64::MAX {
            input.reset();
            self.full_dirty = false;
            self.summary_dirty = false;
            if !view.discard_packets() || loss == u64::MAX { return; }
            self.loss = loss;
        }
        let mut changed = false;
        // A busy window cannot starve the other five windows.
        for _ in 0..PACKET_SLOTS {
            let Some(packet) = view.take_packet() else { break };
            if packet.at.elapsed() > MAX_AGE || !input.push(&packet, full_preview, Some(dsp)) {
                input.reset();
                view.lost();
                view.discard_packets();
                self.full_dirty = false;
                self.summary_dirty = false;
                return;
            }
            changed = true;
        }
        if input.at.is_some_and(|at| at.elapsed() <= MAX_AGE) {
            changed |= input.refresh_loudness(now);
        }
        self.full_dirty |= full_preview && changed;
        self.summary_dirty |= changed;
        if !(self.full_dirty || self.summary_dirty)
            || now < self.next_snapshot || view.loss.load(Ordering::Acquire) != self.loss
        {
            return;
        }
        self.next_snapshot = now + REFRESH;
        if self.summary_dirty {
            let summary = input.live_summary(self.loss);
            if let Ok(mut latest) = view.latest_summary.try_lock() {
                *latest = summary;
                self.summary_dirty = false;
            }
        }
        if self.full_dirty {
            let revision = self.revision.saturating_add(1);
            if let Some(snapshot) = input.snapshot(revision, self.loss) {
                if let Ok(mut latest) = view.latest.try_lock() {
                    *latest = Some(Arc::new(snapshot));
                    self.revision = revision;
                    self.full_dirty = false;
                }
            }
        }
    }
}

fn update_interest(
    requested: &AtomicBool,
    interested: &AtomicBool,
    last_request: &mut Option<Instant>,
    now: Instant,
    startup: bool,
) -> bool {
    if requested.swap(false, Ordering::AcqRel) {
        *last_request = Some(now);
    }
    if last_request.is_some_and(|last| now.duration_since(last) <= INTEREST) {
        interested.store(true, Ordering::Release);
    } else if !startup {
        interested.store(false, Ordering::Release);
        // Don't erase a read that arrived between the first swap and expiry.
        if requested.swap(false, Ordering::AcqRel) {
            *last_request = Some(now);
            interested.store(true, Ordering::Release);
        }
    }
    interested.load(Ordering::Acquire) || startup
}

fn run(shared: Arc<Shared>) {
    let mut slots: Vec<Slot> = Vec::new();
    let mut dsp = DspEngine::new();
    while !shared.closed.load(Ordering::Acquire) {
        slots.retain(|slot| slot.view.upgrade().is_some_and(|view| !view.finished.load(Ordering::Acquire)));
        for _ in 0..MAX_RECORDINGS * 2 {
            let Some(view) = shared.incoming.try_lock().ok().and_then(|mut incoming| incoming.pop_front()) else { break };
            if slots.len() >= MAX_RECORDINGS {
                if let Some(view) = view.upgrade() { view.registered.store(false, Ordering::Release); }
                continue;
            }
            slots.push(Slot::new(view, Instant::now()));
        }
        for slot in &mut slots {
            let Some(view) = slot.view.upgrade() else { continue };
            slot.poll(&view, Instant::now(), &mut dsp);
        }
        thread::sleep(IDLE);
    }
}

fn bin_groups(len: usize, limit: usize) -> Vec<Range<usize>> {
    let count = len.min(limit);
    (0..count).map(|index| index * len / count..(index + 1) * len / count).collect()
}

struct LiveStft {
    rate: u32,
    nfft: usize,
    hop: usize,
    gain_pa_per_unit: f64,
    color_scale_db: Option<[f64; 2]>,
    pending: Vec<f64>,
    cursor_frame: u64,
    freq_groups: Vec<Range<usize>>,
    frequencies_hz: Vec<f64>,
    times_sec: Vec<f64>,
    columns: Vec<Vec<f64>>,
    time_stride: usize,
    stride_count: usize,
    stride_acc_time: f64,
    stride_acc_col: Vec<f64>,
    window: Option<StftWindow>,
    levels_scratch: Vec<f64>,
}

impl LiveStft {
    fn new(rate: u32, setup: StftSetup) -> Option<Self> {
        let hop = (setup.nfft - (setup.nfft as f64 * setup.overlap) as usize).max(1);
        let mut times_sec = Vec::new();
        times_sec.try_reserve_exact(MAX_STFT_TIMES).ok()?;
        let mut columns = Vec::new();
        columns.try_reserve_exact(MAX_STFT_TIMES).ok()?;
        Some(Self {
            rate,
            nfft: setup.nfft,
            hop,
            gain_pa_per_unit: setup.gain_pa_per_unit,
            color_scale_db: setup.color_scale_db,
            pending: Vec::new(),
            cursor_frame: 0,
            freq_groups: Vec::new(),
            frequencies_hz: Vec::new(),
            times_sec,
            columns,
            time_stride: 1,
            stride_count: 0,
            stride_acc_time: 0.0,
            stride_acc_col: Vec::new(),
            window: None,
            levels_scratch: Vec::new(),
        })
    }

    fn reset(&mut self) {
        self.pending.clear();
        self.cursor_frame = 0;
        self.times_sec.clear();
        self.columns.clear();
        self.time_stride = 1;
        self.stride_count = 0;
        self.stride_acc_time = 0.0;
        self.stride_acc_col.clear();
    }

    fn trim_pending(&mut self) {
        if self.pending.len() > MAX_STFT_PENDING {
            let drop_frames = self.pending.len() - self.nfft;
            self.pending.drain(..drop_frames);
            self.cursor_frame += drop_frames as u64;
        }
    }

    fn push_column(&mut self, time_sec: f64, col: Vec<f64>) {
        if self.columns.len() >= MAX_STFT_TIMES {
            let pairs = self.columns.len() / 2;
            let mut compressed_times = Vec::with_capacity(pairs);
            let mut compressed_cols = Vec::with_capacity(pairs);
            for i in 0..pairs {
                compressed_times.push(self.times_sec[i * 2]);
                let merged = self.columns[i * 2]
                    .iter()
                    .zip(&self.columns[i * 2 + 1])
                    .map(|(&a, &b)| a.max(b))
                    .collect();
                compressed_cols.push(merged);
            }
            self.times_sec = compressed_times;
            self.columns = compressed_cols;
            self.time_stride = self.time_stride.saturating_mul(2);
        }
        if self.time_stride <= 1 {
            self.times_sec.push(time_sec);
            self.columns.push(col);
            return;
        }
        if self.stride_count == 0 {
            self.stride_acc_time = time_sec;
            self.stride_acc_col = col;
        } else {
            for (acc, value) in self.stride_acc_col.iter_mut().zip(&col) {
                *acc = acc.max(*value);
            }
        }
        self.stride_count += 1;
        if self.stride_count >= self.time_stride {
            self.stride_count = 0;
            self.times_sec.push(self.stride_acc_time);
            self.columns.push(std::mem::take(&mut self.stride_acc_col));
        }
    }

    fn flush(&mut self, dsp: &mut DspEngine) {
        self.trim_pending();
        if self.pending.len() < self.nfft || self.pending.iter().any(|value| !value.is_finite()) {
            return;
        }
        let mut window = self.window.take().unwrap_or_else(|| dsp.stft_window(self.nfft));
        let bins = self.nfft / 2 + 1;
        let rate = f64::from(self.rate);
        if self.freq_groups.is_empty() {
            self.freq_groups = bin_groups(bins, MAX_STFT_FREQS);
            let nfft_f = self.nfft as f64;
            self.frequencies_hz = self
                .freq_groups
                .iter()
                .map(|group| group.start as f64 * rate / nfft_f)
                .collect();
        }
        let origin_sec = self.cursor_frame as f64 / rate;
        let half_win = self.nfft as f64 / 2.0;
        let mut start = 0usize;
        let mut time_count = 0usize;
        while start + self.nfft <= self.pending.len() {
            window.levels_into(&self.pending[start..start + self.nfft], &mut self.levels_scratch);
            let mut col = Vec::with_capacity(self.freq_groups.len());
            for group in &self.freq_groups {
                let peak = self.levels_scratch[group.clone()]
                    .iter()
                    .copied()
                    .filter(|value| value.is_finite())
                    .fold(f64::NEG_INFINITY, f64::max);
                col.push(if peak.is_finite() { peak.max(-140.0) } else { -140.0 });
            }
            self.push_column(origin_sec + (start as f64 + half_win) / rate, col);
            time_count += 1;
            let Some(next) = start.checked_add(self.hop) else {
                break;
            };
            start = next;
        }
        self.window = Some(window);
        let consumed = time_count.saturating_mul(self.hop).min(self.pending.len());
        self.pending.drain(..consumed);
        self.cursor_frame += consumed as u64;
    }

    fn snapshot_value(&self) -> Option<LiveStftSnapshot> {
        if self.times_sec.is_empty() || self.frequencies_hz.is_empty() {
            return None;
        }
        let freq_count = self.frequencies_hz.len();
        let time_count = self.times_sec.len();
        let mut levels_db = vec![Vec::with_capacity(time_count); freq_count];
        for col in &self.columns {
            for (freq_idx, value) in col.iter().enumerate() {
                if let Some(row) = levels_db.get_mut(freq_idx) {
                    row.push(*value);
                }
            }
        }
        Some(LiveStftSnapshot {
            times_sec: self.times_sec.clone(),
            frequencies_hz: self.frequencies_hz.clone(),
            levels_db,
            color_scale_db: self.color_scale_db,
        })
    }
}

struct Lane {
    source: u16,
    spl: Option<Result<Monitor, Unavailable>>,
    loudness: Option<Result<LoudnessMonitor, Unavailable>>,
    stft: LiveStft,
}

struct Monitor { weighting: &'static str, detector: LiveSpl }

struct LoudnessMonitor {
    config: LoudnessSetup,
    value: Result<f64, Unavailable>,
}

struct LoudnessWindow {
    meter: LiveLoudness,
    scratch: Vec<f32>,
}

impl LoudnessWindow {
    fn new(rate: u32, frames: usize) -> Option<Self> {
        let mut scratch = Vec::new();
        scratch.try_reserve_exact(frames).ok()?;
        scratch.resize(frames, 0.0);
        Some(Self { meter: LiveLoudness::new(rate).ok()?, scratch })
    }
}

impl Lane {
    fn spl_reading(&self, end: u64) -> Option<Spl> {
        Some(match self.spl.as_ref()? {
            Err(reason) => Spl::Unavailable { reason: *reason },
            Ok(monitor) => match monitor.detector.level_db() {
                Some(level_db) => Spl::Measured { weighting: monitor.weighting, level_db, end_frame: end.to_string() },
                None => Spl::Unavailable {
                    reason: if monitor.detector.has_observation() { Unavailable::NoSignal } else { Unavailable::AwaitingSamples },
                },
            },
        })
    }

    fn loudness_reading(&self, end: Option<u64>) -> Option<LoudnessReading> {
        let reading = match self.loudness.as_ref()? {
            Err(reason) => LoudnessReading::Unavailable { reason: *reason },
            Ok(monitor) => match monitor.value {
                Err(reason) => LoudnessReading::Unavailable { reason },
                Ok(value) => LoudnessReading::Measured {
                    unit: monitor.config.unit.as_str(), value, end_frame: end?.to_string(),
                },
            },
        };
        Some(reading)
    }
}

struct Rolling {
    rate: u32,
    generation: u64,
    start: u64,
    lanes: Vec<Lane>,
    samples: VecDeque<f32>,
    capacity_frames: usize,
    wave_capacity: usize,
    loudness: Option<LoudnessWindow>,
    loudness_end_frame: Option<u64>,
    next_loudness_at: Option<Instant>,
    stft_active: bool,
    end: Option<u64>,
    at: Option<Instant>,
}

impl Rolling {
    fn new(setup: &Setup) -> Option<Self> {
        let wave_capacity = (setup.sample_rate as usize / 2).clamp(1, MAX_WAVE_FRAMES);
        let loudness_frames = loudness_window_frames(setup.sample_rate);
        let capacity_frames = wave_capacity.max(loudness_frames.unwrap_or(0));
        let loudness = loudness_frames
            .filter(|_| setup.lanes.iter().any(|lane| matches!(lane.loudness, Some(Ok(_)))))
            .and_then(|frames| LoudnessWindow::new(setup.sample_rate, frames));
        let mut samples = VecDeque::new();
        samples.try_reserve_exact(capacity_frames.checked_mul(setup.lanes.len())?).ok()?;
        let mut lanes = Vec::new();
        lanes.try_reserve_exact(setup.lanes.len()).ok()?;
        for lane in &setup.lanes {
            let spl = lane.spl.map(|spl| spl.and_then(|config| {
                LiveSpl::new(setup.sample_rate, config.weighting, config.time_constant, config.gain_pa_per_unit)
                    .map(|detector| Monitor { weighting:config.weighting, detector })
                    .map_err(|_| Unavailable::InvalidSettings)
            }));
            let loudness_monitor = lane.loudness.map(|settings| settings.and_then(|config| {
                loudness.as_ref().ok_or(Unavailable::CalculationFailed)?;
                Ok(LoudnessMonitor { config, value: Err(Unavailable::AwaitingSamples) })
            }));
            let stft = LiveStft::new(setup.sample_rate, lane.stft)?;
            lanes.push(Lane { source: lane.source, spl, loudness: loudness_monitor, stft });
        }
        Some(Self {
            rate: setup.sample_rate,
            generation: setup.generation,
            start: setup.start,
            lanes,
            samples,
            capacity_frames,
            wave_capacity,
            loudness,
            loudness_end_frame: None,
            next_loudness_at: None,
            stft_active: false,
            end: None,
            at: None,
        })
    }

    fn pause_stft(&mut self) {
        if self.stft_active {
            for lane in &mut self.lanes { lane.stft.reset(); }
            self.stft_active = false;
        }
    }

    fn reset(&mut self) {
        self.samples.clear();
        self.end = None;
        self.at = None;
        self.loudness_end_frame = None;
        self.next_loudness_at = None;
        self.pause_stft();
        for lane in &mut self.lanes {
            if let Some(Ok(monitor)) = &mut lane.spl { monitor.detector.reset(); }
            if let Some(Ok(monitor)) = &mut lane.loudness { monitor.value = Err(Unavailable::AwaitingSamples); }
        }
    }

    fn push(&mut self, packet: &Packet, full_preview: bool, dsp: Option<&mut DspEngine>) -> bool {
        let Some(frames) = usize::try_from(packet.frames).ok().filter(|frames| *frames > 0) else { return false };
        let Some(end) = packet.start.checked_add(packet.frames) else { return false };
        if packet.start < self.start || frames.checked_mul(self.lanes.len()) != Some(packet.samples.len())
            || packet.samples.iter().any(|sample| !sample.is_finite())
        { return false; }
        if self.end != Some(packet.start) { self.reset(); }
        let dsp = dsp.filter(|_| full_preview);
        if dsp.is_none() {
            self.pause_stft();
        } else if !self.stft_active {
            // No STFT samples were retained while the full preview was idle.
            // Start the next window on the original capture time axis.
            for lane in &mut self.lanes {
                lane.stft.reset();
                lane.stft.cursor_frame = packet.start - self.start;
            }
            self.stft_active = true;
        }
        for frame in packet.samples.chunks_exact(self.lanes.len()) {
            for (column, lane) in self.lanes.iter_mut().enumerate() {
                if let Some(Ok(monitor)) = &mut lane.spl { monitor.detector.push(frame[column]); }
                if self.stft_active {
                    lane.stft
                        .pending
                        .push(f64::from(frame[column]) * lane.stft.gain_pa_per_unit);
                }
            }
        }
        if let Some(dsp) = dsp {
            for lane in &mut self.lanes {
                lane.stft.flush(dsp);
            }
        }
        let retained = frames.min(self.capacity_frames);
        let remove = (self.samples.len() / self.lanes.len() + retained).saturating_sub(self.capacity_frames);
        self.samples.drain(..remove * self.lanes.len());
        self.samples.extend(&packet.samples[(frames - retained) * self.lanes.len()..]);
        self.end = Some(end);
        self.at = Some(packet.at);
        true
    }

    fn refresh_loudness(&mut self, now: Instant) -> bool {
        if self.end.is_none() || self.loudness_end_frame == self.end
            || self.next_loudness_at.is_some_and(|due| now < due)
        {
            return false;
        }
        let Some(window) = &mut self.loudness else { return false };
        let columns = self.lanes.len();
        let Some(tail) = self.samples.len().checked_sub(window.scratch.len() * columns) else { return false };
        // Reuse the same contiguous native-rate window for each interleaved lane.
        for (column, lane) in self.lanes.iter_mut().enumerate() {
            let Some(Ok(monitor)) = &mut lane.loudness else { continue };
            let source = self.samples.range(tail + column..).step_by(columns);
            for (sample, &input) in window.scratch.iter_mut().zip(source) { *sample = input; }
            monitor.value = window.meter
                .measure(&window.scratch, monitor.config.gain_pa_per_unit)
                .ok()
                .and_then(|sone| monitor.config.unit.from_sone(sone))
                .ok_or(Unavailable::CalculationFailed);
        }
        self.loudness_end_frame = self.end;
        self.next_loudness_at = Some(now + LOUDNESS_REFRESH);
        true
    }

    fn live_summary(&self, loss: u64) -> Option<LiveSummary> {
        let lane = self.lanes.iter().find(|lane| lane.spl.is_some())?;
        Some(LiveSummary {
            at: self.at?,
            loss,
            source_channel: lane.source,
            spl: lane.spl_reading(self.end?)?,
            loudness: lane.loudness_reading(self.loudness_end_frame)?,
        })
    }

    fn snapshot(&self, revision: u64, loss: u64) -> Option<Snapshot> {
        let end = self.end?;
        let at = self.at?;
        let available = self.samples.len() / self.lanes.len();
        let frames = available.min(self.wave_capacity);
        let offset = available - frames;
        let first = end.checked_sub(frames as u64)?;
        let groups = frames.min(MAX_WAVE_POINTS);
        let mut channels = Vec::new();
        channels.try_reserve_exact(self.lanes.len()).ok()?;
        for (column, lane) in self.lanes.iter().enumerate() {
            let mut waveform = Vec::new();
            waveform.try_reserve_exact(groups).ok()?;
            for group in 0..groups {
                let from = group * frames / groups;
                let to = (group + 1) * frames / groups;
                let mut min = f32::INFINITY;
                let mut max = f32::NEG_INFINITY;
                for frame in from..to {
                    let sample = self.samples[(offset + frame) * self.lanes.len() + column];
                    min = min.min(sample); max = max.max(sample);
                }
                waveform.push(WavePoint { time_sec: (first - self.start + from as u64) as f64 / f64::from(self.rate), min, max });
            }
            let spl = lane.spl_reading(end);
            let stft = lane.stft.snapshot_value();
            channels.push(Channel { source_channel:lane.source, waveform, stft, spl });
        }
        let loudness = self.lanes.iter().filter_map(|lane| {
            Some(LoudnessEntry {
                source_channel: lane.source,
                reading: lane.loudness_reading(self.loudness_end_frame)?,
            })
        }).collect();
        Some(Snapshot { revision, loss, at, sample_rate:self.rate,
            source_generation:self.generation.to_string(), source_start_frame:self.start.to_string(),
            start_frame:first.to_string(), end_frame:end.to_string(), channels, loudness })
    }
}

#[derive(Serialize)]
struct Snapshot {
    #[serde(skip)] revision: u64,
    #[serde(skip)] loss: u64,
    #[serde(skip)] at: Instant,
    sample_rate: u32,
    source_generation: String,
    source_start_frame: String,
    start_frame: String,
    end_frame: String,
    channels: Vec<Channel>,
    #[serde(skip)] loudness: Vec<LoudnessEntry>,
}

#[derive(Clone, Serialize)]
struct LiveSummary {
    #[serde(skip)] loss: u64,
    #[serde(skip)] at: Instant,
    source_channel: u16,
    spl: Spl,
    loudness: LoudnessReading,
}

#[derive(Clone, Serialize)]
struct LoudnessEntry {
    source_channel: u16,
    #[serde(flatten)] reading: LoudnessReading,
}

#[derive(Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum LoudnessReading {
    Measured { unit: &'static str, value: f64, end_frame: String },
    Unavailable { reason: Unavailable },
}

#[derive(Clone, Serialize)]
struct LiveStftSnapshot {
    times_sec: Vec<f64>,
    frequencies_hz: Vec<f64>,
    levels_db: Vec<Vec<f64>>,
    color_scale_db: Option<[f64; 2]>,
}

#[derive(Serialize)]
struct Channel { source_channel: u16, waveform: Vec<WavePoint>, stft: Option<LiveStftSnapshot>, spl: Option<Spl> }

#[derive(Serialize)]
struct WavePoint { time_sec: f64, min: f32, max: f32 }

#[derive(Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Spl {
    Measured { weighting: &'static str, level_db: f64, end_frame: String },
    Unavailable { reason: Unavailable },
}

#[cfg(test)]
mod tests {
    use super::*;
    use jingchen_backend::develop_analysis_inputs::managed_correction_pa_per_v;

    fn setup() -> Setup {
        let lanes = [(5, 94.0), (1, 0.0)].into_iter().map(|(source, correction)| {
            let gain_pa_per_unit = managed_correction_pa_per_v(correction).unwrap();
            LaneSetup {
                source,
                spl: Some(Ok(SplConfig { weighting: "Z", time_constant: 0.125, gain_pa_per_unit })),
                loudness: Some(Ok(LoudnessSetup { unit: LoudnessUnit::Sone, gain_pa_per_unit })),
                stft: StftSetup { nfft: 1024, overlap: 0.5, gain_pa_per_unit, color_scale_db: None },
            }
        }).collect();
        Setup { sample_rate: 48_000, generation: 73, start: 1000, lanes }
    }

    fn packet(start: u64, frames: usize) -> Packet {
        Packet { start, frames:frames as u64, samples:vec![1.0;frames * 2].into(), at:Instant::now() }
    }

    fn loudness_plan() -> CapturePlan {
        use crate::develop_managed_inputs::{parse_calibration_json, ManagedInputAsset, StoredEndpointDescriptor};
        use jingchen_backend::wav_store::WavSpec;

        let calibration = parse_calibration_json(
            r#"{"version":1,"channels":[{"channel_index":0,"trusted":true,"channel_calibration_revision":1,"correction_db":94.0},{"channel_index":1,"trusted":true,"channel_calibration_revision":1,"correction_db":94.0}]}"#,
            2,
        ).unwrap();
        CapturePlan {
            config_id: 5,
            filter_policy: jingchen_backend::audio::CaptureFilterPolicy::disabled(),
            hardware: ManagedInputAsset {
                hardware_id: 7,
                alias: "Test microphone".into(),
                hardware_revision: 1,
                calibration_revision: 1,
                stable_backend_uid: None,
                descriptor: StoredEndpointDescriptor {
                    device_name: "USB".into(), hostapi_name: "Windows WASAPI".into(),
                    sample_rate_hz: 48_000.0, input_channels: 2,
                },
                calibration,
                calibration_sha256: String::new(),
            },
            physical_columns: vec![1, 0],
            spec: WavSpec { sample_rate: 48_000, channels: 2, expected_frames: 48_000 },
            config_snapshot: json!({"config":{"channels":[
                {"channel_index": 0, "spl_weighting": "Z", "spl_time_constant": 0.125, "loudness_unit": "phon"},
                {"channel_index": 1, "spl_weighting": "Z", "spl_time_constant": 0.125}
            ]}}),
            calibration_snapshot: Value::Null,
            frozen_output: None,
            current_meter: Ok(None),
        }
    }

    fn tone_packet(start: u64, frames: usize) -> Packet {
        let samples = (0..frames).flat_map(|index| {
            let phase = std::f64::consts::TAU * 1000.0 * index as f64 / 48_000.0;
            let value = (std::f64::consts::SQRT_2 * phase.sin()) as f32;
            [value, value]
        }).collect::<Vec<_>>();
        Packet { start, frames: frames as u64, samples: samples.into(), at: Instant::now() }
    }

    fn ready_view(setup: Setup) -> View {
        let view = View::new();
        view.worker_alive.set(Arc::new(AtomicBool::new(true))).unwrap();
        view.registered.store(true, Ordering::Release);
        assert!(view.setup.set(Ok(setup)).is_ok());
        view
    }

    fn publish(view: &View, rolling: &Rolling, revision: u64) {
        *view.latest.lock().unwrap() = Some(Arc::new(rolling.snapshot(revision, 0).unwrap()));
        *view.latest_summary.lock().unwrap() = rolling.live_summary(0);
    }

    #[test]
    fn worker_tick_straddles_configuration_and_first_read_without_losing_early_stft() {
        use std::sync::mpsc;
        let view = Arc::new(View::new());
        view.worker_alive.set(Arc::new(AtomicBool::new(true))).unwrap();
        view.registered.store(true, Ordering::Release);
        let (entered, step) = mpsc::sync_channel(1);
        let (proceed, resume) = mpsc::channel();
        let resume = Mutex::new(resume);
        let wait = Duration::from_secs(2);
        assert!(view.poll_gate.set(Box::new(move |stage| {
            entered.send(stage).unwrap();
            resume.lock().unwrap().recv_timeout(wait).unwrap();
        })).is_ok());
        let worker_view = Arc::clone(&view);
        let worker = thread::spawn(move || {
            let now = Instant::now();
            let mut slot = Slot::new(Arc::downgrade(&worker_view), now);
            slot.poll(&worker_view, now, &mut DspEngine::new());
            assert_eq!(slot.last_full_request, Some(now));
            assert!(slot.input.is_some());
        });

        assert_eq!(step.recv_timeout(wait).unwrap(), PollStep::BeforeSetup);
        let plan = loudness_plan();
        view.configure(&plan, 73, 1000);
        let deadline = *view.startup_until.get().unwrap();
        view.configure(&plan, 74, 2000);
        assert_eq!(*view.startup_until.get().unwrap(), deadline);
        let packet = packet(1000, 4096);
        view.offer(&ProjectedBlock { start_frame: 1000, frames: packet.frames, samples: packet.samples });
        assert_eq!(view.packets.lock().unwrap().len(), 1);
        proceed.send(()).unwrap();

        assert_eq!(step.recv_timeout(wait).unwrap(), PollStep::BeforeReadPulse);
        assert!(view.read("run", 5, None, true)["snapshot"].is_null());
        assert!(!view.startup_active(Instant::now()));
        proceed.send(()).unwrap();
        worker.join().unwrap();
        assert!(!view.full_requested.load(Ordering::Acquire));
        let reply = view.read("run", 5, None, true);
        assert_eq!(reply["snapshot"]["end_frame"], "5096");
        assert!(reply["snapshot"]["channels"][0]["stft"]["times_sec"].is_array());
    }

    #[test]
    fn startup_priming_expires_without_a_reader() {
        let view = Arc::new(View::new());
        view.worker_alive.set(Arc::new(AtomicBool::new(true))).unwrap();
        view.registered.store(true, Ordering::Release);
        let mut slot = Slot::new(Arc::downgrade(&view), Instant::now());
        let mut dsp = DspEngine::new();
        view.configure(&loudness_plan(), 73, 1000);
        slot.poll(&view, Instant::now(), &mut dsp);
        assert!(slot.input.is_some());
        let deadline = *view.startup_until.get().unwrap();
        slot.poll(&view, deadline + IDLE, &mut dsp);
        assert!(slot.input.is_none());
        assert!(!view.full_interested.load(Ordering::Acquire));
        assert!(slot.last_full_request.is_none());
    }

    #[test]
    fn pre_setup_worker_does_not_consume_first_read_pulse() {
        let view = Arc::new(View::new());
        view.worker_alive.set(Arc::new(AtomicBool::new(true))).unwrap();
        view.registered.store(true, Ordering::Release);
        let mut slot = Slot::new(Arc::downgrade(&view), Instant::now());
        let mut dsp = DspEngine::new();
        view.read("run", 5, None, true);
        slot.poll(&view, Instant::now(), &mut dsp);
        assert!(view.full_requested.load(Ordering::Acquire));
        view.configure(&loudness_plan(), 73, 1000);
        slot.poll(&view, Instant::now(), &mut dsp);
        assert!(slot.last_full_request.is_some());
    }

    #[test]
    fn live_loudness_reports_calibrated_sone_and_phon_and_resets_on_a_gap() {
        let view = ready_view(Setup::from_plan(&loudness_plan(), 73, 1000).unwrap());
        let mut rolling = Rolling::new(view.setup.get().unwrap().as_ref().unwrap()).unwrap();
        assert!(rolling.push(&tone_packet(1000, 8192), false, None));
        let now = Instant::now();
        assert!(rolling.refresh_loudness(now));
        publish(&view, &rolling, 1);
        let reply = view.read("run", 5, None, true);
        let readings = reply["loudness"].as_array().expect("live loudness array");
        assert_eq!(readings.len(), 2);
        for (reading, channel, unit) in [(&readings[0], 1, "sone"), (&readings[1], 0, "phon")] {
            assert_eq!(reading["source_channel"], channel);
            assert_eq!(reading["status"], "measured");
            assert_eq!(reading["unit"], unit);
            assert_eq!(reading["end_frame"], "9192");
        }
        let sones = readings[0]["value"].as_f64().unwrap();
        assert!((sones - 43.410).abs() < 0.1, "{sones}");
        assert!((readings[1]["value"].as_f64().unwrap() - (40.0 + 10.0 * sones.log2())).abs() < 1e-10);

        assert!(rolling.push(&tone_packet(9192, 100), false, None));
        assert!(!rolling.refresh_loudness(now + LOUDNESS_REFRESH - IDLE));
        assert!(rolling.refresh_loudness(now + LOUDNESS_REFRESH));
        assert!(!rolling.refresh_loudness(now + LOUDNESS_REFRESH * 2));
        publish(&view, &rolling, 2);
        assert_eq!(view.read("run", 5, None, true)["loudness"][0]["end_frame"], "9292");

        assert!(rolling.push(&tone_packet(9500, 100), false, None));
        publish(&view, &rolling, 3);
        let reply = view.read("run", 5, None, true);
        assert_eq!(reply["loudness"][0], json!({"source_channel":1,"status":"unavailable","reason":"awaiting_samples"}));
    }

    #[test]
    fn loudness_settings_exclude_vibration_and_require_trusted_valid_config() {
        let mut plan = loudness_plan();
        plan.config_snapshot["config"]["vibration_view_channel_index"] = json!(1);
        plan.hardware.calibration.channels[0].trusted = false;
        let reading = |plan: &CapturePlan| {
            let view = ready_view(Setup::from_plan(plan, 73, 1000).unwrap());
            let mut rolling = Rolling::new(view.setup.get().unwrap().as_ref().unwrap()).unwrap();
            assert!(rolling.push(&packet(1000, 1), false, None));
            publish(&view, &rolling, 1);
            view.read("run", 5, None, true)["loudness"].clone()
        };
        assert_eq!(reading(&plan), json!([{"source_channel":0,"status":"unavailable","reason":"uncalibrated"}]));
        plan.hardware.calibration.channels[0].trusted = true;
        plan.config_snapshot["config"]["channels"][0]["loudness_unit"] = json!("unknown");
        let invalid = json!([{"source_channel":0,"status":"unavailable","reason":"invalid_settings"}]);
        assert_eq!(reading(&plan), invalid);
        plan.config_snapshot["config"]["channels"][0]["loudness_unit"] = Value::Null;
        plan.spec.sample_rate = 384_001;
        assert_eq!(reading(&plan), invalid);
    }

    #[test]
    fn waveform_uses_only_its_tail_when_the_loudness_window_is_larger() {
        let mut plan = loudness_plan();
        plan.spec.sample_rate = 192_000;
        let mut rolling = Rolling::new(&Setup::from_plan(&plan, 73, 1000).unwrap()).unwrap();
        let frames = 32_768;
        assert!(rolling.push(&packet(1000, frames), false, None));
        assert_eq!(rolling.samples.len(), frames * 2);
        let snapshot = rolling.snapshot(1, 0).unwrap();
        let first = frames - MAX_WAVE_FRAMES;
        assert_eq!(snapshot.start_frame, (1000 + first).to_string());
        assert_eq!(snapshot.channels[0].waveform[0].time_sec, first as f64 / 192_000.0);
    }

    #[test]
    fn stale_preview_downgrades_loudness_and_live_summary_requires_fresh_active_input() {
        let view = ready_view(Setup::from_plan(&loudness_plan(), 73, 1000).unwrap());
        let mut rolling = Rolling::new(view.setup.get().unwrap().as_ref().unwrap()).unwrap();
        let mut packet = tone_packet(1000, 8192);
        assert!(rolling.push(&packet, false, None));
        assert!(rolling.refresh_loudness(Instant::now()));
        publish(&view, &rolling, 1);
        assert_eq!(view.read("run", 5, Some(1), true)["loudness"][0]["status"], "measured");
        assert!(view.read_live_summary(false).is_none());
        assert!(!view.metrics_requested.load(Ordering::Acquire));
        let summary = view.read_live_summary(true).unwrap();
        assert_eq!(summary["source_channel"], 1);
        assert_eq!(summary["spl"]["status"], "measured");
        assert_eq!(summary["loudness"]["status"], "measured");
        {
            let _held = view.latest_summary.lock().unwrap();
            assert!(view.read_live_summary(true).is_none());
        }

        view.lost();
        assert!(view.read_live_summary(true).is_none());
        let dropped = view.read("run", 5, None, true);
        view.loss.store(0, Ordering::Release);
        packet.at = Instant::now() - MAX_AGE - IDLE;
        assert!(rolling.push(&packet, false, None));
        assert!(rolling.refresh_loudness(Instant::now()));
        publish(&view, &rolling, 2);
        assert!(view.read_live_summary(true).is_none());
        let expired = view.read("run", 5, None, true);
        for reply in [dropped, expired] {
            assert_eq!(reply["audio_stale"], true);
            assert!(reply["snapshot"].is_null());
            assert_eq!(reply["loudness"][0], json!({"source_channel":1,"status":"unavailable","reason":"stale"}));
        }
        assert!(rolling.push(&tone_packet(1000, 8192), false, None));
        publish(&view, &rolling, 3);
        assert!(view.read_live_summary(true).is_some());
        view.finish();
        assert!(view.read_live_summary(true).is_none());
    }

    #[test]
    fn metrics_only_rolling_does_not_buffer_stft() {
        let mut rolling = Rolling::new(&setup()).unwrap();
        for chunk in 0..(48_000 * (INTEREST.as_secs() + 1) / 2048) {
            assert!(rolling.push(&packet(1000 + chunk * 2048, 2048), true, None));
            assert!(rolling.lanes.iter().all(|lane| lane.stft.pending.is_empty()));
        }
    }

    #[test]
    fn metrics_interest_outlives_full_preview_and_stft_resumes_at_the_source_cursor() {
        let view = Arc::new(ready_view(setup()));
        let start = Instant::now() - Duration::from_secs(4);
        let mut slot = Slot::new(Arc::downgrade(&view), start);
        let mut dsp = DspEngine::new();
        let mut push = |slot: &mut Slot, start_frame, now| {
            let packet = packet(start_frame, 2048);
            view.offer(&ProjectedBlock { start_frame, frames: packet.frames, samples: packet.samples });
            slot.poll(&view, now, &mut dsp);
        };
        view.read("run", 5, None, true);
        push(&mut slot, 1000, start);
        assert_eq!(slot.input.as_ref().unwrap().lanes[0].stft.times_sec[0], 512.0 / 48_000.0);

        // Advance worker time along the PCM clock without wall-clock sleeps.
        // The status consumer keeps polling but the full preview stops polling.
        for chunk in 1..94 {
            view.read_live_summary(true);
            let offset = chunk * 2048;
            let elapsed = Duration::from_secs_f64(offset as f64 / 48_000.0);
            push(&mut slot, 1000 + offset, start + elapsed);
            if elapsed > INTEREST {
                assert!(view.latest.lock().unwrap().is_none());
                let input = slot.input.as_ref().expect("metrics keep the input running");
                assert_eq!(input.end, Some(1000 + offset + 2048));
                assert!(input.lanes.iter().all(|lane| lane.stft.pending.is_empty() && lane.stft.times_sec.is_empty()));
            }
        }
        let active = view.read_live_summary(true).unwrap();
        assert_eq!(active["source_channel"], 5);
        assert_eq!(active["spl"]["status"], "measured");
        assert_eq!(active["loudness"]["status"], "measured");

        let resume_offset = 94 * 2048;
        view.read("run", 5, None, true);
        let resumed = start + Duration::from_secs(4) + REFRESH;
        push(&mut slot, 1000 + resume_offset, resumed);
        let reply = view.read("run", 5, None, true);
        let times = reply["snapshot"]["channels"][0]["stft"]["times_sec"].as_array().unwrap();
        assert!((times[0].as_f64().unwrap() - (resume_offset as f64 + 512.0) / 48_000.0).abs() < 1e-12);
        let input = slot.input.as_ref().unwrap();
        assert!(input.lanes.iter().all(|lane| lane.stft.pending.len() < lane.stft.nfft));
        assert_eq!(view.loss.load(Ordering::Acquire), 0);

        slot.poll(&view, resumed + IDLE, &mut dsp);
        slot.poll(&view, resumed + INTEREST + IDLE * 2, &mut dsp);
        assert!(slot.input.is_none());
        assert!(view.latest.lock().unwrap().is_none());
        assert!(view.latest_summary.lock().unwrap().is_none());
    }

    #[test]
    fn capture_snapshot_omits_live_metrics_after_the_job_worker_finishes() {
        use super::super::{CaptureTrigger, Control, Job};
        let control = Arc::new(Control::new(Arc::new(AtomicBool::new(false))));
        let view = &control.preview;
        view.worker_alive.set(Arc::new(AtomicBool::new(true))).unwrap();
        view.registered.store(true, Ordering::Release);
        view.configure(&loudness_plan(), 73, 1000);
        let mut rolling = Rolling::new(view.setup.get().unwrap().as_ref().unwrap()).unwrap();
        assert!(rolling.push(&tone_packet(1000, 8192), false, None));
        assert!(rolling.refresh_loudness(Instant::now()));
        publish(view, &rolling, 1);

        let (release, resume) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || { let _ = resume.recv(); });
        let job = Job { session:1, config_id:5, trigger:CaptureTrigger::Manual, run_id:"run".into(), control, worker };
        for phase in ["preparing", "capturing", "saving"] {
            job.control.update(|status| status.phase = phase);
            let active = job.snapshot().unwrap();
            assert_eq!(active["live_metrics"]["source_channel"], 1);
            assert_eq!(active["live_metrics"]["spl"]["status"], "measured");
            assert_eq!(active["live_metrics"]["loudness"]["status"], "measured");
        }
        job.control.update(|status| status.phase = "commit_pending");
        assert!(job.snapshot().unwrap().get("live_metrics").is_none());
        job.control.update(|status| status.phase = "saving");
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !job.worker.is_finished() {
            assert!(Instant::now() < deadline, "worker did not finish");
            thread::yield_now();
        }
        assert!(job.snapshot().unwrap().get("live_metrics").is_none());
        job.worker.join().unwrap();
    }

    #[test]
    fn calibrated_levels_and_physical_channels_are_frozen() {
        let mut rolling = Rolling::new(&setup()).unwrap();
        let mut dsp = DspEngine::new();
        assert!(rolling.push(&packet(1000, 2400), true, Some(&mut dsp)));
        let snapshot = rolling.snapshot(1, 0).unwrap();
        assert_eq!((snapshot.source_generation.as_str(), snapshot.source_start_frame.as_str()), ("73", "1000"));
        assert_eq!((snapshot.channels[0].source_channel, snapshot.channels[1].source_channel), (5, 1));
        assert_eq!(snapshot.channels[0].waveform.len(), MAX_WAVE_POINTS);
        assert_eq!(snapshot.channels[0].waveform[0].time_sec, 0.0);
        let stft = snapshot.channels[0].stft.as_ref().expect("cumulative live stft");
        let freqs = stft.frequencies_hz.len();
        let times = stft.times_sec.len();
        assert!(freqs > 0 && freqs <= MAX_STFT_FREQS);
        assert!(times > 0);
        assert_eq!(stft.levels_db.len(), freqs);
        assert_eq!(stft.levels_db[0].len(), times);
        for (index, expected) in [(0, 94.0), (1, 0.0)] {
            match snapshot.channels[index].spl.as_ref().unwrap() {
                Spl::Measured { weighting, level_db, .. } => {
                    assert_eq!(*weighting, "Z");
                    assert!((level_db - expected).abs() < 1e-8, "{level_db} vs {expected}");
                }
                _ => panic!("expected calibrated SPL"),
            }
        }
    }

    #[test]
    fn a_gap_discards_old_waveform_and_resets_the_spl_detector() {
        let mut rolling = Rolling::new(&setup()).unwrap();
        assert!(rolling.push(&packet(1000, 2400), false, None));
        assert!(rolling.push(&packet(3600, 100), false, None));
        let snapshot = rolling.snapshot(2, 0).unwrap();
        assert_eq!(snapshot.start_frame, "3600");
        assert_eq!(snapshot.end_frame, "3700");
        assert!(matches!(snapshot.channels[0].spl, Some(Spl::Unavailable { reason: Unavailable::AwaitingSamples })));
    }

    #[test]
    fn full_queue_drops_only_preview_and_invalidates_the_old_view() {
        let view = View::new();
        view.worker_alive.set(Arc::new(AtomicBool::new(true))).unwrap();
        view.registered.store(true, Ordering::Release);
        view.full_interested.store(true, Ordering::Release);
        assert!(view.setup.set(Ok(setup())).is_ok());
        let source: Arc<[f32]> = Arc::from([1.0, -0.0]);
        let block = ProjectedBlock { start_frame:1000, frames:1, samples:Arc::clone(&source) };
        for _ in 0..PACKET_SLOTS + 1 { view.offer(&block); }
        assert_eq!(view.packets.lock().unwrap().len(), PACKET_SLOTS);
        assert_eq!(view.loss.load(Ordering::Acquire), 1);
        assert_eq!(source[0].to_bits(), 1.0_f32.to_bits());
        assert_eq!(source[1].to_bits(), (-0.0_f32).to_bits());
        let mut rolling = Rolling::new(view.setup.get().unwrap().as_ref().unwrap()).unwrap();
        assert!(rolling.push(&packet(1000, 2400), false, None));
        *view.latest.lock().unwrap() = Some(Arc::new(rolling.snapshot(1, 0).unwrap()));
        let reply = view.read("original-run", 5, None, true);
        assert_eq!(reply["run_id"], "original-run");
        assert_eq!(reply["audio_stale"], true);
        assert!(reply["snapshot"].is_null());
    }

    #[test]
    fn a_descheduled_preview_consumer_cannot_block_the_capture_producer() {
        let view = View::new();
        view.worker_alive.set(Arc::new(AtomicBool::new(true))).unwrap();
        view.registered.store(true, Ordering::Release);
        view.full_interested.store(true, Ordering::Release);
        assert!(view.setup.set(Ok(setup())).is_ok());
        let block = ProjectedBlock { start_frame:1000, frames:1, samples:Arc::from([1.0, -0.0]) };
        // Same-thread re-entry would deadlock if the producer waited.
        let held = view.packets.lock().unwrap();
        view.offer(&block);
        assert!(held.is_empty());
        assert_eq!(view.loss.load(Ordering::Acquire), 1);
        assert_eq!(block.samples[1].to_bits(), (-0.0_f32).to_bits());
    }

    #[test]
    fn a_busy_registration_does_not_delay_capture_admission() {
        let hub = Hub::start().unwrap();
        let held = hub.shared.incoming.lock().unwrap();
        let view = Arc::new(View::new());
        hub.register(&view);
        assert!(held.is_empty());
        assert!(!view.registered.load(Ordering::Acquire));
    }

    #[test]
    fn independent_runs_publish_without_waiting_for_the_display_lock() {
        let hub = Hub::start().unwrap();
        let first = Arc::new(View::new());
        let second = Arc::new(View::new());
        hub.register(&first);
        hub.register(&second);
        assert!(first.setup.set(Ok(setup())).is_ok());
        let mut second_setup = setup();
        second_setup.generation = 74;
        second_setup.start = 9000;
        assert!(second.setup.set(Ok(second_setup)).is_ok());
        first.read("run-a", 5, None, true);
        second.read("run-b", 6, None, true);
        let one = ProjectedBlock { start_frame:1000, frames:2400, samples:vec![1.0;4800].into() };
        let two = ProjectedBlock { start_frame:9000, frames:2400, samples:vec![0.5;4800].into() };
        {
            let _held = first.latest.lock().unwrap();
            first.offer(&one);
            second.offer(&two);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        let (a, b) = loop {
            let a = first.read("run-a", 5, None, true);
            let b = second.read("run-b", 6, None, true);
            if a["snapshot"].is_object() && b["snapshot"].is_object() { break (a,b); }
            assert!(Instant::now() < deadline, "preview worker did not publish both runs");
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(a["snapshot"]["source_generation"], "73");
        assert_eq!(a["snapshot"]["start_frame"], "1000");
        assert_eq!(b["snapshot"]["source_generation"], "74");
        assert_eq!(b["snapshot"]["start_frame"], "9000");
        assert!((a["snapshot"]["channels"][0]["spl"]["level_db"].as_f64().unwrap() - 94.0).abs() < 1e-8);
        assert!((b["snapshot"]["channels"][0]["spl"]["level_db"].as_f64().unwrap() - (94.0 - 20.0 * 2.0_f64.log10())).abs() < 1e-8);
    }

    #[test]
    fn v2_preview_uses_extended_calibration_and_preserves_voltage_peaks() {
        let mut plan = loudness_plan();
        plan.hardware.calibration.channels[1].correction_db = Some(520.0);
        plan.hardware.calibration.version = 1;
        assert!(Setup::from_plan(&plan, 73, 1000).unwrap().lanes[0].spl.as_ref().unwrap().is_err());
        plan.hardware.calibration.version = 2;
        let setup = Setup::from_plan(&plan, 73, 1000).unwrap();
        let gain = setup.lanes[0].spl.as_ref().unwrap().as_ref().ok().unwrap().gain_pa_per_unit;
        assert_eq!(gain, jingchen_backend::develop_analysis_inputs::voltage_correction_pa_per_v(520.0).unwrap());
        let mut rolling = Rolling::new(&setup).unwrap();
        let packet = Packet { start:1000, frames:2, samples:Arc::from([3.0, 0.0, -2.5, 0.0]), at: Instant::now() };
        assert!(rolling.push(&packet, true, None));
        let snapshot = rolling.snapshot(1, 0).unwrap();
        assert_eq!(snapshot.channels[0].waveform[0].max, 3.0);
        assert_eq!(snapshot.channels[0].waveform[1].min, -2.5);
    }

    #[test]
    fn live_stft_matches_offline_with_calibration_and_defaults_to_unity() {
        let mut plan = loudness_plan();
        plan.hardware.calibration.channels[1].correction_db = Some(114.0);
        plan.hardware.calibration.channels[0].trusted = false;
        let setup = Setup::from_plan(&plan, 73, 1000).unwrap();
        let mut rolling = Rolling::new(&setup).unwrap();
        let packet = tone_packet(1000, 2048);
        let mut dsp = DspEngine::new();
        assert!(rolling.push(&packet, true, Some(&mut dsp)));
        let snapshot = rolling.snapshot(1, 0).unwrap();
        let gain = managed_correction_pa_per_v(114.0).unwrap();
        for (column, expected_gain) in [(0, gain), (1, 1.0)] {
            let live = snapshot.channels[column].stft.as_ref().unwrap();
            let stft = setup.lanes[column].stft;
            let samples = packet
                .samples
                .chunks_exact(2)
                .map(|frame| f64::from(frame[column]) * expected_gain)
                .collect::<Vec<_>>();
            let offline = dsp
                .stft(&samples, f64::from(setup.sample_rate), stft.nfft, stft.overlap)
                .unwrap();
            assert_eq!(live.times_sec, offline.times);
            let groups = bin_groups(offline.levels_db.len(), MAX_STFT_FREQS);
            assert_eq!(live.levels_db.len(), groups.len());
            for (levels, group) in live.levels_db.iter().zip(groups) {
                assert_eq!(levels.len(), offline.times.len());
                for (time, &actual) in levels.iter().enumerate() {
                    let expected = offline.levels_db[group.clone()]
                        .iter()
                        .map(|row| row[time])
                        .fold(-140.0, f64::max);
                    assert!((actual - expected).abs() < 1e-8, "lane {column}: {actual} vs {expected} dB");
                }
            }
        }
        let peak = |column: usize| {
            snapshot.channels[column]
                .stft.as_ref().unwrap()
                .levels_db.iter()
                .map(|level| level[0])
                .fold(f64::NEG_INFINITY, f64::max)
        };
        assert!((peak(0) - peak(1) - 20.0 * gain.log10()).abs() < 1e-8);
    }

    #[test]
    fn cumulative_live_stft_grows_across_packets_and_bounds_long_streams() {
        let mut rolling = Rolling::new(&setup()).unwrap();
        let mut dsp = DspEngine::new();
        rolling.push(&packet(1000, 2048), true, Some(&mut dsp));
        let first_len = rolling.snapshot(1, 0).unwrap().channels[0].stft.as_ref().unwrap().times_sec.len();
        rolling.push(&packet(3048, 2048), true, Some(&mut dsp));
        let second = rolling.snapshot(2, 0).unwrap().channels[0].stft.clone().unwrap();
        let second_len = second.times_sec.len();
        assert!(second_len > first_len);
        assert!(second.times_sec[0] >= 0.0);

        // Push > 500 hops to verify time-stride compression keeps time columns bounded.
        for chunk in 0..140 {
            rolling.push(&packet(5096 + chunk * 2048, 2048), true, Some(&mut dsp));
        }
        let bounded = rolling.snapshot(3, 0).unwrap().channels[0].stft.clone().unwrap();
        let times = &bounded.times_sec;
        assert!(times.len() <= MAX_STFT_TIMES);
        assert!(*times.last().unwrap() > 4.0);
    }
}
