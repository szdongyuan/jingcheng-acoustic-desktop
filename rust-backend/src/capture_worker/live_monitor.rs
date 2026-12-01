//! Best-effort mono monitoring after PCM has entered the recording writer.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use rtrb::{Consumer, Producer, PushError, RingBuffer};

const MAX_SAMPLE_RATE: u32 = 384_000;
const MAX_PACKET_FRAMES: usize = 512;
const MAX_PUBLISH_FRAMES: usize = 4096;
const PREBUFFER_MS: usize = 35;
const CAPACITY_MS: usize = 160;
const MAX_AGE: Duration = Duration::from_millis(200);

struct Packet {
    start_frame: u64,
    overflow_epoch: u64,
    observed_at: Instant,
    frames: usize,
    samples: Box<[f32]>,
}

impl Packet {
    fn end_frame(&self) -> u64 {
        self.start_frame + self.frames as u64
    }
}

#[derive(Default)]
struct Progress {
    stopped: AtomicBool,
    sender_finished: AtomicBool,
    software_drained: AtomicBool,
    overflow_epoch: AtomicU64,
    native_failure: OnceLock<Arc<AtomicBool>>,
    has_input: AtomicBool,
    published_frames: AtomicU64,
    rendered_frames: AtomicU64,
    non_silent_frames: AtomicU64,
    dropped_frames: AtomicU64,
    underruns: AtomicU64,
    discontinuities: AtomicU64,
}

