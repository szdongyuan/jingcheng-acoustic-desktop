//! A physical source owner for develop's ten-second input history. Each
//! capture window obtains its own retention and writer from the source actor.

use crate::audio::{
    AcceptedDevelopHistory, CaptureCoordinator, CaptureFilterPolicy, DevelopCursorError, DevelopCursorWindow,
    DevelopHistoryError, DevelopHistoryHandoff, DevelopHistoryReady, HistoryHandoffInfo,
    RetainedBlock,
};
use crate::cpal_input::{InputChunk, InputConfig, InputCursorObserver, InputStream, StopReport};
use crate::dsp::{CaptureHighPassFilter, ChannelHighPassBank, CAPTURE_HIGHPASS_CUTOFF_HZ};
use crate::pretrigger_ring::{PinId, PretriggerRing, RawPacketQpc, RingError};
use std::mem::size_of;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

const HISTORY_SECONDS: usize = 10;

/// Shared by all resident sources in a process. It accounts for the boxed
/// history, packet and retention storage, filter state and scratch, and the
/// native callback sample pool.
pub struct ResidentMemory {
    limit: usize,
    reserved: AtomicUsize,
}

impl ResidentMemory {
    pub fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            reserved: AtomicUsize::new(0),
        })
    }

    pub fn reserved_bytes(&self) -> usize {
        self.reserved.load(Ordering::Acquire)
    }

    fn reserve(self: &Arc<Self>, bytes: usize) -> Result<ResidentAllocation, String> {
        self.reserved
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |reserved| {
                reserved
                    .checked_add(bytes)
                    .filter(|&total| total <= self.limit)
            })
            .map_err(|reserved| {
                format!("驻留采集内存不足（已预留 {reserved} 字节，此输入需 {bytes} 字节）")
            })?;
        Ok(ResidentAllocation {
            memory: Arc::clone(self),
            bytes,
        })
    }
}

struct ResidentAllocation {
    memory: Arc<ResidentMemory>,
    bytes: usize,
}

impl Drop for ResidentAllocation {
    fn drop(&mut self) {
        self.memory.reserved.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

// A temporary observation upgrade keeps the corresponding memory reservation
// alive while it briefly upgrades the native pool. Stored observers/tickets
// themselves only hold weak references and cannot retain a source or its pool.
struct ResidentSourceIdentity {
    generation: u64,
    active: AtomicBool,
    unknown_ticket: AtomicBool,
    tickets: AtomicUsize,
    max_tickets: usize,
    _allocation: Arc<ResidentAllocation>,
}

#[derive(Clone)]
pub struct ResidentCursorObserver {
    source: Weak<ResidentSourceIdentity>,
    input: InputCursorObserver,
}

/// The cursor was atomically read between the two host instants. These are
/// software observations only; scheduling can make the interval arbitrarily
/// wide and neither instant is a physical input or PLC trigger timestamp.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResidentTicketObservation {
    pub generation: u64,
    pub source_cursor: u64,
    pub observation_begin: Instant,
    pub observation_end: Instant,
    pub monotonic_seconds: f64,
}

const TICKET_AVAILABLE: u8 = 0;
const TICKET_IN_PROGRESS: u8 = 1;
const TICKET_ACCEPTED: u8 = 2;
const TICKET_UNKNOWN: u8 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResidentTicketStatus {
    Available,
    InProgress,
    Accepted,
    OutcomeUnknown,
}

struct ResidentTicketInner {
    source: Weak<ResidentSourceIdentity>,
    observation: ResidentTicketObservation,
    status: AtomicU8,
}

impl Drop for ResidentTicketInner {
    fn drop(&mut self) {
        if let Some(source) = self.source.upgrade() {
            source.tickets.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

struct TicketSlotReservation<'a> {
    source: &'a ResidentSourceIdentity,
    committed: bool,
}
impl Drop for TicketSlotReservation<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.source.tickets.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// Opaque, source-instance-bound ticket; all clones share one admission state.
#[derive(Clone)]
pub struct ResidentTriggerTicket {
    inner: Arc<ResidentTicketInner>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ResidentTicketError {
    SourceNotReady,
    SourceExpired,
    WrongSource,
    SourceFault(String),
    CursorNotPublished,
    InvalidTarget,
    Overflow,
    Capacity,
    HistoryUnavailable,
    PinRequired,
    PinNotExpected,
    Pin(RingError),
    PinRangeMismatch,
    InProgress,
    AlreadyAccepted,
    OutcomeUnknown,
    Coordinator(DevelopCursorError),
    History(DevelopHistoryError),
}

impl ResidentCursorObserver {
    /// Obtain the native application's published cursor from any thread.
    /// Neither this observer nor its tickets keep the native source alive.
    pub fn observe(&self) -> Result<ResidentTriggerTicket, ResidentTicketError> {
        let source = self
            .source
            .upgrade()
            .ok_or(ResidentTicketError::SourceExpired)?;
        if !source.active.load(Ordering::SeqCst) {
            return Err(ResidentTicketError::SourceNotReady);
        }
        if source.unknown_ticket.load(Ordering::SeqCst) {
            return Err(ResidentTicketError::OutcomeUnknown);
        }
        let observed = self
            .input
            .observe()
            .ok_or(ResidentTicketError::SourceNotReady)?;
        if !source.active.load(Ordering::SeqCst) {
            return Err(ResidentTicketError::SourceNotReady);
        }
        if source.unknown_ticket.load(Ordering::SeqCst) {
            return Err(ResidentTicketError::OutcomeUnknown);
        }
        source
            .tickets
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
                count
                    .checked_add(1)
                    .filter(|next| *next <= source.max_tickets)
            })
            .map_err(|_| ResidentTicketError::Capacity)?;
        let mut reservation = TicketSlotReservation {
            source: &source,
            committed: false,
        };
        let ticket = ResidentTriggerTicket {
            inner: Arc::new(ResidentTicketInner {
                source: Arc::downgrade(&source),
                observation: ResidentTicketObservation {
                    generation: source.generation,
                    source_cursor: observed.cursor,
                    observation_begin: observed.observation_begin,
                    observation_end: observed.observation_end,
                    monotonic_seconds: observed.monotonic_seconds,
                },
                status: AtomicU8::new(TICKET_AVAILABLE),
            }),
        };
        reservation.committed = true;
        Ok(ticket)
    }
}

impl ResidentTriggerTicket {
    pub fn observation(&self) -> ResidentTicketObservation {
        self.inner.observation
    }
    pub fn status(&self) -> ResidentTicketStatus {
        match self.inner.status.load(Ordering::SeqCst) {
            TICKET_AVAILABLE => ResidentTicketStatus::Available,
            TICKET_IN_PROGRESS => ResidentTicketStatus::InProgress,
            TICKET_ACCEPTED => ResidentTicketStatus::Accepted,
            _ => ResidentTicketStatus::OutcomeUnknown,
        }
    }
}

struct ResidentTicketClaim {
    ticket: ResidentTriggerTicket,
}

impl ResidentTicketClaim {
    fn acquire(ticket: &ResidentTriggerTicket) -> Result<Self, ResidentTicketError> {
        ticket
            .inner
            .status
            .compare_exchange(
                TICKET_AVAILABLE,
                TICKET_IN_PROGRESS,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .map_err(|status| match status {
                TICKET_IN_PROGRESS => ResidentTicketError::InProgress,
                TICKET_ACCEPTED => ResidentTicketError::AlreadyAccepted,
                _ => ResidentTicketError::OutcomeUnknown,
            })?;
        Ok(Self {
            ticket: ticket.clone(),
        })
    }
    fn accepted(&self) {
        self.ticket
            .inner
            .status
            .store(TICKET_ACCEPTED, Ordering::SeqCst);
    }
}

impl Drop for ResidentTicketClaim {
    fn drop(&mut self) {
        if self.ticket.inner.status.load(Ordering::SeqCst) != TICKET_IN_PROGRESS {
            return;
        }
        if std::thread::panicking() {
            if let Some(source) = self.ticket.inner.source.upgrade() {
                source.unknown_ticket.store(true, Ordering::SeqCst);
                source.active.store(false, Ordering::SeqCst);
            }
            self.ticket
                .inner
                .status
                .store(TICKET_UNKNOWN, Ordering::SeqCst);
        } else {
            self.ticket
                .inner
                .status
                .store(TICKET_AVAILABLE, Ordering::SeqCst);
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResidentTicketPlan {
    pub observation: ResidentTicketObservation,
    pub source_end: u64,
    pub processed_through: u64,
    pub history_range: Option<Range<u64>>,
}

pub enum ResidentTicketAdmission<'a> {
    Live {
        window: DevelopCursorWindow,
        observation: ResidentTicketObservation,
    },
    History(ResidentTicketHistory<'a>),
}

#[must_use = "preserve the original pin or complete its atomic history transfer"]
pub struct ResidentTicketHistory<'a> {
    claim: ResidentTicketClaim,
    history: DevelopHistoryHandoff<'a>,
}

#[must_use = "retry the same atomic seed or preserve its pin and samples"]
pub struct ResidentTicketReady<'a> {
    claim: ResidentTicketClaim,
    history: DevelopHistoryReady<'a>,
}

#[must_use = "retain the accepted seed and pin until durable or safely recovered"]
pub struct AcceptedResidentTicket {
    pub observation: ResidentTicketObservation,
    pub history: AcceptedDevelopHistory,
}

impl<'a> ResidentTicketHistory<'a> {
    pub fn info(&self) -> HistoryHandoffInfo {
        self.history.info()
    }
    pub fn prepare_seed(
        self,
        channels: Box<[usize]>,
        samples: Arc<[f32]>,
    ) -> Result<ResidentTicketReady<'a>, (Self, Box<[usize]>, Arc<[f32]>, DevelopHistoryError)> {
        self.prepare_seed_with_policy(channels, CaptureFilterPolicy::disabled(), samples)
    }

