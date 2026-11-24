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
const REFRESH: Duration = Duration::from_millis(125);
const INTEREST: Duration = Duration::from_secs(2);
const MAX_AGE: Duration = Duration::from_millis(750);
const IDLE: Duration = Duration::from_millis(8);

#[derive(Clone, Copy)]
enum Unavailable {
    Uncalibrated,
    InvalidSettings,
}

#[derive(Clone, Copy)]
struct SplConfig {
    weighting: &'static str,
    time_constant: f64,
    gain_pa_per_unit: f64,
}

#[derive(Clone, Copy)]
struct StftSetup {
    nfft: usize,
    overlap: f64,
    color_scale_db: Option<[f64; 2]>,
}

struct LaneSetup {
    source: u16,
    // None is a vibration lane, not an acoustic pressure reading.
    spl: Option<Result<SplConfig, Unavailable>>,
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
        let mut lanes = Vec::new();
        lanes.try_reserve_exact(plan.physical_columns.len()).map_err(|_| "memory")?;
        for &source in &plan.physical_columns {
            let row = rows.and_then(|rows| rows.iter().find(|row| row["channel_index"].as_u64() == Some(u64::from(source))));
            let gain = plan.hardware.calibration.channels.get(usize::from(source))
                .filter(|channel| channel.channel_index == source && channel.trusted)
                .and_then(|channel| channel.correction_db)
                .and_then(jingchen_backend::develop_analysis_inputs::managed_correction_pa_per_v);
            let weighting = row.and_then(|row| match row["spl_weighting"].as_str() {
                Some("A") => Some("A"), Some("C") => Some("C"), Some("Z") => Some("Z"), _ => None,
            });
            let time_constant = row.and_then(|row| row["spl_time_constant"].as_f64())
                .filter(|value| value.is_finite() && *value > 0.0);
            let spl = if vibration == Some(u64::from(source)) {
                None
            } else if let Some(gain_pa_per_unit) = gain {
                Some(match (weighting, time_constant) {
                    (Some(weighting), Some(time_constant)) => Ok(SplConfig { weighting, time_constant, gain_pa_per_unit }),
                    _ => Err(Unavailable::InvalidSettings),
                })
            } else {
                Some(Err(Unavailable::Uncalibrated))
            };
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
                stft: StftSetup {
                    nfft,
                    overlap,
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
    interested: AtomicBool,
    requested: AtomicBool,
    finished: AtomicBool,
    loss: AtomicU64,
    packets: Mutex<VecDeque<Packet>>,
    packet_storage_ready: bool,
    latest: Mutex<Option<Arc<Snapshot>>>,
}

impl View {
    pub(super) fn new() -> Self {
        let mut packets = VecDeque::new();
        let packet_storage_ready = packets.try_reserve_exact(PACKET_SLOTS).is_ok();
        Self { setup: OnceLock::new(), worker_alive: OnceLock::new(), registered: AtomicBool::new(false),
            interested: AtomicBool::new(false), requested: AtomicBool::new(false),
            finished: AtomicBool::new(false), loss: AtomicU64::new(0),
            packets: Mutex::new(packets), packet_storage_ready, latest: Mutex::new(None) }
    }

    pub(super) fn configure(&self, plan: &CapturePlan, generation: u64, start: u64) {
        if self.registered.load(Ordering::Acquire) {
            let setup = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                Setup::from_plan(plan, generation, start)
            })).unwrap_or(Err("preview_panic"));
            let _ = self.setup.set(setup);
        }
    }

    pub(super) fn offer(&self, block: &ProjectedBlock) {
        // The caller already owns this block. Even a preview invariant panic
        // must return it to the original capture/writer path intact.
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.offer_inner(block))).is_err() {
            self.registered.store(false, Ordering::Release);
            self.interested.store(false, Ordering::Release);
        }
    }

    fn offer_inner(&self, block: &ProjectedBlock) {
        if !self.interested.load(Ordering::Relaxed) || self.finished.load(Ordering::Acquire)
            || !self.registered.load(Ordering::Acquire)
            || !self.worker_alive.get().is_some_and(|alive| alive.load(Ordering::Acquire))
            || !matches!(self.setup.get(), Some(Ok(_)))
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
        self.interested.store(false, Ordering::Release);
    }

    pub(super) fn finish(&self) {
        self.finished.store(true, Ordering::Release);
        self.interested.store(false, Ordering::Release);
    }

    pub(super) fn read(&self, run_id: &str, config_id: i64, after: Option<u64>, active: bool) -> Value {
        if !active || self.finished.load(Ordering::Acquire) {
            return json!({"run_id":run_id,"config_id":config_id.to_string(),"phase":"ended","revision":null,"snapshot":null});
        }
        if !self.registered.load(Ordering::Acquire)
            || !self.worker_alive.get().is_some_and(|alive| alive.load(Ordering::Acquire))
            || matches!(self.setup.get(), Some(Err(_))) {
            return json!({"run_id":run_id,"config_id":config_id.to_string(),"phase":"unavailable","revision":null,"snapshot":null});
        }
        self.interested.store(true, Ordering::Release);
        self.requested.store(true, Ordering::Release);
        let latest = self.latest.try_lock().ok().and_then(|value| value.clone());
        let loss = self.loss.load(Ordering::Acquire);
        let stale = latest.as_ref().is_some_and(|value| {
            loss == u64::MAX || value.loss != loss || value.at.elapsed() > MAX_AGE
        });
        let current = latest.as_deref().filter(|value| !stale && Some(value.revision) != after);
        json!({"run_id":run_id,"config_id":config_id.to_string(),"phase":"capturing",
            "measurement":"provisional_preview", "clock_verified":false,
            "revision":latest.as_ref().map(|value| value.revision.to_string()),
            "snapshot":current,"audio_stale":stale,"dropped_blocks":loss.to_string()})
    }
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
    last_request: Instant,
    next_snapshot: Instant,
    revision: u64,
    loss: u64,
    dirty: bool,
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
            slots.push(Slot { view, input: None, last_request: Instant::now(),
                next_snapshot: Instant::now(), revision: 0, loss: 0, dirty: false });
        }
        for slot in &mut slots {
            let Some(view) = slot.view.upgrade() else { continue };
            let now = Instant::now();
            if view.requested.swap(false, Ordering::AcqRel) {
                slot.last_request = now;
                view.interested.store(true, Ordering::Release);
            }
            if now.duration_since(slot.last_request) > INTEREST {
                view.interested.store(false, Ordering::Release);
                view.discard_packets();
                slot.input = None;
                slot.dirty = false;
                continue;
            }
            if !view.interested.load(Ordering::Acquire) { continue; }
            let Some(Ok(setup)) = view.setup.get() else { continue };
            if slot.input.is_none() {
                match Rolling::new(setup) {
                    Some(input) => slot.input = Some(input),
                    None => { view.registered.store(false, Ordering::Release); continue; }
                }
            }
            let input = slot.input.as_mut().expect("initialized above");
            let loss = view.loss.load(Ordering::Acquire);
            if loss == u64::MAX {
                input.reset();
                view.discard_packets();
                slot.dirty = false;
                continue;
            }
            if loss != slot.loss {
                input.reset();
                slot.dirty = false;
                if !view.discard_packets() { continue; }
                slot.loss = loss;
            }
            let mut changed = false;
            // A busy window cannot starve the other five windows.
            for _ in 0..PACKET_SLOTS {
                let Some(packet) = view.take_packet() else { break };
                if packet.at.elapsed() > MAX_AGE || !input.push(&packet, Some(&mut dsp)) {
                    input.reset();
                    view.lost();
                    view.discard_packets();
                    slot.dirty = false;
                    changed = false;
                    break;
                }
                changed = true;
            }
            slot.dirty |= changed;
            if slot.dirty && now >= slot.next_snapshot && view.loss.load(Ordering::Acquire) == slot.loss {
                let revision = slot.revision.saturating_add(1);
                if let Some(snapshot) = input.snapshot(revision, slot.loss) {
                    if let Ok(mut latest) = view.latest.try_lock() {
                        *latest = Some(Arc::new(snapshot));
                        slot.revision = revision;
                        slot.dirty = false;
                        slot.next_snapshot = now + REFRESH;
                    }
                }
            }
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

struct Lane { source: u16, spl: Option<Result<Monitor, Unavailable>>, stft: LiveStft }
struct Monitor { weighting: &'static str, detector: LiveSpl }

struct Rolling {
    rate: u32,
    generation: u64,
    start: u64,
    lanes: Vec<Lane>,
    samples: VecDeque<f32>,
    capacity_frames: usize,
    end: Option<u64>,
    at: Option<Instant>,
}

impl Rolling {
    fn new(setup: &Setup) -> Option<Self> {
        let capacity_frames = (setup.sample_rate as usize / 2).clamp(1, MAX_WAVE_FRAMES);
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
            let stft = LiveStft::new(setup.sample_rate, lane.stft)?;
            lanes.push(Lane { source:lane.source, spl, stft });
        }
        Some(Self { rate:setup.sample_rate, generation:setup.generation, start:setup.start,
            lanes, samples, capacity_frames, end:None, at:None })
    }

    fn reset(&mut self) {
        self.samples.clear();
        self.end = None;
        self.at = None;
        for lane in &mut self.lanes {
            if let Some(Ok(monitor)) = &mut lane.spl { monitor.detector.reset(); }
            lane.stft.reset();
        }
    }

    fn push(&mut self, packet: &Packet, mut dsp: Option<&mut DspEngine>) -> bool {
        let Some(frames) = usize::try_from(packet.frames).ok().filter(|frames| *frames > 0) else { return false };
        let Some(end) = packet.start.checked_add(packet.frames) else { return false };
        if packet.start < self.start || frames.checked_mul(self.lanes.len()) != Some(packet.samples.len())
            || packet.samples.iter().any(|sample| !sample.is_finite())
        { return false; }
        if self.end != Some(packet.start) {
            self.reset();
            for lane in &mut self.lanes {
                lane.stft.cursor_frame = packet.start - self.start;
            }
        }
        for frame in packet.samples.chunks_exact(self.lanes.len()) {
            for (column, lane) in self.lanes.iter_mut().enumerate() {
                if let Some(Ok(monitor)) = &mut lane.spl { monitor.detector.push(frame[column]); }
                lane.stft.pending.push(f64::from(frame[column]));
            }
        }
        if let Some(dsp) = dsp.as_deref_mut() {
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

    fn snapshot(&self, revision: u64, loss: u64) -> Option<Snapshot> {
        let end = self.end?;
        let at = self.at?;
        let frames = self.samples.len() / self.lanes.len();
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
                    let sample = self.samples[frame * self.lanes.len() + column];
                    min = min.min(sample); max = max.max(sample);
                }
                waveform.push(WavePoint { time_sec: (first - self.start + from as u64) as f64 / f64::from(self.rate), min, max });
            }
            let spl = lane.spl.as_ref().map(|spl| match spl {
                Err(Unavailable::Uncalibrated) => Spl::Unavailable { reason:"uncalibrated" },
                Err(Unavailable::InvalidSettings) => Spl::Unavailable { reason:"invalid_settings" },
                Ok(monitor) => match monitor.detector.level_db() {
                    Some(level_db) => Spl::Measured { weighting:monitor.weighting, level_db, end_frame:end.to_string() },
                    None => Spl::Unavailable { reason:if monitor.detector.has_observation() { "no_signal" } else { "awaiting_samples" } },
                },
            });
            let stft = lane.stft.snapshot_value();
            channels.push(Channel { source_channel:lane.source, waveform, stft, spl });
        }
        Some(Snapshot { revision, loss, at, sample_rate:self.rate,
            source_generation:self.generation.to_string(), source_start_frame:self.start.to_string(),
            start_frame:first.to_string(), end_frame:end.to_string(), channels })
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

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Spl {
    Measured { weighting: &'static str, level_db: f64, end_frame: String },
    Unavailable { reason: &'static str },
}

#[cfg(test)]
mod tests {
    use super::*;
    use jingchen_backend::develop_analysis_inputs::managed_correction_pa_per_v;

    fn setup() -> Setup {
        let stft = StftSetup { nfft: 1024, overlap: 0.5, color_scale_db: None };
        Setup { sample_rate:48_000, generation:73, start:1000, lanes:vec![
            LaneSetup { source:5, spl:Some(Ok(SplConfig { weighting:"Z", time_constant:0.125,
                gain_pa_per_unit:managed_correction_pa_per_v(94.0).unwrap() })), stft },
            LaneSetup { source:1, spl:Some(Ok(SplConfig { weighting:"Z", time_constant:0.125,
                gain_pa_per_unit:managed_correction_pa_per_v(0.0).unwrap() })), stft },
        ] }
    }

    fn packet(start: u64, frames: usize) -> Packet {
        Packet { start, frames:frames as u64, samples:vec![1.0;frames * 2].into(), at:Instant::now() }
    }

    #[test]
    fn calibrated_levels_and_physical_channels_are_frozen() {
        let mut rolling = Rolling::new(&setup()).unwrap();
        let mut dsp = DspEngine::new();
        assert!(rolling.push(&packet(1000, 2400), Some(&mut dsp)));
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
        assert!(rolling.push(&packet(1000, 2400), None));
        assert!(rolling.push(&packet(3600, 100), None));
        let snapshot = rolling.snapshot(2, 0).unwrap();
        assert_eq!(snapshot.start_frame, "3600");
        assert_eq!(snapshot.end_frame, "3700");
        assert!(matches!(snapshot.channels[0].spl, Some(Spl::Unavailable { reason:"awaiting_samples" })));
    }

    #[test]
    fn full_queue_drops_only_preview_and_invalidates_the_old_view() {
        let view = View::new();
        view.worker_alive.set(Arc::new(AtomicBool::new(true))).unwrap();
        view.registered.store(true, Ordering::Release);
        view.interested.store(true, Ordering::Release);
        assert!(view.setup.set(Ok(setup())).is_ok());
        let source: Arc<[f32]> = Arc::from([1.0, -0.0]);
        let block = ProjectedBlock { start_frame:1000, frames:1, samples:Arc::clone(&source) };
        for _ in 0..PACKET_SLOTS + 1 { view.offer(&block); }
        assert_eq!(view.packets.lock().unwrap().len(), PACKET_SLOTS);
        assert_eq!(view.loss.load(Ordering::Acquire), 1);
        assert_eq!(source[0].to_bits(), 1.0_f32.to_bits());
        assert_eq!(source[1].to_bits(), (-0.0_f32).to_bits());
        let mut rolling = Rolling::new(view.setup.get().unwrap().as_ref().unwrap()).unwrap();
        assert!(rolling.push(&packet(1000, 2400), None));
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
        view.interested.store(true, Ordering::Release);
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
    fn cumulative_live_stft_grows_across_packets_and_bounds_long_streams() {
        let mut rolling = Rolling::new(&setup()).unwrap();
        let mut dsp = DspEngine::new();
        rolling.push(&packet(1000, 2048), Some(&mut dsp));
        let first_len = rolling.snapshot(1, 0).unwrap().channels[0].stft.as_ref().unwrap().times_sec.len();
        rolling.push(&packet(3048, 2048), Some(&mut dsp));
        let second = rolling.snapshot(2, 0).unwrap().channels[0].stft.clone().unwrap();
        let second_len = second.times_sec.len();
        assert!(second_len > first_len);
        assert!(second.times_sec[0] >= 0.0);

        // Push > 500 hops to verify time-stride compression keeps time columns bounded.
        for chunk in 0..140 {
            rolling.push(&packet(5096 + chunk * 2048, 2048), Some(&mut dsp));
        }
        let bounded = rolling.snapshot(3, 0).unwrap().channels[0].stft.clone().unwrap();
        let times = &bounded.times_sec;
        assert!(times.len() <= MAX_STFT_TIMES);
        assert!(*times.last().unwrap() > 4.0);
    }
}
