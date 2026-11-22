//! Device-independent, bounded playback buffering for a future output worker.
//!
//! This module opens no device, reads no files and performs no IPC. Construct
//! the preallocated pool away from real-time threads. The sole producer fills
//! blocks on a worker; the sole consumer's `fill` is suitable for an output
//! callback and performs no allocation, deallocation, blocking, disk I/O or
//! logging. A bounded process registry retains each pool until every handle
//! exits, then releases it on a non-real-time cleanup thread. A caller must
//! coordinate playback with capture/storage before use.
//!
//! Copied samples are not proof that an audio backend accepted or played them.
//! Only a trusted, non-IPC adapter may acknowledge actual submitted and consumed
//! frame watermarks. Finalization additionally requires both producer and
//! callback to have exited, with all faults/cancellation processed. This API
//! cannot itself prove physical sound was emitted by a device.

use crossbeam_queue::ArrayQueue;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
    Arc, Condvar, Mutex, MutexGuard, OnceLock,
};
use std::time::Duration;

pub const MAX_POOL_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_BLOCK_SAMPLES: usize = 16 * 1024;
pub const MAX_CALLBACK_SAMPLES: usize = 256 * 1024;
/// Upper bound for conservatively accounted pool allocations across players.
pub const MAX_PROCESS_POOL_BYTES: usize = 64 * 1024 * 1024;
const MAX_CHANNELS: usize = 256;
const MAX_SLOTS: usize = 64;
const MAX_RETAINED_POOLS: usize = 256;

