//! Bounded history for a single, explicitly identified input-stream generation.
//!
//! The capture worker owns this structure and serializes append and trigger
//! requests. Its operations never lock or allocate after construction. It is
//! not connected to production capture, disk, IPC or a clock-quality decision.
//! The stream creator must assign a new, never-reused generation on every
//! reopen. Comparing caller-provided generations cannot enforce uniqueness.
//!
//! A pinned historical interval stays protected until it has been copied into
//! one caller-owned buffer and that whole buffer has been atomically accepted
//! by a bounded writer queue or a recovery cache. Partial queue transfers are
//! forbidden: a retry could otherwise duplicate a previously accepted prefix.
//! Callers must not acknowledge unless the whole buffer was truly accepted.
//! A writer without atomic whole-buffer admission cannot use this module yet.
//! Raw WASAPI QPC values and candidate ranges do not validate physical timing.
//!
//! A retention guard protects both samples and packet descriptors from its
//! floor until validated conversion. An empty-history fence keeps protecting
//! new input until a serialized coordinator installs an owner at its cursor.
//! This module checks only the caller's stated owner boundary; it cannot verify
//! owner registration, physical timing, or end-to-end recording completeness.

use std::mem::size_of;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::audio::{frames_for_duration, CaptureFilterPolicy, SESSION_WARMUP_SECONDS};
use crate::candidate_coverage::{CandidateCoverage, DevelopCandidateCoverage};
use crate::pretrigger_alignment::{retained_candidates, CandidateError};
use crate::qpc_alignment::{
    align_wasapi_packet, wasapi_qpc_100ns_from_nanos, AssumedErrorBounds, PacketAlignment,
    TriggerQpc,
};

pub const HARD_MEMORY_LIMIT_BYTES: usize = 512 * 1024 * 1024;
static NEXT_RING_INSTANCE: AtomicU64 = AtomicU64::new(1);

fn allocate_ring_instance(counter: &AtomicU64) -> Result<u64, RingError> {
    counter
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
            if value == 0 {
                None
            } else {
                value.checked_add(1)
            }
        })
        .map_err(|_| RingError::InstanceIdExhausted)
}

