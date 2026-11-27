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
    /// Source frames copied to an output callback, including genuine silence.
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
}

pub struct LiveMonitorReceiver {
    free: Producer<Packet>,
    ready: Consumer<Packet>,
    control: LiveMonitorControl,
    gain: f32,
    prebuffer_frames: usize,
    fade_in_total: usize,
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
    Ok((
        LiveMonitorSender {
            sample_rate,
            input_channels,
            source_channel,
            free: free_rx,
            ready: ready_tx,
            control: control.clone(),
            pending: None,
        },
        LiveMonitorReceiver {
            free: free_tx,
            ready: ready_rx,
            control: control.clone(),
            gain: 10.0_f64.powf(gain_db / 20.0) as f32,
            prebuffer_frames: (rate * prebuffer_ms).div_ceil(1000),
            fade_in_total: (rate * fade_in_ms).div_ceil(1000),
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
                self.control.count_dropped(pcm.len() / self.input_channels);
                return;
            };
            if packet.frames == 0 {
                packet.start_frame = start_frame;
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
                let pushed_frames = packet.frames as u64;
                if let Err(PushError::Full(mut packet)) = self.ready.push(packet) {
                    // The fixed pool cannot fill `ready` while the sender
                    // holds a packet. Keep ownership even on failure.
                    self.control
                        .count_dropped(packet.frames + rest.len() / self.input_channels);
                    packet.frames = 0;
                    self.pending = Some(packet);
                    return;
                }
                self.control
                    .0
                    .published_frames
                    .fetch_add(pushed_frames, Ordering::Release);
                let has_input = &self.control.0.has_input;
                if !has_input.load(Ordering::Relaxed) {
                    has_input.store(true, Ordering::Release);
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
        self.stop();
    }
}

impl LiveMonitorReceiver {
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
        output.fill(0.0);
        if output_channels == 0
            || output.is_empty()
            || output.len() % output_channels != 0
            || self.control.is_stopped()
        {
            return 0;
        }
        self.collect_fresh(now);
        if !self.playing && self.queued_frames < self.prebuffer_frames {
            return 0;
        }
        let requested = output.len() / output_channels;
        let copied = self.queued_frames.min(requested);
        let mut written = 0;
        let mut non_silent = 0;
        while written < copied {
            let Some(packet) = self.queued.front() else {
                break;
            };
            let take = (packet.frames - self.offset).min(copied - written);
            for (dest, &sample) in output
                [written * output_channels..(written + take) * output_channels]
                .chunks_exact_mut(output_channels)
                .zip(&packet.samples[self.offset..self.offset + take])
            {
                let sample_gain = if self.fade_in_pos < self.fade_in_total {
                    let factor = self.fade_in_pos as f32 / self.fade_in_total as f32;
                    self.fade_in_pos += 1;
                    self.gain * factor
                } else {
                    self.gain
                };
                let value = if sample.is_finite() {
                    (sample * sample_gain).clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                dest.fill(value);
                non_silent += u64::from(value != 0.0);
            }
            self.offset += take;
            written += take;
            self.queued_frames -= take;
            if self.offset == packet.frames {
                if let Some(packet) = self.queued.pop_front() {
                    self.recycle(packet);
                }
                self.offset = 0;
            }
        }
        // The source may be stopped while a native callback is copying this
        // packet. Such a buffer must stay silent and never count as rendered.
        if self.control.is_stopped() {
            output.fill(0.0);
            return 0;
        }
        self.playing = written == requested;
        if !self.playing {
            self.control.0.underruns.fetch_add(1, Ordering::Relaxed);
            self.control.0.discontinuities.fetch_add(1, Ordering::Relaxed);
            self.fade_in_pos = 0;
        }
        self.control
            .0
            .rendered_frames
            .fetch_add(written as u64, Ordering::Release);
        self.control
            .0
            .non_silent_frames
            .fetch_add(non_silent, Ordering::Release);
        written
    }

    fn collect_fresh(&mut self, now: Instant) {
        while self
            .queued
            .front()
            .is_some_and(|packet| expired(packet, now, self.max_age))
        {
            self.discard_front();
            self.playing = false;
            self.fade_in_pos = 0;
        }
        for _ in 0..self.ready.buffer().capacity() {
            let Ok(packet) = self.ready.pop() else {
                break;
            };
            if expired(&packet, now, self.max_age) {
                self.control.count_dropped(packet.frames);
                self.recycle(packet);
                self.playing = false;
                self.fade_in_pos = 0;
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
                    self.control.0.discontinuities.fetch_add(1, Ordering::Relaxed);
                }
                self.playing = false;
                self.fade_in_pos = 0;
            }
            self.expected_next = Some(packet.end_frame());
            self.queued_frames += packet.frames;
            self.queued.push_back(packet);
        }
        if !self.playing {
            // Catch up after startup delays without trimming below the prebuffer.
            let stale_start_age = self.max_age / 3;
            while self
                .queued
                .front()
                .zip(self.queued.back())
                .is_some_and(|(front, back)| {
                    back.observed_at > front.observed_at
                        && now.saturating_duration_since(front.observed_at) >= stale_start_age
                        && self.queued_frames.saturating_sub(front.frames - self.offset)
                            >= self.prebuffer_frames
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
                assert!(startup_drops > 0, "cold start must discard the stale backlog");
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