const PRIMING: u8 = 0;
const PLAYING: u8 = 1;
const DRAINING: u8 = 2;
const STOPPING: u8 = 3;
const FINISHED: u8 = 4;
const CANCELLED: u8 = 5;
const FAILED: u8 = 6;
const REPORTER_ACTIVE: u8 = 0x80;
const PHASE_MASK: u8 = 0x7f;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackFault {
    InvalidInput = 1,
    NonFiniteSample = 2,
    FrameOrder = 3,
    Underrun = 4,
    InvalidCallbackBuffer = 5,
    PoolInvariant = 6,
    SourceError = 7,
    DeviceError = 8,
    ProducerExited = 9,
    ConsumerExited = 10,
    InvalidProgress = 11,
    DeviceReporterExited = 12,
}
impl PlaybackFault {
    fn from_code(value: u8) -> Option<Self> {
        Some(match value {
            1 => Self::InvalidInput,
            2 => Self::NonFiniteSample,
            3 => Self::FrameOrder,
            4 => Self::Underrun,
            5 => Self::InvalidCallbackBuffer,
            6 => Self::PoolInvariant,
            7 => Self::SourceError,
            8 => Self::DeviceError,
            9 => Self::ProducerExited,
            10 => Self::ConsumerExited,
            11 => Self::InvalidProgress,
            12 => Self::DeviceReporterExited,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackError {
    InvalidSpec,
    ResourceLimit,
    AllocationFailed,
    CleanupUnavailable,
    WouldBlock,
    NotPrimed,
    MissingErrorReporter,
    NotQuiescent,
    Incomplete,
    Stopped,
    AlreadyTerminal,
    Fault(PlaybackFault),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackPhase {
    Priming,
    Playing,
    Draining,
    Stopping,
    Finished,
    Cancelled,
    Failed(PlaybackFault),
}

#[derive(Debug, Clone, Copy)]
pub struct PlaybackSpec {
    pub channels: usize,
    pub expected_frames: u64,
    pub block_frames: usize,
    pub slots: usize,
    pub prefill_frames: usize,
    /// Output adapter must guarantee that each callback stays within this.
    pub max_callback_frames: usize,
}

struct Block {
    samples: Vec<f32>,
    start: u64,
    frames: usize,
}
struct Shared {
    spec: PlaybackSpec,
    free: ArrayQueue<Block>,
    ready: ArrayQueue<Block>,
    // Only the sole consumer's destructor writes here. Keeping these two slots
    // separate makes an occupied producer/free queue irrelevant to cleanup.
    retired: ArrayQueue<Block>,
    phase: AtomicU8,
    fault: AtomicU8,
    published: AtomicU64,
    copied: AtomicU64,
    producer_finished: AtomicBool,
    producer_exited: AtomicBool,
    consumer_exited: AtomicBool,
    consumed: AtomicU64,
}

struct RetainedPool {
    shared: Arc<Shared>,
    bytes: usize,
}

struct CleanupState {
    pools: Vec<RetainedPool>,
    bytes: usize,
}

impl CleanupState {
    /// Only a non-real-time thread may remove the last strong reference.
    fn collect_released(&mut self) {
        let mut index = 0;
        while index < self.pools.len() {
            if Arc::strong_count(&self.pools[index].shared) == 1 {
                let pool = self.pools.swap_remove(index);
                self.bytes -= pool.bytes;
                drop(pool);
            } else {
                index += 1;
            }
        }
    }
}

struct CleanupRegistry {
    state: Mutex<CleanupState>,
    wake: Condvar,
    worker_alive: AtomicBool,
    #[cfg(test)]
    scans: AtomicUsize,
}

impl CleanupRegistry {
    fn reserve(&self, minimum: usize) -> Result<MutexGuard<'_, CleanupState>, PlaybackError> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if !self.worker_alive.load(Ordering::Acquire) {
            return Err(PlaybackError::CleanupUnavailable);
        }
        state.collect_released();
        if state.pools.len() >= MAX_RETAINED_POOLS
            || state
                .bytes
                .checked_add(minimum)
                .is_none_or(|bytes| bytes > MAX_PROCESS_POOL_BYTES)
        {
            return Err(PlaybackError::ResourceLimit);
        }
        Ok(state)
    }
}

struct CleanupThreadGuard(Arc<CleanupRegistry>);
impl Drop for CleanupThreadGuard {
    fn drop(&mut self) {
        self.0.worker_alive.store(false, Ordering::Release);
    }
}

// The registry keeps a non-real-time owner for every pool until all client
// handles (including the output callback) have released their own Arcs.
// Callback paths never take this mutex or signal the cleanup thread.
static CLEANUP_REGISTRY: OnceLock<Result<Arc<CleanupRegistry>, PlaybackError>> = OnceLock::new();

fn create_cleanup_registry(
    spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
) -> Result<Arc<CleanupRegistry>, PlaybackError> {
    let mut pools = Vec::new();
    pools
        .try_reserve_exact(MAX_RETAINED_POOLS)
        .map_err(|_| PlaybackError::AllocationFailed)?;
    let registry = Arc::new(CleanupRegistry {
        state: Mutex::new(CleanupState { pools, bytes: 0 }),
        wake: Condvar::new(),
        worker_alive: AtomicBool::new(true),
        #[cfg(test)]
        scans: AtomicUsize::new(0),
    });
    let worker = Arc::clone(&registry);
    spawn(Box::new(move || {
        let _guard = CleanupThreadGuard(Arc::clone(&worker));
        let mut state = worker
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        loop {
            // With no retained pools, sleep until a non-realtime constructor
            // registers one. Callback destruction never signals or locks.
            while state.pools.is_empty() {
                state = worker
                    .wake
                    .wait(state)
                    .unwrap_or_else(|error| error.into_inner());
            }
            state = worker
                .wake
                .wait_timeout(state, Duration::from_millis(10))
                .unwrap_or_else(|error| error.into_inner())
                .0;
            #[cfg(test)]
            worker.scans.fetch_add(1, Ordering::Relaxed);
            state.collect_released();
        }
    }))
    .map_err(|_| PlaybackError::CleanupUnavailable)?;
    Ok(registry)
}

fn cleanup_registry() -> Result<&'static Arc<CleanupRegistry>, PlaybackError> {
    match CLEANUP_REGISTRY.get_or_init(|| {
        create_cleanup_registry(|task| {
            std::thread::Builder::new()
                .name("playback-cleanup".into())
                .spawn(task)
                .map(|_| ())
        })
    }) {
        Ok(registry) => Ok(registry),
        Err(error) => Err(*error),
    }
}

impl Shared {
    fn phase(&self) -> PlaybackPhase {
        if let Some(fault) = PlaybackFault::from_code(self.fault.load(Ordering::Acquire)) {
            return PlaybackPhase::Failed(fault);
        }
        match self.phase.load(Ordering::Acquire) & PHASE_MASK {
            PRIMING => PlaybackPhase::Priming,
            PLAYING => PlaybackPhase::Playing,
            DRAINING => PlaybackPhase::Draining,
            STOPPING => PlaybackPhase::Stopping,
            FINISHED => PlaybackPhase::Finished,
            CANCELLED => PlaybackPhase::Cancelled,
            FAILED => PlaybackPhase::Failed(
                PlaybackFault::from_code(self.fault.load(Ordering::Acquire))
                    .unwrap_or(PlaybackFault::PoolInvariant),
            ),
            _ => PlaybackPhase::Failed(PlaybackFault::PoolInvariant),
        }
    }
    fn latch_fault(&self, fault: PlaybackFault) {
        // Finalization is only allowed once producer and consumer have exited;
        // an adapter must report all device errors before finalizing.
        let mut state = self.phase.load(Ordering::Acquire);
        if matches!(state & PHASE_MASK, FINISHED | CANCELLED) {
            return;
        }
        let _ = self
            .fault
            .compare_exchange(0, fault as u8, Ordering::AcqRel, Ordering::Acquire);
        loop {
            if matches!(state & PHASE_MASK, FINISHED | CANCELLED) {
                return;
            }
            let failed = FAILED | (state & REPORTER_ACTIVE);
            match self.phase.compare_exchange_weak(
                state,
                failed,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(current) => state = current,
            }
        }
    }
}

pub struct PlaybackProducer {
    shared: Arc<Shared>,
    next_frame: u64,
    finished: bool,
}
pub struct PlaybackConsumer {
    shared: Arc<Shared>,
    current: Option<Block>,
    held_fault: Option<Block>,
    offset: usize,
    copied: u64,
}
pub struct PlaybackControl {
    // After all workers have exited, retain only the small status snapshot.
    // The registry then owns the pool until it is reclaimed off callback.
    shared: Option<Arc<Shared>>,
    terminal_status: Option<PlaybackStatus>,
    submitted: u64,
    consumed: u64,
    reporter_issued: bool,
}

pub struct PlaybackFaultHandle {
    shared: Arc<Shared>,
}
impl PlaybackFaultHandle {
    /// A future device error callback may latch a fault without allocation.
    pub fn device_error(&self) {
        self.shared.latch_fault(PlaybackFault::DeviceError);
    }
}
impl Drop for PlaybackFaultHandle {
    fn drop(&mut self) {
        loop {
            let state = self.shared.phase.load(Ordering::Acquire);
            if state & REPORTER_ACTIVE == 0 {
                return;
            }
            let needs_reporter = match state & PHASE_MASK {
                PLAYING => true,
                DRAINING => {
                    !self.shared.consumer_exited.load(Ordering::Acquire)
                        || self.shared.consumed.load(Ordering::Acquire)
                            != self.shared.spec.expected_frames
                }
                _ => false,
            };
            if needs_reporter {
                self.shared.latch_fault(PlaybackFault::DeviceReporterExited);
                continue;
            }
            if self
                .shared
                .phase
                .compare_exchange_weak(
                    state,
                    state & PHASE_MASK,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return;
            }
        }
    }
}

/// Bounded pool construction only; queue/Arc construction uses library heap
/// allocation, so call this off all real-time and capture-critical threads.
pub fn new(
    spec: PlaybackSpec,
) -> Result<(PlaybackProducer, PlaybackConsumer, PlaybackControl), PlaybackError> {
    new_with_registry(spec, None, || {})
}

fn new_with_registry<F: FnOnce()>(
    spec: PlaybackSpec,
    override_registry: Option<&CleanupRegistry>,
    before_registration: F,
) -> Result<(PlaybackProducer, PlaybackConsumer, PlaybackControl), PlaybackError> {
    if spec.channels == 0
        || spec.channels > MAX_CHANNELS
        || spec.expected_frames == 0
        || spec.block_frames == 0
        || !(2..=MAX_SLOTS).contains(&spec.slots)
        || spec.prefill_frames == 0
        || spec.max_callback_frames == 0
    {
        return Err(PlaybackError::InvalidSpec);
    }
    let block_samples = spec
        .block_frames
        .checked_mul(spec.channels)
        .ok_or(PlaybackError::ResourceLimit)?;
    let pool_samples = block_samples
        .checked_mul(spec.slots)
        .ok_or(PlaybackError::ResourceLimit)?;
    let pool_bytes = pool_samples
        .checked_mul(std::mem::size_of::<f32>())
        .ok_or(PlaybackError::ResourceLimit)?;
    let capacity_frames = spec
        .block_frames
        .checked_mul(spec.slots)
        .ok_or(PlaybackError::ResourceLimit)?;
    let max_callback_samples = spec
        .max_callback_frames
        .checked_mul(spec.channels)
        .ok_or(PlaybackError::ResourceLimit)?;
    let required_callback_frames = (spec.max_callback_frames as u64).min(spec.expected_frames);
    if block_samples > MAX_BLOCK_SAMPLES
        || pool_bytes > MAX_POOL_BYTES
        || spec.prefill_frames > capacity_frames
        || max_callback_samples > MAX_CALLBACK_SAMPLES
        || (capacity_frames as u64) < required_callback_frames
        || (spec.prefill_frames as u64) < required_callback_frames
    {
        return Err(PlaybackError::ResourceLimit);
    }
    // Include the Arc allocation, all three ArrayQueue backing buffers, and
    // conservative allocator/alignment overhead as well as sample Vecs. The
    // allocator's actual physical fragmentation is outside our control.
    let alignment = std::mem::align_of::<Block>().max(std::mem::align_of::<usize>());
    let slot_bytes = std::mem::size_of::<Block>()
        .checked_add(std::mem::size_of::<usize>())
        .and_then(|n| n.checked_add(alignment))
        .ok_or(PlaybackError::ResourceLimit)?;
    let queue_slots = spec
        .slots
        .checked_mul(2)
        .and_then(|n| n.checked_add(2))
        .ok_or(PlaybackError::ResourceLimit)?;
    let allocator_allowance = spec
        .slots
        .checked_add(4)
        .and_then(|n| n.checked_mul(128))
        .ok_or(PlaybackError::ResourceLimit)?;
    let overhead = queue_slots
        .checked_mul(slot_bytes)
        .and_then(|n| n.checked_add(std::mem::size_of::<Shared>()))
        .and_then(|n| n.checked_add(allocator_allowance))
        .and_then(|n| n.checked_add(128))
        .ok_or(PlaybackError::ResourceLimit)?;
    let minimum = pool_bytes
        .checked_add(overhead)
        .ok_or(PlaybackError::ResourceLimit)?;
    let registry = match override_registry {
        Some(registry) => registry,
        None => cleanup_registry()?.as_ref(),
    };
    let mut cleanup = registry.reserve(minimum)?;
    let shared = Arc::new(Shared {
        spec,
        free: ArrayQueue::new(spec.slots),
        ready: ArrayQueue::new(spec.slots),
        retired: ArrayQueue::new(2),
        phase: AtomicU8::new(PRIMING),
        fault: AtomicU8::new(0),
        published: AtomicU64::new(0),
        copied: AtomicU64::new(0),
        producer_finished: AtomicBool::new(false),
        producer_exited: AtomicBool::new(false),
        consumer_exited: AtomicBool::new(false),
        consumed: AtomicU64::new(0),
    });
    let mut retained_bytes = overhead;
    let mut retained_samples = 0usize;
    for _ in 0..spec.slots {
        let mut samples = Vec::new();
        samples
            .try_reserve_exact(block_samples)
            .map_err(|_| PlaybackError::AllocationFailed)?;
        let sample_bytes = samples
            .capacity()
            .checked_mul(std::mem::size_of::<f32>())
            .ok_or(PlaybackError::ResourceLimit)?;
        retained_samples = retained_samples
            .checked_add(sample_bytes)
            .ok_or(PlaybackError::ResourceLimit)?;
        if retained_samples > MAX_POOL_BYTES {
            return Err(PlaybackError::ResourceLimit);
        }
        retained_bytes = retained_bytes
            .checked_add(sample_bytes)
            .ok_or(PlaybackError::ResourceLimit)?;
        if cleanup
            .bytes
            .checked_add(retained_bytes)
            .is_none_or(|bytes| bytes > MAX_PROCESS_POOL_BYTES)
        {
            return Err(PlaybackError::ResourceLimit);
        }
        samples.resize(block_samples, 0.0);
        if shared
            .free
            .push(Block {
                samples,
                start: 0,
                frames: 0,
            })
            .is_err()
        {
            return Err(PlaybackError::Fault(PlaybackFault::PoolInvariant));
        }
    }
    // If the cleanup thread died during allocation, discard this still-local
    // pool and leave the shared budget unchanged; no callback has received it.
    before_registration();
    if !registry.worker_alive.load(Ordering::Acquire) {
        return Err(PlaybackError::CleanupUnavailable);
    }
    // A last reference is always retained by this non-real-time registry. It
    // is published before any callback can receive the consumer.
    cleanup.bytes += retained_bytes;
    cleanup.pools.push(RetainedPool {
        shared: Arc::clone(&shared),
        bytes: retained_bytes,
    });
    drop(cleanup);
    registry.wake.notify_one();
    Ok((
        PlaybackProducer {
            shared: Arc::clone(&shared),
            next_frame: 0,
            finished: false,
        },
        PlaybackConsumer {
            shared: Arc::clone(&shared),
            current: None,
            held_fault: None,
            offset: 0,
            copied: 0,
        },
        PlaybackControl {
            shared: Some(shared),
            terminal_status: None,
            submitted: 0,
            consumed: 0,
            reporter_issued: false,
        },
    ))
}

impl PlaybackProducer {
    /// Copy one ordered, whole-frame block into a free preallocated slot.
    /// `WouldBlock` leaves the source and frame cursor unchanged and may be
    /// retried on the worker. All other malformed data latches a failure.
    pub fn push(&mut self, start_frame: u64, samples: &[f32]) -> Result<(), PlaybackError> {
        match self.shared.phase() {
            PlaybackPhase::Priming | PlaybackPhase::Playing => {}
            PlaybackPhase::Failed(fault) => return Err(PlaybackError::Fault(fault)),
            _ => return Err(PlaybackError::Stopped),
        }
        if self.finished
            || samples.is_empty()
            || samples.len() % self.shared.spec.channels != 0
            || samples.len() / self.shared.spec.channels > self.shared.spec.block_frames
        {
            self.shared.latch_fault(PlaybackFault::InvalidInput);
            return Err(PlaybackError::Fault(PlaybackFault::InvalidInput));
        }
        if start_frame != self.next_frame {
            self.shared.latch_fault(PlaybackFault::FrameOrder);
            return Err(PlaybackError::Fault(PlaybackFault::FrameOrder));
        }
        if samples.iter().any(|sample| !sample.is_finite()) {
            self.shared.latch_fault(PlaybackFault::NonFiniteSample);
            return Err(PlaybackError::Fault(PlaybackFault::NonFiniteSample));
        }
        let frames = samples.len() / self.shared.spec.channels;
        let end = self
            .next_frame
            .checked_add(frames as u64)
            .filter(|end| *end <= self.shared.spec.expected_frames)
            .ok_or_else(|| {
                self.shared.latch_fault(PlaybackFault::InvalidInput);
                PlaybackError::Fault(PlaybackFault::InvalidInput)
            })?;
        // Full non-final blocks ensure a finite pool cannot fill with tiny
        // fragments while leaving the configured prefill unreachable.
        if frames != self.shared.spec.block_frames && end != self.shared.spec.expected_frames {
            self.shared.latch_fault(PlaybackFault::InvalidInput);
            return Err(PlaybackError::Fault(PlaybackFault::InvalidInput));
        }
        let Some(mut block) = self.shared.free.pop() else {
            return Err(PlaybackError::WouldBlock);
        };
        block.samples[..samples.len()].copy_from_slice(samples);
        block.start = start_frame;
        block.frames = frames;
        if self.shared.ready.push(block).is_err() {
            // This path runs on the producer, never the output callback.
            self.shared.latch_fault(PlaybackFault::PoolInvariant);
            return Err(PlaybackError::Fault(PlaybackFault::PoolInvariant));
        }
        self.next_frame = end;
        self.shared.published.store(end, Ordering::Release);
        Ok(())
    }

    /// Mark a clean input EOF only after every declared frame was published.
    pub fn finish(&mut self) -> Result<(), PlaybackError> {
        if self.finished {
            return Err(PlaybackError::AlreadyTerminal);
        }
        match self.shared.phase() {
            PlaybackPhase::Priming | PlaybackPhase::Playing | PlaybackPhase::Draining => {}
            PlaybackPhase::Failed(fault) => return Err(PlaybackError::Fault(fault)),
            _ => return Err(PlaybackError::Stopped),
        }
        if self.next_frame != self.shared.spec.expected_frames {
            self.shared.latch_fault(PlaybackFault::SourceError);
            return Err(PlaybackError::Fault(PlaybackFault::SourceError));
        }
        self.finished = true;
        self.shared.producer_finished.store(true, Ordering::Release);
        Ok(())
    }

    pub fn source_error(&self) {
        self.shared.latch_fault(PlaybackFault::SourceError);
    }
}

impl Drop for PlaybackProducer {
    fn drop(&mut self) {
        if !self.finished
            && matches!(
                self.shared.phase(),
                PlaybackPhase::Priming | PlaybackPhase::Playing | PlaybackPhase::Draining
            )
        {
            self.shared.latch_fault(PlaybackFault::ProducerExited);
        }
        self.shared.producer_exited.store(true, Ordering::Release);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FillReport {
    pub copied_frames: usize,
    pub reached_end: bool,
}

impl PlaybackConsumer {
    #[cfg(test)]
    pub(crate) fn held_sample_address(&self) -> Option<usize> {
        self.current
            .as_ref()
            .or(self.held_fault.as_ref())
            .map(|block| block.samples.as_ptr() as usize)
    }

    #[cfg(test)]
    pub(crate) fn corrupt_next_block_for_test(&mut self) {
        let mut block = self.shared.ready.pop().expect("one queued block");
        block.start = block.start.wrapping_add(1);
        assert!(self.shared.ready.push(block).is_ok());
    }

    /// Fill an interleaved f32 device buffer. Priming, stopping, draining and
    /// failed states output silence. This method never allocates or blocks.
    /// Oversized buffers are still fully zeroed before faulting; the adapter
    /// must guarantee the configured maximum callback size.
    pub fn fill(&mut self, output: &mut [f32]) -> FillReport {
        output.fill(0.0);
        let channels = self.shared.spec.channels;
        if output.is_empty()
            || output.len() > self.shared.spec.max_callback_frames * channels
            || output.len() % channels != 0
        {
            self.shared
                .latch_fault(PlaybackFault::InvalidCallbackBuffer);
            return FillReport {
                copied_frames: 0,
                reached_end: false,
            };
        }
        if self.shared.phase() != PlaybackPhase::Playing {
            return FillReport {
                copied_frames: 0,
                reached_end: self.copied == self.shared.spec.expected_frames,
            };
        }
        let wanted = output.len() / channels;
        let mut copied_now = 0usize;
        while copied_now < wanted && self.copied < self.shared.spec.expected_frames {
            if self.shared.phase() != PlaybackPhase::Playing {
                break;
            }
            if self.current.is_none() {
                match self.shared.ready.pop() {
                    Some(block)
                        if block.start == self.copied
                            && block.frames > 0
                            && block.frames <= self.shared.spec.block_frames =>
                    {
                        self.current = Some(block);
                        self.offset = 0;
                    }
                    Some(block) => {
                        // Preserve ownership rather than freeing on callback.
                        self.held_fault = Some(block);
                        self.shared.latch_fault(PlaybackFault::FrameOrder);
                        break;
                    }
                    None => {
                        if self.shared.phase() == PlaybackPhase::Playing {
                            self.shared.latch_fault(PlaybackFault::Underrun);
                        }
                        break;
                    }
                }
            }
            let block = self.current.as_ref().expect("block established above");
            let take = (wanted - copied_now).min(block.frames - self.offset);
            let source_start = self.offset * channels;
            let count = take * channels;
            let target_start = copied_now * channels;
            output[target_start..target_start + count]
                .copy_from_slice(&block.samples[source_start..source_start + count]);
            self.offset += take;
            copied_now += take;
            self.copied += take as u64;
            if self.offset == block.frames {
                let block = self.current.take().expect("block exists");
                if let Err(block) = self.shared.free.push(block) {
                    self.held_fault = Some(block);
                    self.shared.latch_fault(PlaybackFault::PoolInvariant);
                    break;
                }
                self.offset = 0;
            }
        }
        self.shared.copied.store(self.copied, Ordering::Release);
        let reached_end = self.copied == self.shared.spec.expected_frames;
        if reached_end {
            let _ = self.shared.phase.compare_exchange(
                PLAYING | REPORTER_ACTIVE,
                DRAINING | REPORTER_ACTIVE,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        FillReport {
            copied_frames: copied_now,
            reached_end,
        }
    }
}

impl Drop for PlaybackConsumer {
    fn drop(&mut self) {
        if self.copied != self.shared.spec.expected_frames
            && matches!(
                self.shared.phase(),
                PlaybackPhase::Priming | PlaybackPhase::Playing | PlaybackPhase::Draining
            )
        {
            self.shared.latch_fault(PlaybackFault::ConsumerExited);
        }
        // The callback may be dropped while it owns a partially consumed or
        // invalid block. Transfer both allocations back to the retained pool;
        // they must not be freed by the callback thread. The sole consumer
        // has at most two blocks, and no other code writes this queue.
        for block in [self.current.take(), self.held_fault.take()]
            .into_iter()
            .flatten()
        {
            if let Err(block) = self.shared.retired.push(block) {
                // This indicates a broken pool invariant. Prefer retaining a
                // rare orphan to deallocating memory on the callback thread.
                self.shared.latch_fault(PlaybackFault::PoolInvariant);
                std::mem::forget(block);
            }
        }
        self.shared.consumer_exited.store(true, Ordering::Release);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaybackStatus {
    pub phase: PlaybackPhase,
    /// Separate atomics are diagnostic snapshots, not a transaction.
    pub published_frames: u64,
    pub copied_frames: u64,
    pub submitted_frames: u64,
    pub consumed_frames: u64,
    pub producer_exited: bool,
    pub consumer_exited: bool,
    pub device_reporter_active: bool,
}

impl PlaybackControl {
    /// At most one reporter may be issued, during setup. It must be dropped
    /// after the device error callback is quiescent before finalization.
    pub fn fault_handle(&mut self) -> Result<PlaybackFaultHandle, PlaybackError> {
        let shared = self.shared.as_ref().ok_or(PlaybackError::AlreadyTerminal)?;
        if self.reporter_issued || shared.phase() != PlaybackPhase::Priming {
            return Err(PlaybackError::AlreadyTerminal);
        }
        shared
            .phase
            .compare_exchange(
                PRIMING,
                PRIMING | REPORTER_ACTIVE,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map_err(|_| PlaybackError::AlreadyTerminal)?;
        let reporter = PlaybackFaultHandle {
            shared: Arc::clone(shared),
        };
        self.reporter_issued = true;
        Ok(reporter)
    }
    pub fn status(&self) -> PlaybackStatus {
        if let Some(status) = self.terminal_status {
            return status;
        }
        let shared = self
            .shared
            .as_ref()
            .expect("live playback control owns its pool");
        PlaybackStatus {
            phase: shared.phase(),
            published_frames: shared.published.load(Ordering::Acquire),
            copied_frames: shared.copied.load(Ordering::Acquire),
            submitted_frames: self.submitted,
            consumed_frames: self.consumed,
            producer_exited: shared.producer_exited.load(Ordering::Acquire),
            consumer_exited: shared.consumer_exited.load(Ordering::Acquire),
            device_reporter_active: shared.phase.load(Ordering::Acquire) & REPORTER_ACTIVE != 0,
        }
    }

    // All writers and the device reporter must already have retired. The
    // cached status no longer pins the large pool; the registry still owns it
    // until the cleanup thread can destroy the last Arc off the callback.
    fn detach_terminal(&mut self) {
        let status = self.status();
        debug_assert!(matches!(
            status.phase,
            PlaybackPhase::Finished | PlaybackPhase::Cancelled | PlaybackPhase::Failed(_)
        ));
        debug_assert!(
            status.producer_exited && status.consumer_exited && !status.device_reporter_active
        );
        self.terminal_status = Some(status);
        drop(self.shared.take());
    }

    pub fn start(&mut self) -> Result<(), PlaybackError> {
        let shared = self.shared.as_ref().ok_or(PlaybackError::AlreadyTerminal)?;
        match shared.phase() {
            PlaybackPhase::Priming => {}
            PlaybackPhase::Failed(fault) => return Err(PlaybackError::Fault(fault)),
            _ => return Err(PlaybackError::AlreadyTerminal),
        }
        if !self.reporter_issued || shared.phase.load(Ordering::Acquire) & REPORTER_ACTIVE == 0 {
            return Err(PlaybackError::MissingErrorReporter);
        }
        let required = (shared.spec.prefill_frames as u64).min(shared.spec.expected_frames);
        if shared.published.load(Ordering::Acquire) < required {
            return Err(PlaybackError::NotPrimed);
        }
        shared
            .phase
            .compare_exchange(
                PRIMING | REPORTER_ACTIVE,
                PLAYING | REPORTER_ACTIVE,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map(|_| ())
            .map_err(|_| match shared.phase() {
                PlaybackPhase::Failed(fault) => PlaybackError::Fault(fault),
                PlaybackPhase::Priming => PlaybackError::MissingErrorReporter,
                _ => PlaybackError::Stopped,
            })
    }
    pub fn request_stop(&mut self) -> Result<(), PlaybackError> {
        let shared = self.shared.as_ref().ok_or(PlaybackError::AlreadyTerminal)?;
        loop {
            let phase = shared.phase.load(Ordering::Acquire);
            match phase & PHASE_MASK {
                PRIMING | PLAYING | DRAINING => {
                    if shared
                        .phase
                        .compare_exchange(
                            phase,
                            STOPPING | (phase & REPORTER_ACTIVE),
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        return Ok(());
                    }
                }
                FAILED => {
                    return Err(PlaybackError::Fault(
                        PlaybackFault::from_code(shared.fault.load(Ordering::Acquire))
                            .unwrap_or(PlaybackFault::PoolInvariant),
                    ))
                }
                _ => return Err(PlaybackError::AlreadyTerminal),
            }
        }
    }
    /// Called only by a trusted output adapter after actual backend submission.
    pub fn acknowledge_submitted(&mut self, through: u64) -> Result<(), PlaybackError> {
        let shared = self.shared.as_ref().ok_or(PlaybackError::AlreadyTerminal)?;
        if !matches!(
            shared.phase(),
            PlaybackPhase::Playing | PlaybackPhase::Draining
        ) {
            return Err(PlaybackError::Stopped);
        }
        if through < self.submitted || through > shared.copied.load(Ordering::Acquire) {
            shared.latch_fault(PlaybackFault::InvalidProgress);
            return Err(PlaybackError::Fault(PlaybackFault::InvalidProgress));
        }
        self.submitted = through;
        Ok(())
    }
    /// Called only on trusted device-consumption evidence, not callback output.
    pub fn acknowledge_consumed(&mut self, through: u64) -> Result<(), PlaybackError> {
        let shared = self.shared.as_ref().ok_or(PlaybackError::AlreadyTerminal)?;
        if !matches!(
            shared.phase(),
            PlaybackPhase::Playing | PlaybackPhase::Draining
        ) {
            return Err(PlaybackError::Stopped);
        }
        if through < self.consumed || through > self.submitted {
            shared.latch_fault(PlaybackFault::InvalidProgress);
            return Err(PlaybackError::Fault(PlaybackFault::InvalidProgress));
        }
        self.consumed = through;
        shared.consumed.store(through, Ordering::Release);
        Ok(())
    }
    pub fn finish_complete(&mut self) -> Result<(), PlaybackError> {
        let shared = self.shared.as_ref().ok_or(PlaybackError::AlreadyTerminal)?;
        match shared.phase() {
            PlaybackPhase::Failed(fault) => return Err(PlaybackError::Fault(fault)),
            PlaybackPhase::Draining => {}
            _ => return Err(PlaybackError::Stopped),
        }
        if !shared.producer_exited.load(Ordering::Acquire)
            || !shared.consumer_exited.load(Ordering::Acquire)
            || shared.phase.load(Ordering::Acquire) & REPORTER_ACTIVE != 0
        {
            return Err(PlaybackError::NotQuiescent);
        }
        let expected = shared.spec.expected_frames;
        if !self.reporter_issued
            || !shared.producer_finished.load(Ordering::Acquire)
            || shared.copied.load(Ordering::Acquire) != expected
            || self.submitted != expected
            || self.consumed != expected
            || shared.consumed.load(Ordering::Acquire) != expected
        {
            return Err(PlaybackError::Incomplete);
        }
        shared
            .phase
            .compare_exchange(DRAINING, FINISHED, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| PlaybackError::Stopped)?;
        self.detach_terminal();
        Ok(())
    }
    /// Only after output and producer have stopped; no claim that queued audio
    /// was delivered. The owner must close the actual output device separately.
    pub fn finish_cancel(&mut self) -> Result<(), PlaybackError> {
        let shared = self.shared.as_ref().ok_or(PlaybackError::AlreadyTerminal)?;
        if shared.phase() != PlaybackPhase::Stopping {
            return Err(PlaybackError::Stopped);
        }
        if !shared.producer_exited.load(Ordering::Acquire)
            || !shared.consumer_exited.load(Ordering::Acquire)
            || shared.phase.load(Ordering::Acquire) & REPORTER_ACTIVE != 0
        {
            return Err(PlaybackError::NotQuiescent);
        }
        shared
            .phase
            .compare_exchange(STOPPING, CANCELLED, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| PlaybackError::Stopped)?;
        self.detach_terminal();
        Ok(())
    }

    /// Freeze a failed status after the producer, output callback and device
    /// error reporter have all exited. This releases the control's pool
    /// reference; it does not claim the output was complete or the device was
    /// closed. The adapter must stop/close the real stream independently.
    pub fn settle_failure(&mut self) -> Result<(), PlaybackError> {
        let shared = self.shared.as_ref().ok_or(PlaybackError::AlreadyTerminal)?;
        if !matches!(shared.phase(), PlaybackPhase::Failed(_)) {
            return Err(PlaybackError::Stopped);
        }
        if !shared.producer_exited.load(Ordering::Acquire)
            || !shared.consumer_exited.load(Ordering::Acquire)
            || shared.phase.load(Ordering::Acquire) != FAILED
        {
            return Err(PlaybackError::NotQuiescent);
        }
        self.detach_terminal();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(expected_frames: u64) -> PlaybackSpec {
        PlaybackSpec {
            channels: 2,
            expected_frames,
            block_frames: 2,
            slots: 2,
            prefill_frames: 2,
            max_callback_frames: 2,
        }
    }

    #[test]
    fn cleanup_registration_and_worker_failures_leave_budget_available() {
        let failed =
            create_cleanup_registry(|_| Err(std::io::Error::other("injected spawn failure")));
        assert!(matches!(failed, Err(PlaybackError::CleanupUnavailable)));
        let local = Arc::new(CleanupRegistry {
            state: Mutex::new(CleanupState {
                pools: Vec::new(),
                bytes: 0,
            }),
            wake: Condvar::new(),
            worker_alive: AtomicBool::new(true),
            scans: AtomicUsize::new(0),
        });
        {
            let state = local.reserve(MAX_PROCESS_POOL_BYTES).unwrap();
            assert_eq!(state.bytes, 0); // A failed later allocation has not committed a reservation.
        }
        assert_eq!(local.state.lock().unwrap().bytes, 0);
        assert!(matches!(
            local.reserve(MAX_PROCESS_POOL_BYTES + 1),
            Err(PlaybackError::ResourceLimit)
        ));
        assert_eq!(local.state.lock().unwrap().bytes, 0);
        drop(CleanupThreadGuard(Arc::clone(&local))); // simulated cleanup worker exit
        assert!(matches!(
            local.reserve(1),
            Err(PlaybackError::CleanupUnavailable)
        ));
        assert_eq!(local.state.lock().unwrap().bytes, 0);
    }

    #[test]
    fn cleanup_worker_exit_during_pool_allocation_rejects_before_registration() {
        let mut pools = Vec::new();
        pools.try_reserve_exact(MAX_RETAINED_POOLS).unwrap();
        let local = CleanupRegistry {
            state: Mutex::new(CleanupState { pools, bytes: 0 }),
            wake: Condvar::new(),
            worker_alive: AtomicBool::new(true),
            scans: AtomicUsize::new(0),
        };
        let outcome = new_with_registry(spec(4), Some(&local), || {
            // This runs after the pool was fully allocated but before any
            // registration or handle publication, deterministically placing
            // the cleanup failure inside the previous check/commit window.
            local.worker_alive.store(false, Ordering::Release);
        });
        assert!(matches!(outcome, Err(PlaybackError::CleanupUnavailable)));
        let state = local.state.lock().unwrap();
        assert!(state.pools.is_empty());
        assert_eq!(state.bytes, 0);
    }

    #[test]
    fn cleanup_sleeps_without_pools_and_wakes_for_registration() {
        let registry = create_cleanup_registry(|task| {
            std::thread::Builder::new()
                .name("playback-cleanup-test".into())
                .spawn(task)
                .map(|_| ())
        })
        .unwrap();
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(registry.scans.load(Ordering::Acquire), 0);
        let (producer, consumer, control) =
            new_with_registry(spec(4), Some(&registry), || {}).unwrap();
        drop(producer);
        drop(consumer);
        drop(control);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            if registry.scans.load(Ordering::Acquire) > 0
                && registry.state.lock().unwrap().pools.is_empty()
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "cleanup thread did not release the pool"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        let scans = registry.scans.load(Ordering::Acquire);
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(registry.scans.load(Ordering::Acquire), scans);
    }

    fn wait_for_reclaimed_pool(registry: &CleanupRegistry) {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            if registry.state.lock().unwrap().pools.is_empty() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "terminal pool was not reclaimed"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        let scans = registry.scans.load(Ordering::Acquire);
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(
            registry.scans.load(Ordering::Acquire),
            scans,
            "idle cleanup kept scanning"
        );
    }

    #[test]
    fn terminal_controls_keep_status_without_pinning_pools_or_waking_cleanup() {
        let registry = create_cleanup_registry(|task| {
            std::thread::Builder::new()
                .name("terminal-playback-cleanup-test".into())
                .spawn(task)
                .map(|_| ())
        })
        .unwrap();

        let (mut producer, mut consumer, mut complete) =
            new_with_registry(spec(2), Some(&registry), || {}).unwrap();
        let reporter = complete.fault_handle().unwrap();
        producer.push(0, &[1.0, 10.0, 2.0, 20.0]).unwrap();
        complete.start().unwrap();
        assert_eq!(consumer.fill(&mut [0.0; 4]).copied_frames, 2);
        producer.finish().unwrap();
        drop(producer);
        complete.acknowledge_submitted(2).unwrap();
        complete.acknowledge_consumed(2).unwrap();
        drop(consumer);
        drop(reporter);
        complete.finish_complete().unwrap();
        let complete_status = complete.status();
        assert_eq!(complete_status.phase, PlaybackPhase::Finished);
        assert_eq!(
            (
                complete_status.published_frames,
                complete_status.copied_frames,
                complete_status.submitted_frames,
                complete_status.consumed_frames
            ),
            (2, 2, 2, 2)
        );
        assert!(complete.shared.is_none());
        wait_for_reclaimed_pool(&registry);
        assert_eq!(complete.status(), complete_status);
        assert_eq!(complete.request_stop(), Err(PlaybackError::AlreadyTerminal));

        let (producer, consumer, mut cancelled) =
            new_with_registry(spec(4), Some(&registry), || {}).unwrap();
        let reporter = cancelled.fault_handle().unwrap();
        cancelled.request_stop().unwrap();
        drop(producer);
        drop(consumer);
        drop(reporter);
        cancelled.finish_cancel().unwrap();
        let cancelled_status = cancelled.status();
        assert_eq!(cancelled_status.phase, PlaybackPhase::Cancelled);
        assert!(cancelled.shared.is_none());
        wait_for_reclaimed_pool(&registry);
        assert_eq!(cancelled.status(), cancelled_status);
        assert_eq!(
            cancelled.finish_complete(),
            Err(PlaybackError::AlreadyTerminal)
        );

        let (mut producer, mut consumer, mut failed) =
            new_with_registry(spec(4), Some(&registry), || {}).unwrap();
        let reporter = failed.fault_handle().unwrap();
        producer.push(0, &[1.0, 10.0, 2.0, 20.0]).unwrap();
        failed.start().unwrap();
        assert_eq!(consumer.fill(&mut [0.0; 4]).copied_frames, 2);
        assert_eq!(consumer.fill(&mut [0.0; 2]).copied_frames, 0);
        assert_eq!(
            failed.status().phase,
            PlaybackPhase::Failed(PlaybackFault::Underrun)
        );
        assert_eq!(failed.settle_failure(), Err(PlaybackError::NotQuiescent));
        drop(producer);
        assert_eq!(failed.settle_failure(), Err(PlaybackError::NotQuiescent));
        drop(consumer);
        assert_eq!(failed.settle_failure(), Err(PlaybackError::NotQuiescent));
        drop(reporter);
        failed.settle_failure().unwrap();
        let failed_status = failed.status();
        assert_eq!(
            failed_status.phase,
            PlaybackPhase::Failed(PlaybackFault::Underrun)
        );
        assert_eq!(
            (failed_status.published_frames, failed_status.copied_frames),
            (2, 2)
        );
        assert!(failed.shared.is_none());
        wait_for_reclaimed_pool(&registry);
        assert_eq!(failed.status(), failed_status);
        assert_eq!(failed.settle_failure(), Err(PlaybackError::AlreadyTerminal));
    }

    #[test]
    fn pool_budget_covers_all_allocations_and_is_returned_after_last_handle() {
        let configuration = spec(4);
        let (producer, consumer, control) = new(configuration).unwrap();
        let identity = Arc::as_ptr(&consumer.shared);
        let weak = Arc::downgrade(&consumer.shared);
        let registry = cleanup_registry().unwrap();
        {
            let state = registry.state.lock().unwrap();
            let entry = state
                .pools
                .iter()
                .find(|entry| Arc::as_ptr(&entry.shared) == identity)
                .unwrap();
            let samples = configuration.slots
                * configuration.block_frames
                * configuration.channels
                * std::mem::size_of::<f32>();
            assert!(entry.bytes > samples + std::mem::size_of::<Shared>());
            assert!(state.bytes >= entry.bytes && state.bytes <= MAX_PROCESS_POOL_BYTES);
        }
        drop(producer);
        drop(control);
        drop(consumer);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while weak.upgrade().is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "pool cleanup did not run"
            );
            std::thread::yield_now();
        }
        let state = registry.state.lock().unwrap();
        assert!(!state
            .pools
            .iter()
            .any(|entry| Arc::as_ptr(&entry.shared) == identity));
    }

    #[test]
    fn multichannel_blocks_preserve_frames_and_complete_only_after_device_consumption() {
        let mut configuration = spec(5);
        configuration.prefill_frames = 3;
        configuration.max_callback_frames = 3;
        let (mut producer, mut consumer, mut control) = new(configuration).unwrap();
        let reporter = control.fault_handle().unwrap();
        producer.push(0, &[1.0, 10.0, 2.0, 20.0]).unwrap();
        producer.push(2, &[3.0, 30.0, 4.0, 40.0]).unwrap();
        control.start().unwrap();
        let mut first = [99.0; 6];
        assert_eq!(
            consumer.fill(&mut first),
            FillReport {
                copied_frames: 3,
                reached_end: false
            }
        );
        assert_eq!(first, [1.0, 10.0, 2.0, 20.0, 3.0, 30.0]);
        producer.push(4, &[5.0, 50.0]).unwrap();
        producer.finish().unwrap();
        drop(producer);
        let mut last = [99.0; 6];
        assert_eq!(
            consumer.fill(&mut last),
            FillReport {
                copied_frames: 2,
                reached_end: true
            }
        );
        assert_eq!(last, [4.0, 40.0, 5.0, 50.0, 0.0, 0.0]);
        assert_eq!(control.status().phase, PlaybackPhase::Draining);
        assert_eq!(control.status().copied_frames, 5);
        assert_eq!(control.status().submitted_frames, 0);
        assert_eq!(control.status().consumed_frames, 0);
        control.acknowledge_submitted(5).unwrap();
        control.acknowledge_consumed(4).unwrap();
        assert_eq!(
            control.finish_complete().unwrap_err(),
            PlaybackError::NotQuiescent
        );
        drop(consumer);
        assert_eq!(
            control.finish_complete().unwrap_err(),
            PlaybackError::NotQuiescent
        );
        control.acknowledge_consumed(5).unwrap();
        drop(reporter);
        control.finish_complete().unwrap();
        assert_eq!(control.status().phase, PlaybackPhase::Finished);
    }

    #[test]
    fn priming_and_backpressure_never_consume_or_skip_source_frames() {
        let mut configuration = spec(6);
        configuration.prefill_frames = 4;
        let (mut producer, mut consumer, mut control) = new(configuration).unwrap();
        let reporter = control.fault_handle().unwrap();
        producer.push(0, &[1.0, 10.0, 2.0, 20.0]).unwrap();
        assert_eq!(control.start().unwrap_err(), PlaybackError::NotPrimed);
        let mut priming = [99.0; 4];
        assert_eq!(consumer.fill(&mut priming).copied_frames, 0);
        assert_eq!(priming, [0.0; 4]);
        producer.push(2, &[3.0, 30.0, 4.0, 40.0]).unwrap();
        assert_eq!(
            producer.push(4, &[5.0, 50.0, 6.0, 60.0]).unwrap_err(),
            PlaybackError::WouldBlock
        );
        assert_eq!(control.status().published_frames, 4);
        control.start().unwrap();
        let mut output = [0.0; 4];
        assert_eq!(consumer.fill(&mut output).copied_frames, 2);
        assert_eq!(output, [1.0, 10.0, 2.0, 20.0]);
        producer.push(4, &[5.0, 50.0, 6.0, 60.0]).unwrap();
        producer.finish().unwrap();
        drop(producer);
        assert_eq!(consumer.fill(&mut output).copied_frames, 2);
        assert_eq!(output, [3.0, 30.0, 4.0, 40.0]);
        assert_eq!(consumer.fill(&mut output).copied_frames, 2);
        assert_eq!(output, [5.0, 50.0, 6.0, 60.0]);
        drop(consumer);
        control.acknowledge_submitted(6).unwrap();
        control.acknowledge_consumed(6).unwrap();
        drop(reporter);
        control.finish_complete().unwrap();
    }

    #[test]
    fn underrun_and_bad_samples_latch_failure_without_inventing_audio() {
        let (mut producer, mut consumer, mut control) = new(spec(4)).unwrap();
        let _reporter = control.fault_handle().unwrap();
        producer.push(0, &[1.0, 10.0, 2.0, 20.0]).unwrap();
        control.start().unwrap();
        let mut first = [99.0; 2];
        assert_eq!(consumer.fill(&mut first).copied_frames, 1);
        assert_eq!(first, [1.0, 10.0]);
        let mut output = [99.0; 4];
        assert_eq!(
            consumer.fill(&mut output),
            FillReport {
                copied_frames: 1,
                reached_end: false
            }
        );
        assert_eq!(output, [2.0, 20.0, 0.0, 0.0]);
        assert_eq!(
            control.status().phase,
            PlaybackPhase::Failed(PlaybackFault::Underrun)
        );
        assert_eq!(
            producer.push(2, &[3.0, 30.0]).unwrap_err(),
            PlaybackError::Fault(PlaybackFault::Underrun)
        );
        assert_eq!(
            control.finish_complete().unwrap_err(),
            PlaybackError::Fault(PlaybackFault::Underrun)
        );
        let (mut producer, _consumer, control) = new(spec(4)).unwrap();
        assert_eq!(
            producer.push(0, &[1.0, f32::NAN]).unwrap_err(),
            PlaybackError::Fault(PlaybackFault::NonFiniteSample)
        );
        assert_eq!(
            control.status().phase,
            PlaybackPhase::Failed(PlaybackFault::NonFiniteSample)
        );
    }

    #[test]
    fn invalid_frame_order_and_impossible_device_progress_fail_closed() {
        let (mut producer, _consumer, control) = new(spec(4)).unwrap();
        assert_eq!(
            producer.push(1, &[1.0, 2.0]).unwrap_err(),
            PlaybackError::Fault(PlaybackFault::FrameOrder)
        );
        assert_eq!(
            control.status().phase,
            PlaybackPhase::Failed(PlaybackFault::FrameOrder)
        );
        let (mut producer, mut consumer, mut control) = new(spec(4)).unwrap();
        let _reporter = control.fault_handle().unwrap();
        producer.push(0, &[1.0, 2.0, 3.0, 4.0]).unwrap();
        control.start().unwrap();
        consumer.fill(&mut [0.0; 4]);
        assert_eq!(
            control.acknowledge_submitted(3).unwrap_err(),
            PlaybackError::Fault(PlaybackFault::InvalidProgress)
        );
        assert_eq!(
            control.status().phase,
            PlaybackPhase::Failed(PlaybackFault::InvalidProgress)
        );
        let (mut producer, mut consumer, mut control) = new(spec(4)).unwrap();
        let _reporter = control.fault_handle().unwrap();
        producer.push(0, &[1.0, 2.0, 3.0, 4.0]).unwrap();
        control.start().unwrap();
        consumer.fill(&mut [0.0; 4]);
        control.acknowledge_submitted(2).unwrap();
        assert_eq!(
            control.acknowledge_consumed(3).unwrap_err(),
            PlaybackError::Fault(PlaybackFault::InvalidProgress)
        );
    }

    #[test]
    fn cancellation_waits_for_both_workers_and_never_becomes_completion() {
        let (mut producer, mut consumer, mut control) = new(spec(4)).unwrap();
        let reporter = control.fault_handle().unwrap();
        producer.push(0, &[1.0, 2.0, 3.0, 4.0]).unwrap();
        control.start().unwrap();
        consumer.fill(&mut [0.0; 2]);
        control.request_stop().unwrap();
        let mut output = [99.0; 4];
        assert_eq!(consumer.fill(&mut output).copied_frames, 0);
        assert_eq!(output, [0.0; 4]);
        assert_eq!(
            producer.push(2, &[5.0, 6.0]).unwrap_err(),
            PlaybackError::Stopped
        );
        assert_eq!(
            control.finish_cancel().unwrap_err(),
            PlaybackError::NotQuiescent
        );
        drop(producer);
        drop(consumer);
        drop(reporter);
        control.finish_cancel().unwrap();
        assert_eq!(control.status().phase, PlaybackPhase::Cancelled);
        assert_eq!(
            control.finish_complete().unwrap_err(),
            PlaybackError::AlreadyTerminal
        );
    }

    #[test]
    fn device_error_reporter_must_exit_before_completion() {
        let (mut producer, mut consumer, mut control) = new(spec(2)).unwrap();
        let reporter = control.fault_handle().unwrap();
        assert!(matches!(
            control.fault_handle(),
            Err(PlaybackError::AlreadyTerminal)
        ));
        producer.push(0, &[1.0, 2.0, 3.0, 4.0]).unwrap();
        producer.finish().unwrap();
        drop(producer);
        control.start().unwrap();
        consumer.fill(&mut [0.0; 4]);
        drop(consumer);
        control.acknowledge_submitted(2).unwrap();
        control.acknowledge_consumed(2).unwrap();
        assert_eq!(
            control.finish_complete().unwrap_err(),
            PlaybackError::NotQuiescent
        );
        reporter.device_error();
        drop(reporter);
        assert_eq!(
            control.finish_complete().unwrap_err(),
            PlaybackError::Fault(PlaybackFault::DeviceError)
        );
        assert_eq!(
            control.status().phase,
            PlaybackPhase::Failed(PlaybackFault::DeviceError)
        );
    }

    #[test]
    fn start_requires_a_live_reporter_and_early_reporter_exit_is_a_fault() {
        let (mut producer, _consumer, mut control) = new(spec(2)).unwrap();
        producer.push(0, &[1.0, 2.0, 3.0, 4.0]).unwrap();
        assert_eq!(
            control.start().unwrap_err(),
            PlaybackError::MissingErrorReporter
        );
        let reporter = control.fault_handle().unwrap();
        drop(reporter);
        assert_eq!(
            control.start().unwrap_err(),
            PlaybackError::MissingErrorReporter
        );

        let (mut producer, _consumer, mut control) = new(spec(2)).unwrap();
        let reporter = control.fault_handle().unwrap();
        producer.push(0, &[1.0, 2.0, 3.0, 4.0]).unwrap();
        control.start().unwrap();
        drop(reporter);
        assert_eq!(
            control.status().phase,
            PlaybackPhase::Failed(PlaybackFault::DeviceReporterExited)
        );
    }

    #[test]
    fn invalid_or_unbounded_specs_are_rejected_before_pool_construction() {
        let mut invalid = spec(4);
        invalid.channels = 0;
        assert!(matches!(new(invalid), Err(PlaybackError::InvalidSpec)));
        invalid = spec(4);
        invalid.slots = MAX_SLOTS + 1;
        assert!(matches!(new(invalid), Err(PlaybackError::InvalidSpec)));
        invalid = spec(4);
        invalid.block_frames = usize::MAX;
        assert!(matches!(new(invalid), Err(PlaybackError::ResourceLimit)));
        invalid = spec(4);
        invalid.prefill_frames = 5;
        assert!(matches!(new(invalid), Err(PlaybackError::ResourceLimit)));
        invalid = spec(4);
        invalid.max_callback_frames = 3;
        assert!(matches!(new(invalid), Err(PlaybackError::ResourceLimit)));
    }

    #[test]
    fn partial_nonfinal_blocks_cannot_deadlock_prefill() {
        let mut configuration = spec(4);
        configuration.prefill_frames = 4;
        let (mut producer, _consumer, control) = new(configuration).unwrap();
        assert_eq!(
            producer.push(0, &[1.0, 2.0]).unwrap_err(),
            PlaybackError::Fault(PlaybackFault::InvalidInput)
        );
        assert_eq!(
            control.status().phase,
            PlaybackPhase::Failed(PlaybackFault::InvalidInput)
        );
    }

    #[test]
    fn oversize_callback_is_silenced_and_fails_without_copying_source() {
        let (mut producer, mut consumer, mut control) = new(spec(4)).unwrap();
        let _reporter = control.fault_handle().unwrap();
        producer.push(0, &[1.0, 2.0, 3.0, 4.0]).unwrap();
        control.start().unwrap();
        let mut output = [99.0; 6];
        assert_eq!(consumer.fill(&mut output).copied_frames, 0);
        assert_eq!(output, [0.0; 6]);
        assert_eq!(
            control.status().phase,
            PlaybackPhase::Failed(PlaybackFault::InvalidCallbackBuffer)
        );
    }

    #[test]
    fn reporter_cannot_exit_after_callback_before_last_device_consumption() {
        let (mut producer, mut consumer, mut control) = new(spec(2)).unwrap();
        let reporter = control.fault_handle().unwrap();
        producer.push(0, &[1.0, 2.0, 3.0, 4.0]).unwrap();
        producer.finish().unwrap();
        drop(producer);
        control.start().unwrap();
        consumer.fill(&mut [0.0; 4]);
        drop(consumer);
        control.acknowledge_submitted(2).unwrap();
        control.acknowledge_consumed(1).unwrap();
        drop(reporter);
        assert_eq!(
            control.status().phase,
            PlaybackPhase::Failed(PlaybackFault::DeviceReporterExited)
        );
        assert_eq!(
            control.finish_complete().unwrap_err(),
            PlaybackError::Fault(PlaybackFault::DeviceReporterExited)
        );
    }

    #[test]
    fn concurrent_reporter_exit_and_start_cannot_leave_unprotected_playback() {
        use std::sync::Barrier;
        use std::thread;
        for _ in 0..200 {
            let (mut producer, _consumer, mut control) = new(spec(2)).unwrap();
            let reporter = control.fault_handle().unwrap();
            producer.push(0, &[1.0, 2.0, 3.0, 4.0]).unwrap();
            let barrier = Arc::new(Barrier::new(2));
            let worker_barrier = Arc::clone(&barrier);
            let worker = thread::spawn(move || {
                worker_barrier.wait();
                drop(reporter);
            });
            barrier.wait();
            let result = control.start();
            worker.join().unwrap();
            let status = control.status();
            assert!(!status.device_reporter_active);
            match result {
                Ok(()) => assert_eq!(
                    status.phase,
                    PlaybackPhase::Failed(PlaybackFault::DeviceReporterExited)
                ),
                Err(PlaybackError::MissingErrorReporter) => {
                    assert_eq!(status.phase, PlaybackPhase::Priming)
                }
                Err(error) => panic!("unexpected start outcome: {error:?}"),
            }
        }
    }

    #[test]
    fn concurrent_stop_never_reports_success_or_reuses_a_stale_generation() {
        use std::sync::Barrier;
        use std::thread;
        for _ in 0..40 {
            let (mut producer, mut consumer, mut control) = new(spec(2)).unwrap();
            let reporter = control.fault_handle().unwrap();
            producer.push(0, &[1.0, 2.0, 3.0, 4.0]).unwrap();
            producer.finish().unwrap();
            drop(producer);
            control.start().unwrap();
            let barrier = Arc::new(Barrier::new(2));
            let worker_barrier = Arc::clone(&barrier);
            let worker = thread::spawn(move || {
                worker_barrier.wait();
                let mut output = [0.0; 4];
                consumer.fill(&mut output);
                drop(consumer);
            });
            barrier.wait();
            control.request_stop().unwrap();
            worker.join().unwrap();
            drop(reporter);
            control.finish_cancel().unwrap();
            assert_eq!(control.status().phase, PlaybackPhase::Cancelled);
            assert_eq!(
                control.finish_complete().unwrap_err(),
                PlaybackError::AlreadyTerminal
            );
        }
    }
}