    pub fn prepare_seed_with_policy(
        self,
        channels: Box<[usize]>,
        policy: CaptureFilterPolicy,
        samples: Arc<[f32]>,
    ) -> Result<ResidentTicketReady<'a>, (Self, Box<[usize]>, Arc<[f32]>, DevelopHistoryError)>
    {
        let Self { claim, history } = self;
        match history.prepare_seed_with_policy(channels, policy, samples) {
            Ok(history) => Ok(ResidentTicketReady { claim, history }),
            Err((history, channels, samples, error)) => {
                Err((Self { claim, history }, channels, samples, error))
            }
        }
    }
}

impl<'a> ResidentTicketReady<'a> {
    pub fn info(&self) -> HistoryHandoffInfo {
        self.history.info()
    }
    pub fn samples(&self) -> &Arc<[f32]> {
        self.history.samples()
    }
    pub fn filter_unique_samples(&mut self, filter: impl FnOnce(&mut [f32])) -> bool {
        self.history.filter_unique_samples(filter)
    }
    /// `Err` must mean no part was accepted. A panic leaves the ticket and
    /// source in an unknown state and the original pin remains protected.
    pub fn try_handoff<E>(
        self,
        admit: impl FnOnce(HistoryHandoffInfo, &[usize], &Arc<[f32]>) -> Result<(), E>,
    ) -> Result<AcceptedResidentTicket, (Self, E)> {
        let Self { claim, history } = self;
        let observation = claim.ticket.observation();
        match history.try_handoff(admit) {
            Ok(history) => {
                claim.accepted();
                Ok(AcceptedResidentTicket {
                    observation,
                    history,
                })
            }
            Err((history, error)) => Err((Self { claim, history }, error)),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct HistoryLimits {
    pub retained_packets: usize,
    pub concurrent_windows: usize,
}

pub struct ResidentObservation {
    pub generation: u64,
    pub retained_frames: Option<Range<u64>>,
    pub native_clean_through: Option<u64>,
    pub fault: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PacketCustody {
    BeforeHandoff,
    LiveHandoffCommitted,
    HandoffUncertain,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ResidentCursorError {
    SourceNotReady,
    SourceFault(String),
    FormatMismatch,
    Capacity,
    CursorNotPublished,
    Coordinator(DevelopCursorError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResidentTailError {
    SourceNotClosed,
}

struct RetainedSourcePacket {
    chunk: InputChunk,
    custody: PacketCustody,
}

/// One stopped source's original, ordered raw packet tail. Keep the complete
/// bundle until its recovery copy is durably confirmed; samples never move out
/// independently of the process-memory lease.
#[must_use = "retain the raw tail until separately preserved"]
pub struct ResidentUnprocessedTail {
    packets: Vec<RetainedSourcePacket>,
    generation: u64,
    accepted_through: u64,
    processed_through: u64,
    _allocation: Arc<ResidentAllocation>,
}

impl ResidentUnprocessedTail {
    pub fn len(&self) -> usize {
        self.packets.len()
    }
    pub fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }
    pub fn packet(&self, index: usize) -> Option<(&InputChunk, PacketCustody)> {
        self.packets
            .get(index)
            .map(|packet| (&packet.chunk, packet.custody))
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn accepted_through(&self) -> u64 {
        self.accepted_through
    }
    pub fn processed_through(&self) -> u64 {
        self.processed_through
    }
}

pub struct DevelopResidentInput {
    input: InputStream,
    identity: Arc<ResidentSourceIdentity>,
    ring: PretriggerRing,
    coordinator: CaptureCoordinator,
    inflight: Option<InputChunk>,
    highpass: Option<ChannelHighPassBank>,
    // When an in-flight packet exists, the matching prefix is already filtered.
    filtered_scratch: Box<[f32]>,
    custody: PacketCustody,
    fault: Option<String>,
    stopping: bool,
    last_stop: Option<StopReport>,
    tail_packets: Vec<RetainedSourcePacket>,
    max_windows: usize,
    _allocation: Arc<ResidentAllocation>,
}

impl DevelopResidentInput {
    pub fn open(
        config: &InputConfig,
        generation: u64,
        limits: HistoryLimits,
        memory: &Arc<ResidentMemory>,
    ) -> Result<Self, String> {
        Self::open_with_hpf(config, generation, limits, memory, true, |config| {
            InputStream::open_resident(config, None)
        })
    }

    pub fn open_checked(
        config: &InputConfig,
        generation: u64,
        limits: HistoryLimits,
        memory: &Arc<ResidentMemory>,
        expected_formats: Vec<String>,
    ) -> Result<Self, String> {
        Self::open_with_hpf(config, generation, limits, memory, true, |config| {
            InputStream::open_resident(config, Some(expected_formats))
        })
    }

    #[cfg(test)]
    fn open_with(
        config: &InputConfig,
        generation: u64,
        limits: HistoryLimits,
        memory: &Arc<ResidentMemory>,
        open: impl FnOnce(&InputConfig) -> Result<InputStream, String>,
    ) -> Result<Self, String> {
        // Only the 10 Hz synthetic ring/timing fixtures run without DSP.
        let disable_hpf_for_timing_test = config.sample_rate == 10;
        Self::open_with_hpf(config, generation, limits, memory, !disable_hpf_for_timing_test, open)
    }

    fn open_with_hpf(
        config: &InputConfig,
        generation: u64,
        limits: HistoryLimits,
        memory: &Arc<ResidentMemory>,
        enable_hpf: bool,
        open: impl FnOnce(&InputConfig) -> Result<InputStream, String>,
    ) -> Result<Self, String> {
        if enable_hpf && f64::from(config.sample_rate) <= 2.0 * CAPTURE_HIGHPASS_CUTOFF_HZ {
            return Err("驻留输入采样率必须高于 40 Hz 才能启用 20 Hz 高通滤波".into());
        }
        let capacity = (config.sample_rate as usize)
            .checked_mul(HISTORY_SECONDS)
            .and_then(|frames| frames.checked_add(config.max_callback_frames))
            .ok_or("驻留采集容量溢出")?;
        let history_bytes = PretriggerRing::required_dual_allocation_bytes(
            config.channels,
            capacity,
            limits.retained_packets,
            limits.concurrent_windows,
        )
        .map_err(|error| format!("驻留采集环的容量设置无效 ({error:?})"))?;
        let channels = usize::from(config.channels);
        let (scratch_samples, bank_bytes) = if enable_hpf {
            (
                config.max_callback_frames.checked_mul(channels).ok_or("驻留采集内存计算溢出")?,
                channels.checked_mul(size_of::<CaptureHighPassFilter>()).ok_or("驻留采集内存计算溢出")?,
            )
        } else {
            (0, 0)
        };
        let bytes = history_bytes
            .checked_add(config.preallocated_sample_bytes()?)
            .and_then(|bytes| bytes.checked_add(config.queue_capacity.checked_mul(size_of::<RetainedSourcePacket>())?))
            .and_then(|bytes| bytes.checked_add(scratch_samples.checked_mul(size_of::<f32>())?))
            .and_then(|bytes| bytes.checked_add(bank_bytes))
            .ok_or("驻留采集内存计算溢出")?;
        let allocation = Arc::new(memory.reserve(bytes)?);
        let highpass = enable_hpf
            .then(|| ChannelHighPassBank::new(channels, CAPTURE_HIGHPASS_CUTOFF_HZ, f64::from(config.sample_rate)))
            .transpose()
            .map_err(|error| format!("无法创建驻留采集高通滤波器 ({error:?})"))?;
        let mut filtered_scratch = Vec::new();
        filtered_scratch.try_reserve_exact(scratch_samples).map_err(|error| error.to_string())?;
        filtered_scratch.resize(scratch_samples, 0.0);
        // A raw tail contains at most the preallocated native pool, including
        // the inflight slot. Reserve its metadata before starting the stream.
        let mut tail_packets = Vec::new();
        tail_packets
            .try_reserve_exact(config.queue_capacity)
            .map_err(|error| error.to_string())?;
        let ring = PretriggerRing::new_dual(
            generation,
            config.sample_rate,
            config.channels,
            capacity,
            limits.retained_packets,
            limits.concurrent_windows,
            history_bytes,
        )
        .map_err(|error| format!("无法创建驻留采集环 ({error:?})"))?;
        let mut coordinator =
            CaptureCoordinator::new(config.sample_rate, usize::from(config.channels))
                .map_err(|error| format!("无法创建驻留采集窗口 ({error:?})"))?;
        coordinator
            .bind_develop_generation(generation)
            .map_err(|error| format!("无法绑定驻留输入流代数 ({error:?})"))?;
        let input = open(config)?;
        let identity = Arc::new(ResidentSourceIdentity {
            generation,
            active: AtomicBool::new(false),
            unknown_ticket: AtomicBool::new(false),
            tickets: AtomicUsize::new(0),
            max_tickets: limits.concurrent_windows,
            _allocation: Arc::clone(&allocation),
        });
        Ok(Self {
            input,
            identity,
            ring,
            coordinator,
            inflight: None,
            highpass,
            filtered_scratch: filtered_scratch.into_boxed_slice(),
            custody: PacketCustody::BeforeHandoff,
            fault: None,
            stopping: false,
            last_stop: None,
            tail_packets,
            max_windows: limits.concurrent_windows,
            _allocation: allocation,
        })
    }

    pub fn start(&mut self) -> Result<(), String> {
        if self.fault.is_some() || self.stopping {
            return Err("已故障的驻留源需要完成退出后重新打开".into());
        }
        self.input.start()?;
        self.identity.active.store(true, Ordering::SeqCst);
        Ok(())
    }

    pub fn cursor_observer(&self) -> ResidentCursorObserver {
        ResidentCursorObserver {
            source: Arc::downgrade(&self.identity),
            input: self.input.cursor_observer(),
        }
    }

    /// Calculate the exact retained prefix for this ticket without reserving
    /// or changing it. The serial source actor must reserve the returned range
    /// in the same turn, then call `prepare_observed`; the latter rechecks all
    /// boundaries. The writer route and bounded seed memory must be reserved
    /// before transferring a seed. An evicted range is never shifted forward.
    pub fn plan_observed(
        &self,
        ticket: &ResidentTriggerTicket,
        target_frames: u64,
    ) -> Result<ResidentTicketPlan, ResidentTicketError> {
        match ticket.status() {
            ResidentTicketStatus::Available => {}
            ResidentTicketStatus::InProgress => return Err(ResidentTicketError::InProgress),
            ResidentTicketStatus::Accepted => return Err(ResidentTicketError::AlreadyAccepted),
            ResidentTicketStatus::OutcomeUnknown => {
                return Err(ResidentTicketError::OutcomeUnknown)
            }
        }
        let original = ticket
            .inner
            .source
            .upgrade()
            .ok_or(ResidentTicketError::SourceExpired)?;
        if !Arc::ptr_eq(&original, &self.identity) || original.generation != self.ring.generation()
        {
            return Err(ResidentTicketError::WrongSource);
        }
        if self.identity.unknown_ticket.load(Ordering::SeqCst) {
            return Err(ResidentTicketError::OutcomeUnknown);
        }
        if self.stopping || !self.identity.active.load(Ordering::SeqCst) {
            return Err(ResidentTicketError::SourceNotReady);
        }
        if let Some(fault) = &self.fault {
            return Err(ResidentTicketError::SourceFault(fault.clone()));
        }
        if self.input.check_timeout(Duration::from_secs(3)).is_some()
            || self.input.fault().is_some()
            || self.input.backend_faults() != 0
        {
            return Err(ResidentTicketError::SourceFault(
                "驻留音频输入已发生故障".into(),
            ));
        }
        if self.inflight.is_some() && self.custody != PacketCustody::BeforeHandoff {
            return Err(ResidentTicketError::SourceFault(
                "驻留输入交接尚未确认".into(),
            ));
        }
        if self.coordinator.owner_count() >= self.max_windows {
            return Err(ResidentTicketError::Capacity);
        }
        if target_frames == 0 {
            return Err(ResidentTicketError::InvalidTarget);
        }
        let observation = ticket.observation();
        let source_end = observation
            .source_cursor
            .checked_add(target_frames)
            .ok_or(ResidentTicketError::Overflow)?;
        let processed_through = self.coordinator.next_sample();
        if self.ring.retained_range().map_or(0, |range| range.end) != processed_through {
            return Err(ResidentTicketError::SourceFault(
                "驻留源与窗口游标不一致".into(),
            ));
        }
        if observation.source_cursor > self.input.accepted_through() {
            return Err(ResidentTicketError::CursorNotPublished);
        }
        let history_range = if observation.source_cursor < processed_through {
            let end = source_end.min(processed_through);
            let range = self
                .observe()
                .retained_frames
                .ok_or(ResidentTicketError::HistoryUnavailable)?;
            if observation.source_cursor < range.start || end > range.end {
                return Err(ResidentTicketError::HistoryUnavailable);
            }
            Some(observation.source_cursor..end)
        } else {
            None
        };
        Ok(ResidentTicketPlan {
            observation,
            source_end,
            processed_through,
            history_range,
        })
    }

    /// Install a single owner from the same source and ticket. The actor owns
    /// any `pin` it supplies even on error, panic, or abandoned transfer; the
    /// source never silently releases that protected history. A refused queue
    /// transfer retains the same claim, pin and preallocated seed for retry.
    pub fn prepare_observed<'a>(
        &'a mut self,
        ticket: &ResidentTriggerTicket,
        target_frames: u64,
        pin: Option<PinId>,
    ) -> Result<ResidentTicketAdmission<'a>, ResidentTicketError> {
        let plan = self.plan_observed(ticket, target_frames)?;
        let claim = ResidentTicketClaim::acquire(ticket)?;
        match plan.history_range {
            None => {
                if pin.is_some() {
                    return Err(ResidentTicketError::PinNotExpected);
                }
                let window = self
                    .coordinator
                    .request_develop_at_cursor(
                        plan.observation.generation,
                        plan.observation.monotonic_seconds,
                        plan.observation.source_cursor,
                        target_frames,
                    )
                    .map_err(ResidentTicketError::Coordinator)?;
                claim.accepted();
                Ok(ResidentTicketAdmission::Live {
                    window,
                    observation: plan.observation,
                })
            }
            Some(range) => {
                let pin = pin.ok_or(ResidentTicketError::PinRequired)?;
                if self.ring.pin_range(pin).map_err(ResidentTicketError::Pin)? != range {
                    return Err(ResidentTicketError::PinRangeMismatch);
                }
                let history = self
                    .coordinator
                    .prepare_develop_cursor_history(
                        &mut self.ring,
                        plan.observation.generation,
                        plan.observation.monotonic_seconds,
                        plan.observation.source_cursor,
                        target_frames,
                        pin,
                    )
                    .map_err(ResidentTicketError::History)?;
                Ok(ResidentTicketAdmission::History(ResidentTicketHistory {
                    claim,
                    history,
                }))
            }
        }
    }

    /// Attach a manual window to the last application-input boundary published
    /// while this source owner observes the command. The native callback may
    /// already have begun another packet; this is a software ordering boundary,
    /// not a calibrated sample time. Packets whose end was published before
    /// this read are excluded even when not yet pumped. A packet concurrently
    /// entering the callback may be ordered on either side of this observation.
    ///
    /// The actor must reserve a complete writer route and bounded fanout
    /// capacity before calling. All source generation, format, and window-count
    /// checks complete before an owner is installed.
    pub fn request_develop_at_cursor(
        &mut self,
        generation: u64,
        sample_rate: u32,
        input_channels: u16,
        target_frames: u64,
    ) -> Result<DevelopCursorWindow, ResidentCursorError> {
        if self.identity.unknown_ticket.load(Ordering::SeqCst) {
            return Err(ResidentCursorError::SourceFault("触发交接结果未知".into()));
        }
        if self.stopping {
            return Err(ResidentCursorError::SourceNotReady);
        }
        if let Some(fault) = &self.fault {
            return Err(ResidentCursorError::SourceFault(fault.clone()));
        }
        if self.input.check_timeout(Duration::from_secs(3)).is_some()
            || self.input.backend_faults() != 0
        {
            return Err(ResidentCursorError::SourceFault(
                "驻留音频输入已发生故障".into(),
            ));
        }
        if generation == 0
            || generation != self.ring.generation()
            || sample_rate != self.ring.sample_rate()
            || usize::from(input_channels) != self.ring.channels()
        {
            return Err(ResidentCursorError::FormatMismatch);
        }
        if self.coordinator.owner_count() >= self.max_windows {
            return Err(ResidentCursorError::Capacity);
        }
        if self.inflight.is_some() && self.custody != PacketCustody::BeforeHandoff {
            return Err(ResidentCursorError::SourceFault(
                "驻留输入交接尚未确认".into(),
            ));
        }
        let observed = Instant::now();
        let requested = self
            .input
            .trigger_seconds(observed)
            .map_err(|_| ResidentCursorError::SourceNotReady)?;
        let published = self.input.accepted_through();
        let processed = self.coordinator.next_sample();
        let ring_cursor = self.ring.retained_range().map_or(0, |range| range.end);
        if ring_cursor != processed {
            return Err(ResidentCursorError::SourceFault(
                "驻留源与窗口游标不一致".into(),
            ));
        }
        if published < processed {
            return Err(ResidentCursorError::CursorNotPublished);
        }
        if self.input.fault().is_some() || self.input.backend_faults() != 0 {
            return Err(ResidentCursorError::SourceFault(
                "驻留音频输入已发生故障".into(),
            ));
        }
        self.coordinator
            .request_develop_at_cursor(generation, requested, published, target_frames)
            .map_err(ResidentCursorError::Coordinator)
    }

    /// One bounded trip through the native input queue. Disk and SQLite wait
    /// on their own workers. Keep a rejected input packet in its original pool.
    pub fn pump(&mut self, max_packets: usize) -> Result<usize, String> {
        self.pump_to(max_packets, |_| Ok(false))
    }

    /// The sink takes custody of every planned slice before it returns `true`.
    /// Returning `false` accepts none and leaves the original packet to retry.
    /// An error or unwind halts the source and retains the original packet.
    pub fn pump_to(
        &mut self,
        max_packets: usize,
        mut handoff: impl FnMut(&[RetainedBlock<'_>]) -> Result<bool, String>,
    ) -> Result<usize, String> {
        if self.identity.unknown_ticket.load(Ordering::SeqCst) {
            return self.fail("触发交接结果未知".into());
        }
        if let Some(fault) = &self.fault {
            return Err(fault.clone());
        }
        let mut count = 0;
        while count < max_packets {
            if self.inflight.is_none() {
                self.inflight = self.input.try_recv();
                self.custody = PacketCustody::BeforeHandoff;
                if let (Some(packet), Some(highpass)) = (&self.inflight, &mut self.highpass) {
                    let raw = packet.as_audio_block().data;
                    if let Err(error) = highpass.process_interleaved_into(raw, &mut self.filtered_scratch[..raw.len()]) {
                        return self.fail(format!("驻留采集高通滤波失败 ({error:?})"));
                    }
                }
            }
            let Some(packet) = &self.inflight else { break };
            let block = packet.as_audio_block();
            let sample_start = block.sample_start;
            let samples = block.data;
            let filtered = self.highpass.as_ref().map(|_| &self.filtered_scratch[..samples.len()]);
            let qpc = packet.wasapi_qpc_diagnostic().map(|stamp| RawPacketQpc {
                capture_nanos: stamp.capture_nanos,
                callback_nanos: stamp.callback_nanos,
            });
            let plan = match self.coordinator.prepare_block_with_filtered(block, filtered) {
                Ok(plan) => plan,
                Err(error) => return self.fail(format!("无法连续建立录音窗口 ({error:?})")),
            };
            if !plan.retained().is_empty() {
                let accepted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    handoff(plan.retained())
                }));
                match accepted {
                    Ok(Ok(true)) => {}
                    Ok(Ok(false)) => break,
                    outcome => {
                        let message = match outcome {
                            Ok(Err(detail)) => detail,
                            _ => "录音块交接结果未知".into(),
                        };
                        drop(plan);
                        self.custody = PacketCustody::HandoffUncertain;
                        return self.fail(message);
                    }
                }
            }
            plan.commit();
            self.custody = PacketCustody::LiveHandoffCommitted;
            if let Err(error) = self
                .ring
                .push_dual(self.ring.generation(), sample_start, samples, filtered.unwrap_or(samples), qpc)
            {
                return self.fail(format!("无法连续保留输入包 ({error:?})"));
            }
            self.inflight = None;
            count += 1;
        }
        let fault = self.input.check_timeout(Duration::from_secs(3));
        let backend_faults = self.input.backend_faults();
        if fault.is_some() || backend_faults != 0 {
            return self.fail(format!("驻留音频输入故障 ({fault:?}, {backend_faults})"));
        }
        Ok(count)
    }

    pub fn observe(&self) -> ResidentObservation {
        let logical_frames = u64::from(self.ring.sample_rate()) * HISTORY_SECONDS as u64;
        let retained = self
            .ring
            .retained_range()
            .map(|range| range.start.max(range.end.saturating_sub(logical_frames))..range.end);
        let native = self
            .input
            .clean_through_frames()
            .zip(retained.as_ref())
            .map(|(clean, range)| clean.min(range.end));
        ResidentObservation {
            generation: self.ring.generation(),
            retained_frames: retained,
            native_clean_through: native,
            fault: self.fault.clone(),
        }
    }

    pub fn stable_accepted_through(&self) -> Option<u64> {
        self.input.stable_accepted_through()
    }

    pub fn supports_clean_prefix(&self) -> bool {
        self.input.supports_clean_prefix()
    }

    pub fn positive_full_scale(&self) -> f32 {
        self.input.positive_full_scale()
    }

    /// Borrow the same source range and pin owner for trigger resolution.
    pub fn history(&mut self) -> &mut PretriggerRing {
        &mut self.ring
    }

    /// A serial actor uses this pair to transfer a retained prefix and attach
    /// its live continuation before pumping another native packet.
    pub fn capture_parts(&mut self) -> (&mut CaptureCoordinator, &mut PretriggerRing) {
        (&mut self.coordinator, &mut self.ring)
    }

    pub fn stop(&mut self, timeout: Duration) -> StopReport {
        self.identity.active.store(false, Ordering::SeqCst);
        self.stopping = true;
        let report = self.input.stop(timeout);
        self.last_stop = Some(report.clone());
        report
    }

    /// Transfer all original raw packets after the same native source has
    /// closed and callbacks have quiesced. The first packet may already be
    /// committed or uncertain; retain that tag and never blindly replay it.
    /// The remaining queued packets were not handed to the coordinator.
    pub fn retain_unprocessed_tail(
        &mut self,
    ) -> Result<ResidentUnprocessedTail, ResidentTailError> {
        let report = self
            .last_stop
            .clone()
            .ok_or(ResidentTailError::SourceNotClosed)?;
        if !self.input.closed_and_quiescent(&report) {
            return Err(ResidentTailError::SourceNotClosed);
        }
        Ok(self.drain_tail())
    }

    /// A driver that refuses to close may still have a stable application
    /// prefix. Its driver lease stays quarantined and cannot certify a run.
    pub fn can_drain_tail(&self) -> bool {
        self.last_stop
            .as_ref()
            .is_some_and(|report| report.quiescent)
            || (self.stopping
                && !self.input.stop_waiting()
                && self.input.application_prefix_sealed())
    }

    pub fn take_sealed_tail(&mut self) -> Option<ResidentUnprocessedTail> {
        self.can_drain_tail().then(|| self.drain_tail())
    }

    fn drain_tail(&mut self) -> ResidentUnprocessedTail {
        let mut packets = std::mem::take(&mut self.tail_packets);
        if let Some(chunk) = self.inflight.take() {
            packets.push(RetainedSourcePacket {
                chunk,
                custody: self.custody,
            });
        }
        while let Some(chunk) = self.input.try_recv() {
            packets.push(RetainedSourcePacket {
                chunk,
                custody: PacketCustody::BeforeHandoff,
            });
        }
        ResidentUnprocessedTail {
            packets,
            generation: self.ring.generation(),
            accepted_through: self.input.accepted_through(),
            processed_through: self.coordinator.next_sample(),
            _allocation: Arc::clone(&self._allocation),
        }
    }

    pub fn retained_input_packet(&self) -> Option<(&InputChunk, PacketCustody)> {
        self.inflight.as_ref().map(|packet| (packet, self.custody))
    }

    pub fn try_share_wasapi_monitor(&self) -> Result<crate::audio_process_lease::WasapiMonitorPermit, String> {
        self.input.try_share_wasapi_monitor()
    }

    fn fail<T>(&mut self, detail: String) -> Result<T, String> {
        self.identity.active.store(false, Ordering::SeqCst);
        self.fault = Some(detail.clone());
        Err(detail)
    }
}

impl Drop for DevelopResidentInput {
    fn drop(&mut self) {
        self.identity.active.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpal_input::HostKind;

    fn configuration() -> InputConfig {
        InputConfig {
            dyblue: None,
            host: HostKind::Wasapi,
            device_id: "test-source".into(),
            sample_rate: 10,
            channels: 2,
            channel_scales_v: vec![1.0; 2],
            max_callback_frames: 8,
            queue_capacity: 8,
        }
    }

    fn limits() -> HistoryLimits {
        HistoryLimits {
            retained_packets: 160,
            concurrent_windows: 6,
        }
    }

    #[test]
    fn every_source_reserves_the_same_process_budget_before_opening() {
        let config = InputConfig { sample_rate: 100, ..configuration() };
        let estimate = PretriggerRing::required_dual_allocation_bytes(2, 1008, 160, 6).unwrap()
            + config.preallocated_sample_bytes().unwrap()
            + config.queue_capacity * size_of::<RetainedSourcePacket>()
            + config.max_callback_frames * 2 * size_of::<f32>()
            + 2 * size_of::<CaptureHighPassFilter>();
        let memory = ResidentMemory::new(estimate);
        let first = DevelopResidentInput::open_with(
            &config,
            1,
            limits(),
            &memory,
            InputStream::synthetic,
        )
        .unwrap();
        assert_eq!(memory.reserved_bytes(), estimate);
        assert!(DevelopResidentInput::open_with(
            &config,
            2,
            limits(),
            &memory,
            |_| panic!("driver opens after memory admission")
        )
        .is_err());
        drop(first);
        assert_eq!(memory.reserved_bytes(), 0);
    }

    #[test]
    fn the_source_keeps_absolute_contiguous_history_and_respects_bounded_pumps() {
        let memory = ResidentMemory::new(1 << 20);
        let mut owner = DevelopResidentInput::open_with(
            &configuration(),
            7,
            limits(),
            &memory,
            InputStream::synthetic,
        )
        .unwrap();
        owner.input.synthetic_push(&[0.5, 0.25, -0.5, -0.25], None);
        owner.input.synthetic_push(&[0.125, -0.125], None);
        assert_eq!(owner.pump(1), Ok(1));
        assert_eq!(owner.observe().retained_frames, Some(0..2));
        assert_eq!(owner.pump(1), Ok(1));
        assert_eq!(owner.observe().retained_frames, Some(0..3));
        assert_eq!(owner.capture_parts().0.next_sample(), 3);
        assert_eq!(owner.observe().generation, 7);
        assert!(owner.observe().native_clean_through.is_none());
    }

    #[test]
    fn reported_retention_excludes_the_extra_callback_capacity() {
        let memory = ResidentMemory::new(1 << 20);
        let mut owner = DevelopResidentInput::open_with(
            &configuration(),
            7,
            limits(),
            &memory,
            InputStream::synthetic,
        )
        .unwrap();
        for _ in 0..15 {
            owner.input.synthetic_push(&[0.25; 16], None);
            assert_eq!(owner.pump(1), Ok(1));
        }
        assert_eq!(owner.history().retained_range(), Some(12..120));
        assert_eq!(owner.observe().retained_frames, Some(20..120));
    }

    #[test]
    fn live_window_backpressure_keeps_one_raw_packet_and_both_source_cursors() {
        use crate::audio::{CaptureBounds, TimingQuality};
        use crate::candidate_coverage::DevelopCandidateCoverage;
        use crate::pretrigger_alignment::retained_candidates;
        use crate::pretrigger_ring::{GenerationTrigger, RetentionRequest, RetentionResolution};
        use crate::qpc_alignment::TriggerQpc;

        let memory = ResidentMemory::new(1 << 20);
        let mut config = configuration();
        config.sample_rate = 1_000;
        let mut source =
            DevelopResidentInput::open_with(&config, 11, limits(), &memory, InputStream::synthetic)
                .unwrap();
        let push_packet = |input: &InputStream, start: u32| {
            let samples: Vec<_> = (start..start + 8)
                .flat_map(|sample| [sample as f32, sample as f32 + 0.5])
                .collect();
            let qpc = 1_000_000_000 + u128::from(start) * 1_000_000;
            input.synthetic_push_with_qpc(&samples, None, qpc, qpc + 10_000_000);
        };
        push_packet(&source.input, 0);
        push_packet(&source.input, 8);
        assert_eq!(source.pump(2), Ok(2));
        let trigger = GenerationTrigger {
            generation: 11,
            qpc: TriggerQpc::new(10_045_000, 10_000_000).unwrap(),
        };
        let (coordinator, ring) = source.capture_parts();
        let mut reservation = None;
        ring.reserve_develop_retention(
            RetentionRequest {
                trigger,
                assumed_errors: None,
                max_adjacent_error_ns: 1000,
                business_frames: 20,
            },
            16,
            &mut reservation,
        )
        .unwrap();
        let guard = ring
            .install_reserved_retention(reservation.unwrap())
            .unwrap();
        let coverage = DevelopCandidateCoverage::new(
            retained_candidates(ring, trigger, None, 1000).unwrap(),
            20,
        )
        .unwrap();
        let RetentionResolution::Pinned(pin) =
            ring.resolve_develop_retention(guard, &coverage).unwrap()
        else {
            panic!("需要保留触发帧起始的历史")
        };
        let accepted = coordinator
            .prepare_develop_history(
                ring,
                &coverage,
                pin,
                CaptureBounds {
                    requested_monotonic_seconds: 0.0,
                    attach_sample: 5,
                    attach_monotonic_seconds: 0.0,
                    timing_quality: TimingQuality::UnverifiedCaptureClock,
                    warmup_frames: 0,
                    target_frames: 20,
                    retained_start: 5,
                    retained_end: 25,
                },
            )
            .ok()
            .unwrap()
            .prepare_seed(vec![0].into_boxed_slice(), Arc::from(vec![0.0; 11]))
            .ok()
            .unwrap()
            .try_handoff(|_, _, _| Ok::<(), ()>(()))
            .ok()
            .unwrap();
        assert_eq!(
            &accepted.samples()[..],
            &[5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 11.0, 12.0, 13.0, 14.0, 15.0]
        );

        push_packet(&source.input, 16);
        assert_eq!(
            source.pump_to(1, |blocks| {
                assert_eq!(blocks.len(), 1);
                assert_eq!(blocks[0].sample_start, 11);
                Ok(false)
            }),
            Ok(0)
        );
        let (pending, custody) = source.retained_input_packet().unwrap();
        assert_eq!(pending.as_audio_block().sample_start, 16);
        assert_eq!(custody, PacketCustody::BeforeHandoff);
        assert_eq!(source.observe().retained_frames, Some(0..16));
        assert_eq!(source.capture_parts().0.next_sample(), 16);
        assert_eq!(
            source.pump_to(1, |blocks| {
                assert_eq!(blocks[0].capture_id, accepted.capture_id());
                assert_eq!((blocks[0].sample_start, blocks[0].data[0]), (11, 16.0));
                Ok(true)
            }),
            Ok(1)
        );
        assert!(source.retained_input_packet().is_none());
        assert_eq!(source.observe().retained_frames, Some(0..24));
        assert_eq!(source.capture_parts().0.next_sample(), 24);
    }

    #[test]
    fn manual_cursor_excludes_published_backlog_and_retries_both_live_owners() {
        let memory = ResidentMemory::new(1 << 20);
        let mut config = configuration();
        config.sample_rate = 1_000;
        let mut source =
            DevelopResidentInput::open_with(&config, 11, limits(), &memory, InputStream::synthetic)
                .unwrap();
        let first = source.request_develop_at_cursor(11, 1_000, 2, 6).unwrap();
        assert_eq!((first.source_start, first.source_end), (0, 6));
        source.input.synthetic_push(&[0.0, 0.5, 1.0, 1.5], None);
        source.input.synthetic_push(&[2.0, 2.5, 3.0, 3.5], None);
        source
            .pump_to(1, |blocks| {
                assert_eq!(
                    (
                        blocks[0].capture_id,
                        blocks[0].sample_start,
                        blocks[0].sample_end
                    ),
                    (first.capture_id, 0, 2)
                );
                Ok(true)
            })
            .unwrap();
        let second = source.request_develop_at_cursor(11, 1_000, 2, 4).unwrap();
        assert_eq!((second.source_start, second.source_end), (4, 8));
        assert!(source
            .capture_parts()
            .0
            .snapshot(second.capture_id)
            .unwrap()
            .bounds
            .is_none());
        source
            .pump_to(1, |blocks| {
                assert_eq!(blocks.len(), 1);
                assert_eq!(
                    (
                        blocks[0].capture_id,
                        blocks[0].sample_start,
                        blocks[0].sample_end
                    ),
                    (first.capture_id, 2, 4)
                );
                Ok(true)
            })
            .unwrap();
        source.input.synthetic_push(&[4.0, 4.5, 5.0, 5.5], None);
        assert_eq!(
            source.pump_to(1, |blocks| {
                assert_eq!(blocks.len(), 2);
                assert_eq!(
                    (
                        blocks[1].capture_id,
                        blocks[1].sample_start,
                        blocks[1].sample_end
                    ),
                    (second.capture_id, 0, 2)
                );
                Ok(false)
            }),
            Ok(0)
        );
        assert_eq!(
            source
                .capture_parts()
                .0
                .snapshot(first.capture_id)
                .unwrap()
                .retained_frames,
            4
        );
        assert_eq!(
            source
                .capture_parts()
                .0
                .snapshot(second.capture_id)
                .unwrap()
                .retained_frames,
            0
        );
        assert_eq!(
            source
                .retained_input_packet()
                .unwrap()
                .0
                .as_audio_block()
                .sample_start,
            4
        );
        source
            .pump_to(1, |blocks| {
                assert_eq!(blocks.len(), 2);
                assert_eq!(
                    (
                        blocks[0].capture_id,
                        blocks[0].sample_start,
                        blocks[0].sample_end
                    ),
                    (first.capture_id, 4, 6)
                );
                assert_eq!(
                    (
                        blocks[1].capture_id,
                        blocks[1].sample_start,
                        blocks[1].sample_end
                    ),
                    (second.capture_id, 0, 2)
                );
                assert_eq!(blocks[1].data, &[4.0, 4.5, 5.0, 5.5]);
                Ok(true)
            })
            .unwrap();
        source.input.synthetic_push(&[6.0, 6.5, 7.0, 7.5], None);
        source
            .pump_to(1, |blocks| {
                assert_eq!(blocks.len(), 1);
                assert_eq!(
                    (
                        blocks[0].capture_id,
                        blocks[0].sample_start,
                        blocks[0].sample_end
                    ),
                    (second.capture_id, 2, 4)
                );
                assert_eq!(blocks[0].data, &[6.0, 6.5, 7.0, 7.5]);
                Ok(true)
            })
            .unwrap();
        assert!(
            source
                .capture_parts()
                .0
                .snapshot(first.capture_id)
                .unwrap()
                .complete
        );
        assert!(
            source
                .capture_parts()
                .0
                .snapshot(second.capture_id)
                .unwrap()
                .complete
        );
    }

    #[test]
    fn manual_cursor_rejects_wrong_format_capacity_and_unpublished_cursor() {
        let memory = ResidentMemory::new(1 << 20);
        let mut limit = limits();
        limit.concurrent_windows = 1;
        let mut source = DevelopResidentInput::open_with(
            &configuration(),
            7,
            limit,
            &memory,
            InputStream::synthetic,
        )
        .unwrap();
        assert_eq!(
            source.request_develop_at_cursor(8, 10, 2, 2),
            Err(ResidentCursorError::FormatMismatch)
        );
        assert_eq!(
            source.request_develop_at_cursor(7, 11, 2, 2),
            Err(ResidentCursorError::FormatMismatch)
        );
        assert_eq!(
            source.request_develop_at_cursor(7, 10, 1, 2),
            Err(ResidentCursorError::FormatMismatch)
        );
        assert!(source.request_develop_at_cursor(7, 10, 2, 2).is_ok());
        assert_eq!(
            source.request_develop_at_cursor(7, 10, 2, 2),
            Err(ResidentCursorError::Capacity)
        );
        source.stop(Duration::ZERO);
        assert_eq!(
            source.request_develop_at_cursor(7, 10, 2, 2),
            Err(ResidentCursorError::SourceNotReady)
        );

        let mut source = DevelopResidentInput::open_with(
            &configuration(),
            7,
            limits(),
            &memory,
            InputStream::synthetic,
        )
        .unwrap();
        // Model a packet popped after its queue push but before the native
        // callback published its accepted_through value.
        let raw = [0.0, 0.5, 1.0, 1.5];
        let (coordinator, ring) = source.capture_parts();
        coordinator
            .push_block(crate::audio::AudioBlock {
                sample_start: 0,
                data: &raw,
                callback_monotonic_seconds: 0.1,
                capture_delay_seconds: None,
                capture_clock_verified: false,
                input_overflow: false,
            })
            .unwrap();
        ring.push_dual(7, 0, &raw, &raw, None).unwrap();
        assert_eq!(
            source.request_develop_at_cursor(7, 10, 2, 2),
            Err(ResidentCursorError::CursorNotPublished)
        );
        assert_eq!(source.capture_parts().0.owner_count(), 0);
    }

    #[test]
    fn stopped_raw_tail_keeps_packet_order_and_resident_memory_lease() {
        let memory = ResidentMemory::new(1 << 20);
        let mut source = DevelopResidentInput::open_with(
            &configuration(),
            7,
            limits(),
            &memory,
            InputStream::synthetic,
        )
        .unwrap();
        source.request_develop_at_cursor(7, 10, 2, 8).unwrap();
        source.input.synthetic_push(&[0.0, 0.5, 1.0, 1.5], None);
        source.input.synthetic_push(&[2.0, 2.5], None);
        assert_eq!(source.pump_to(1, |_| Ok(false)), Ok(0));
        assert!(matches!(
            source.retain_unprocessed_tail(),
            Err(ResidentTailError::SourceNotClosed)
        ));
        assert_eq!(
            source
                .retained_input_packet()
                .unwrap()
                .0
                .as_audio_block()
                .sample_start,
            0
        );
        source.stop(Duration::ZERO);
        let reserved = memory.reserved_bytes();
        let tail = source.retain_unprocessed_tail().ok().unwrap();
        assert_eq!(
            (
                tail.generation(),
                tail.processed_through(),
                tail.accepted_through()
            ),
            (7, 0, 3)
        );
        assert_eq!(tail.len(), 2);
        assert_eq!(
            (
                tail.packet(0).unwrap().0.as_audio_block().sample_start,
                tail.packet(0).unwrap().1
            ),
            (0, PacketCustody::BeforeHandoff)
        );
        assert_eq!(
            (
                tail.packet(1).unwrap().0.as_audio_block().sample_start,
                tail.packet(1).unwrap().1
            ),
            (2, PacketCustody::BeforeHandoff)
        );
        drop(source);
        assert_eq!(memory.reserved_bytes(), reserved);
        assert_eq!(
            tail.packet(0).unwrap().0.as_audio_block().data,
            &[0.0, 0.5, 1.0, 1.5]
        );
        drop(tail);
        assert_eq!(memory.reserved_bytes(), 0);
    }

    #[test]
    fn stopped_raw_tail_never_calls_a_committed_packet_unprocessed() {
        let memory = ResidentMemory::new(1 << 20);
        let mut limit = limits();
        limit.retained_packets = 1;
        let mut source = DevelopResidentInput::open_with(
            &configuration(),
            7,
            limit,
            &memory,
            InputStream::synthetic,
        )
        .unwrap();
        source.input.synthetic_push(&[0.0, 0.5, 1.0, 1.5], None);
        source.pump(1).unwrap();
        let pin = source.history().pin(7, 0..1).unwrap();
        source.request_develop_at_cursor(7, 10, 2, 6).unwrap();
        source.input.synthetic_push(&[2.0, 2.5, 3.0, 3.5], None);
        source.input.synthetic_push(&[4.0, 4.5], None);
        assert!(source.pump_to(1, |_| Ok(true)).is_err());
        assert_eq!(
            source.retained_input_packet().unwrap().1,
            PacketCustody::LiveHandoffCommitted
        );
        source.stop(Duration::ZERO);
        let tail = source.retain_unprocessed_tail().ok().unwrap();
        assert_eq!(tail.len(), 2);
        assert_eq!(
            (
                tail.packet(0).unwrap().0.as_audio_block().sample_start,
                tail.packet(0).unwrap().1
            ),
            (2, PacketCustody::LiveHandoffCommitted)
        );
        assert_eq!(
            (
                tail.packet(1).unwrap().0.as_audio_block().sample_start,
                tail.packet(1).unwrap().1
            ),
            (4, PacketCustody::BeforeHandoff)
        );
        assert_eq!(source.history().pin_range(pin), Ok(0..1));
    }

    fn observable_source(generation: u64) -> (DevelopResidentInput, Arc<ResidentMemory>) {
        let memory = ResidentMemory::new(1 << 20);
        let mut config = configuration();
        config.sample_rate = 1_000;
        let source = DevelopResidentInput::open_with(
            &config,
            generation,
            limits(),
            &memory,
            InputStream::synthetic,
        )
        .unwrap();
        // The synthetic input is already started without a native device.
        source.identity.active.store(true, Ordering::SeqCst);
        (source, memory)
    }

    #[test]
    fn endpoint_larger_than_the_dual_plane_budget_is_refused_before_open() {
        let config = InputConfig { sample_rate: 192_000, channels: 16, channel_scales_v: vec![1.0; 16], max_callback_frames: 4096,
            queue_capacity: 256, ..configuration() };
        let memory = ResidentMemory::new(256 * 1024 * 1024);
        let result = DevelopResidentInput::open_with_hpf(&config, 11, limits(), &memory, true,
            |_| panic!("a raw-only budget must not open a dual-plane endpoint"));
        assert!(result.err().unwrap().contains("驻留采集内存不足"));
        assert_eq!(memory.reserved_bytes(), 0);
    }

    #[test]
    fn rejects_invalid_production_hpf_geometry_before_open() {
        let mut config = configuration();
        config.sample_rate = 40;
        let memory = ResidentMemory::new(1 << 20);
        let result = DevelopResidentInput::open_with_hpf(&config, 11, limits(), &memory, true,
            |_| panic!("invalid filter geometry must be rejected before opening"));
        assert!(result.is_err());
        assert_eq!(memory.reserved_bytes(), 0);
    }

    #[test]
    fn filtered_history_and_partial_live_retry_match_one_continuous_pass() {
        use crate::audio::CaptureFilterPolicy;
        use crate::dsp::{ChannelHighPassBank, CAPTURE_HIGHPASS_CUTOFF_HZ};
        const RATE: u32 = 8_000;
        const SECONDS: usize = 3;
        let mut config = configuration();
        config.sample_rate = RATE;
        config.max_callback_frames = 1000;
        let memory = ResidentMemory::new(2 << 20);
        let mut source = DevelopResidentInput::open_with_hpf(&config, 11, limits(), &memory, true, InputStream::synthetic).unwrap();
        source.identity.active.store(true, Ordering::SeqCst);
        let raw: Vec<f32> = (0..RATE as usize * SECONDS).flat_map(|frame| {
            let t = frame as f64 / f64::from(RATE);
            let signal = |hz: f64| (std::f64::consts::TAU * t * hz).sin() as f32;
            let sample = 0.3 * signal(5.0) + 0.2 * signal(1000.0);
            [sample, sample]
        }).collect();
        let mut filtered = vec![0.; raw.len()];
        ChannelHighPassBank::new(2, CAPTURE_HIGHPASS_CUTOFF_HZ, f64::from(RATE)).unwrap()
            .process_interleaved_masked_into(&raw, &mut filtered, Some(1)).unwrap();
        let policy = CaptureFilterPolicy { highpass_20hz_enabled: true, vibration_channel: Some(1), cutoff_milli_hz: 0 };
        let start = 1000;
        for packet in raw[..2 * start].chunks(2000) {
            source.input.synthetic_push(packet, None);
            assert_eq!(source.pump(1), Ok(1));
        }
        let observer = source.cursor_observer();
        let refused = observer.observe().unwrap();
        let ticket = observer.observe().unwrap();
        let raw_ticket = observer.observe().unwrap();
        let reservation = memory.reserved_bytes();
        let split = 16_000;
        for packet in raw[2 * start..2 * split].chunks(2000) {
            source.input.synthetic_push(packet, None);
            assert_eq!(source.pump(1), Ok(1));
        }
        let end = raw.len() / 2 - 17;
        let frames = (end - start) as u64;
        let range = start as u64..split as u64;
        let mut seeded = vec![];
        let mut id = 0;
        for (ticket, accept) in [(&refused, false), (&ticket, true)] {
            let pin = source.history().pin(11, range.clone()).unwrap();
            let ResidentTicketAdmission::History(history) = source.prepare_observed(ticket, frames, Some(pin)).ok().unwrap() else { panic!("expected seed") };
            let ready = history.prepare_seed_with_policy(vec![0, 1].into_boxed_slice(), policy,
                Arc::from(vec![0.; 2 * (split - start)])).ok().unwrap();
            assert!(ready.samples().as_ref() == &filtered[2 * start..2 * split], "seed must match one continuous pass");
            let outcome = ready.try_handoff(|_, _, samples| {
                if !accept { return Err(()); }
                seeded.extend_from_slice(samples);
                Ok(())
            }).map_err(|(_, ())| ());
            match outcome {
                Ok(accepted) => {
                    assert!(accept);
                    id = accepted.history.capture_id();
                    assert_eq!(source.history().acknowledge_transfer(pin, crate::pretrigger_ring::TransferAcknowledgement::WriterQueueAccepted), Ok(true));
                }
                Err(()) => {
                    assert!(!accept);
                    let mut recovery = vec![0.; 2 * (split - start)];
                    source.history().copy_projected_for_recovery_with_policy(pin, &[0, 1], policy, &mut recovery).unwrap();
                    assert_eq!(recovery, filtered[2 * start..2 * split]);
                }
            }
        }
        // Admit a concurrent raw/calibration window on the same source and pin table.
        let raw_pin = source.history().pin(11, range).unwrap();
        let ResidentTicketAdmission::History(raw_history) = source
            .prepare_observed(&raw_ticket, frames, Some(raw_pin)).ok().unwrap()
        else {
            panic!("expected raw seed");
        };
        let raw_ready = raw_history.prepare_seed_with_policy(
            vec![0, 1].into_boxed_slice(), CaptureFilterPolicy::disabled(),
            Arc::from(vec![0.; 2 * (split - start)]),
        ).ok().unwrap();
        let raw_window = raw_ready.try_handoff(|_, _, samples| {
            assert!(samples.as_ref() == &raw[2 * start..2 * split]);
            Ok::<_, ()>(())
        }).ok().unwrap();
        let raw_id = raw_window.history.capture_id();
        assert_eq!(memory.reserved_bytes(), reservation);
        for (index, packet) in raw[2 * split..].chunks(2000).enumerate() {
            source.input.synthetic_push(packet, None);
            let check = |blocks: &[RetainedBlock<'_>]| {
                let block = blocks.iter().find(|b| b.capture_id == id).unwrap();
                let raw_block = blocks.iter().find(|b| b.capture_id == raw_id).unwrap();
                let range = 2 * (start + block.sample_start as usize)..2 * (start + block.sample_end as usize);
                assert_eq!(block.data, &raw[range.clone()]);
                assert_eq!(raw_block.data, block.data);
                let samples = block.filtered.expect("continuous filtered plane");
                for (frame, expected) in samples.chunks_exact(2).zip(filtered[range].chunks_exact(2)) {
                    assert_eq!(frame[0], expected[0]);
                }
            };
            if index == 0 {
                assert_eq!(source.pump_to(1, |blocks| { check(blocks); Ok(false) }), Ok(0));
            }
            assert_eq!(source.pump_to(1, |blocks| {
                check(blocks);
                let live = blocks.iter().find(|block| block.capture_id == id).unwrap();
                for (raw, filtered) in live.data.chunks_exact(2).zip(live.filtered.unwrap().chunks_exact(2)) {
                    seeded.extend([filtered[0], raw[1]]);
                }
                Ok(true)
            }), Ok(1));
        }
        assert_eq!(seeded, filtered[2 * start..2 * end]);
        let amplitude = |hz: f64| {
            let (sin, cos) = seeded.chunks_exact(2).enumerate().filter(|(i, _)| (RATE as usize..2 * RATE as usize).contains(&(i + start)))
                .fold((0.0, 0.0), |(sin, cos), (i, frame)| {
                    let angle = std::f64::consts::TAU * hz * (i + start) as f64 / f64::from(RATE);
                    (sin + f64::from(frame[0]) * angle.sin(), cos + f64::from(frame[0]) * angle.cos())
                });
            2.0 * sin.hypot(cos) / f64::from(RATE)
        };
        assert!(20.0 * (amplitude(5.0) / 0.3).log10() <= -40.0);
        assert!((20.0 * (amplitude(1000.0) / 0.2).log10()).abs() <= 0.1);
    }

    #[test]
    fn observed_cursor_retries_one_seed_and_joins_live_without_replay() {
        use crate::audio::TimingQuality;
        let (mut source, _) = observable_source(11);
        let earlier = source.request_develop_at_cursor(11, 1_000, 2, 12).unwrap();
        source
            .input
            .synthetic_push(&[0., 0.5, 1., 1.5, 2., 2.5, 3., 3.5], None);
        let observer = source.cursor_observer();
        let ticket = std::thread::spawn(move || observer.observe().ok().unwrap())
            .join()
            .unwrap();
        let retry = ticket.clone();
        assert_eq!(ticket.observation().source_cursor, 4);
        assert!(ticket.observation().observation_begin <= ticket.observation().observation_end);
        source
            .pump_to(1, |blocks| {
                assert_eq!(blocks[0].capture_id, earlier.capture_id);
                Ok(true)
            })
            .unwrap();
        source
            .input
            .synthetic_push(&[4., 4.5, 5., 5.5, 6., 6.5, 7., 7.5], None);
        source.pump_to(1, |_| Ok(true)).unwrap();
        let plan = source.plan_observed(&ticket, 6).unwrap();
        assert_eq!(plan.history_range, Some(4..8));
        let pin = source.history().pin(11, 4..8).unwrap();
        let ResidentTicketAdmission::History(history) =
            source.prepare_observed(&ticket, 6, Some(pin)).ok().unwrap()
        else {
            panic!("expected history")
        };
        assert_eq!(
            history.info().bounds.timing_quality,
            TimingQuality::PublishedCursorObservation
        );
        let ready = history
            .prepare_seed(vec![1, 0].into_boxed_slice(), Arc::from(vec![0.0; 8]))
            .ok()
            .unwrap();
        assert_eq!(&ready.samples()[..], &[4.5, 4., 5.5, 5., 6.5, 6., 7.5, 7.]);
        let original = Arc::clone(ready.samples());
        let (ready, ()) = match ready.try_handoff(|_, _, _| Err::<(), _>(())) {
            Err(failure) => failure,
            Ok(_) => panic!("queue must reject"),
        };
        assert!(Arc::ptr_eq(&original, ready.samples()));
        assert_eq!(retry.status(), ResidentTicketStatus::InProgress);
        let accepted = ready
            .try_handoff(|_, _, samples| {
                assert!(Arc::ptr_eq(samples, &original));
                Ok::<_, ()>(())
            })
            .ok()
            .unwrap();
        assert_eq!(ticket.status(), ResidentTicketStatus::Accepted);
        assert!(matches!(
            source.plan_observed(&retry, 6),
            Err(ResidentTicketError::AlreadyAccepted)
        ));
        let id = accepted.history.capture_id();
        source.input.synthetic_push(&[8., 8.5, 9., 9.5], None);
        source
            .pump_to(1, |blocks| {
                let continuation = blocks.iter().find(|block| block.capture_id == id).unwrap();
                assert_eq!((continuation.sample_start, continuation.sample_end), (4, 6));
                assert_eq!(continuation.data, &[8., 8.5, 9., 9.5]);
                assert!(blocks
                    .iter()
                    .any(|block| block.capture_id == earlier.capture_id));
                Ok(true)
            })
            .unwrap();
        assert_eq!(source.history().pin_range(pin), Ok(4..8));
        assert!(source.capture_parts().0.snapshot(id).unwrap().complete);
    }

    #[test]
    fn observed_cursor_excludes_backlog_and_is_bound_to_exact_source() {
        let (mut source, _) = observable_source(11);
        let (other, _) = observable_source(11);
        source.input.synthetic_push(&[0., 0.5, 1., 1.5], None);
        let ticket = source.cursor_observer().observe().ok().unwrap();
        assert!(matches!(
            other.plan_observed(&ticket, 2),
            Err(ResidentTicketError::WrongSource)
        ));
        assert_eq!(
            source.plan_observed(&ticket, 2).unwrap().history_range,
            None
        );
        let ResidentTicketAdmission::Live { window, .. } =
            source.prepare_observed(&ticket, 2, None).ok().unwrap()
        else {
            panic!("expected live")
        };
        assert_eq!((window.source_start, window.source_end), (2, 4));
        source
            .pump_to(1, |blocks| {
                assert!(blocks.is_empty());
                Ok(true)
            })
            .unwrap();
        source.input.synthetic_push(&[2., 2.5, 3., 3.5], None);
        source
            .pump_to(1, |blocks| {
                assert_eq!((blocks[0].sample_start, blocks[0].sample_end), (0, 2));
                assert_eq!(blocks[0].data, &[2., 2.5, 3., 3.5]);
                Ok(true)
            })
            .unwrap();
        assert_eq!(ticket.status(), ResidentTicketStatus::Accepted);
    }

    #[test]
    fn completed_history_needs_no_extra_live_frame() {
        let (mut source, _) = observable_source(11);
        let ticket = source.cursor_observer().observe().ok().unwrap();
        source
            .input
            .synthetic_push(&[0., 0.5, 1., 1.5, 2., 2.5], None);
        source.pump(1).unwrap();
        assert_eq!(
            source.plan_observed(&ticket, 2).unwrap().history_range,
            Some(0..2)
        );
        let pin = source.history().pin(11, 0..2).unwrap();
        let ResidentTicketAdmission::History(history) =
            source.prepare_observed(&ticket, 2, Some(pin)).ok().unwrap()
        else {
            panic!()
        };
        let seed = history
            .prepare_seed(vec![0].into_boxed_slice(), Arc::from(vec![0.; 2]))
            .ok()
            .unwrap();
        let accepted = seed.try_handoff(|_, _, _| Ok::<_, ()>(())).ok().unwrap();
        assert_eq!(accepted.history.info().history_frames(), 2);
        assert_eq!(&accepted.history.samples()[..], &[0., 1.]);
        assert!(
            source
                .capture_parts()
                .0
                .snapshot(accepted.history.capture_id())
                .unwrap()
                .complete
        );
        assert_eq!(source.history().pin_range(pin), Ok(0..2));
    }

    #[test]
    fn expired_history_and_bad_pin_are_explicit_and_preserve_the_ticket() {
        let (mut source, _) = observable_source(7);
        source.input.synthetic_push(&[0., 0.5, 1., 1.5], None);
        let ticket = source.cursor_observer().observe().ok().unwrap();
        source.pump(1).unwrap();
        source.input.synthetic_push(&[2., 2.5, 3., 3.5], None);
        source.pump(1).unwrap();
        assert!(matches!(
            source.prepare_observed(&ticket, 2, None),
            Err(ResidentTicketError::PinRequired)
        ));
        let wrong = source.history().pin(7, 0..1).unwrap();
        assert!(matches!(
            source.prepare_observed(&ticket, 2, Some(wrong)),
            Err(ResidentTicketError::PinRangeMismatch)
        ));
        assert_eq!(source.history().pin_range(wrong), Ok(0..1));
        assert_eq!(ticket.status(), ResidentTicketStatus::Available);
        assert_eq!(source.capture_parts().0.owner_count(), 0);

        let (mut expired, _) = observable_source(8);
        let early = expired.cursor_observer().observe().ok().unwrap();
        for _ in 0..126 {
            expired.input.synthetic_push(&[0.25; 16], None);
            expired.pump(1).unwrap();
        }
        // Logical retention is 10 seconds, regardless of the extra packet
        // capacity included in the ring for safe callback overshoot.
        for _ in 0..1126 {
            expired.input.synthetic_push(&[0.25; 16], None);
            expired.pump(1).unwrap();
        }
        assert!(matches!(
            expired.plan_observed(&early, 2),
            Err(ResidentTicketError::HistoryUnavailable)
        ));
        assert_eq!(early.status(), ResidentTicketStatus::Available);
    }

    #[test]
    fn history_panic_latches_unknown_and_keeps_original_pin() {
        let (mut source, _) = observable_source(7);
        source.input.synthetic_push(&[0., 0.5], None);
        let ticket = source.cursor_observer().observe().ok().unwrap();
        source.pump(1).unwrap();
        source.input.synthetic_push(&[1., 1.5], None);
        source.pump(1).unwrap();
        let pin = source.history().pin(7, 1..2).unwrap();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let ResidentTicketAdmission::History(history) =
                source.prepare_observed(&ticket, 2, Some(pin)).ok().unwrap()
            else {
                panic!()
            };
            let ready = history
                .prepare_seed(vec![0].into_boxed_slice(), Arc::from(vec![0.]))
                .ok()
                .unwrap();
            let _: Result<AcceptedResidentTicket, (_, ())> =
                ready.try_handoff(|_, _, _| panic!("injected admission unwind"));
        }));
        assert!(result.is_err());
        assert_eq!(ticket.status(), ResidentTicketStatus::OutcomeUnknown);
        assert_eq!(source.history().pin_range(pin), Ok(1..2));
        assert!(source.pump(1).is_err());
        assert!(matches!(
            source.plan_observed(&ticket, 2),
            Err(ResidentTicketError::OutcomeUnknown)
        ));
    }

    #[test]
    fn observers_are_bounded_and_do_not_hold_the_source_memory() {
        let (mut source, memory) = observable_source(9);
        let observer = source.cursor_observer();
        let tickets: Vec<_> = (0..limits().concurrent_windows)
            .map(|_| observer.observe().ok().unwrap())
            .collect();
        assert!(matches!(
            observer.observe(),
            Err(ResidentTicketError::Capacity)
        ));
        drop(tickets[0].clone()); // a clone shares its slot
        assert!(matches!(
            observer.observe(),
            Err(ResidentTicketError::Capacity)
        ));
        drop(tickets);
        let last = observer.observe().ok().unwrap(); // dropping the last clone returns its slot
        source.stop(Duration::ZERO);
        assert!(matches!(
            observer.observe(),
            Err(ResidentTicketError::SourceNotReady)
        ));
        drop(source);
        assert_eq!(memory.reserved_bytes(), 0);
        assert!(matches!(
            observer.observe(),
            Err(ResidentTicketError::SourceExpired)
        ));
        drop(last);
    }

    #[cfg(feature = "production-audio")]
    #[test]
    #[ignore = "requires the Dongyuan six-channel WASAPI input"]
    fn dongyuan_resident_source_retains_the_full_history_horizon() {
        use crate::cpal_input::enumerate;
        use crate::pretrigger_ring::TransferAcknowledgement;
        use std::time::Instant;

        let devices: Vec<_> = enumerate(HostKind::Wasapi)
            .unwrap()
            .into_iter()
            .filter(|device| {
                device.name.to_ascii_lowercase().contains("dongyuan")
                    && device.formats.iter().any(|format| {
                        format.channels == 6
                            && format.min_sample_rate <= 48000
                            && format.max_sample_rate >= 48000
                    })
            })
            .collect();
        let [device] = devices.as_slice() else {
            panic!("需要唯一的董源六通道 WASAPI 输入")
        };
        let config = InputConfig {
            dyblue: None,
            host: HostKind::Wasapi,
            device_id: device.id.clone(),
            sample_rate: 48000,
            channels: 6,
            channel_scales_v: vec![1.0; 6],
            max_callback_frames: 4096,
            queue_capacity: 32,
        };
        let memory = ResidentMemory::new(64 * 1024 * 1024);
        let mut source = DevelopResidentInput::open(
            &config,
            1,
            HistoryLimits {
                retained_packets: 32768,
                concurrent_windows: 6,
            },
            &memory,
        )
        .unwrap();
        source.start().unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        let window = loop {
            source.pump(32).unwrap();
            let observation = source.observe();
            if let Some(range) = observation.retained_frames {
                if range.end >= 500_000
                    && observation
                        .native_clean_through
                        .is_some_and(|end| end >= range.end)
                {
                    break range;
                }
            }
            assert!(
                Instant::now() < deadline,
                "未获得完整的董源驻留历史或 WASAPI 前缀确认"
            );
            std::thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(window.end - window.start, 480_000);
        let ring = source.history();
        let first = ring.pin(1, window.end - 64..window.end - 16).unwrap();
        let second = ring.pin(1, window.end - 32..window.end).unwrap();
        let mut first_samples = [0.0_f32; 48];
        let mut second_samples = [0.0_f32; 32];
        ring.copy_projected(first, &[0], &mut first_samples)
            .unwrap();
        ring.copy_projected(second, &[0], &mut second_samples)
            .unwrap();
        assert!(first_samples[32..]
            .iter()
            .zip(&second_samples[..16])
            .all(|(left, right)| left.to_bits() == right.to_bits()));
        ring.acknowledge_transfer(first, TransferAcknowledgement::RecoveryCacheAccepted)
            .unwrap();
        ring.acknowledge_transfer(second, TransferAcknowledgement::RecoveryCacheAccepted)
            .unwrap();
        assert!(source.stop(Duration::from_secs(3)).clean());
    }
}