/// The lifetime of the logical PCM tap, independent of native stream teardown.
#[derive(Clone)]
pub struct LiveMonitorControl(Arc<Progress>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveMonitorSnapshot {
    /// PCM rendered to output callbacks, including genuine silence, in output frames.
    pub rendered_frames: u64,
    pub non_silent_frames: u64,
    pub dropped_frames: u64,
    pub underruns: u64,
}

impl LiveMonitorControl {
    pub fn stop(&self) {
        self.0.stopped.store(true, Ordering::Release);
    }

    pub fn is_stopped(&self) -> bool {
        self.0.stopped.load(Ordering::Acquire) || self.native_failed()
    }

    #[cfg(any(test, all(windows, feature = "asio")))]
    pub(crate) fn bind_native_failure(&self, failure: Arc<AtomicBool>) {
        let _ = self.0.native_failure.set(failure);
    }

    pub fn native_failed(&self) -> bool {
        self.0
            .native_failure
            .get()
            .is_some_and(|failure| failure.load(Ordering::Acquire))
    }

    pub fn is_sender_finished(&self) -> bool {
        self.0.sender_finished.load(Ordering::Acquire)
    }

    pub fn is_software_drained(&self) -> bool {
        self.0.software_drained.load(Ordering::Acquire)
    }

    /// True once at least one complete packet made it into the monitor queue.
    pub fn has_input(&self) -> bool {
        self.0.has_input.load(Ordering::Acquire)
    }

    pub fn snapshot(&self) -> LiveMonitorSnapshot {
        let non_silent_frames = self.0.non_silent_frames.load(Ordering::Acquire);
        LiveMonitorSnapshot {
            rendered_frames: self.0.rendered_frames.load(Ordering::Acquire),
            non_silent_frames,
            dropped_frames: self.0.dropped_frames.load(Ordering::Relaxed),
            underruns: self.0.underruns.load(Ordering::Relaxed),
        }
    }

    pub fn published_frames(&self) -> u64 {
        self.0.published_frames.load(Ordering::Acquire)
    }

    pub fn discontinuities(&self) -> u64 {
        self.0.discontinuities.load(Ordering::Relaxed)
    }

    fn count_dropped(&self, frames: usize) {
        if frames != 0 {
            self.0
                .dropped_frames
                .fetch_add(frames as u64, Ordering::Relaxed);
            self.0.discontinuities.fetch_add(1, Ordering::Relaxed);
        }
    }
}

pub struct LiveMonitorSender {
    sample_rate: u32,
    input_channels: usize,
    source_channel: usize,
    free: Consumer<Packet>,
    ready: Producer<Packet>,
    control: LiveMonitorControl,
    pending: Option<Packet>,
    finished_gracefully: bool,
}

pub struct LiveMonitorReceiver {
    free: Producer<Packet>,
    ready: Consumer<Packet>,
    control: LiveMonitorControl,
    gain: f32,
    adaptive: bool,
    input_rate: u32,
    output_rate: u32,
    base_prebuffer_frames: usize,
    target_prebuffer_frames: usize,
    max_recovery_frames: usize,
    capacity_frames: usize,
    recovery_mode: bool,
    // The front sample is the left interpolation anchor; the fractional
    // cursor survives callbacks, packet boundaries and exact-copy periods.
    frac_pos: f64,
    seen_overflow_epoch: u64,
    fade_in_ms: usize,
    fade_in_total: usize,
    active_fade_total: usize,
    fade_in_pos: usize,
    max_age: Duration,
    queued: VecDeque<Packet>,
    queued_frames: usize,
    offset: usize,
    expected_next: Option<u64>,
    playing: bool,
}

/// Allocate a bounded packet pool and independent mono output consumer.
pub fn live_monitor_channel(
    sample_rate: u32,
    input_channels: usize,
    source_channel: usize,
    gain_db: f64,
) -> Result<(LiveMonitorSender, LiveMonitorReceiver, LiveMonitorControl), String> {
    live_monitor_channel_with_config(
        sample_rate,
        input_channels,
        source_channel,
        gain_db,
        CAPACITY_MS,
        PREBUFFER_MS,
        0,
        MAX_AGE,
        false,
    )
}

/// Allocate a bounded packet pool with custom ring capacity, prebuffer, and fade-in ramp.
pub fn live_monitor_channel_with_options(
    sample_rate: u32,
    input_channels: usize,
    source_channel: usize,
    gain_db: f64,
    capacity_ms: usize,
    prebuffer_ms: usize,
    fade_in_ms: usize,
) -> Result<(LiveMonitorSender, LiveMonitorReceiver, LiveMonitorControl), String> {
    if capacity_ms == 0 || capacity_ms > 5_000 || prebuffer_ms > capacity_ms || fade_in_ms > 5_000 {
        return Err("音频监听缓冲或淡入参数无效".into());
    }
    live_monitor_channel_with_config(
        sample_rate,
        input_channels,
        source_channel,
        gain_db,
        capacity_ms,
        prebuffer_ms,
        fade_in_ms,
        Duration::from_millis(capacity_ms.saturating_add(100) as u64),
        true,
    )
}

fn live_monitor_channel_with_config(
    sample_rate: u32,
    input_channels: usize,
    source_channel: usize,
    gain_db: f64,
    capacity_ms: usize,
    prebuffer_ms: usize,
    fade_in_ms: usize,
    max_age: Duration,
    adaptive: bool,
) -> Result<(LiveMonitorSender, LiveMonitorReceiver, LiveMonitorControl), String> {
    if !(1..=MAX_SAMPLE_RATE).contains(&sample_rate)
        || source_channel >= input_channels
        || !(-60.0..=35.0).contains(&gain_db)
    {
        return Err("音频监听通道、采样率或增益无效".into());
    }
    let rate = sample_rate as usize;
    let packet_frames = rate.div_ceil(200).min(MAX_PACKET_FRAMES);
    let slots = (rate * capacity_ms)
        .div_ceil(1000)
        .div_ceil(packet_frames)
        .max(2);
    let control = LiveMonitorControl(Arc::default());
    // Each packet travels from the recorder to the output on `ready` and
    // returns on `free`. Each ring has exactly one producer and consumer.
    let (mut free_tx, free_rx) = RingBuffer::new(slots);
    let (ready_tx, ready_rx) = RingBuffer::new(slots);
    let observed_at = Instant::now();
    for _ in 0..slots {
        let mut samples = Vec::new();
        samples
            .try_reserve_exact(packet_frames)
            .map_err(|_| "无法分配音频监听缓冲区")?;
        samples.resize(packet_frames, 0.0);
        free_tx
            .push(Packet {
                start_frame: 0,
                overflow_epoch: 0,
                observed_at,
                frames: 0,
                samples: samples.into_boxed_slice(),
            })
            .map_err(|_| "无法初始化音频监听缓冲区")?;
    }
    let mut queued = VecDeque::new();
    queued
        .try_reserve_exact(slots)
        .map_err(|_| "无法分配音频监听队列")?;
    let base_prebuffer_frames = (rate * prebuffer_ms).div_ceil(1000);
    let fade_in_total = (rate * fade_in_ms).div_ceil(1000);
    Ok((
        LiveMonitorSender {
            sample_rate,
            input_channels,
            source_channel,
            free: free_rx,
            ready: ready_tx,
            control: control.clone(),
            pending: None,
            finished_gracefully: false,
        },
        LiveMonitorReceiver {
            free: free_tx,
            ready: ready_rx,
            control: control.clone(),
            gain: 10.0_f64.powf(gain_db / 20.0) as f32,
            adaptive,
            input_rate: sample_rate,
            output_rate: sample_rate,
            base_prebuffer_frames,
            target_prebuffer_frames: base_prebuffer_frames,
            max_recovery_frames: (base_prebuffer_frames * 3 / 4)
                .min((rate * 70).div_ceil(1000))
                .max(1),
            capacity_frames: slots * packet_frames,
            recovery_mode: false,
            frac_pos: 0.0,
            seen_overflow_epoch: 0,
            fade_in_ms,
            fade_in_total,
            active_fade_total: fade_in_total,
            fade_in_pos: 0,
            max_age,
            queued,
            queued_frames: 0,
            offset: 0,
            expected_next: None,
            playing: false,
        },
        control,
    ))
}

impl LiveMonitorSender {
    pub fn finish_gracefully(mut self) {
        if let Some(packet) = self.pending.take().filter(|packet| packet.frames != 0) {
            if let Err(packet) = self.push_ready(packet) {
                self.control.count_dropped(packet.frames);
            }
        }
        self.control
            .0
            .sender_finished
            .store(true, Ordering::Release);
        self.finished_gracefully = true;
    }

    fn push_ready(&mut self, packet: Packet) -> Result<(), Packet> {
        let frames = packet.frames as u64;
        if let Err(PushError::Full(packet)) = self.ready.push(packet) {
            self.control
                .0
                .overflow_epoch
                .fetch_add(1, Ordering::Release);
            return Err(packet);
        }
        self.control
            .0
            .published_frames
            .fetch_add(frames, Ordering::Release);
        self.control.0.has_input.store(true, Ordering::Release);
        Ok(())
    }

    pub fn matches_source(&self, sample_rate: u32, input_channels: usize) -> bool {
        self.sample_rate == sample_rate && self.input_channels == input_channels
    }

    pub fn stop(&self) {
        self.control.stop();
    }

    pub fn is_stopped(&self) -> bool {
        self.control.is_stopped()
    }

    pub fn publish(&mut self, start_frame: u64, observed_at: Instant, pcm: &[f32]) {
        if self.control.is_stopped() || pcm.is_empty() || pcm.len() % self.input_channels != 0 {
            return;
        }
        let frames = pcm.len() / self.input_channels;
        if start_frame.checked_add(frames as u64).is_none() {
            return;
        }
        let skipped = frames.saturating_sub(MAX_PUBLISH_FRAMES);
        self.control.count_dropped(skipped);
        let mut start_frame = start_frame + skipped as u64;
        let mut pcm = &pcm[skipped * self.input_channels..];
        if let Some(packet) = self.pending.as_mut() {
            if packet.end_frame() != start_frame {
                // Only the output returns packets to the free ring. Reuse
                // this unsubmitted packet locally after discarding its gap.
                self.control.count_dropped(packet.frames);
                packet.frames = 0;
            }
        }
        while !pcm.is_empty() {
            let Some(mut packet) = self.pending.take().or_else(|| self.free.pop().ok()) else {
                self.control
                    .0
                    .overflow_epoch
                    .fetch_add(1, Ordering::Release);
                self.control.count_dropped(pcm.len() / self.input_channels);
                return;
            };
            if packet.frames == 0 {
                packet.start_frame = start_frame;
                packet.overflow_epoch = self.control.0.overflow_epoch.load(Ordering::Relaxed);
                packet.observed_at = observed_at;
            }
            let take = (pcm.len() / self.input_channels).min(packet.samples.len() - packet.frames);
            let (input, rest) = pcm.split_at(take * self.input_channels);
            for (sample, frame) in packet.samples[packet.frames..packet.frames + take]
                .iter_mut()
                .zip(input.chunks_exact(self.input_channels))
            {
                *sample = frame[self.source_channel];
            }
            packet.frames += take;
            if packet.frames == packet.samples.len() {
                if let Err(mut packet) = self.push_ready(packet) {
                    // The fixed pool cannot fill `ready` while the sender
                    // holds a packet. Keep ownership even on failure.
                    self.control
                        .count_dropped(packet.frames + rest.len() / self.input_channels);
                    packet.frames = 0;
                    self.pending = Some(packet);
                    return;
                }
            } else {
                self.pending = Some(packet);
            }
            start_frame += take as u64;
            pcm = rest;
        }
    }
}

impl Drop for LiveMonitorSender {
    fn drop(&mut self) {
        if !self.finished_gracefully {
            self.stop();
        }
    }
}

impl LiveMonitorReceiver {
    pub fn set_output_rate(&mut self, output_rate: u32) {
        assert!(
            (1..=MAX_SAMPLE_RATE).contains(&output_rate),
            "invalid monitor output rate"
        );
        self.output_rate = output_rate;
        self.fade_in_total = (output_rate as usize * self.fade_in_ms).div_ceil(1000);
        self.active_fade_total = if self.recovery_mode {
            self.recovery_fade_frames()
        } else {
            self.fade_in_total
        };
    }

    pub fn is_stopped_or_drained(&self) -> bool {
        self.control.is_stopped() || self.control.is_software_drained()
    }

    pub fn is_playing(&self) -> bool {
        self.playing && !self.is_stopped_or_drained()
    }

    pub fn is_ready_to_play(&mut self, output_frames: usize) -> bool {
        if self.is_stopped_or_drained() {
            return false;
        }
        self.collect_fresh(Instant::now(), output_frames);
        self.can_start(output_frames)
    }

    pub fn begin_crossfade_handoff(&mut self) {
        self.fade_in_pos = self.active_fade_total;
    }

    fn base_step(&self) -> f64 {
        f64::from(self.input_rate) / f64::from(self.output_rate)
    }

    fn drift(&self) -> f64 {
        let target = self.target_prebuffer_frames;
        if !self.adaptive || (target / 2..=target * 5 / 2).contains(&self.queued_frames) {
            return 0.0;
        }
        ((self.queued_frames as f64 / target.max(1) as f64 - 1.0) * 0.002).clamp(-0.002, 0.002)
    }

    fn required_start_frames(&self, output_frames: usize) -> usize {
        if !self.adaptive {
            return self.base_prebuffer_frames;
        }
        let needed = if self.input_rate == self.output_rate && self.drift() == 0.0 {
            output_frames
        } else {
            ((output_frames as f64 * self.base_step() * 1.002).ceil() as usize).saturating_add(2)
        };
        let watermark = if self.recovery_mode {
            (self.target_prebuffer_frames / 2).min(self.max_recovery_frames)
        } else {
            self.target_prebuffer_frames
        };
        watermark.max(needed)
    }

    fn can_start(&self, output_frames: usize) -> bool {
        if self.control.is_sender_finished() {
            self.queued_frames > 0
        } else {
            self.queued_frames >= self.required_start_frames(output_frames)
        }
    }

    fn recovery_fade_frames(&self) -> usize {
        self.fade_in_total
            .min((self.output_rate as usize * 10).div_ceil(1000))
    }

    /// Write the monitored lane equally to every output channel. Frames
    /// without fresh PCM are filled with zero.
    pub fn fill(&mut self, output: &mut [f32], output_channels: usize) -> usize {
        self.fill_at(output, output_channels, Instant::now())
    }

    pub(super) fn fill_at(
        &mut self,
        output: &mut [f32],
        output_channels: usize,
        now: Instant,
    ) -> usize {
        self.fill_at_with_gate(output, output_channels, now, 0)
    }

    pub(crate) fn fill_period_chunk(
        &mut self,
        output: &mut [f32],
        output_channels: usize,
        period_frames: usize,
    ) -> usize {
        self.fill_at_with_gate(output, output_channels, Instant::now(), period_frames)
    }

    fn fill_at_with_gate(
        &mut self,
        output: &mut [f32],
        output_channels: usize,
        now: Instant,
        period_frames: usize,
    ) -> usize {
        output.fill(0.0);
        if output_channels == 0
            || output.is_empty()
            || output.len() % output_channels != 0
            || self.control.is_stopped()
        {
            return 0;
        }
        let requested = output.len() / output_channels;
        let startup_gate = requested.max(period_frames);
        self.collect_fresh(now, startup_gate);
        if !self.playing && !self.can_start(startup_gate) {
            return 0;
        }
        // A finite tail has no producer clock left to correct.
        let drift = if self.control.is_sender_finished() {
            0.0
        } else {
            self.drift()
        };
        let step = self.base_step() * (1.0 + drift);
        let copy = self.input_rate == self.output_rate && drift == 0.0;
        let mut written = 0;
        for dest in output.chunks_exact_mut(output_channels) {
            let Some(packet) = self.queued.front() else {
                break;
            };
            let prev_sample = packet.samples[self.offset];
            let sample = if copy || self.frac_pos == 0.0 {
                prev_sample
            } else {
                let next_sample = if self.offset + 1 < packet.frames {
                    packet.samples[self.offset + 1]
                } else {
                    self.queued
                        .get(1)
                        .map_or(prev_sample, |next| next.samples[0])
                };
                prev_sample + (next_sample - prev_sample) * self.frac_pos as f32
            };
            let sample_gain = if self.fade_in_pos < self.active_fade_total {
                let factor = self.fade_in_pos as f32 / self.active_fade_total as f32;
                self.fade_in_pos += 1;
                self.gain * factor
            } else {
                self.gain
            };
            dest.fill(if sample.is_finite() {
                (sample * sample_gain).clamp(-1.0, 1.0)
            } else {
                0.0
            });
            written += 1;
            if copy {
                // Advance by one without rounding or losing the resampler's phase.
                self.consume(1);
            } else {
                self.frac_pos += step;
                let advance = self.frac_pos as usize;
                self.frac_pos -= advance as f64;
                self.consume(advance.min(self.queued_frames));
            }
        }
        // A source stop during the fill invalidates the whole native buffer.
        if self.control.is_stopped() {
            output.fill(0.0);
            return 0;
        }
        let finished = self.control.is_sender_finished();
        let drained = finished && self.queued_frames == 0 && self.ready.is_empty();
        let underrun = !finished && written < requested;
        if drained || (underrun && self.adaptive) {
            let ramp = written.min(64);
            for (pos, frame) in output
                [(written - ramp) * output_channels..written * output_channels]
                .chunks_exact_mut(output_channels)
                .enumerate()
            {
                let gain = (ramp - pos - 1) as f32 / (ramp - 1).max(1) as f32;
                for value in frame {
                    *value *= gain;
                }
            }
        }
        self.playing = !drained && written == requested;
        if underrun {
            self.control.0.underruns.fetch_add(1, Ordering::Relaxed);
            self.control
                .0
                .discontinuities
                .fetch_add(1, Ordering::Relaxed);
            self.reset_playback();
            if self.adaptive {
                self.recovery_mode = true;
                self.target_prebuffer_frames = (self.target_prebuffer_frames
                    + self.input_rate as usize * 20 / 1000)
                    .min(self.capacity_frames / 3);
                self.active_fade_total = self.recovery_fade_frames();
            }
        }
        let non_silent = output[..written * output_channels]
            .chunks_exact(output_channels)
            .filter(|frame| frame[0] != 0.0)
            .count();
        self.control
            .0
            .rendered_frames
            .fetch_add(written as u64, Ordering::Release);
        self.control
            .0
            .non_silent_frames
            .fetch_add(non_silent as u64, Ordering::Release);
        if drained {
            self.control
                .0
                .software_drained
                .store(true, Ordering::Release);
        }
        written
    }

    fn consume(&mut self, mut frames: usize) {
        self.queued_frames -= frames;
        while frames != 0 {
            let in_packet = self.queued[0].frames - self.offset;
            if frames < in_packet {
                self.offset += frames;
                break;
            }
            frames -= in_packet;
            self.offset = 0;
            let packet = self.queued.pop_front().expect("queued source frames");
            self.recycle(packet);
        }
    }

    fn reset_playback(&mut self) {
        self.playing = false;
        self.fade_in_pos = 0;
        self.frac_pos = 0.0;
    }

    fn collect_fresh(&mut self, now: Instant, requested: usize) {
        let finished = self.control.is_sender_finished();
        let epoch = self.control.0.overflow_epoch.load(Ordering::Acquire);
        if !self.playing && epoch != self.seen_overflow_epoch {
            while !self.queued.is_empty() {
                self.discard_front();
            }
            self.expected_next = None;
            self.seen_overflow_epoch = epoch;
            self.reset_playback();
        }
        while !finished
            && self
                .queued
                .front()
                .is_some_and(|packet| expired(packet, now, self.max_age))
        {
            self.discard_front();
            self.reset_playback();
        }
        for _ in 0..self.ready.buffer().capacity() {
            let Ok(packet) = self.ready.pop() else {
                break;
            };
            if packet.overflow_epoch < self.seen_overflow_epoch
                || (!finished && expired(&packet, now, self.max_age))
            {
                self.control.count_dropped(packet.frames);
                self.recycle(packet);
                self.reset_playback();
                continue;
            }
            if self
                .expected_next
                .is_some_and(|frame| frame != packet.start_frame)
            {
                // Leave time to prebuffer again. Never splice disparate input
                // intervals into one callback to cover a missing packet.
                let mut cleared = false;
                while !self.queued.is_empty() {
                    self.discard_front();
                    cleared = true;
                }
                if !cleared {
                    self.control
                        .0
                        .discontinuities
                        .fetch_add(1, Ordering::Relaxed);
                }
                self.reset_playback();
            }
            self.seen_overflow_epoch = packet.overflow_epoch;
            self.expected_next = Some(packet.end_frame());
            self.queued_frames += packet.frames;
            self.queued.push_back(packet);
        }
        if finished && self.queued_frames == 0 && self.ready.is_empty() {
            self.control
                .0
                .software_drained
                .store(true, Ordering::Release);
        }
        if !self.playing && !finished {
            // Catch up after startup delays without trimming below the start gate.
            let stale_start_age = self.max_age / 3;
            while self
                .queued
                .front()
                .zip(self.queued.back())
                .is_some_and(|(front, back)| {
                    back.observed_at > front.observed_at
                        && now.saturating_duration_since(front.observed_at) >= stale_start_age
                        && self
                            .queued_frames
                            .saturating_sub(front.frames - self.offset)
                            >= self.required_start_frames(requested)
                })
            {
                self.discard_front();
            }
        }
    }

    fn discard_front(&mut self) {
        if let Some(packet) = self.queued.pop_front() {
            let discarded = packet.frames - self.offset;
            self.queued_frames -= discarded;
            self.control.count_dropped(discarded);
            self.recycle(packet);
            self.offset = 0;
        }
    }

    fn recycle(&mut self, mut packet: Packet) {
        packet.frames = 0;
        if let Err(PushError::Full(packet)) = self.free.push(packet) {
            // Every slot corresponds to one uniquely owned packet, so a
            // full ring here is an invariant failure. Keep deallocation out
            // of the native output callback even on this path.
            std::mem::forget(packet);
            self.control.stop();
        }
    }
}

impl Drop for LiveMonitorReceiver {
    fn drop(&mut self) {
        self.control.stop();
    }
}

fn expired(packet: &Packet, now: Instant, max_age: Duration) -> bool {
    now.saturating_duration_since(packet.observed_at) >= max_age
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptive_startup_waits_for_the_whole_first_callback() {
        let (mut tx, mut rx, control) =
            live_monitor_channel_with_options(1000, 1, 0, 0.0, 1500, 120, 0).unwrap();
        let now = Instant::now();
        let mut out = [9.0; 200];
        tx.publish(0, now, &[0.25; 195]);
        assert_eq!(rx.fill_at(&mut out, 1, now), 0);
        assert_eq!(out, [0.0; 200]);
        tx.publish(195, now, &[0.25; 5]);
        assert_eq!(rx.fill_at(&mut out, 1, now), 200);
        assert_eq!(out, [0.25; 200]);
        assert_eq!(control.snapshot().underruns, 0);
    }

    #[test]
    fn first_callback_recycles_overflowed_prefix_before_any_post_gap_publish() {
        let (mut tx, mut rx, control) =
            live_monitor_channel_with_options(1000, 1, 0, 0.0, 1500, 120, 0).unwrap();
        let now = Instant::now();
        let mut out = [9.0; 120];
        tx.publish(0, now, &[0.25; 1505]);
        assert_eq!(control.snapshot().dropped_frames, 5);
        assert_eq!(rx.fill_at(&mut out, 1, now), 0);
        assert_eq!(out, [0.0; 120]);
        assert_eq!(control.snapshot().dropped_frames, 1505);
        tx.publish(1505, now, &[0.5; 120]);
        assert_eq!(rx.fill_at(&mut out, 1, now), 120);
        assert_eq!(out, [0.5; 120]);
        assert_eq!(control.snapshot().underruns, 0);
    }

    #[test]
    fn repeated_delivery_stalls_ramp_down_and_recover_under_70_ms() {
        let (mut tx, mut rx, control) =
            live_monitor_channel_with_options(1000, 1, 0, 0.0, 1500, 120, 20).unwrap();
        let mut now = Instant::now();
        let mut out = [0.0; 20];
        tx.publish(0, now, &[0.5; 125]);
        let mut cursor = 125;
        for stall in 1..=25 {
            while rx.fill_at(&mut out, 1, now) == 20 {}
            assert!(out[0] > 0.0);
            assert!(out.windows(2).all(|p| p[0] >= p[1]));
            // Slow clock correction can interpolate one extra output frame.
            assert!(out[5..].iter().all(|&sample| sample == 0.0));
            assert_eq!(control.snapshot().underruns, stall);
            now += Duration::from_millis(150);
            let target = (120 + 20 * stall as usize).min(500);
            assert_eq!(rx.target_prebuffer_frames, target);
            assert_eq!(rx.max_recovery_frames, 70);
            let recovery = (target / 2).min(70);
            tx.publish(cursor, now, &vec![0.5; recovery - 5]);
            assert_eq!(rx.fill_at(&mut out, 1, now), 0);
            tx.publish(cursor + recovery as u64 - 5, now, &[0.5; 5]);
            assert_eq!(rx.fill_at(&mut out, 1, now), 20, "stall {stall}");
            assert_eq!(out[0], 0.0);
            assert_eq!(out[10], 0.5);
            // Ensure the next stall leaves five input frames in the last callback.
            let extra = (25 - recovery % 20) % 20;
            cursor += recovery as u64;
            tx.publish(cursor, now, &vec![0.5; extra]);
            cursor += extra as u64;
        }
        assert_eq!(control.discontinuities(), 25);
        assert_eq!(control.snapshot().dropped_frames, 0);
    }

    #[test]
    fn native_rate_resampling_streams_continuous_pcm() {
        for (input_rate, output_rate) in [(51_200, 48_000), (48_000, 44_100)] {
            let (mut tx, mut rx, control) =
                live_monitor_channel_with_options(input_rate, 1, 0, 0.0, 1500, 120, 0).unwrap();
            rx.set_output_rate(output_rate);
            let start = Instant::now();
            let input_period = input_rate as usize / 100;
            let mut out = vec![0.0; output_rate as usize / 100];
            let mut cursor = 0;
            let mut last = None;
            for tick in 0..1000 {
                let now = start + Duration::from_millis(tick * 10);
                let input: Vec<_> = (cursor..cursor + input_period)
                    .map(|frame| (frame as f64 * 0.01).sin() as f32 * 0.5)
                    .collect();
                tx.publish(cursor as u64, now, &input);
                cursor += input.len();
                if rx.fill_at(&mut out, 1, now) == 0 && tick < 12 {
                    continue;
                }
                for &value in &out {
                    assert!(value.is_finite());
                    if let Some(prev) = last {
                        assert!((value - prev as f32).abs() < 0.006);
                    }
                    last = Some(value);
                }
            }
            assert_eq!(control.snapshot().underruns, 0);
            assert_eq!(control.snapshot().dropped_frames, 0);
            assert!(rx.queued_frames < input_rate as usize / 5);
        }
    }

    #[test]
    fn crystal_drift_stabilizes_at_both_deadband_edges_without_expiry() {
        for (edge, ppm) in [(2880, -300.0), (14_400, 300.0)] {
            let (mut tx, mut rx, control) =
                live_monitor_channel_with_options(48_000, 1, 0, 0.0, 1500, 120, 0).unwrap();
            let start = Instant::now();
            let mut out = [0.0; 480];
            tx.publish(0, start, &[0.25; 3840]);
            tx.publish(3840, start, &[0.25; 1920]);
            assert_eq!(rx.fill_at(&mut out, 1, start), 480);
            let mut cursor = 5760;
            // Move the initial backlog to the inside of the selected edge, then
            // change only the clock: 300 ppm moves 432 frames in 30 seconds.
            let after_fill = edge - 480;
            while rx.queued_frames > after_fill {
                assert_eq!(rx.fill_at(&mut out, 1, start), 480);
            }
            while cursor - (control.snapshot().rendered_frames as usize) < after_fill {
                tx.publish(cursor as u64, start, &[0.25; 240]);
                cursor += 240;
            }
            let initial = cursor;
            let mut crossed = false;
            for tick in 1..=3000 {
                let frames = initial + (tick as f64 * 480.0 * (1.0 + ppm / 1e6)).round() as usize;
                let now = start + Duration::from_millis(tick * 10);
                tx.publish(cursor as u64, now, &vec![0.25; frames - cursor]);
                cursor = frames;
                assert_eq!(rx.fill_at(&mut out, 1, now), 480);
                let before_fill = rx.queued_frames + 480;
                crossed |= if ppm < 0.0 {
                    before_fill < edge
                } else {
                    before_fill > edge
                };
                if tick >= 2000 {
                    assert!(
                        (before_fill as isize - edge as isize).abs() <= 250,
                        "{before_fill} around {edge}"
                    );
                }
            }
            assert!(crossed);
            assert_eq!(control.snapshot().dropped_frames, 0);
            assert_eq!(control.snapshot().underruns, 0);
        }
    }

    #[test]
    fn graceful_eof_flushes_partial_packet_even_below_startup_threshold() {
        for frames in [128, 240 * 25 + 128] {
            let (mut tx, mut rx, control) =
                live_monitor_channel_with_options(48_000, 1, 0, 0.0, 1500, 120, 0).unwrap();
            let now = Instant::now();
            for start in (0..frames).step_by(240) {
                tx.publish(start as u64, now, &vec![0.5; (frames - start).min(240)]);
            }
            assert_eq!(control.published_frames(), (frames - 128) as u64);
            tx.finish_gracefully();
            assert!(control.is_sender_finished());
            assert!(!control.is_stopped());
            assert_eq!(control.published_frames(), frames as u64);
            let mut out = vec![9.0; frames + 64];
            assert_eq!(rx.fill_at(&mut out, 1, now), frames);
            assert!(out[..frames - 64].iter().all(|&sample| sample == 0.5));
            assert!(out[frames - 64..].windows(2).all(|p| p[0] >= p[1]));
            assert_eq!(out[frames - 1..], [0.0; 65]);
            assert!(control.is_software_drained());
            assert_eq!(rx.fill_at(&mut out, 1, now), 0);
            assert_eq!(control.snapshot().underruns, 0);
            assert_eq!(control.discontinuities(), 0);
        }
        let (mut tx, mut rx, control) = live_monitor_channel(1000, 1, 0, 0.0).unwrap();
        tx.publish(0, Instant::now(), &[0.5; 40]);
        drop(tx);
        assert!(control.is_stopped());
        let mut out = [9.0; 40];
        assert_eq!(rx.fill(&mut out, 1), 0);
        assert_eq!(out, [0.0; 40]);
    }

    #[test]
    fn prebuffer_selects_one_lane_and_only_counts_real_pcm_after_render() {
        const GAIN: f64 = 6.020599913279624;
        let (mut tx, mut rx, control) = live_monitor_channel(1000, 3, 1, GAIN).unwrap();
        let now = Instant::now();
        let lane = [-0.0_f32, 0.125, -0.75, f32::NAN, 0.0];
        let input: Vec<_> = (0..35)
            .flat_map(|frame| [0.8, lane[frame % lane.len()], -0.8])
            .collect();
        let mut output = [9.0; 70];
        tx.publish(0, now, &input[..12]);
        assert!(!control.has_input());
        tx.publish(4, now, &input[12..15]);
        assert!(control.has_input());
        assert_eq!(rx.fill_at(&mut output, 2, now), 0);
        assert_eq!(output, [0.0; 70]);
        tx.publish(5, now, &input[15..]);
        assert_eq!(rx.fill_at(&mut output, 2, now), 35);
        let expected = [-0.0_f32, 0.25, -1.0, 0.0, 0.0];
        for (index, frame) in output.chunks_exact(2).enumerate() {
            let expected_bits = expected[index % expected.len()].to_bits();
            assert_eq!(frame[0].to_bits(), expected_bits);
            assert_eq!(frame[1].to_bits(), expected_bits);
        }
        assert_eq!(
            control.snapshot(),
            LiveMonitorSnapshot {
                rendered_frames: 35,
                non_silent_frames: 14,
                dropped_frames: 0,
                underruns: 0,
            }
        );
    }

    #[test]
    fn cold_start_backlog_trims_stale_front_packets_and_plays_fresh_stereo_without_expiry() {
        const BURST_FRAMES: usize = 2048;
        let (mut tx, mut rx, control) =
            live_monitor_channel_with_options(48_000, 2, 0, 20.0, 1200, 90, 20).unwrap();
        let t0 = Instant::now();
        let stale = [0.015625, -0.5].repeat(BURST_FRAMES);
        let fresh = [0.0625, -0.5].repeat(BURST_FRAMES);
        for burst in 0..15 {
            tx.publish(
                (burst * BURST_FRAMES) as u64,
                t0 + Duration::from_millis(burst as u64 * 43),
                // At the first callback, the first six bursts are older than max_age / 3.
                if burst < 6 { &stale } else { &fresh },
            );
        }
        assert_eq!(control.snapshot().dropped_frames, 0);

        let mut next_burst = 15;
        let mut output = [0.0; 480 * 2];
        let mut startup_drops = 0;
        for (callback, ms) in (650..=4000).step_by(10).enumerate() {
            while next_burst as u64 * 43 <= ms {
                tx.publish(
                    (next_burst * BURST_FRAMES) as u64,
                    t0 + Duration::from_millis(next_burst as u64 * 43),
                    &fresh,
                );
                next_burst += 1;
            }
            assert_eq!(
                rx.fill_at(&mut output, 2, t0 + Duration::from_millis(ms)),
                480
            );
            let snapshot = control.snapshot();
            if callback == 0 {
                startup_drops = snapshot.dropped_frames;
                assert!(
                    startup_drops > 0,
                    "cold start must discard the stale backlog"
                );
            }
            assert_eq!(snapshot.dropped_frames, startup_drops, "expired at {ms} ms");
            assert_eq!(snapshot.underruns, 0, "underrun at {ms} ms");
            for (index, frame) in output.chunks_exact(2).enumerate() {
                // Only the first frame is silent; the 20 ms fade must not restart.
                let ramp_frame = (callback * 480 + index).min(960);
                let expected = 0.625 * (ramp_frame as f32 / 960.0);
                assert_eq!(frame, [expected, expected]);
            }
        }
    }

    #[test]
    fn dyblue_2048_frame_bursts_at_48khz_sustain_90ms_prebuffer_without_underrun() {
        const BURST_FRAMES: usize = 2048;
        let (mut tx, mut rx, control) =
            live_monitor_channel_with_options(48_000, 4, 1, 20.0, 1200, 90, 20).unwrap();
        let t0 = Instant::now();
        let input = [-0.5, 0.025, 0.75, -0.75].repeat(BURST_FRAMES);
        // A 2048-frame period at 48 kHz rounded to microseconds, with occasional
        // late bursts (up to a 65 ms interval) that do not accumulate clock drift.
        let burst_time_us =
            |burst: usize| burst as u64 * 42_667 + if burst % 7 == 1 { 22_333 } else { 0 };
        let mut next_burst = 0;
        let mut output = [0.0; 480 * 2];
        for ms in (0..=3000).step_by(10) {
            while burst_time_us(next_burst) <= ms * 1000 {
                tx.publish(
                    (next_burst * BURST_FRAMES) as u64,
                    t0 + Duration::from_micros(burst_time_us(next_burst)),
                    &input,
                );
                next_burst += 1;
            }
            let written = rx.fill_at(&mut output, 2, t0 + Duration::from_millis(ms));
            assert_eq!(written, if ms < 90 { 0 } else { 480 }, "at {ms} ms");
            for frame in output.chunks_exact(2) {
                assert_eq!(frame[0], frame[1], "at {ms} ms");
            }
            if ms >= 110 {
                assert_eq!(output, [0.25; 480 * 2]);
            }
        }
        assert_eq!(control.snapshot().underruns, 0);
        assert_eq!(control.discontinuities(), 0);
    }

    #[test]
    fn expiry_and_gaps_discard_old_segments_and_require_a_new_prebuffer() {
        let (mut tx, mut rx, control) = live_monitor_channel(1000, 1, 0, 0.0).unwrap();
        let old = Instant::now();
        let now = old + MAX_AGE;
        tx.publish(0, old, &[0.125; 40]);
        let mut output = [9.0; 5];
        assert_eq!(rx.fill_at(&mut output, 1, now), 0);
        assert_eq!(output, [0.0; 5]);
        assert_eq!(control.snapshot().dropped_frames, 40);
        tx.publish(40, now, &[0.25; 35]);
        assert_eq!(rx.fill_at(&mut output, 1, now), 5);
        assert_eq!(output, [0.25; 5]);
        // The preceding 30 queued frames cannot make a discontinuous five
        // frames eligible for playback. Preserve the newer segment only.
        tx.publish(80, now, &[0.5; 5]);
        assert_eq!(rx.fill_at(&mut output, 1, now), 0);
        assert_eq!(output, [0.0; 5]);
        assert_eq!(control.snapshot().dropped_frames, 70);
        tx.publish(85, now, &[0.5; 30]);
        assert_eq!(rx.fill_at(&mut output, 1, now), 5);
        assert_eq!(output, [0.5; 5]);
    }

    #[test]
    fn short_callbacks_pad_silence_and_stop_invalidates_buffered_pcm() {
        let (mut tx, mut rx, control) = live_monitor_channel(1000, 1, 0, 0.0).unwrap();
        let now = Instant::now();
        tx.publish(0, now, &[0.25; 35]);
        let mut output = [9.0; 40];
        assert_eq!(rx.fill_at(&mut output, 1, now), 35);
        assert_eq!(output[..35], [0.25; 35]);
        assert_eq!(output[35..], [0.0; 5]);
        assert_eq!(control.snapshot().underruns, 1);
        tx.publish(35, now, &[0.5; 5]);
        assert_eq!(rx.fill_at(&mut output, 1, now), 0);
        assert_eq!(control.snapshot().underruns, 1);
        tx.publish(40, now, &[0.5; 40]);
        control.stop();
        assert_eq!(rx.fill_at(&mut output, 1, now), 0);
        assert_eq!(output, [0.0; 40]);
        assert_eq!(control.snapshot().rendered_frames, 35);
    }

    #[test]
    fn native_monitor_fault_silences_queued_and_future_packets() {
        let (mut tx, mut rx, control) = live_monitor_channel(1000, 1, 0, 0.0).unwrap();
        let failure = Arc::new(AtomicBool::new(false));
        control.bind_native_failure(Arc::clone(&failure));
        let now = Instant::now();
        let mut output = [0.0; 5];
        tx.publish(0, now, &[0.25; 100]);
        assert_eq!(rx.fill_at(&mut output, 1, now), 5);
        failure.store(true, Ordering::Release);
        assert!(control.native_failed());
        assert!(control.is_stopped());
        tx.publish(100, now, &[0.5; 100]);
        assert_eq!(rx.fill_at(&mut output, 1, now), 0);
        assert_eq!(output, [0.0; 5]);
        assert_eq!(control.snapshot().rendered_frames, 5);
    }

    #[test]
    fn paused_consumer_saturates_only_the_bounded_monitor_pool() {
        let (mut tx, mut rx, control) = live_monitor_channel(1000, 1, 0, 0.0).unwrap();
        let now = Instant::now();
        tx.publish(0, now, &[0.125; 1000]);
        assert_eq!(control.snapshot().dropped_frames, 840);
        tx.publish(1000, now, &[0.25; 35]);
        assert_eq!(control.snapshot().dropped_frames, 875);
        let mut output = [9.0; 160];
        assert_eq!(rx.fill_at(&mut output, 1, now + MAX_AGE), 0);
        assert_eq!(control.snapshot().dropped_frames, 1035);
        tx.publish(1035, now + MAX_AGE, &[0.5; 35]);
        assert_eq!(rx.fill_at(&mut output[..35], 1, now + MAX_AGE), 35);
        assert_eq!(output[..35], [0.5; 35]);
        drop(tx);
        assert!(control.is_stopped());
    }

    #[test]
    fn gap_in_partial_packet_preserves_the_whole_pool() {
        let (mut tx, mut rx, control) = live_monitor_channel(1000, 1, 0, 0.0).unwrap();
        let now = Instant::now();
        tx.publish(0, now, &[0.125; 4]);
        assert!(!control.has_input());
        let mut output = [0.0; 160];
        for (start, sample) in [(10, 0.25), (170, 0.5)] {
            tx.publish(start, now, &[sample; 160]);
            assert_eq!(rx.fill_at(&mut output, 1, now), 160);
            assert_eq!(output, [sample; 160]);
            assert_eq!(control.snapshot().dropped_frames, 4);
        }
    }

    #[test]
    fn options_support_500ms_buffer_60ms_prebuffer_50ms_fade_in_and_35db_gain_cap() {
        assert!(live_monitor_channel_with_options(1000, 1, 0, 36.0, 500, 60, 50).is_err());
        let (mut tx, mut rx, control) =
            live_monitor_channel_with_options(1000, 2, 1, 35.0, 500, 60, 50).unwrap();
        assert!(tx.matches_source(1000, 2));
        assert!(!tx.is_stopped());

        let base = Instant::now();
        // Send 59 frames (one short of 60ms prebuffer at 1kHz, packet_frames = 5 -> 55 published < 60).
        let input: Vec<f32> = (0..120).flat_map(|_| [0.0_f32, 0.01_f32]).collect();
        tx.publish(0, base, &input[..59 * 2]);
        assert_eq!(control.published_frames(), 55);
        let mut output = [9.0_f32; 50];
        assert_eq!(rx.fill_at(&mut output, 1, base), 0);
        assert_eq!(output, [0.0; 50]);

        // Publish remainder so prebuffer >= 60 is met, and advance clock >200ms (still < 600ms max_age!).
        tx.publish(59, base, &input[59 * 2..]);
        assert_eq!(control.published_frames(), 120);
        let later = base + Duration::from_millis(350);
        assert_eq!(rx.fill_at(&mut output, 1, later), 50);
        // Frame 0 starts at factor 0.0 (silence), frame 25 is 0.5 * 10^(35/20) * 0.01 (~0.281),
        // and all samples saturate cleanly at +/-1.0.
        assert_eq!(output[0], 0.0);
        let expected_mid = (0.01_f32 * (10.0_f64.powf(35.0 / 20.0) as f32) * 0.5).clamp(-1.0, 1.0);
        assert!((output[25] - expected_mid).abs() < 1e-5);
        assert_eq!(control.discontinuities(), 0);

        // Trigger a gap to verify discontinuity counter & fade-in reset on recovery.
        tx.publish(200, later, &input);
        let mut small = [0.0_f32; 20];
        assert_eq!(rx.fill_at(&mut small, 1, later), 20);
        assert_eq!(small[0], 0.0);
        assert!(control.discontinuities() >= 1);
    }
}