fn accounted_allocation_bytes(
    samples: usize,
    channels: usize,
    packets: usize,
    slots: usize,
) -> Option<usize> {
    samples
        .checked_mul(size_of::<f32>())
        .and_then(|n| n.checked_add(channels.checked_mul(size_of::<u8>())?))
        .and_then(|n| n.checked_add(packets.checked_mul(size_of::<Packet>())?))
        .and_then(|n| n.checked_add(slots.checked_mul(size_of::<Option<Protection>>())?))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawPacketQpc {
    pub capture_nanos: u128,
    pub callback_nanos: u128,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GenerationTrigger {
    pub generation: u64,
    pub qpc: TriggerQpc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RingFault {
    InvalidBlock,
    FrameOverflow,
    BlockTooLarge,
    NonContiguous,
    ProtectedHistory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RingError {
    InvalidConfiguration,
    MemoryLimit,
    AllocationFailed,
    GenerationMismatch,
    Faulted(RingFault),
    InvalidRange,
    HistoryUnavailable,
    PinLimit,
    PinIdExhausted,
    InstanceIdExhausted,
    InvalidPin,
    InvalidReservation,
    InvalidGuard,
    InvalidEmptyFence,
    InvalidRecoverySnapshot,
    OwnerBoundaryMismatch,
    NewHistoryPending,
    NoNewHistory,
    InvalidOutput,
    CopyAlreadyPrepared,
    CopyIncomplete,
    PacketNotFound,
    QpcUnavailable,
    InvalidQpc,
    AlignmentFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferAcknowledgement {
    NotAccepted,
    WriterQueueAccepted,
    RecoveryCacheAccepted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PinId {
    generation: u64,
    instance: u64,
    slot: usize,
    serial: u64,
}

/// Immutable event and model assumptions for a pending candidate window.
/// These are caller declarations, not proof of physical timing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionRequest {
    pub trigger: GenerationTrigger,
    pub assumed_errors: Option<AssumedErrorBounds>,
    pub max_adjacent_error_ns: u64,
    pub business_frames: u64,
}

/// The two modes have separate entry points and resolvers. A source owner must
/// retain this mode alongside the request if a failure requires recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetentionPolicy {
    LegacyWarmup,
    DevelopZeroWarmup,
}

/// A ring-instance/generation/slot/serial capability. Stale copies cannot
/// release or convert a later guard occupying the same slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionGuardId {
    generation: u64,
    instance: u64,
    slot: usize,
    serial: u64,
}

/// Worker-owned identity written before the corresponding ring slot changes.
/// IDs are unique for the ring instance even for identical event assumptions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionReservationId {
    generation: u64,
    instance: u64,
    slot: usize,
    serial: u64,
}

impl From<RetentionGuardId> for RetentionReservationId {
    fn from(id: RetentionGuardId) -> Self {
        Self {
            generation: id.generation,
            instance: id.instance,
            slot: id.slot,
            serial: id.serial,
        }
    }
}

/// Slot state only: `AbsentOrReleased` does not establish whether it was
/// never installed, cancelled, transferred or superseded after retirement.
/// Callers must retain their separate admission and recovery state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetentionReservationState {
    AbsentOrReleased,
    Reserved,
    Guarded(RetentionGuardId),
    Pinned(PinId),
    EmptyFence(EmptyHistoryFenceId),
}

/// An empty-history result still protects newly arriving samples until the
/// owner is installed or the accumulated range is transferred to a pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmptyHistoryFenceId {
    generation: u64,
    instance: u64,
    slot: usize,
    serial: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetentionResolution {
    Pinned(PinId),
    Empty(EmptyHistoryFenceId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetentionResolveError {
    Ring(RingError),
    Candidate(CandidateError),
    CoverageMismatch,
}
impl From<RingError> for RetentionResolveError {
    fn from(error: RingError) -> Self {
        Self::Ring(error)
    }
}
impl From<CandidateError> for RetentionResolveError {
    fn from(error: CandidateError) -> Self {
        Self::Candidate(error)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionSnapshot {
    pub request: RetentionRequest,
    pub policy: RetentionPolicy,
    pub warmup_frames: u64,
    pub initial_cursor: u64,
    /// Raw input still protected by the guard; empty is valid before input.
    pub protected: Range<u64>,
    pub fault: Option<RingFault>,
}

/// Identity and exact retained range for a read-only recovery copy. This is
/// not a lock: the owner must stop input and serialize all ring operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RingRecoverySnapshot {
    pub generation: u64,
    pub sample_rate: u32,
    pub channels: usize,
    pub retained: Option<Range<u64>>,
    pub fault: Option<RingFault>,
    instance: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketInfo {
    /// Original complete packet range, even when the oldest part has expired.
    pub packet_start: u64,
    pub packet_end: u64,
    /// This packet's overlap with the requested retained or pinned interval.
    pub available_start: u64,
    pub available_end: u64,
    pub wasapi_qpc: Option<RawPacketQpc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlignedPacket {
    pub packet: PacketInfo,
    /// Unclipped candidates relative to the original packet start; callers
    /// must check the entire range is present before selecting any samples.
    pub alignment: PacketAlignment,
}

#[derive(Debug, Clone, Copy, Default)]
struct Packet {
    start: u64,
    end: u64,
    qpc: Option<RawPacketQpc>,
}

#[derive(Debug, Clone, Copy)]
struct Pin {
    serial: u64,
    start: u64,
    end: u64,
    copied: bool,
}

#[derive(Debug, Clone, Copy)]
struct Guard {
    serial: u64,
    floor: u64,
    initial_cursor: u64,
    request: RetentionRequest,
    policy: RetentionPolicy,
    warmup_frames: u64,
}

#[derive(Debug, Clone, Copy)]
struct EmptyFence {
    serial: u64,
    floor: u64,
    cursor: u64,
    request: RetentionRequest,
    policy: RetentionPolicy,
    warmup_frames: u64,
}

#[derive(Debug, Clone, Copy)]
enum Protection {
    Pin(Pin),
    Reserved(Guard),
    Guard(Guard),
    EmptyFence(EmptyFence),
}

pub struct PretriggerRing {
    generation: u64,
    instance: u64,
    sample_rate: u32,
    channels: usize,
    capacity_frames: usize,
    samples: Box<[f32]>,
    filtered: Option<Box<[f32]>>,
    channel_marks: Box<[u8]>,
    packets: Box<[Packet]>,
    packet_head: usize,
    packet_len: usize,
    pins: Box<[Option<Protection>]>,
    next_pin_serial: u64,
    oldest: Option<u64>,
    newest: u64,
    fault: Option<RingFault>,
}

impl PretriggerRing {
    /// Requested layout bytes for a raw-only ring's preallocated slices, before
    /// allocation. This includes samples, channel marks, packet descriptors
    /// and all protection slots, but excludes allocator rounding/metadata,
    /// input queues, writer state and other sources' allocations. A production
    /// owner must reserve those separately in a process-wide budget.
    pub fn required_allocation_bytes(
        channels: u16,
        capacity_frames: usize,
        max_packets: usize,
        max_pins: usize,
    ) -> Result<usize, RingError> {
        Self::required_plane_bytes(channels, capacity_frames, max_packets, max_pins, false)
    }

    pub fn required_dual_allocation_bytes(
        channels: u16,
        capacity_frames: usize,
        max_packets: usize,
        max_pins: usize,
    ) -> Result<usize, RingError> {
        Self::required_plane_bytes(channels, capacity_frames, max_packets, max_pins, true)
    }

    fn required_plane_bytes(
        channels: u16,
        capacity_frames: usize,
        max_packets: usize,
        max_pins: usize,
        dual: bool,
    ) -> Result<usize, RingError> {
        if channels == 0 || capacity_frames == 0 || max_packets == 0 || max_pins == 0 {
            return Err(RingError::InvalidConfiguration);
        }
        let channels = usize::from(channels);
        let sample_count = capacity_frames
            .checked_mul(channels)
            .and_then(|samples| samples.checked_mul(1 + usize::from(dual)))
            .ok_or(RingError::MemoryLimit)?;
        let bytes = accounted_allocation_bytes(sample_count, channels, max_packets, max_pins)
            .ok_or(RingError::MemoryLimit)?;
        if bytes > HARD_MEMORY_LIMIT_BYTES {
            return Err(RingError::MemoryLimit);
        }
        Ok(bytes)
    }

    pub fn new_dual(
        generation: u64,
        sample_rate: u32,
        channels: u16,
        capacity_frames: usize,
        max_packets: usize,
        max_pins: usize,
        memory_limit_bytes: usize,
    ) -> Result<Self, RingError> {
        Self::new_with_planes(generation, sample_rate, channels, capacity_frames, max_packets,
            max_pins, memory_limit_bytes, true)
    }

    pub fn new(
        generation: u64,
        sample_rate: u32,
        channels: u16,
        capacity_frames: usize,
        max_packets: usize,
        max_pins: usize,
        memory_limit_bytes: usize,
    ) -> Result<Self, RingError> {
        Self::new_with_planes(generation, sample_rate, channels, capacity_frames, max_packets,
            max_pins, memory_limit_bytes, false)
    }

    fn new_with_planes(
        generation: u64,
        sample_rate: u32,
        channels: u16,
        capacity_frames: usize,
        max_packets: usize,
        max_pins: usize,
        memory_limit_bytes: usize,
        dual: bool,
    ) -> Result<Self, RingError> {
        if generation == 0 || sample_rate == 0 {
            return Err(RingError::InvalidConfiguration);
        }
        let bytes = Self::required_plane_bytes(channels, capacity_frames, max_packets, max_pins, dual)?;
        if bytes > memory_limit_bytes {
            return Err(RingError::MemoryLimit);
        }
        let channels = usize::from(channels);
        let sample_count = capacity_frames * channels;
        let allocate_plane = || {
            let mut samples = Vec::new();
            samples.try_reserve_exact(sample_count).map_err(|_| RingError::AllocationFailed)?;
            samples.resize(sample_count, 0.0);
            Ok(samples.into_boxed_slice())
        };
        let samples = allocate_plane()?;
        let filtered = dual.then(allocate_plane).transpose()?;
        let mut packets = Vec::new();
        packets
            .try_reserve_exact(max_packets)
            .map_err(|_| RingError::AllocationFailed)?;
        packets.resize(max_packets, Packet::default());
        let mut pins = Vec::new();
        pins.try_reserve_exact(max_pins)
            .map_err(|_| RingError::AllocationFailed)?;
        pins.resize(max_pins, None);
        let mut channel_marks = Vec::new();
        channel_marks
            .try_reserve_exact(channels)
            .map_err(|_| RingError::AllocationFailed)?;
        channel_marks.resize(channels, 0);
        let instance = allocate_ring_instance(&NEXT_RING_INSTANCE)?;
        Ok(Self {
            generation,
            instance,
            sample_rate,
            channels,
            capacity_frames,
            samples,
            filtered,
            channel_marks: channel_marks.into_boxed_slice(),
            packets: packets.into_boxed_slice(),
            packet_head: 0,
            packet_len: 0,
            pins: pins.into_boxed_slice(),
            next_pin_serial: 1,
            oldest: None,
            newest: 0,
            fault: None,
        })
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
    pub fn channels(&self) -> usize {
        self.channels
    }
    pub fn fault(&self) -> Option<RingFault> {
        self.fault
    }
    pub fn retained_range(&self) -> Option<Range<u64>> {
        self.oldest.map(|start| start..self.newest)
    }

    /// Bytes charged for the actual preallocated boxed slices; allocator
    /// headers and rounding are separate. No input or protection is changed.
    pub fn allocated_bytes(&self) -> Result<usize, RingError> {
        accounted_allocation_bytes(
            self.samples.len() + self.filtered.as_ref().map_or(0, |plane| plane.len()),
            self.channel_marks.len(),
            self.packets.len(),
            self.pins.len(),
        )
        .ok_or(RingError::MemoryLimit)
    }

    fn fail<T>(&mut self, fault: RingFault) -> Result<T, RingError> {
        self.fault = Some(fault);
        Err(RingError::Faulted(fault))
    }

    /// Append parallel views of the same packet under one eviction decision.
    pub fn push_dual(
        &mut self,
        generation: u64,
        sample_start: u64,
        raw: &[f32],
        filtered: &[f32],
        wasapi_qpc: Option<RawPacketQpc>,
    ) -> Result<(), RingError> {
        self.push_planes(generation, sample_start, raw, Some(filtered), wasapi_qpc)
    }

    /// Append exactly one complete, interleaved input packet. An overflow or
    /// discontinuity latches a fault, while already-pinned history remains
    /// readable for recovery. Stale-generation blocks are never joined.
    pub fn push(
        &mut self,
        generation: u64,
        sample_start: u64,
        interleaved: &[f32],
        wasapi_qpc: Option<RawPacketQpc>,
    ) -> Result<(), RingError> {
        self.push_planes(generation, sample_start, interleaved, None, wasapi_qpc)
    }

    fn push_planes(
        &mut self,
        generation: u64,
        sample_start: u64,
        interleaved: &[f32],
        filtered: Option<&[f32]>,
        wasapi_qpc: Option<RawPacketQpc>,
    ) -> Result<(), RingError> {
        if generation != self.generation {
            return Err(RingError::GenerationMismatch);
        }
        if let Some(fault) = self.fault {
            return Err(RingError::Faulted(fault));
        }
        if interleaved.is_empty()
            || interleaved.len() % self.channels != 0
            || filtered.is_some() != self.filtered.is_some()
            || filtered.is_some_and(|samples| samples.len() != interleaved.len())
        {
            return self.fail(RingFault::InvalidBlock);
        }
        let frames = interleaved.len() / self.channels;
        if frames > self.capacity_frames {
            return self.fail(RingFault::BlockTooLarge);
        }
        if (self.oldest.is_some() && sample_start != self.newest)
            || (self.oldest.is_none()
                && self
                    .pins
                    .iter()
                    .flatten()
                    .any(|protection| match protection {
                        Protection::Reserved(guard) | Protection::Guard(guard) => {
                            guard.floor != sample_start
                        }
                        Protection::EmptyFence(fence) => fence.floor != sample_start,
                        Protection::Pin(_) => false,
                    }))
        {
            return self.fail(RingFault::NonContiguous);
        }
        let Ok(frames64) = u64::try_from(frames) else {
            return self.fail(RingFault::FrameOverflow);
        };
        let Some(end) = sample_start.checked_add(frames64) else {
            return self.fail(RingFault::FrameOverflow);
        };
        let oldest = self.oldest.unwrap_or(sample_start);
        let capacity64 = self.capacity_frames as u64;
        let mut next_oldest = oldest.max(end.saturating_sub(capacity64));
        let mut discard = 0;
        while discard < self.packet_len && self.packet(discard).end <= next_oldest {
            discard += 1;
        }
        // If metadata is full, discard the oldest entire packet, never a
        // newer one, and treat that packet's frames as expired as well.
        if self.packet_len - discard == self.packets.len() {
            next_oldest = next_oldest.max(self.packet(discard).end);
            while discard < self.packet_len && self.packet(discard).end <= next_oldest {
                discard += 1;
            }
        }
        if self
            .pins
            .iter()
            .flatten()
            .any(|protection| match protection {
                Protection::Pin(pin) => pin.start < next_oldest,
                Protection::Reserved(guard) | Protection::Guard(guard) => guard.floor < next_oldest,
                Protection::EmptyFence(fence) => fence.floor < next_oldest,
            })
        {
            return self.fail(RingFault::ProtectedHistory);
        }
        let slot = (sample_start % capacity64) as usize;
        let first_frames = frames.min(self.capacity_frames - slot);
        let first_samples = first_frames * self.channels;
        let index = slot * self.channels;
        let write = |plane: &mut [f32], packet: &[f32]| {
            plane[index..index + first_samples].copy_from_slice(&packet[..first_samples]);
            plane[..packet.len() - first_samples].copy_from_slice(&packet[first_samples..]);
        };
        write(&mut self.samples, interleaved);
        if let Some((plane, packet)) = self.filtered.as_deref_mut().zip(filtered) {
            write(plane, packet);
        }
        self.packet_head = (self.packet_head + discard) % self.packets.len();
        self.packet_len -= discard;
        let tail = (self.packet_head + self.packet_len) % self.packets.len();
        self.packets[tail] = Packet {
            start: sample_start,
            end,
            qpc: wasapi_qpc,
        };
        self.packet_len += 1;
        self.oldest = Some(next_oldest);
        self.newest = end;
        Ok(())
    }

    fn packet(&self, index: usize) -> Packet {
        self.packets[(self.packet_head + index) % self.packets.len()]
    }

    /// Obtain an immutable recovery view, including after fault and when every
    /// protection slot is occupied. The caller must first stop input and
    /// serialize further ring operations; this value itself does not freeze the
    /// ring. It is evidence only and never claims source or business success.
    /// If a push unwound, even matching cursors cannot prove its mutation state:
    /// preserve the in-flight source block and report that outcome as unknown.
    pub fn recovery_snapshot(&self) -> RingRecoverySnapshot {
        RingRecoverySnapshot {
            generation: self.generation,
            instance: self.instance,
            sample_rate: self.sample_rate,
            channels: self.channels,
            retained: self.retained_range(),
            fault: self.fault,
        }
    }

    fn check_recovery_snapshot(&self, snapshot: &RingRecoverySnapshot) -> Result<(), RingError> {
        if snapshot.generation != self.generation {
            return Err(RingError::GenerationMismatch);
        }
        if snapshot.instance != self.instance
            || snapshot.sample_rate != self.sample_rate
            || snapshot.channels != self.channels
            || snapshot.retained != self.retained_range()
            || snapshot.fault != self.fault
        {
            return Err(RingError::InvalidRecoverySnapshot);
        }
        Ok(())
    }

    /// Bit-preserving copy of every currently retained channel, requiring the
    /// exact snapshot and an exactly sized caller buffer. It does not allocate,
    /// reserve a pin, acknowledge persistence, or release any protection.
    pub fn copy_recovery_snapshot(
        &self,
        snapshot: &RingRecoverySnapshot,
        output: &mut [f32],
    ) -> Result<(), RingError> {
        self.check_recovery_snapshot(snapshot)?;
        let Some(range) = snapshot.retained.as_ref() else {
            return if output.is_empty() {
                Ok(())
            } else {
                Err(RingError::InvalidOutput)
            };
        };
        self.copy_recovery_range(snapshot, range.clone(), output)
    }

    /// Copy one absolute-frame page from the same frozen recovery snapshot.
    /// The caller owns the bounded output buffer and must serialize this with
    /// all pushes; this operation does not acknowledge or release anything.
    pub fn copy_recovery_range(
        &self,
        snapshot: &RingRecoverySnapshot,
        range: Range<u64>,
        output: &mut [f32],
    ) -> Result<(), RingError> {
        self.check_recovery_snapshot(snapshot)?;
        let retained = snapshot.retained.as_ref().ok_or(RingError::InvalidRange)?;
        if range.start > range.end || range.start < retained.start || range.end > retained.end {
            return Err(RingError::InvalidRange);
        }
        let frames =
            usize::try_from(range.end - range.start).map_err(|_| RingError::InvalidOutput)?;
        let required = frames
            .checked_mul(self.channels)
            .ok_or(RingError::InvalidOutput)?;
        if output.len() != required {
            return Err(RingError::InvalidOutput);
        }
        let slot = (range.start % self.capacity_frames as u64) as usize;
        let first = frames.min(self.capacity_frames - slot) * self.channels;
        let index = slot * self.channels;
        let remaining = output.len() - first;
        output[..first].copy_from_slice(&self.samples[index..index + first]);
        output[first..].copy_from_slice(&self.samples[..remaining]);
        Ok(())
    }

    /// Visit the original packet boundaries and exact QPC values supplied to
    /// `push`, including after fault. `None` remains missing; if the caller
    /// discarded an invalid QPC or its validity before `push`, this ring cannot
    /// reconstruct it. The worker must separately retain that original data
    /// and each packet's callback/capture-delay mapping for complete diagnosis.
    pub fn visit_recovery_packets(
        &self,
        snapshot: &RingRecoverySnapshot,
        mut visit: impl FnMut(PacketInfo),
    ) -> Result<(), RingError> {
        self.check_recovery_snapshot(snapshot)?;
        let Some(range) = snapshot.retained.as_ref() else {
            return Ok(());
        };
        for index in 0..self.packet_len {
            let packet = self.packet(index);
            let start = packet.start.max(range.start);
            let end = packet.end.min(range.end);
            if start < end {
                visit(PacketInfo {
                    packet_start: packet.start,
                    packet_end: packet.end,
                    available_start: start,
                    available_end: end,
                    wasapi_qpc: packet.qpc,
                });
            }
        }
        Ok(())
    }

    /// Protect the entire currently retained history and all later input while
    /// candidate timing remains unresolved. On an empty ring, `cursor` is the
    /// next expected source frame, and the first push must start exactly there.
    /// The capture coordinator must serialize this call, pushes, conversion and
    /// installation of the live receiver. A slot and identifier are reserved
    /// now; no writer is created and physical clock accuracy is not established.
    /// This convenience method keeps the capability on its own stack until it
    /// returns. If it unwinds after reserving a slot, the caller cannot recover
    /// that ID. Recoverable trigger paths must instead call `reserve_retention`
    /// with an output stored in their persistent worker-owned event slot, then
    /// inspect and install that exact reservation.
    pub fn begin_retention(
        &mut self,
        request: RetentionRequest,
        cursor: u64,
    ) -> Result<RetentionGuardId, RingError> {
        let mut reservation = None;
        self.reserve_retention(request, cursor, &mut reservation)?;
        self.install_reserved_retention(reservation.ok_or(RingError::InvalidReservation)?)
    }

    /// Reserve a slot using an output stored persistently by the owning worker,
    /// not a temporary local that may disappear during unwinding. The unique
    /// ID is published to that output before the slot is changed; a panic can
    /// therefore be investigated with `retention_reservation_state` without
    /// guessing from the event fields. Once Reserved, it protects exactly like
    /// an active guard, including an empty ring's next expected source frame.
    ///
    /// The caller must not permit any further input after an error or unwind
    /// until it has examined the outcome and established safe ownership.
    /// PinLimit returns before any slot or samples are modified. The serial is
    /// never reused even if installing the slot is interrupted. This does not
    /// create a live receiver, writer, or durable reservation.
    pub fn reserve_retention(
        &mut self,
        request: RetentionRequest,
        cursor: u64,
        reservation: &mut Option<RetentionReservationId>,
    ) -> Result<(), RingError> {
        self.reserve_retention_with(request, cursor, reservation, || Ok(()), || Ok(()))
    }

    /// Reserve the develop zero-warmup contract. As with the legacy method,
    /// put the output in a persistent owner slot before accepting input; a
    /// pending or unknown reservation must not be silently abandoned.
    pub fn reserve_develop_retention(
        &mut self,
        request: RetentionRequest,
        cursor: u64,
        reservation: &mut Option<RetentionReservationId>,
    ) -> Result<(), RingError> {
        self.reserve_retention_for_with(
            request,
            cursor,
            reservation,
            RetentionPolicy::DevelopZeroWarmup,
            0,
            || Ok(()),
            || Ok(()),
        )
    }

    fn reserve_retention_with<B, A>(
        &mut self,
        request: RetentionRequest,
        cursor: u64,
        reservation: &mut Option<RetentionReservationId>,
        before_slot: B,
        after_slot: A,
    ) -> Result<(), RingError>
    where
        B: FnOnce() -> Result<(), RingError>,
        A: FnOnce() -> Result<(), RingError>,
    {
        let warmup = frames_for_duration(self.sample_rate, SESSION_WARMUP_SECONDS)
            .map_err(|_| RingError::InvalidConfiguration)?;
        self.reserve_retention_for_with(
            request,
            cursor,
            reservation,
            RetentionPolicy::LegacyWarmup,
            warmup,
            before_slot,
            after_slot,
        )
    }

    fn reserve_retention_for_with<B, A>(
        &mut self,
        request: RetentionRequest,
        cursor: u64,
        reservation: &mut Option<RetentionReservationId>,
        policy: RetentionPolicy,
        warmup: u64,
        before_slot: B,
        after_slot: A,
    ) -> Result<(), RingError>
    where
        B: FnOnce() -> Result<(), RingError>,
        A: FnOnce() -> Result<(), RingError>,
    {
        if reservation.is_some() {
            return Err(RingError::InvalidReservation);
        }
        if request.trigger.generation != self.generation {
            return Err(RingError::GenerationMismatch);
        }
        if let Some(fault) = self.fault {
            return Err(RingError::Faulted(fault));
        }
        if request.business_frames == 0 || request.business_frames.checked_add(warmup).is_none() {
            return Err(RingError::InvalidRange);
        }
        if self.oldest.is_some() && self.newest != cursor {
            return Err(RingError::InvalidRange);
        }
        if self.oldest.is_none()
            && self
                .pins
                .iter()
                .flatten()
                .any(|protection| match protection {
                    Protection::Reserved(guard) | Protection::Guard(guard) => guard.floor != cursor,
                    Protection::EmptyFence(fence) => fence.floor != cursor,
                    Protection::Pin(_) => false,
                })
        {
            return Err(RingError::InvalidRange);
        }
        let slot = self
            .pins
            .iter()
            .position(Option::is_none)
            .ok_or(RingError::PinLimit)?;
        let serial = self.next_pin_serial;
        let next_serial = serial.checked_add(1).ok_or(RingError::PinIdExhausted)?;
        let floor = self.oldest.unwrap_or(cursor);
        // Consuming the serial before exposing it makes an interrupted ID
        // permanently distinct from every subsequent protection in this ring.
        self.next_pin_serial = next_serial;
        *reservation = Some(RetentionReservationId {
            generation: self.generation,
            instance: self.instance,
            slot,
            serial,
        });
        before_slot()?;
        self.pins[slot] = Some(Protection::Reserved(Guard {
            serial,
            floor,
            initial_cursor: cursor,
            request,
            policy,
            warmup_frames: warmup,
        }));
        after_slot()?;
        Ok(())
    }

    /// Inspect the same capability across reservation, activation, pinning,
    /// fencing and release. Absence alone never proves a transfer or cancel.
    pub fn retention_reservation_state(
        &self,
        id: RetentionReservationId,
    ) -> Result<RetentionReservationState, RingError> {
        if id.generation != self.generation {
            return Err(RingError::GenerationMismatch);
        }
        if id.instance != self.instance {
            return Err(RingError::InvalidReservation);
        }
        let guard_id = RetentionGuardId {
            generation: id.generation,
            instance: id.instance,
            slot: id.slot,
            serial: id.serial,
        };
        let pin_id = PinId {
            generation: id.generation,
            instance: id.instance,
            slot: id.slot,
            serial: id.serial,
        };
        let fence_id = EmptyHistoryFenceId {
            generation: id.generation,
            instance: id.instance,
            slot: id.slot,
            serial: id.serial,
        };
        Ok(match self.pins.get(id.slot).copied().flatten() {
            Some(Protection::Reserved(guard)) if guard.serial == id.serial => {
                RetentionReservationState::Reserved
            }
            Some(Protection::Guard(guard)) if guard.serial == id.serial => {
                RetentionReservationState::Guarded(guard_id)
            }
            Some(Protection::Pin(pin)) if pin.serial == id.serial => {
                RetentionReservationState::Pinned(pin_id)
            }
            Some(Protection::EmptyFence(fence)) if fence.serial == id.serial => {
                RetentionReservationState::EmptyFence(fence_id)
            }
            _ => RetentionReservationState::AbsentOrReleased,
        })
    }

    /// Activate a previously reserved capability in the same slot. The
    /// reserved state already blocks eviction; no protection gap is introduced.
    pub fn install_reserved_retention(
        &mut self,
        id: RetentionReservationId,
    ) -> Result<RetentionGuardId, RingError> {
        self.install_reserved_retention_with(id, || Ok(()), || Ok(()))
    }

    fn install_reserved_retention_with<B, A>(
        &mut self,
        id: RetentionReservationId,
        before_slot: B,
        after_slot: A,
    ) -> Result<RetentionGuardId, RingError>
    where
        B: FnOnce() -> Result<(), RingError>,
        A: FnOnce() -> Result<(), RingError>,
    {
        if self.retention_reservation_state(id)? != RetentionReservationState::Reserved {
            return Err(RingError::InvalidReservation);
        }
        if let Some(fault) = self.fault {
            return Err(RingError::Faulted(fault));
        }
        let Some(Protection::Reserved(guard)) = self.pins[id.slot] else {
            return Err(RingError::InvalidReservation);
        };
        before_slot()?;
        self.pins[id.slot] = Some(Protection::Guard(guard));
        after_slot()?;
        Ok(RetentionGuardId {
            generation: id.generation,
            instance: id.instance,
            slot: id.slot,
            serial: id.serial,
        })
    }

    /// Explicitly discard only this known-unsubmitted reservation or guard.
    /// The caller must independently prove no owner, writer, uncertain block
    /// or other recovery claim depends on it. A faulted ring refuses ordinary
    /// cancellation so its evidence remains available for recovery.
    pub fn cancel_retention(&mut self, id: RetentionReservationId) -> Result<(), RingError> {
        self.cancel_retention_with(id, || Ok(()), || Ok(()))
    }

    fn cancel_retention_with<B, A>(
        &mut self,
        id: RetentionReservationId,
        before_slot: B,
        after_slot: A,
    ) -> Result<(), RingError>
    where
        B: FnOnce() -> Result<(), RingError>,
        A: FnOnce() -> Result<(), RingError>,
    {
        let state = self.retention_reservation_state(id)?;
        if !matches!(
            state,
            RetentionReservationState::Reserved | RetentionReservationState::Guarded(_)
        ) {
            return Err(RingError::InvalidReservation);
        }
        if let Some(fault) = self.fault {
            return Err(RingError::Faulted(fault));
        }
        before_slot()?;
        self.pins[id.slot] = None;
        after_slot()?;
        Ok(())
    }

    /// Inspect a Reserved or Guarded capability, including after ring fault.
    pub fn reservation_snapshot(
        &self,
        id: RetentionReservationId,
    ) -> Result<RetentionSnapshot, RingError> {
        let state = self.retention_reservation_state(id)?;
        if !matches!(
            state,
            RetentionReservationState::Reserved | RetentionReservationState::Guarded(_)
        ) {
            return Err(RingError::InvalidReservation);
        }
        let guard = match self.pins[id.slot] {
            Some(Protection::Reserved(guard) | Protection::Guard(guard)) => guard,
            _ => return Err(RingError::InvalidReservation),
        };
        Ok(RetentionSnapshot {
            request: guard.request,
            policy: guard.policy,
            warmup_frames: guard.warmup_frames,
            initial_cursor: guard.initial_cursor,
            protected: guard.floor..self.protected_end(guard.floor),
            fault: self.fault,
        })
    }

    fn get_guard(&self, id: RetentionGuardId) -> Result<Guard, RingError> {
        if id.generation != self.generation {
            return Err(RingError::GenerationMismatch);
        }
        if id.instance != self.instance {
            return Err(RingError::InvalidGuard);
        }
        match self.pins.get(id.slot).copied().flatten() {
            Some(Protection::Guard(guard)) if guard.serial == id.serial => Ok(guard),
            _ => Err(RingError::InvalidGuard),
        }
    }

    fn get_fence(&self, id: EmptyHistoryFenceId) -> Result<EmptyFence, RingError> {
        if id.generation != self.generation {
            return Err(RingError::GenerationMismatch);
        }
        if id.instance != self.instance {
            return Err(RingError::InvalidEmptyFence);
        }
        match self.pins.get(id.slot).copied().flatten() {
            Some(Protection::EmptyFence(fence)) if fence.serial == id.serial => Ok(fence),
            _ => Err(RingError::InvalidEmptyFence),
        }
    }

    fn protected_end(&self, floor: u64) -> u64 {
        if self.oldest.is_some() {
            self.newest
        } else {
            floor
        }
    }

    /// Inspect the whole protected prefix even after a push fault. This does
    /// not copy, transfer, release or certify any data.
    pub fn retention_snapshot(&self, id: RetentionGuardId) -> Result<RetentionSnapshot, RingError> {
        let guard = self.get_guard(id)?;
        Ok(RetentionSnapshot {
            request: guard.request,
            policy: guard.policy,
            warmup_frames: guard.warmup_frames,
            initial_cursor: guard.initial_cursor,
            protected: guard.floor..self.protected_end(guard.floor),
            fault: self.fault,
        })
    }

    /// Inspect input accumulated since an empty-history decision, including
    /// after a push fault. It remains protected until an explicit transition.
    pub fn empty_fence_snapshot(
        &self,
        id: EmptyHistoryFenceId,
    ) -> Result<RetentionSnapshot, RingError> {
        let fence = self.get_fence(id)?;
        Ok(RetentionSnapshot {
            request: fence.request,
            policy: fence.policy,
            warmup_frames: fence.warmup_frames,
            initial_cursor: fence.cursor,
            protected: fence.floor..self.protected_end(fence.floor),
            fault: self.fault,
        })
    }

    /// Copy a guard's complete raw protected history for diagnosis or recovery.
    /// Unlike a pin copy this does not mark or authorize a transfer.
    pub fn copy_retention(
        &self,
        id: RetentionGuardId,
        output: &mut [f32],
    ) -> Result<(), RingError> {
        let guard = self.get_guard(id)?;
        let end = self.protected_end(guard.floor);
        let frames = usize::try_from(end - guard.floor).map_err(|_| RingError::InvalidOutput)?;
        let required = frames
            .checked_mul(self.channels)
            .ok_or(RingError::InvalidOutput)?;
        if output.len() != required {
            return Err(RingError::InvalidOutput);
        }
        let slot = (guard.floor % self.capacity_frames as u64) as usize;
        let first = frames.min(self.capacity_frames - slot) * self.channels;
        let index = slot * self.channels;
        let remaining = output.len() - first;
        output[..first].copy_from_slice(&self.samples[index..index + first]);
        output[first..].copy_from_slice(&self.samples[..remaining]);
        Ok(())
    }

    /// Visit packet descriptors overlapping a guard, including after fault.
    pub fn visit_retention_packets(
        &self,
        id: RetentionGuardId,
        mut visit: impl FnMut(PacketInfo),
    ) -> Result<(), RingError> {
        let guard = self.get_guard(id)?;
        let end = self.protected_end(guard.floor);
        for index in 0..self.packet_len {
            let packet = self.packet(index);
            let start = packet.start.max(guard.floor);
            let stop = packet.end.min(end);
            if start < stop {
                visit(PacketInfo {
                    packet_start: packet.start,
                    packet_end: packet.end,
                    available_start: start,
                    available_end: stop,
                    wasapi_qpc: packet.qpc,
                });
            }
        }
        Ok(())
    }

    /// Recompute candidates from all retained packet timestamps and verify the
    /// supplied coverage against the guard's original event and assumptions.
    /// In one serialized operation, replace the guard with either a pin over the
    /// exact currently present saved range, or a fence at the current cursor.
    /// Any failure leaves the guard intact, including NeedMoreAudio and fault.
    /// Candidate evidence preceding a resulting pin may subsequently expire;
    /// preserve any needed audit metadata before converting. Pin/owner handoff
    /// is a separate coordinator responsibility and must not skip later input.
    pub fn resolve_retention(
        &mut self,
        id: RetentionGuardId,
        coverage: &CandidateCoverage,
    ) -> Result<RetentionResolution, RetentionResolveError> {
        self.resolve_retention_with(id, coverage, || Ok(()))
    }

    /// Convert only a zero-warmup develop reservation. An ambiguous plan pins
    /// its entire model-conditional diagnostic envelope, not a normal window
    /// or an approval of the trigger's physical accuracy.
    pub fn resolve_develop_retention(
        &mut self,
        id: RetentionGuardId,
        coverage: &DevelopCandidateCoverage,
    ) -> Result<RetentionResolution, RetentionResolveError> {
        self.resolve_retention_for_with_hooks(
            id,
            coverage.inner(),
            RetentionPolicy::DevelopZeroWarmup,
            || Ok(()),
            || Ok(()),
        )
    }

    fn resolve_retention_with(
        &mut self,
        id: RetentionGuardId,
        coverage: &CandidateCoverage,
        before_commit: impl FnOnce() -> Result<(), RingError>,
    ) -> Result<RetentionResolution, RetentionResolveError> {
        self.resolve_retention_with_hooks(id, coverage, before_commit, || Ok(()))
    }

    fn resolve_retention_with_hooks(
        &mut self,
        id: RetentionGuardId,
        coverage: &CandidateCoverage,
        before_commit: impl FnOnce() -> Result<(), RingError>,
        after_commit: impl FnOnce() -> Result<(), RingError>,
    ) -> Result<RetentionResolution, RetentionResolveError> {
        self.resolve_retention_for_with_hooks(
            id,
            coverage,
            RetentionPolicy::LegacyWarmup,
            before_commit,
            after_commit,
        )
    }

    fn resolve_retention_for_with_hooks(
        &mut self,
        id: RetentionGuardId,
        coverage: &CandidateCoverage,
        policy: RetentionPolicy,
        before_commit: impl FnOnce() -> Result<(), RingError>,
        after_commit: impl FnOnce() -> Result<(), RingError>,
    ) -> Result<RetentionResolution, RetentionResolveError> {
        let guard = self.get_guard(id)?;
        let given = coverage.candidates();
        if guard.policy != policy
            || coverage.warmup_frames() != guard.warmup_frames
            || given.trigger != guard.request.trigger
            || given.assumed_errors != guard.request.assumed_errors
            || given.max_adjacent_error_ns != guard.request.max_adjacent_error_ns
            || given.sample_rate != self.sample_rate
            || coverage.target_frames() != guard.request.business_frames
        {
            return Err(RetentionResolveError::CoverageMismatch);
        }
        let actual = retained_candidates(
            self,
            guard.request.trigger,
            guard.request.assumed_errors,
            guard.request.max_adjacent_error_ns,
        )?;
        if actual != given {
            return Err(RetentionResolveError::CoverageMismatch);
        }
        let range = coverage.saved_range();
        let cursor = self.protected_end(guard.floor);
        let end = range.end.min(cursor);
        let (replacement, outcome) = if range.start < end {
            if range.start < guard.floor || self.oldest.is_none_or(|oldest| range.start < oldest) {
                return Err(RingError::HistoryUnavailable.into());
            }
            let pin = Pin {
                serial: guard.serial,
                start: range.start,
                end,
                copied: false,
            };
            (
                Protection::Pin(pin),
                RetentionResolution::Pinned(PinId {
                    generation: self.generation,
                    instance: self.instance,
                    slot: id.slot,
                    serial: guard.serial,
                }),
            )
        } else {
            let fence = EmptyFence {
                serial: guard.serial,
                floor: cursor,
                cursor,
                request: guard.request,
                policy: guard.policy,
                warmup_frames: guard.warmup_frames,
            };
            (
                Protection::EmptyFence(fence),
                RetentionResolution::Empty(EmptyHistoryFenceId {
                    generation: self.generation,
                    instance: self.instance,
                    slot: id.slot,
                    serial: guard.serial,
                }),
            )
        };
        before_commit()?;
        self.pins[id.slot] = Some(replacement);
        after_commit()?;
        Ok(outcome)
    }

    /// Release an empty-history fence only if the coordinator has installed a
    /// live receiver at `owner_next_frame` and no frames have arrived since the
    /// fence was created. The ring can compare the supplied boundary but cannot
    /// verify that the receiver exists or will accept future frames. Installation
    /// and this operation must be serialized with input, and the receiver's
    /// stream generation and lifetime remain the coordinator's responsibility.
    pub fn release_empty_fence(
        &mut self,
        id: EmptyHistoryFenceId,
        owner_next_frame: u64,
    ) -> Result<(), RingError> {
        self.release_empty_fence_with(id, owner_next_frame, || Ok(()))
    }

    fn release_empty_fence_with(
        &mut self,
        id: EmptyHistoryFenceId,
        owner_next_frame: u64,
        before_commit: impl FnOnce() -> Result<(), RingError>,
    ) -> Result<(), RingError> {
        let fence = self.get_fence(id)?;
        if let Some(fault) = self.fault {
            return Err(RingError::Faulted(fault));
        }
        if owner_next_frame != fence.cursor {
            return Err(RingError::OwnerBoundaryMismatch);
        }
        if self.protected_end(fence.floor) != fence.cursor {
            return Err(RingError::NewHistoryPending);
        }
        before_commit()?;
        self.pins[id.slot] = None;
        Ok(())
    }

    /// If input arrived before owner installation, atomically freeze all of it
    /// into a pin for complete backfill. The coordinator must install a live
    /// receiver at the returned pin's end before processing further input, or
    /// explicitly retain and backfill every later frame as well. A faulted ring
    /// allows this recovery transition but does not assert source completeness.
    pub fn pin_advanced_empty_fence(
        &mut self,
        id: EmptyHistoryFenceId,
    ) -> Result<PinId, RingError> {
        self.pin_advanced_empty_fence_with(id, || Ok(()))
    }

    fn pin_advanced_empty_fence_with(
        &mut self,
        id: EmptyHistoryFenceId,
        before_commit: impl FnOnce() -> Result<(), RingError>,
    ) -> Result<PinId, RingError> {
        let fence = self.get_fence(id)?;
        let end = self.protected_end(fence.floor);
        if end == fence.cursor {
            return Err(RingError::NoNewHistory);
        }
        if end < fence.cursor || self.oldest.is_none_or(|oldest| oldest > fence.floor) {
            return Err(RingError::HistoryUnavailable);
        }
        let pin = Pin {
            serial: fence.serial,
            start: fence.floor,
            end,
            copied: false,
        };
        before_commit()?;
        self.pins[id.slot] = Some(Protection::Pin(pin));
        Ok(PinId {
            generation: self.generation,
            instance: self.instance,
            slot: id.slot,
            serial: fence.serial,
        })
    }

    /// Pin already-retained history. A late or future request is rejected;
    /// the caller must never replace it with the nearest available sample.
    pub fn pin(&mut self, generation: u64, range: Range<u64>) -> Result<PinId, RingError> {
        if generation != self.generation {
            return Err(RingError::GenerationMismatch);
        }
        if let Some(fault) = self.fault {
            return Err(RingError::Faulted(fault));
        }
        if range.start >= range.end {
            return Err(RingError::InvalidRange);
        }
        if self
            .oldest
            .is_none_or(|oldest| range.start < oldest || range.end > self.newest)
        {
            return Err(RingError::HistoryUnavailable);
        }
        let slot = self
            .pins
            .iter()
            .position(Option::is_none)
            .ok_or(RingError::PinLimit)?;
        let serial = self.next_pin_serial;
        self.next_pin_serial = serial.checked_add(1).ok_or(RingError::PinIdExhausted)?;
        self.pins[slot] = Some(Protection::Pin(Pin {
            serial,
            start: range.start,
            end: range.end,
            copied: false,
        }));
        Ok(PinId {
            generation,
            instance: self.instance,
            slot,
            serial,
        })
    }

    fn get_pin(&self, id: PinId) -> Result<Pin, RingError> {
        if id.generation != self.generation {
            return Err(RingError::GenerationMismatch);
        }
        if id.instance != self.instance {
            return Err(RingError::InvalidPin);
        }
        match self.pins.get(id.slot).copied().flatten() {
            Some(Protection::Pin(pin)) if pin.serial == id.serial => Ok(pin),
            _ => Err(RingError::InvalidPin),
        }
    }

    fn pin_mut(&mut self, id: PinId) -> Result<&mut Pin, RingError> {
        if id.generation != self.generation {
            return Err(RingError::GenerationMismatch);
        }
        if id.instance != self.instance {
            return Err(RingError::InvalidPin);
        }
        match self.pins.get_mut(id.slot) {
            Some(Some(Protection::Pin(pin))) if pin.serial == id.serial => Ok(pin),
            _ => Err(RingError::InvalidPin),
        }
    }

    pub fn pin_range(&self, id: PinId) -> Result<Range<u64>, RingError> {
        let pin = self.get_pin(id)?;
        Ok(pin.start..pin.end)
    }

    /// Copy the *entire* pin into one preallocated caller-owned buffer. Partial
    /// copies are rejected before touching the output. Admission to a writer or
    /// recovery cache must be atomic for that whole buffer. A prepared copy
    /// cannot be made again until NotAccepted confirms the prior attempt failed.
    pub fn copy_pinned(&mut self, id: PinId, output: &mut [f32]) -> Result<(), RingError> {
        let pin = self.get_pin(id)?;
        if pin.copied {
            return Err(RingError::CopyAlreadyPrepared);
        }
        let frames = usize::try_from(pin.end - pin.start).map_err(|_| RingError::InvalidOutput)?;
        let required = frames
            .checked_mul(self.channels)
            .ok_or(RingError::InvalidOutput)?;
        if output.len() != required {
            return Err(RingError::InvalidOutput);
        }
        let slot = (pin.start % self.capacity_frames as u64) as usize;
        let first = frames.min(self.capacity_frames - slot) * self.channels;
        let index = slot * self.channels;
        let remaining = output.len() - first;
        output[..first].copy_from_slice(&self.samples[index..index + first]);
        output[first..].copy_from_slice(&self.samples[..remaining]);
        self.pin_mut(id)?.copied = true;
        Ok(())
    }

    /// Copy a complete pinned interval with a validated, ordered channel map
    /// directly into one caller-owned buffer. This is all-or-nothing: invalid
    /// channels or output sizes leave both the output and pin unchanged.
    pub fn copy_projected(
        &mut self,
        id: PinId,
        channels: &[usize],
        output: &mut [f32],
    ) -> Result<(), RingError> {
        self.copy_projected_with_policy(id, channels, CaptureFilterPolicy::disabled(), output)
    }

    pub fn copy_projected_with_policy(
        &mut self,
        id: PinId,
        channels: &[usize],
        policy: CaptureFilterPolicy,
        output: &mut [f32],
    ) -> Result<(), RingError> {
        let pin = self.get_pin(id)?;
        if pin.copied {
            return Err(RingError::CopyAlreadyPrepared);
        }
        self.copy_projected_samples(pin, channels, policy, output)?;
        self.pin_mut(id)?.copied = true;
        Ok(())
    }

    /// Copy a protected projection solely for stopped-source recovery. This
    /// neither asserts whether a prior transfer was accepted nor changes its
    /// copied/acknowledgement state. The caller must serialize input and keep
    /// the original pin until a separate, version-aware recovery decision.
    pub fn copy_projected_for_recovery(
        &mut self,
        id: PinId,
        channels: &[usize],
        output: &mut [f32],
    ) -> Result<(), RingError> {
        self.copy_projected_for_recovery_with_policy(id, channels, CaptureFilterPolicy::disabled(), output)
    }

    pub fn copy_projected_for_recovery_with_policy(
        &mut self,
        id: PinId,
        channels: &[usize],
        policy: CaptureFilterPolicy,
        output: &mut [f32],
    ) -> Result<(), RingError> {
        let pin = self.get_pin(id)?;
        self.copy_projected_samples(pin, channels, policy, output)
    }

    pub fn warm_channel_filter(
        &self,
        channel: usize,
        until_frame: u64,
        max_warmup_frames: u64,
        filter: &mut crate::dsp::CaptureHighPassFilter,
    ) {
        if channel >= self.channels {
            return;
        }
        let Some(oldest) = self.oldest else {
            return;
        };
        let end = until_frame.min(self.newest);
        if end <= oldest {
            return;
        }
        let start = oldest.max(end.saturating_sub(max_warmup_frames));
        let start_slot = (start % self.capacity_frames as u64) as usize;
        let count = (end - start) as usize;
        for frame_index in 0..count {
            let slot = ((start_slot + frame_index) % self.capacity_frames) * self.channels;
            let _ = filter.process_sample(self.samples[slot + channel]);
        }
    }

    fn copy_projected_samples(
        &mut self,
        pin: Pin,
        channels: &[usize],
        policy: CaptureFilterPolicy,
        output: &mut [f32],
    ) -> Result<(), RingError> {
        if channels.is_empty() {
            return Err(RingError::InvalidOutput);
        }
        let frames = usize::try_from(pin.end - pin.start).map_err(|_| RingError::InvalidOutput)?;
        let required = frames
            .checked_mul(channels.len())
            .ok_or(RingError::InvalidOutput)?;
        if output.len() != required {
            return Err(RingError::InvalidOutput);
        }
        self.channel_marks.fill(0);
        let custom_cutoff = policy.uses_custom_cutoff();
        for &channel in channels {
            let mark = self
                .channel_marks
                .get_mut(channel)
                .ok_or(RingError::InvalidOutput)?;
            if *mark != 0 {
                return Err(RingError::InvalidOutput);
            }
            let uses_filter = policy.filters_channel(channel as u16);
            if uses_filter && !custom_cutoff && self.filtered.is_none() {
                return Err(RingError::InvalidOutput);
            }
            *mark = if uses_filter { 2 } else { 1 };
        }
        let start_slot = (pin.start % self.capacity_frames as u64) as usize;
        if custom_cutoff {
            let cutoff_hz = policy.cutoff_hz();
            let rate = f64::from(self.sample_rate);
            let mut custom_filters: Vec<Option<crate::dsp::CaptureHighPassFilter>> =
                Vec::with_capacity(channels.len());
            for &channel in channels {
                if self.channel_marks[channel] == 2 {
                    let mut filter = crate::dsp::CaptureHighPassFilter::new(cutoff_hz, rate)
                        .map_err(|_| RingError::InvalidOutput)?;
                    self.warm_channel_filter(channel, pin.start, u64::from(self.sample_rate), &mut filter);
                    custom_filters.push(Some(filter));
                } else {
                    custom_filters.push(None);
                }
            }
            for (frame_index, target) in output.chunks_exact_mut(channels.len()).enumerate() {
                let start = ((start_slot + frame_index) % self.capacity_frames) * self.channels;
                for ((value, &channel), filter) in
                    target.iter_mut().zip(channels).zip(custom_filters.iter_mut())
                {
                    let raw = self.samples[start + channel];
                    *value = match filter {
                        Some(filter) => filter.process_sample(raw),
                        None => raw,
                    };
                }
            }
            return Ok(());
        }
        // If no filtered plane exists, no validated channel can select it.
        let filtered = self.filtered.as_deref().unwrap_or(&self.samples);
        for (frame_index, target) in output.chunks_exact_mut(channels.len()).enumerate() {
            let start = ((start_slot + frame_index) % self.capacity_frames) * self.channels;
            for (value, &channel) in target.iter_mut().zip(channels) {
                *value = if self.channel_marks[channel] == 2 {
                    filtered[start + channel]
                } else {
                    self.samples[start + channel]
                };
            }
        }
        Ok(())
    }

    /// The acceptance is supplied by the caller after a *complete* copy has
    /// entered a bounded writer queue or explicit recovery cache. A failed
    /// queue attempt must pass NotAccepted and leaves the interval pinned.
    pub fn acknowledge_transfer(
        &mut self,
        id: PinId,
        ack: TransferAcknowledgement,
    ) -> Result<bool, RingError> {
        let pin = self.get_pin(id)?;
        if ack == TransferAcknowledgement::NotAccepted {
            self.pin_mut(id)?.copied = false;
            return Ok(false);
        }
        if !pin.copied {
            return Err(RingError::CopyIncomplete);
        }
        self.pins[id.slot] = None;
        Ok(true)
    }

    pub fn visit_packets(
        &self,
        id: PinId,
        mut visit: impl FnMut(PacketInfo),
    ) -> Result<(), RingError> {
        let pin = self.get_pin(id)?;
        for index in 0..self.packet_len {
            let packet = self.packet(index);
            let start = packet.start.max(pin.start);
            let end = packet.end.min(pin.end);
            if start < end {
                visit(PacketInfo {
                    packet_start: packet.start,
                    packet_end: packet.end,
                    available_start: start,
                    available_end: end,
                    wasapi_qpc: packet.qpc,
                });
            }
        }
        Ok(())
    }

    /// Inspect the current retained packets before a caller knows what range to
    /// pin. Callers must calculate candidates and pin in the same serialized
    /// worker turn, before processing any further push that could evict them.
    pub fn visit_retained_packets(
        &self,
        generation: u64,
        mut visit: impl FnMut(PacketInfo),
    ) -> Result<(), RingError> {
        if generation != self.generation {
            return Err(RingError::GenerationMismatch);
        }
        if let Some(fault) = self.fault {
            return Err(RingError::Faulted(fault));
        }
        let Some(oldest) = self.oldest else {
            return Ok(());
        };
        for index in 0..self.packet_len {
            let packet = self.packet(index);
            let start = packet.start.max(oldest);
            let end = packet.end.min(self.newest);
            if start < end {
                visit(PacketInfo {
                    packet_start: packet.start,
                    packet_end: packet.end,
                    available_start: start,
                    available_end: end,
                    wasapi_qpc: packet.qpc,
                });
            }
        }
        Ok(())
    }

    pub fn align_retained_packet(
        &self,
        packet_start: u64,
        trigger: GenerationTrigger,
        assumed_errors: Option<AssumedErrorBounds>,
    ) -> Result<AlignedPacket, RingError> {
        if trigger.generation != self.generation {
            return Err(RingError::GenerationMismatch);
        }
        if let Some(fault) = self.fault {
            return Err(RingError::Faulted(fault));
        }
        let oldest = self.oldest.ok_or(RingError::PacketNotFound)?;
        let packet = (0..self.packet_len)
            .map(|index| self.packet(index))
            .find(|packet| packet.start == packet_start && packet.end > oldest)
            .ok_or(RingError::PacketNotFound)?;
        self.align_info(
            PacketInfo {
                packet_start: packet.start,
                packet_end: packet.end,
                available_start: packet.start.max(oldest),
                available_end: packet.end.min(self.newest),
                wasapi_qpc: packet.qpc,
            },
            trigger,
            assumed_errors,
        )
    }

    /// Preserve the whole integer-derived candidate interval; this does not
    /// establish physical trigger accuracy or approve a recording.
    pub fn align_packet(
        &self,
        id: PinId,
        packet_start: u64,
        trigger: GenerationTrigger,
        assumed_errors: Option<AssumedErrorBounds>,
    ) -> Result<AlignedPacket, RingError> {
        if trigger.generation != self.generation {
            return Err(RingError::GenerationMismatch);
        }
        let pin = self.get_pin(id)?;
        let packet = (0..self.packet_len)
            .map(|index| self.packet(index))
            .find(|packet| {
                packet.start == packet_start && packet.start < pin.end && packet.end > pin.start
            })
            .ok_or(RingError::PacketNotFound)?;
        self.align_info(
            PacketInfo {
                packet_start: packet.start,
                packet_end: packet.end,
                available_start: packet.start.max(pin.start),
                available_end: packet.end.min(pin.end),
                wasapi_qpc: packet.qpc,
            },
            trigger,
            assumed_errors,
        )
    }

    fn align_info(
        &self,
        packet: PacketInfo,
        trigger: GenerationTrigger,
        assumed_errors: Option<AssumedErrorBounds>,
    ) -> Result<AlignedPacket, RingError> {
        let qpc = packet.wasapi_qpc.ok_or(RingError::QpcUnavailable)?;
        if qpc.capture_nanos == 0 || qpc.capture_nanos > qpc.callback_nanos {
            return Err(RingError::InvalidQpc);
        }
        let capture =
            wasapi_qpc_100ns_from_nanos(qpc.capture_nanos).map_err(|_| RingError::InvalidQpc)?;
        wasapi_qpc_100ns_from_nanos(qpc.callback_nanos).map_err(|_| RingError::InvalidQpc)?;
        let alignment = align_wasapi_packet(
            trigger.qpc,
            capture,
            packet.packet_end - packet.packet_start,
            self.sample_rate,
            assumed_errors,
        )
        .map_err(|_| RingError::AlignmentFailed)?;
        Ok(AlignedPacket { packet, alignment })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ring(capacity: usize, packets: usize, pins: usize) -> PretriggerRing {
        PretriggerRing::new(11, 1_000, 2, capacity, packets, pins, 1_000_000).unwrap()
    }

    fn values(start: u64, end: u64) -> Vec<f32> {
        (start..end)
            .flat_map(|n| [n as f32, n as f32 + 0.5])
            .collect()
    }

    #[test]
    fn wrapped_packet_keeps_multichannel_order_and_original_qpc_range() {
        let mut ring = ring(5, 4, 2);
        ring.push(11, 0, &values(0, 3), None).unwrap();
        let qpc = RawPacketQpc {
            capture_nanos: 100_000_000,
            callback_nanos: 101_000_000,
        };
        ring.push(11, 3, &values(3, 6), Some(qpc)).unwrap();
        assert_eq!(ring.retained_range(), Some(1..6));
        let pin = ring.pin(11, 3..6).unwrap();
        let mut output = [0.0; 6];
        ring.copy_pinned(pin, &mut output).unwrap();
        assert_eq!(output, values(3, 6).as_slice());
        let mut packets = Vec::new();
        ring.visit_packets(pin, |packet| packets.push(packet))
            .unwrap();
        assert_eq!(
            packets,
            vec![PacketInfo {
                packet_start: 3,
                packet_end: 6,
                available_start: 3,
                available_end: 6,
                wasapi_qpc: Some(qpc)
            }]
        );
        let trigger = GenerationTrigger {
            generation: 11,
            qpc: TriggerQpc::new(1_010_000, 10_000_000).unwrap(),
        };
        let aligned = ring.align_packet(pin, 3, trigger, None).unwrap();
        assert_eq!(aligned.packet, packets[0]);
        assert_eq!(
            aligned.alignment,
            align_wasapi_packet(trigger.qpc, 1_000_000, 3, 1_000, None).unwrap()
        );
        assert!(aligned.alignment.with_assumed_errors.is_none());
    }

    #[test]
    fn pins_need_complete_copy_and_real_acceptance_before_release() {
        let mut ring = ring(8, 4, 2);
        ring.push(11, 0, &values(0, 4), None).unwrap();
        let first = ring.pin(11, 0..4).unwrap();
        let overlap = ring.pin(11, 1..3).unwrap();
        assert_eq!(
            ring.acknowledge_transfer(first, TransferAcknowledgement::WriterQueueAccepted),
            Err(RingError::CopyIncomplete)
        );
        let mut out = [-9.0; 4];
        assert_eq!(
            ring.copy_pinned(first, &mut out),
            Err(RingError::InvalidOutput)
        );
        assert_eq!(out, [-9.0; 4]);
        assert_eq!(
            ring.acknowledge_transfer(first, TransferAcknowledgement::RecoveryCacheAccepted),
            Err(RingError::CopyIncomplete)
        );
        assert_eq!(
            ring.acknowledge_transfer(first, TransferAcknowledgement::NotAccepted),
            Ok(false)
        );
        let mut all = [0.0; 8];
        ring.copy_pinned(first, &mut all).unwrap();
        assert_eq!(all, values(0, 4).as_slice());
        assert_eq!(
            ring.copy_pinned(first, &mut all),
            Err(RingError::CopyAlreadyPrepared)
        );
        assert_eq!(
            ring.acknowledge_transfer(first, TransferAcknowledgement::NotAccepted),
            Ok(false)
        );
        ring.copy_pinned(first, &mut all).unwrap();
        assert_eq!(
            ring.acknowledge_transfer(first, TransferAcknowledgement::WriterQueueAccepted),
            Ok(true)
        );
        assert_eq!(
            ring.acknowledge_transfer(first, TransferAcknowledgement::NotAccepted),
            Err(RingError::InvalidPin)
        );
        let mut second = [0.0; 4];
        ring.copy_pinned(overlap, &mut second).unwrap();
        assert_eq!(second, values(1, 3).as_slice());
        assert_eq!(
            ring.acknowledge_transfer(overlap, TransferAcknowledgement::RecoveryCacheAccepted),
            Ok(true)
        );
    }

    #[test]
    fn projected_copy_is_whole_ordered_and_rejects_invalid_maps_without_writes() {
        let mut ring = ring(5, 4, 1);
        ring.push(11, 0, &values(0, 3), None).unwrap();
        ring.push(11, 3, &values(3, 6), None).unwrap();
        let pin = ring.pin(11, 2..6).unwrap();
        let mut output = [-9.0; 8];
        assert_eq!(
            ring.copy_projected(pin, &[0, 0], &mut output),
            Err(RingError::InvalidOutput)
        );
        assert_eq!(output, [-9.0; 8]);
        assert_eq!(
            ring.copy_projected(pin, &[0, 2], &mut output),
            Err(RingError::InvalidOutput)
        );
        assert_eq!(output, [-9.0; 8]);
        assert_eq!(
            ring.copy_projected(pin, &[1, 0], &mut output[..7]),
            Err(RingError::InvalidOutput)
        );
        assert_eq!(output, [-9.0; 8]);
        ring.copy_projected(pin, &[1, 0], &mut output).unwrap();
        assert_eq!(output, [2.5, 2.0, 3.5, 3.0, 4.5, 4.0, 5.5, 5.0]);
        assert_eq!(
            ring.acknowledge_transfer(pin, TransferAcknowledgement::NotAccepted),
            Ok(false)
        );
        let mut one_channel = [0.0; 4];
        ring.copy_projected(pin, &[1], &mut one_channel).unwrap();
        assert_eq!(one_channel, [2.5, 3.5, 4.5, 5.5]);
        assert_eq!(
            ring.acknowledge_transfer(pin, TransferAcknowledgement::WriterQueueAccepted),
            Ok(true)
        );
    }

    #[test]
    fn dual_planes_share_wrapping_pin_eviction_and_acknowledgement() {
        let policy = CaptureFilterPolicy::new(true, &[1], 0);
        let mut ring = PretriggerRing::new_dual(7, 48_000, 2, 3, 4, 1, 4096).unwrap();
        ring.push_dual(7, 2, &[1., 2., 3., 4.], &[11., 12., 13., 14.], None).unwrap();
        let pin = ring.pin(7, 2..4).unwrap();
        assert_eq!(ring.push_dual(7, 4, &[5., 6., 7., 8.], &[15., 16., 17., 18.], None),
            Err(RingError::Faulted(RingFault::ProtectedHistory)));
        assert_eq!(ring.retained_range(), Some(2..4));
        let mut out = [0.; 4];
        ring.copy_projected_for_recovery_with_policy(pin, &[1, 0], policy, &mut out).unwrap();
        assert_eq!(out, [2., 11., 4., 13.]);
        assert_eq!(ring.acknowledge_transfer(pin, TransferAcknowledgement::WriterQueueAccepted), Err(RingError::CopyIncomplete));
        ring.copy_projected_with_policy(pin, &[0, 1], policy, &mut out).unwrap();
        assert_eq!(out, [11., 2., 13., 4.]);
        assert_eq!(ring.copy_projected_with_policy(pin, &[0, 1], policy, &mut out), Err(RingError::CopyAlreadyPrepared));
        ring.copy_projected_for_recovery_with_policy(pin, &[0, 1], policy, &mut out).unwrap();
        assert_eq!(out, [11., 2., 13., 4.]);
        ring.copy_projected_for_recovery(pin, &[0, 1], &mut out).unwrap();
        assert_eq!(out, [1., 2., 3., 4.]);
        assert_eq!(ring.acknowledge_transfer(pin, TransferAcknowledgement::WriterQueueAccepted), Ok(true));
    }

    #[test]
    fn six_lane_seed_and_recovery_keep_both_vibration_lanes_raw() {
        let mut ring = PretriggerRing::new_dual(7, 8000, 6, 4, 4, 1, 8192).unwrap();
        let policy = CaptureFilterPolicy::new(true, &[2, 3], 20_000);
        let raw = [1., 2., -0.0, 4., 5., 6., 21., 22., 23., -0.0, 25., 26.];
        let filtered = [11., 12., 13., 14., 15., 16., 31., 32., 33., 34., 35., 36.];
        ring.push_dual(7, 3, &raw[..6], &filtered[..6], None).unwrap();
        ring.push_dual(7, 4, &raw[6..], &filtered[6..], None).unwrap();
        let pin = ring.pin(7, 3..5).unwrap();
        let columns = [5, 3, 0, 2, 1, 4];
        let expected = [16.0_f32, 4., 11., -0.0, 12., 15., 36., -0.0, 31., 23., 32., 35.].map(f32::to_bits);
        let mut seed = [0.0; 12];
        ring.copy_projected_with_policy(pin, &columns, policy, &mut seed).unwrap();
        assert_eq!(seed.map(f32::to_bits), expected);
        let mut recovery = [0.0; 12];
        ring.copy_projected_for_recovery_with_policy(pin, &columns, policy, &mut recovery).unwrap();
        assert_eq!(recovery.map(f32::to_bits), expected);
    }

    #[test]
    fn recovery_projection_does_not_change_transfer_acknowledgement_state() {
        let mut ring = ring(5, 4, 1);
        ring.push(11, 0, &values(0, 4), None).unwrap();
        let pin = ring.pin(11, 1..4).unwrap();
        let mut recovered = [0.0; 3];
        ring.copy_projected_for_recovery(pin, &[1], &mut recovered)
            .unwrap();
        assert_eq!(recovered, [1.5, 2.5, 3.5]);
        assert_eq!(
            ring.acknowledge_transfer(pin, TransferAcknowledgement::WriterQueueAccepted),
            Err(RingError::CopyIncomplete)
        );
        let mut admitted = [0.0; 3];
        ring.copy_projected(pin, &[1], &mut admitted).unwrap();
        recovered.fill(0.0);
        ring.copy_projected_for_recovery(pin, &[1], &mut recovered)
            .unwrap();
        assert_eq!(recovered, admitted);
        assert_eq!(
            ring.copy_projected(pin, &[1], &mut recovered),
            Err(RingError::CopyAlreadyPrepared)
        );
        assert_eq!(ring.pin_range(pin), Ok(1..4));
    }

    #[test]
    fn pinned_history_blocks_overwrite_and_remains_recoverable() {
        let mut ring = ring(4, 4, 2);
        ring.push(11, 0, &values(0, 4), None).unwrap();
        let pin = ring.pin(11, 1..3).unwrap();
        ring.push(11, 4, &values(4, 5), None).unwrap();
        assert_eq!(ring.retained_range(), Some(1..5));
        assert_eq!(
            ring.push(11, 5, &values(5, 6), None),
            Err(RingError::Faulted(RingFault::ProtectedHistory))
        );
        assert_eq!(ring.retained_range(), Some(1..5));
        let mut saved = [0.0; 4];
        ring.copy_pinned(pin, &mut saved).unwrap();
        assert_eq!(saved, values(1, 3).as_slice());
        assert_eq!(
            ring.pin(11, 3..4),
            Err(RingError::Faulted(RingFault::ProtectedHistory))
        );
    }

    #[test]
    fn packet_descriptor_pressure_evicts_oldest_only_and_obeys_pins() {
        let mut ring = ring(8, 2, 2);
        ring.push(11, 0, &values(0, 2), None).unwrap();
        ring.push(11, 2, &values(2, 4), None).unwrap();
        let pin = ring.pin(11, 1..3).unwrap();
        assert_eq!(
            ring.push(11, 4, &values(4, 6), None),
            Err(RingError::Faulted(RingFault::ProtectedHistory))
        );
        let mut out = [0.0; 4];
        ring.copy_pinned(pin, &mut out).unwrap();
        assert_eq!(out, values(1, 3).as_slice());

        let mut other = PretriggerRing::new(11, 1_000, 2, 8, 2, 1, 1_000_000).unwrap();
        other.push(11, 0, &values(0, 2), None).unwrap();
        other.push(11, 2, &values(2, 4), None).unwrap();
        other.push(11, 4, &values(4, 6), None).unwrap();
        assert_eq!(other.retained_range(), Some(2..6));
        assert_eq!(other.pin(11, 1..3), Err(RingError::HistoryUnavailable));
        let pin = other.pin(11, 2..6).unwrap();
        let mut packets = Vec::new();
        other
            .visit_packets(pin, |p| packets.push((p.packet_start, p.packet_end)))
            .unwrap();
        assert_eq!(packets, vec![(2, 4), (4, 6)]);
    }

    #[test]
    fn late_future_empty_and_stale_generation_requests_are_rejected() {
        let mut ring = ring(4, 4, 2);
        ring.push(11, 20, &values(20, 24), None).unwrap();
        ring.push(11, 24, &values(24, 26), None).unwrap();
        assert_eq!(ring.retained_range(), Some(22..26));
        assert_eq!(ring.pin(11, 21..23), Err(RingError::HistoryUnavailable));
        assert_eq!(ring.pin(11, 24..27), Err(RingError::HistoryUnavailable));
        assert_eq!(ring.pin(11, 24..24), Err(RingError::InvalidRange));
        assert_eq!(ring.pin(10, 22..24), Err(RingError::GenerationMismatch));
        let pin = ring.pin(11, 22..24).unwrap();
        let stale = GenerationTrigger {
            generation: 10,
            qpc: TriggerQpc::new(1, 10).unwrap(),
        };
        assert_eq!(
            ring.align_packet(pin, 20, stale, None),
            Err(RingError::GenerationMismatch)
        );
        assert_eq!(
            ring.push(10, 26, &values(26, 27), None),
            Err(RingError::GenerationMismatch)
        );
        assert_eq!(ring.fault(), None);
    }

    #[test]
    fn retained_enumeration_supports_boundary_candidates_before_pin() {
        let mut ring = ring(5, 4, 1);
        let first = RawPacketQpc {
            capture_nanos: 100_000_000,
            callback_nanos: 103_000_000,
        };
        let second = RawPacketQpc {
            capture_nanos: 103_000_000,
            callback_nanos: 106_000_000,
        };
        ring.push(11, 0, &values(0, 3), Some(first)).unwrap();
        ring.push(11, 3, &values(3, 6), Some(second)).unwrap();
        let mut packets = Vec::new();
        ring.visit_retained_packets(11, |packet| packets.push(packet))
            .unwrap();
        assert_eq!(
            packets,
            vec![
                PacketInfo {
                    packet_start: 0,
                    packet_end: 3,
                    available_start: 1,
                    available_end: 3,
                    wasapi_qpc: Some(first)
                },
                PacketInfo {
                    packet_start: 3,
                    packet_end: 6,
                    available_start: 3,
                    available_end: 6,
                    wasapi_qpc: Some(second)
                },
            ]
        );
        let trigger = GenerationTrigger {
            generation: 11,
            qpc: TriggerQpc::new(1_030_000, 10_000_000).unwrap(),
        };
        let before = ring.align_retained_packet(0, trigger, None).unwrap();
        let after = ring.align_retained_packet(3, trigger, None).unwrap();
        assert!(before.alignment.qpc_quantization_only.may_reach_next_packet);
        assert!(after.alignment.qpc_quantization_only.may_precede_packet);
        assert!(before.alignment.with_assumed_errors.is_none());
        assert!(after.alignment.with_assumed_errors.is_none());
        let pin = ring.pin(11, 2..5).unwrap();
        let mut copy = [0.0; 6];
        ring.copy_pinned(pin, &mut copy).unwrap();
        assert_eq!(copy, values(2, 5).as_slice());
        assert_eq!(
            ring.visit_retained_packets(10, |_| {}),
            Err(RingError::GenerationMismatch)
        );
    }

    #[test]
    fn repeated_wraps_preserve_frame_and_packet_indexes() {
        let mut ring = ring(7, 3, 1);
        let mut next = 0;
        let mut random = 0x5a17_u32;
        for _ in 0..1000 {
            random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let count = u64::from(random % 4 + 1);
            let qpc = RawPacketQpc {
                capture_nanos: (next as u128 + 1) * 100,
                callback_nanos: (next as u128 + 2) * 100,
            };
            ring.push(11, next, &values(next, next + count), Some(qpc))
                .unwrap();
            next += count;
            let retained = ring.retained_range().unwrap();
            let pin = ring.pin(11, retained.clone()).unwrap();
            let mut copied = vec![0.0; (retained.end - retained.start) as usize * 2];
            ring.copy_pinned(pin, &mut copied).unwrap();
            assert_eq!(copied, values(retained.start, retained.end));
            let mut cursor = retained.start;
            ring.visit_packets(pin, |packet| {
                assert_eq!(packet.available_start, cursor);
                assert!(packet.packet_start <= packet.available_start);
                assert!(packet.packet_end >= packet.available_end);
                assert!(packet.wasapi_qpc.is_some());
                cursor = packet.available_end;
            })
            .unwrap();
            assert_eq!(cursor, retained.end);
            assert_eq!(
                ring.acknowledge_transfer(pin, TransferAcknowledgement::RecoveryCacheAccepted),
                Ok(true)
            );
        }
    }

    #[test]
    fn continuity_overflow_and_resource_limits_fail_explicitly() {
        assert!(matches!(
            PretriggerRing::new(0, 1, 1, 1, 1, 1, 1000),
            Err(RingError::InvalidConfiguration)
        ));
        assert!(matches!(
            PretriggerRing::new(1, 1, 2, usize::MAX, 1, 1, usize::MAX),
            Err(RingError::MemoryLimit)
        ));
        assert!(matches!(
            PretriggerRing::new(1, 1, 2, 5, 1, 1, 1),
            Err(RingError::MemoryLimit)
        ));
        let mut empty = ring(4, 4, 1);
        assert_eq!(
            empty.push(11, 0, &[], None),
            Err(RingError::Faulted(RingFault::InvalidBlock))
        );
        let mut large = ring(4, 4, 1);
        assert_eq!(
            large.push(11, 0, &values(0, 5), None),
            Err(RingError::Faulted(RingFault::BlockTooLarge))
        );
        let mut gap = ring(4, 4, 1);
        gap.push(11, 4, &values(4, 6), None).unwrap();
        assert_eq!(
            gap.push(11, 7, &values(7, 8), None),
            Err(RingError::Faulted(RingFault::NonContiguous))
        );
        let mut overflow = ring(4, 4, 1);
        assert_eq!(
            overflow.push(11, u64::MAX, &[0.0, 1.0], None),
            Err(RingError::Faulted(RingFault::FrameOverflow))
        );
    }

    #[test]
    fn failed_queue_transfer_keeps_history_pinned_across_threads() {
        use std::sync::{mpsc, Arc, Mutex};
        let ring = Arc::new(Mutex::new(ring(4, 4, 1)));
        let pin = {
            let mut ring = ring.lock().unwrap();
            ring.push(11, 0, &values(0, 4), None).unwrap();
            let pin = ring.pin(11, 0..4).unwrap();
            let mut copy = [0.0; 8];
            ring.copy_pinned(pin, &mut copy).unwrap();
            assert_eq!(
                ring.acknowledge_transfer(pin, TransferAcknowledgement::NotAccepted),
                Ok(false)
            );
            pin
        };
        let (send, receive) = mpsc::channel();
        let capture = Arc::clone(&ring);
        let worker = std::thread::spawn(move || {
            let result = capture.lock().unwrap().push(11, 4, &values(4, 5), None);
            send.send(result).unwrap();
        });
        assert_eq!(
            receive.recv().unwrap(),
            Err(RingError::Faulted(RingFault::ProtectedHistory))
        );
        worker.join().unwrap();
        let mut ring = ring.lock().unwrap();
        let mut recovered = [0.0; 8];
        ring.copy_pinned(pin, &mut recovered).unwrap();
        assert_eq!(recovered, values(0, 4).as_slice());
    }

    fn request(at_ns: u64, business_frames: u64) -> RetentionRequest {
        RetentionRequest {
            trigger: GenerationTrigger {
                generation: 11,
                qpc: TriggerQpc::new((at_ns / 100) as i64, 10_000_000).unwrap(),
            },
            assumed_errors: None,
            max_adjacent_error_ns: 1_000,
            business_frames,
        }
    }

    fn timed_packet(ring: &mut PretriggerRing, start: u64, end: u64) {
        let capture = 1_000_000_000 + u128::from(start) * 1_000_000;
        ring.push(
            11,
            start,
            &values(start, end),
            Some(RawPacketQpc {
                capture_nanos: capture,
                callback_nanos: capture + 10_000_000,
            }),
        )
        .unwrap();
    }

    fn coverage(ring: &PretriggerRing, request: RetentionRequest) -> CandidateCoverage {
        let candidates = retained_candidates(
            ring,
            request.trigger,
            request.assumed_errors,
            request.max_adjacent_error_ns,
        )
        .unwrap();
        CandidateCoverage::new(candidates, request.business_frames).unwrap()
    }

    fn develop_coverage(
        ring: &PretriggerRing,
        request: RetentionRequest,
    ) -> DevelopCandidateCoverage {
        let candidates = retained_candidates(
            ring,
            request.trigger,
            request.assumed_errors,
            request.max_adjacent_error_ns,
        )
        .unwrap();
        DevelopCandidateCoverage::new(candidates, request.business_frames).unwrap()
    }

    #[test]
    fn develop_overlapping_windows_retain_each_trigger_frame_and_live_seam() {
        use crate::candidate_coverage::DevelopCoverageKind;
        let mut ring = ring(32, 8, 2);
        for start in [0, 8, 16] {
            timed_packet(&mut ring, start, start + 8);
        }
        let first = request(1_003_500_000, 16);
        let second = request(1_011_500_000, 16);
        let mut first_id = None;
        let mut second_id = None;
        ring.reserve_develop_retention(first, 24, &mut first_id)
            .unwrap();
        ring.reserve_develop_retention(second, 24, &mut second_id)
            .unwrap();
        let first_guard = ring.install_reserved_retention(first_id.unwrap()).unwrap();
        let second_guard = ring.install_reserved_retention(second_id.unwrap()).unwrap();
        let first_plan = develop_coverage(&ring, first);
        let second_plan = develop_coverage(&ring, second);
        assert_eq!(first_plan.kind(), DevelopCoverageKind::UniqueWindow);
        assert_eq!(second_plan.kind(), DevelopCoverageKind::UniqueWindow);
        assert_eq!(first_plan.source_range(), 4..20);
        assert_eq!(second_plan.source_range(), 12..28);
        assert_eq!(
            ring.retention_snapshot(first_guard).unwrap().policy,
            RetentionPolicy::DevelopZeroWarmup
        );
        assert_eq!(
            ring.retention_snapshot(second_guard).unwrap().warmup_frames,
            0
        );
        let first_pin = match ring
            .resolve_develop_retention(first_guard, &first_plan)
            .unwrap()
        {
            RetentionResolution::Pinned(pin) => pin,
            _ => panic!("first window is retained"),
        };
        let second_pin = match ring
            .resolve_develop_retention(second_guard, &second_plan)
            .unwrap()
        {
            RetentionResolution::Pinned(pin) => pin,
            _ => panic!("second window has historical frames"),
        };
        assert_eq!(ring.pin_range(first_pin), Ok(4..20));
        assert_eq!(ring.pin_range(second_pin), Ok(12..24));
        let mut first_copy = vec![0.0; 32];
        ring.copy_pinned(first_pin, &mut first_copy).unwrap();
        assert_eq!(first_copy, values(4, 20));
        // The complete copied seed remains in this test's recovery buffer.
        assert_eq!(
            ring.acknowledge_transfer(first_pin, TransferAcknowledgement::RecoveryCacheAccepted),
            Ok(true)
        );
        timed_packet(&mut ring, 24, 28);
        let mut second_copy = vec![0.0; 24];
        ring.copy_pinned(second_pin, &mut second_copy).unwrap();
        assert_eq!(
            ring.acknowledge_transfer(second_pin, TransferAcknowledgement::NotAccepted),
            Ok(false)
        );
        assert_eq!(ring.pin_range(second_pin), Ok(12..24));
        let tail = ring.pin(11, 24..28).unwrap();
        let mut tail_copy = vec![0.0; 8];
        ring.copy_pinned(tail, &mut tail_copy).unwrap();
        second_copy.extend_from_slice(&tail_copy);
        assert_eq!(second_copy, values(12, 28));
        assert_eq!(&first_copy[16..], &second_copy[..16]);
    }

    #[test]
    fn develop_ambiguity_is_an_envelope_and_cross_policy_resolution_is_rejected() {
        use crate::candidate_coverage::DevelopCoverageKind;
        let mut ring = ring(24, 4, 2);
        timed_packet(&mut ring, 0, 8);
        timed_packet(&mut ring, 8, 16);
        let req = request(1_004_000_000, 4);
        let mut dev_id = None;
        ring.reserve_develop_retention(req, 16, &mut dev_id)
            .unwrap();
        let dev_guard = ring.install_reserved_retention(dev_id.unwrap()).unwrap();
        let legacy_guard = ring.begin_retention(req, 16).unwrap();
        let dev = develop_coverage(&ring, req);
        let legacy = coverage(&ring, req);
        assert_eq!(dev.kind(), DevelopCoverageKind::DiagnosticEnvelope);
        assert_eq!((dev.candidates().earliest, dev.candidates().latest), (4, 5));
        assert_eq!(dev.source_range(), 4..9);
        assert_eq!(
            ring.resolve_retention(dev_guard, &legacy),
            Err(RetentionResolveError::CoverageMismatch)
        );
        assert_eq!(
            ring.resolve_develop_retention(legacy_guard, &dev),
            Err(RetentionResolveError::CoverageMismatch)
        );
        assert_eq!(ring.retention_snapshot(dev_guard).unwrap().protected, 0..16);
        assert_eq!(
            ring.retention_snapshot(legacy_guard).unwrap().policy,
            RetentionPolicy::LegacyWarmup
        );
        let pin = match ring.resolve_develop_retention(dev_guard, &dev).unwrap() {
            RetentionResolution::Pinned(pin) => pin,
            _ => panic!("the candidate envelope is retained"),
        };
        assert_eq!(ring.pin_range(pin), Ok(4..9));
        let mut actual = vec![0.0; 10];
        ring.copy_pinned(pin, &mut actual).unwrap();
        assert_eq!(actual, values(4, 9));
        assert_eq!(dev.offsets_for_candidate(4), Ok(0..4));
        assert_eq!(dev.offsets_for_candidate(5), Ok(1..5));
    }

    #[test]
    fn develop_future_and_stale_generation_do_not_discard_the_reservation() {
        use crate::pretrigger_alignment::CandidateRange;
        let mut ring = ring(16, 4, 1);
        let req = request(1_004_500_000, 4);
        let mut stale = req;
        stale.trigger.generation = 12;
        let mut id = None;
        assert_eq!(
            ring.reserve_develop_retention(stale, 0, &mut id),
            Err(RingError::GenerationMismatch)
        );
        assert!(id.is_none());
        ring.reserve_develop_retention(req, 0, &mut id).unwrap();
        let guard = ring.install_reserved_retention(id.unwrap()).unwrap();
        let plan = DevelopCandidateCoverage::new(
            CandidateRange {
                earliest: 5,
                latest: 5,
                trigger: req.trigger,
                sample_rate: 1_000,
                assumed_errors: req.assumed_errors,
                max_adjacent_error_ns: req.max_adjacent_error_ns,
            },
            req.business_frames,
        )
        .unwrap();
        assert_eq!(
            ring.resolve_develop_retention(guard, &plan),
            Err(RetentionResolveError::Candidate(
                CandidateError::NeedMoreAudio
            ))
        );
        assert_eq!(ring.retention_snapshot(guard).unwrap().protected, 0..0);
        timed_packet(&mut ring, 0, 8);
        let actual = develop_coverage(&ring, req);
        assert_eq!(actual.source_range(), 5..9);
        let pin = match ring.resolve_develop_retention(guard, &actual).unwrap() {
            RetentionResolution::Pinned(pin) => pin,
            _ => panic!("available prefix is retained"),
        };
        assert_eq!(ring.pin_range(pin), Ok(5..8));
    }

    #[test]
    fn empty_guard_records_cursor_and_prevents_discontinuous_first_push() {
        let mut ring = ring(4, 4, 2);
        let req = request(1_001_500_000, 1);
        let guard = ring.begin_retention(req, 100).unwrap();
        assert_eq!(ring.retention_snapshot(guard).unwrap().protected, 100..100);
        assert_eq!(ring.begin_retention(req, 101), Err(RingError::InvalidRange));
        ring.copy_retention(guard, &mut []).unwrap();
        assert_eq!(
            ring.push(11, 101, &values(101, 102), None),
            Err(RingError::Faulted(RingFault::NonContiguous))
        );
        assert_eq!(ring.retention_snapshot(guard).unwrap().protected, 100..100);
        assert_eq!(
            ring.retention_snapshot(guard).unwrap().fault,
            Some(RingFault::NonContiguous)
        );
    }

    #[test]
    fn guard_preserves_exact_samples_and_descriptors_when_capacity_faults() {
        let mut ring = ring(4, 4, 1);
        let guard = ring
            .begin_retention(request(1_001_500_000, 1), 100)
            .unwrap();
        let bits = [
            0x8000_0000,
            0x7fc0_0042,
            0x3f80_0000,
            0x4000_0000,
            0x4040_0000,
            0x4080_0000,
            0x40a0_0000,
            0x40c0_0000,
        ];
        let samples: Vec<f32> = bits.iter().copied().map(f32::from_bits).collect();
        ring.push(
            11,
            100,
            &samples,
            Some(RawPacketQpc {
                capture_nanos: 100,
                callback_nanos: 200,
            }),
        )
        .unwrap();
        assert_eq!(
            ring.push(11, 104, &values(104, 105), None),
            Err(RingError::Faulted(RingFault::ProtectedHistory))
        );
        assert_eq!(ring.retention_snapshot(guard).unwrap().protected, 100..104);
        let mut recovered = [0.0; 8];
        ring.copy_retention(guard, &mut recovered).unwrap();
        assert_eq!(recovered.map(f32::to_bits), bits);
        let mut packets = Vec::new();
        ring.visit_retention_packets(guard, |packet| packets.push(packet))
            .unwrap();
        assert_eq!(
            packets,
            vec![PacketInfo {
                packet_start: 100,
                packet_end: 104,
                available_start: 100,
                available_end: 104,
                wasapi_qpc: Some(RawPacketQpc {
                    capture_nanos: 100,
                    callback_nanos: 200
                })
            }]
        );
    }

    #[test]
    fn guard_blocks_packet_descriptor_eviction_even_when_samples_fit() {
        let mut ring = ring(16, 2, 1);
        timed_packet(&mut ring, 0, 2);
        timed_packet(&mut ring, 2, 4);
        let guard = ring.begin_retention(request(1_001_500_000, 1), 4).unwrap();
        assert_eq!(
            ring.push(11, 4, &values(4, 6), None),
            Err(RingError::Faulted(RingFault::ProtectedHistory))
        );
        let mut samples = [0.0; 8];
        ring.copy_retention(guard, &mut samples).unwrap();
        assert_eq!(samples, values(0, 4).as_slice());
        let mut packets = Vec::new();
        ring.visit_retention_packets(guard, |packet| {
            packets.push((packet.packet_start, packet.packet_end))
        })
        .unwrap();
        assert_eq!(packets, vec![(0, 2), (2, 4)]);
    }

    #[test]
    fn validated_guard_becomes_exact_pin_without_needing_an_extra_slot() {
        let mut ring = ring(96, 16, 1);
        for start in (0..64).step_by(8) {
            timed_packet(&mut ring, start, start + 8);
        }
        let req = request(1_010_500_000, 16);
        let guard = ring.begin_retention(req, 64).unwrap();
        assert_eq!(ring.pin(11, 0..1), Err(RingError::PinLimit));
        timed_packet(&mut ring, 64, 72);
        let plan = coverage(&ring, req);
        assert_eq!(plan.saved_range(), 61..77);
        let pin = match ring.resolve_retention(guard, &plan).unwrap() {
            RetentionResolution::Pinned(pin) => pin,
            _ => panic!("expected a pin"),
        };
        assert_eq!(pin.slot, guard.slot);
        assert_eq!(ring.pin_range(pin), Ok(61..72));
        assert_eq!(ring.retention_snapshot(guard), Err(RingError::InvalidGuard));
        assert_eq!(
            ring.acknowledge_transfer(pin, TransferAcknowledgement::WriterQueueAccepted),
            Err(RingError::CopyIncomplete)
        );
        let mut output = [0.0; 22];
        ring.copy_pinned(pin, &mut output).unwrap();
        assert_eq!(output, values(61, 72).as_slice());
        let mut packets = Vec::new();
        ring.visit_packets(pin, |packet| {
            packets.push((packet.available_start, packet.available_end))
        })
        .unwrap();
        assert_eq!(packets, vec![(61, 64), (64, 72)]);
        assert_eq!(
            ring.acknowledge_transfer(pin, TransferAcknowledgement::RecoveryCacheAccepted),
            Ok(true)
        );
    }

    #[test]
    fn guarded_candidate_recomputation_rejects_forgery_and_preserves_on_failure_or_panic() {
        use std::panic::{catch_unwind, AssertUnwindSafe};
        let mut ring = ring(32, 4, 1);
        timed_packet(&mut ring, 0, 8);
        timed_packet(&mut ring, 8, 16);
        let req = request(1_008_500_000, 4);
        let guard = ring.begin_retention(req, 16).unwrap();
        let plan = coverage(&ring, req);
        let before = ring.retention_snapshot(guard).unwrap();
        let mut altered = plan.candidates();
        altered.earliest += 1;
        altered.latest += 1;
        let forged = CandidateCoverage::new(altered, req.business_frames).unwrap();
        assert_eq!(
            ring.resolve_retention(guard, &forged),
            Err(RetentionResolveError::CoverageMismatch)
        );
        assert_eq!(
            ring.resolve_retention_with(guard, &plan, || Err(RingError::AllocationFailed)),
            Err(RetentionResolveError::Ring(RingError::AllocationFailed))
        );
        assert!(catch_unwind(AssertUnwindSafe(|| {
            let _ = ring.resolve_retention_with(guard, &plan, || panic!("injected"));
        }))
        .is_err());
        assert_eq!(ring.retention_snapshot(guard).unwrap(), before);
        let fence = match ring.resolve_retention(guard, &plan).unwrap() {
            RetentionResolution::Empty(fence) => fence,
            _ => panic!("expected empty history"),
        };
        assert_eq!(
            ring.release_empty_fence_with(fence, 16, || Err(RingError::AllocationFailed)),
            Err(RingError::AllocationFailed)
        );
        assert!(catch_unwind(AssertUnwindSafe(|| {
            let _ = ring.release_empty_fence_with(fence, 16, || panic!("injected"));
        }))
        .is_err());
        assert_eq!(ring.empty_fence_snapshot(fence).unwrap().protected, 16..16);
        assert_eq!(
            ring.pin_advanced_empty_fence(fence),
            Err(RingError::NoNewHistory)
        );
        assert_eq!(
            ring.release_empty_fence(fence, 17),
            Err(RingError::OwnerBoundaryMismatch)
        );
        assert_eq!(ring.release_empty_fence(fence, 16), Ok(()));
        assert_eq!(
            ring.empty_fence_snapshot(fence),
            Err(RingError::InvalidEmptyFence)
        );
    }

    #[test]
    fn unresolved_future_and_expired_events_keep_the_original_guard() {
        use crate::pretrigger_alignment::CandidateRange;
        let req = request(1_004_500_000, 4);
        let guessed = CandidateCoverage::new(
            CandidateRange {
                earliest: 5,
                latest: 5,
                sample_rate: 1_000,
                assumed_errors: req.assumed_errors,
                max_adjacent_error_ns: req.max_adjacent_error_ns,
                trigger: req.trigger,
            },
            req.business_frames,
        )
        .unwrap();
        let mut future = ring(16, 4, 1);
        let guard = future.begin_retention(req, 0).unwrap();
        assert_eq!(
            future.resolve_retention(guard, &guessed),
            Err(RetentionResolveError::Candidate(
                CandidateError::NeedMoreAudio
            ))
        );
        timed_packet(&mut future, 0, 4);
        assert_eq!(
            future.resolve_retention(guard, &guessed),
            Err(RetentionResolveError::Candidate(
                CandidateError::NeedMoreAudio
            ))
        );
        assert_eq!(future.retention_snapshot(guard).unwrap().protected, 0..4);
        timed_packet(&mut future, 4, 8);
        let plan = coverage(&future, req);
        assert!(matches!(
            future.resolve_retention(guard, &plan),
            Ok(RetentionResolution::Empty(_))
        ));

        let mut expired = ring(8, 4, 1);
        timed_packet(&mut expired, 0, 8);
        timed_packet(&mut expired, 8, 16);
        let prior = request(1_002_500_000, 4);
        let old_guess = CandidateCoverage::new(
            CandidateRange {
                earliest: 3,
                latest: 3,
                sample_rate: 1_000,
                assumed_errors: prior.assumed_errors,
                max_adjacent_error_ns: prior.max_adjacent_error_ns,
                trigger: prior.trigger,
            },
            prior.business_frames,
        )
        .unwrap();
        let old_guard = expired.begin_retention(prior, 16).unwrap();
        assert_eq!(
            expired.resolve_retention(old_guard, &old_guess),
            Err(RetentionResolveError::Candidate(
                CandidateError::HistoryUnavailable
            ))
        );
        assert_eq!(
            expired.retention_snapshot(old_guard).unwrap().protected,
            8..16
        );
    }

    #[test]
    fn advancing_empty_fence_never_releases_and_can_recover_after_metadata_fault() {
        use std::panic::{catch_unwind, AssertUnwindSafe};
        let mut ring = ring(32, 2, 1);
        timed_packet(&mut ring, 0, 8);
        timed_packet(&mut ring, 8, 16);
        let req = request(1_008_500_000, 4);
        let guard = ring.begin_retention(req, 16).unwrap();
        let plan = coverage(&ring, req);
        let fence = match ring.resolve_retention(guard, &plan).unwrap() {
            RetentionResolution::Empty(fence) => fence,
            _ => panic!("expected empty history"),
        };
        timed_packet(&mut ring, 16, 20);
        assert_eq!(
            ring.release_empty_fence(fence, 16),
            Err(RingError::NewHistoryPending)
        );
        timed_packet(&mut ring, 20, 24);
        assert_eq!(
            ring.pin_advanced_empty_fence_with(fence, || Err(RingError::AllocationFailed)),
            Err(RingError::AllocationFailed)
        );
        assert!(catch_unwind(AssertUnwindSafe(|| {
            let _ = ring.pin_advanced_empty_fence_with(fence, || panic!("injected"));
        }))
        .is_err());
        assert_eq!(ring.empty_fence_snapshot(fence).unwrap().protected, 16..24);
        assert_eq!(
            ring.push(11, 24, &values(24, 28), None),
            Err(RingError::Faulted(RingFault::ProtectedHistory))
        );
        assert_eq!(
            ring.release_empty_fence(fence, 16),
            Err(RingError::Faulted(RingFault::ProtectedHistory))
        );
        let pin = ring.pin_advanced_empty_fence(fence).unwrap();
        assert_eq!(ring.pin_range(pin), Ok(16..24));
        let mut output = [0.0; 16];
        ring.copy_pinned(pin, &mut output).unwrap();
        assert_eq!(output, values(16, 24).as_slice());
        let mut packets = Vec::new();
        ring.visit_packets(pin, |p| packets.push((p.packet_start, p.packet_end)))
            .unwrap();
        assert_eq!(packets, vec![(16, 20), (20, 24)]);
    }

    #[test]
    fn capabilities_are_ring_bound_and_never_reuse_exhausted_serials() {
        let counter = AtomicU64::new(u64::MAX - 1);
        assert_eq!(allocate_ring_instance(&counter), Ok(u64::MAX - 1));
        assert_eq!(
            allocate_ring_instance(&counter),
            Err(RingError::InstanceIdExhausted)
        );
        assert_eq!(
            allocate_ring_instance(&AtomicU64::new(0)),
            Err(RingError::InstanceIdExhausted)
        );
        let mut first = ring(32, 4, 1);
        let mut second = ring(32, 4, 1);
        timed_packet(&mut first, 0, 8);
        timed_packet(&mut second, 0, 8);
        let req = request(1_002_500_000, 4);
        let guard1 = first.begin_retention(req, 8).unwrap();
        let guard2 = second.begin_retention(req, 8).unwrap();
        assert_eq!(
            second.retention_snapshot(guard1),
            Err(RingError::InvalidGuard)
        );
        assert!(second.retention_snapshot(guard2).is_ok());
        let fence1 = match first
            .resolve_retention(guard1, &coverage(&second, req))
            .unwrap()
        {
            RetentionResolution::Empty(fence) => fence,
            _ => panic!("expected fence"),
        };
        let fence2 = match second
            .resolve_retention(guard2, &coverage(&first, req))
            .unwrap()
        {
            RetentionResolution::Empty(fence) => fence,
            _ => panic!("expected fence"),
        };
        assert_eq!(
            second.release_empty_fence(fence1, 8),
            Err(RingError::InvalidEmptyFence)
        );
        timed_packet(&mut first, 8, 10);
        timed_packet(&mut second, 8, 10);
        let pin1 = first.pin_advanced_empty_fence(fence1).unwrap();
        let pin2 = second.pin_advanced_empty_fence(fence2).unwrap();
        assert_eq!(second.pin_range(pin1), Err(RingError::InvalidPin));
        assert_eq!(
            second.acknowledge_transfer(pin1, TransferAcknowledgement::NotAccepted),
            Err(RingError::InvalidPin)
        );
        assert_eq!(second.pin_range(pin2), Ok(8..10));
        let mut exhausted = ring(4, 4, 1);
        exhausted.next_pin_serial = u64::MAX;
        assert_eq!(
            exhausted.begin_retention(req, 0),
            Err(RingError::PinIdExhausted)
        );
        assert!(exhausted.pins[0].is_none());

        let mut final_serial = ring(16, 4, 1);
        timed_packet(&mut final_serial, 0, 8);
        final_serial.next_pin_serial = u64::MAX - 1;
        let last_guard = final_serial.begin_retention(req, 8).unwrap();
        let plan = coverage(&final_serial, req);
        let last_fence = match final_serial.resolve_retention(last_guard, &plan).unwrap() {
            RetentionResolution::Empty(fence) => fence,
            _ => panic!("expected fence"),
        };
        timed_packet(&mut final_serial, 8, 10);
        let final_pin = final_serial.pin_advanced_empty_fence(last_fence).unwrap();
        assert_eq!(final_serial.pin_range(final_pin), Ok(8..10));
    }

    #[test]
    fn protected_slots_are_included_in_the_hard_memory_budget() {
        let bytes = 4 * 2 * size_of::<f32>()
            + 2
            + 2 * size_of::<Packet>()
            + 3 * size_of::<Option<Protection>>();
        assert_eq!(
            PretriggerRing::required_allocation_bytes(2, 4, 2, 3),
            Ok(bytes)
        );
        assert!(matches!(
            PretriggerRing::new(11, 1_000, 2, 4, 2, 3, bytes - 1),
            Err(RingError::MemoryLimit)
        ));
        let ring = PretriggerRing::new(11, 1_000, 2, 4, 2, 3, bytes).unwrap();
        assert_eq!(ring.allocated_bytes(), Ok(bytes));
        assert_eq!(accounted_allocation_bytes(usize::MAX, 1, 1, 1), None);
        assert_eq!(accounted_allocation_bytes(1, usize::MAX, 1, 1), None);
        assert_eq!(accounted_allocation_bytes(1, 1, usize::MAX, 1), None);
        assert_eq!(accounted_allocation_bytes(1, 1, 1, usize::MAX), None);
        assert_eq!(
            PretriggerRing::required_allocation_bytes(0, 4, 2, 3),
            Err(RingError::InvalidConfiguration)
        );
        assert_eq!(
            PretriggerRing::required_allocation_bytes(2, 0, 2, 3),
            Err(RingError::InvalidConfiguration)
        );
        assert_eq!(
            PretriggerRing::required_allocation_bytes(2, 4, 0, 3),
            Err(RingError::InvalidConfiguration)
        );
        assert_eq!(
            PretriggerRing::required_allocation_bytes(2, 4, 2, 0),
            Err(RingError::InvalidConfiguration)
        );
        assert_eq!(
            PretriggerRing::required_allocation_bytes(2, usize::MAX, 1, 1),
            Err(RingError::MemoryLimit)
        );
        assert_eq!(
            PretriggerRing::required_allocation_bytes(1, HARD_MEMORY_LIMIT_BYTES / 4 + 1, 1, 1),
            Err(RingError::MemoryLimit)
        );
    }

    #[test]
    fn converted_pin_retains_samples_and_intersecting_packet_metadata() {
        let mut ring = ring(96, 9, 1);
        for start in (0..72).step_by(8) {
            timed_packet(&mut ring, start, start + 8);
        }
        let req = request(1_010_500_000, 16);
        let guard = ring.begin_retention(req, 72).unwrap();
        let plan = coverage(&ring, req);
        let pin = match ring.resolve_retention(guard, &plan).unwrap() {
            RetentionResolution::Pinned(pin) => pin,
            _ => panic!("expected pin"),
        };
        for start in (72..128).step_by(8) {
            timed_packet(&mut ring, start, start + 8);
        }
        assert_eq!(ring.retained_range(), Some(56..128));
        assert_eq!(
            ring.push(11, 128, &values(128, 136), None),
            Err(RingError::Faulted(RingFault::ProtectedHistory))
        );
        let mut output = [0.0; 22];
        ring.copy_pinned(pin, &mut output).unwrap();
        assert_eq!(output, values(61, 72).as_slice());
        let mut packets = Vec::new();
        ring.visit_packets(pin, |p| {
            packets.push((
                p.packet_start,
                p.packet_end,
                p.available_start,
                p.available_end,
            ))
        })
        .unwrap();
        assert_eq!(packets, vec![(56, 64, 61, 64), (64, 72, 64, 72)]);
    }

    #[test]
    fn serialized_conversion_precedes_competing_push_and_preserves_future_input() {
        use std::sync::{mpsc, Arc, Mutex};
        let mut initial = ring(32, 4, 1);
        timed_packet(&mut initial, 0, 8);
        timed_packet(&mut initial, 8, 16);
        let req = request(1_008_500_000, 4);
        let guard = initial.begin_retention(req, 16).unwrap();
        let plan = coverage(&initial, req);
        let ring = Arc::new(Mutex::new(initial));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let converting = Arc::clone(&ring);
        let conversion = std::thread::spawn(move || {
            converting
                .lock()
                .unwrap()
                .resolve_retention_with(guard, &plan, || {
                    entered_tx.send(()).unwrap();
                    resume_rx.recv().unwrap();
                    Ok(())
                })
                .unwrap()
        });
        entered_rx.recv().unwrap();
        let (attempted_tx, attempted_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let pushing = Arc::clone(&ring);
        let producer = std::thread::spawn(move || {
            attempted_tx.send(()).unwrap();
            timed_packet(&mut pushing.lock().unwrap(), 16, 20);
            done_tx.send(()).unwrap();
        });
        attempted_rx.recv().unwrap();
        assert!(matches!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        resume_tx.send(()).unwrap();
        let fence = match conversion.join().unwrap() {
            RetentionResolution::Empty(fence) => fence,
            _ => panic!("expected fence"),
        };
        producer.join().unwrap();
        let mut ring = ring.lock().unwrap();
        assert_eq!(
            ring.release_empty_fence(fence, 16),
            Err(RingError::NewHistoryPending)
        );
        let pin = ring.pin_advanced_empty_fence(fence).unwrap();
        assert_eq!(ring.pin_range(pin), Ok(16..20));
        let mut output = [0.0; 8];
        ring.copy_pinned(pin, &mut output).unwrap();
        assert_eq!(output, values(16, 20).as_slice());
    }

    #[test]
    fn identical_events_get_distinct_protected_reservations_and_independent_cancel() {
        let mut ring = ring(4, 4, 2);
        let req = request(1_001_500_000, 4);
        let mut first = None;
        let mut second = None;
        ring.reserve_retention(req, 100, &mut first).unwrap();
        ring.reserve_retention(req, 100, &mut second).unwrap();
        let first = first.unwrap();
        let second = second.unwrap();
        assert_ne!(first, second);
        assert_eq!(
            ring.retention_reservation_state(first),
            Ok(RetentionReservationState::Reserved)
        );
        assert_eq!(
            ring.retention_reservation_state(second),
            Ok(RetentionReservationState::Reserved)
        );
        assert_eq!(
            ring.reservation_snapshot(second).unwrap().protected,
            100..100
        );
        ring.cancel_retention(first).unwrap();
        assert_eq!(
            ring.retention_reservation_state(first),
            Ok(RetentionReservationState::AbsentOrReleased)
        );
        ring.push(11, 100, &values(100, 104), None).unwrap();
        assert_eq!(
            ring.reservation_snapshot(second).unwrap().protected,
            100..104
        );
        assert_eq!(
            ring.push(11, 104, &values(104, 105), None),
            Err(RingError::Faulted(RingFault::ProtectedHistory))
        );
        assert_eq!(
            ring.cancel_retention(second),
            Err(RingError::Faulted(RingFault::ProtectedHistory))
        );
        assert_eq!(
            ring.retention_reservation_state(second),
            Ok(RetentionReservationState::Reserved)
        );
    }

    #[test]
    fn reservation_reports_both_sides_of_installation_panics_without_reusing_ids() {
        use std::panic::{catch_unwind, AssertUnwindSafe};
        let mut ring = ring(8, 4, 1);
        let req = request(1_002_500_000, 4);
        let mut absent = None;
        assert!(catch_unwind(AssertUnwindSafe(|| {
            let _ = ring.reserve_retention_with(
                req,
                0,
                &mut absent,
                || panic!("before reservation slot"),
                || Ok(()),
            );
        }))
        .is_err());
        let absent = absent.unwrap();
        assert_eq!(
            ring.retention_reservation_state(absent),
            Ok(RetentionReservationState::AbsentOrReleased)
        );
        let mut reserved = None;
        assert!(catch_unwind(AssertUnwindSafe(|| {
            let _ = ring.reserve_retention_with(
                req,
                0,
                &mut reserved,
                || Ok(()),
                || panic!("after reservation slot"),
            );
        }))
        .is_err());
        let reserved = reserved.unwrap();
        assert_ne!(absent, reserved);
        assert_eq!(
            ring.retention_reservation_state(absent),
            Ok(RetentionReservationState::AbsentOrReleased)
        );
        assert_eq!(
            ring.retention_reservation_state(reserved),
            Ok(RetentionReservationState::Reserved)
        );
        assert!(catch_unwind(AssertUnwindSafe(|| {
            let _ = ring.install_reserved_retention_with(
                reserved,
                || panic!("before activation"),
                || Ok(()),
            );
        }))
        .is_err());
        assert_eq!(
            ring.retention_reservation_state(reserved),
            Ok(RetentionReservationState::Reserved)
        );
        assert!(catch_unwind(AssertUnwindSafe(|| {
            let _ = ring.install_reserved_retention_with(
                reserved,
                || Ok(()),
                || panic!("after activation"),
            );
        }))
        .is_err());
        let guard = match ring.retention_reservation_state(reserved).unwrap() {
            RetentionReservationState::Guarded(guard) => guard,
            state => panic!("unexpected state: {state:?}"),
        };
        assert_eq!(ring.retention_snapshot(guard).unwrap().protected, 0..0);
        assert_eq!(
            ring.install_reserved_retention(reserved),
            Err(RingError::InvalidReservation)
        );
        assert!(catch_unwind(AssertUnwindSafe(|| {
            let _ =
                ring.cancel_retention_with(reserved, || Ok(()), || panic!("after cancellation"));
        }))
        .is_err());
        assert_eq!(
            ring.retention_reservation_state(reserved),
            Ok(RetentionReservationState::AbsentOrReleased)
        );
        let mut next = None;
        ring.reserve_retention(req, 0, &mut next).unwrap();
        assert_ne!(reserved, next.unwrap());
        assert_eq!(
            ring.retention_reservation_state(reserved),
            Ok(RetentionReservationState::AbsentOrReleased)
        );
    }

    #[test]
    fn capability_query_recovers_pin_and_fence_after_conversion_unwind() {
        use std::panic::{catch_unwind, AssertUnwindSafe};
        for (cursor, expected_pin) in [(16_u64, false), (72, true)] {
            let mut ring = ring(96, 16, 1);
            for start in (0..cursor).step_by(8) {
                timed_packet(&mut ring, start, start + 8);
            }
            let req = request(1_010_500_000, 16);
            let mut reservation = None;
            ring.reserve_retention(req, cursor, &mut reservation)
                .unwrap();
            let reservation = reservation.unwrap();
            let guard = ring.install_reserved_retention(reservation).unwrap();
            let plan = coverage(&ring, req);
            assert!(catch_unwind(AssertUnwindSafe(|| {
                let _ = ring.resolve_retention_with_hooks(
                    guard,
                    &plan,
                    || Ok(()),
                    || panic!("after conversion"),
                );
            }))
            .is_err());
            match ring.retention_reservation_state(reservation).unwrap() {
                RetentionReservationState::Pinned(pin) if expected_pin => {
                    assert_eq!(ring.pin_range(pin), Ok(61..72));
                    let mut output = [0.0; 22];
                    ring.copy_pinned(pin, &mut output).unwrap();
                    assert_eq!(output, values(61, 72).as_slice());
                    assert_eq!(
                        ring.cancel_retention(reservation),
                        Err(RingError::InvalidReservation)
                    );
                }
                RetentionReservationState::EmptyFence(fence) if !expected_pin => {
                    assert_eq!(ring.empty_fence_snapshot(fence).unwrap().protected, 16..16);
                    assert_eq!(
                        ring.cancel_retention(reservation),
                        Err(RingError::InvalidReservation)
                    );
                }
                state => panic!("unexpected state: {state:?}"),
            }
        }
    }

    #[test]
    fn recovery_view_needs_no_free_slot_and_preserves_qpc_and_bits_after_fault() {
        let mut ring = ring(4, 2, 1);
        let raw = [
            0x8000_0000,
            0x7fc0_0042,
            0x3f80_0000,
            0x4000_0000,
            0x4040_0000,
            0x4080_0000,
            0x40a0_0000,
            0x40c0_0000,
        ];
        let samples: Vec<_> = raw.iter().copied().map(f32::from_bits).collect();
        let qpc = RawPacketQpc {
            capture_nanos: 0,
            callback_nanos: u128::MAX,
        };
        ring.push(11, 0, &samples, Some(qpc)).unwrap();
        let pin = ring.pin(11, 0..4).unwrap();
        let mut reservation = None;
        assert_eq!(
            ring.reserve_retention(request(1_001_500_000, 1), 4, &mut reservation),
            Err(RingError::PinLimit)
        );
        assert_eq!(reservation, None);
        let before_fault = ring.recovery_snapshot();
        assert_eq!(
            ring.push(11, 4, &values(4, 5), None),
            Err(RingError::Faulted(RingFault::ProtectedHistory))
        );
        let mut untouched = [-9.0; 8];
        assert_eq!(
            ring.copy_recovery_snapshot(&before_fault, &mut untouched),
            Err(RingError::InvalidRecoverySnapshot)
        );
        assert_eq!(untouched, [-9.0; 8]);
        let snapshot = ring.recovery_snapshot();
        let mut output = [0.0; 8];
        ring.copy_recovery_snapshot(&snapshot, &mut output).unwrap();
        assert_eq!(output.map(f32::to_bits), raw);
        let mut packets = Vec::new();
        ring.visit_recovery_packets(&snapshot, |packet| packets.push(packet))
            .unwrap();
        assert_eq!(
            packets,
            vec![PacketInfo {
                packet_start: 0,
                packet_end: 4,
                available_start: 0,
                available_end: 4,
                wasapi_qpc: Some(qpc)
            }]
        );
        assert_eq!(ring.pin_range(pin), Ok(0..4));
        assert_eq!(
            ring.acknowledge_transfer(pin, TransferAcknowledgement::WriterQueueAccepted),
            Err(RingError::CopyIncomplete)
        );
        let mut different = self::ring(4, 2, 1);
        different.push(11, 0, &samples, Some(qpc)).unwrap();
        assert_eq!(
            different.copy_recovery_snapshot(&snapshot, &mut output),
            Err(RingError::InvalidRecoverySnapshot)
        );
    }

    #[test]
    fn reservation_checks_instance_and_recovery_snapshot_rejects_changed_ring() {
        let mut first = ring(8, 4, 1);
        let mut second = ring(8, 4, 1);
        let req = request(1_001_500_000, 1);
        let mut id1 = None;
        let mut id2 = None;
        first.reserve_retention(req, 0, &mut id1).unwrap();
        second.reserve_retention(req, 0, &mut id2).unwrap();
        let id1 = id1.unwrap();
        let id2 = id2.unwrap();
        assert_ne!(id1, id2);
        assert_eq!(
            second.retention_reservation_state(id1),
            Err(RingError::InvalidReservation)
        );
        assert_eq!(
            second.install_reserved_retention(id1),
            Err(RingError::InvalidReservation)
        );
        assert_eq!(
            second.cancel_retention(id1),
            Err(RingError::InvalidReservation)
        );
        let empty = first.recovery_snapshot();
        first.push(11, 0, &values(0, 2), None).unwrap();
        assert_eq!(
            first.copy_recovery_snapshot(&empty, &mut []),
            Err(RingError::InvalidRecoverySnapshot)
        );
        let current = first.recovery_snapshot();
        let mut wrong_size = [-9.0; 3];
        assert_eq!(
            first.copy_recovery_snapshot(&current, &mut wrong_size),
            Err(RingError::InvalidOutput)
        );
        assert_eq!(wrong_size, [-9.0; 3]);
        assert_eq!(
            second.retention_reservation_state(id2),
            Ok(RetentionReservationState::Reserved)
        );
    }

    #[test]
    fn recovery_snapshot_keeps_wrapped_samples_and_original_packet_boundaries() {
        let mut ring = ring(5, 4, 1);
        let qpc = RawPacketQpc {
            capture_nanos: 123,
            callback_nanos: 456,
        };
        ring.push(11, 0, &values(0, 3), Some(qpc)).unwrap();
        ring.push(11, 3, &values(3, 6), None).unwrap();
        let snapshot = ring.recovery_snapshot();
        assert_eq!(snapshot.retained, Some(1..6));
        let mut output = [0.0; 10];
        ring.copy_recovery_snapshot(&snapshot, &mut output).unwrap();
        assert_eq!(output, values(1, 6).as_slice());
        // This page crosses the physical end of the ring. Concatenated pages
        // must reproduce the same absolute frame sequence without a full copy.
        let mut first = [0.0; 6];
        let mut second = [0.0; 4];
        ring.copy_recovery_range(&snapshot, 1..4, &mut first)
            .unwrap();
        ring.copy_recovery_range(&snapshot, 4..6, &mut second)
            .unwrap();
        assert_eq!([first.as_slice(), second.as_slice()].concat(), output);
        let mut untouched = [99.0; 4];
        assert_eq!(
            ring.copy_recovery_range(&snapshot, 0..2, &mut untouched),
            Err(RingError::InvalidRange)
        );
        assert_eq!(untouched, [99.0; 4]);
        assert_eq!(
            ring.copy_recovery_range(&snapshot, 3..6, &mut untouched),
            Err(RingError::InvalidOutput)
        );
        assert_eq!(untouched, [99.0; 4]);
        let mut packets = Vec::new();
        ring.visit_recovery_packets(&snapshot, |packet| packets.push(packet))
            .unwrap();
        assert_eq!(
            packets,
            vec![
                PacketInfo {
                    packet_start: 0,
                    packet_end: 3,
                    available_start: 1,
                    available_end: 3,
                    wasapi_qpc: Some(qpc)
                },
                PacketInfo {
                    packet_start: 3,
                    packet_end: 6,
                    available_start: 3,
                    available_end: 6,
                    wasapi_qpc: None
                },
            ]
        );
    }
}
