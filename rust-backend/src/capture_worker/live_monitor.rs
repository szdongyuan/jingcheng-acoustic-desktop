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
    rendered_frames: AtomicU64,
    non_silent_frames: AtomicU64,
    dropped_frames: AtomicU64,
    underruns: AtomicU64,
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
    fn count_dropped(&self, frames: usize) {
        if frames != 0 {
            self.0
                .dropped_frames
                .fetch_add(frames as u64, Ordering::Relaxed);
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
    if !(1..=MAX_SAMPLE_RATE).contains(&sample_rate)
        || source_channel >= input_channels
        || !(-60.0..=24.0).contains(&gain_db)
    {
        return Err("音频监听通道、采样率或增益无效".into());
    }
    let rate = sample_rate as usize;
    let packet_frames = rate.div_ceil(200).min(MAX_PACKET_FRAMES);
    let slots = (rate * CAPACITY_MS)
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
            prebuffer_frames: (rate * PREBUFFER_MS).div_ceil(1000),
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
    pub(super) fn matches_source(&self, sample_rate: u32, input_channels: usize) -> bool {
        self.sample_rate == sample_rate && self.input_channels == input_channels
    }

    pub(super) fn stop(&self) {
        self.control.stop();
    }

    pub(super) fn publish(&mut self, start_frame: u64, observed_at: Instant, pcm: &[f32]) {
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
                if let Err(PushError::Full(mut packet)) = self.ready.push(packet) {
                    // The fixed pool cannot fill `ready` while the sender
                    // holds a packet. Keep ownership even on failure.
                    self.control
                        .count_dropped(packet.frames + rest.len() / self.input_channels);
                    packet.frames = 0;
                    self.pending = Some(packet);
                    return;
                }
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
    /// Write the monitored lane to the first output channel. The remaining
    /// channels and any frames without fresh PCM are filled with zero.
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
                let value = if sample.is_finite() {
                    (sample * self.gain).clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                dest[0] = value;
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
            .is_some_and(|packet| expired(packet, now))
        {
            self.discard_front();
            self.playing = false;
        }
        for _ in 0..self.ready.buffer().capacity() {
            let Ok(packet) = self.ready.pop() else {
                break;
            };
            if expired(&packet, now) {
                self.control.count_dropped(packet.frames);
                self.recycle(packet);
                self.playing = false;
                continue;
            }
            if self
                .expected_next
                .is_some_and(|frame| frame != packet.start_frame)
            {
                // Leave time to prebuffer again. Never splice disparate input
                // intervals into one callback to cover a missing packet.
                while !self.queued.is_empty() {
                    self.discard_front();
                }
                self.playing = false;
            }
            self.expected_next = Some(packet.end_frame());
            self.queued_frames += packet.frames;
            self.queued.push_back(packet);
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

fn expired(packet: &Packet, now: Instant) -> bool {
    now.saturating_duration_since(packet.observed_at) >= MAX_AGE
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
            assert_eq!(
                frame[0].to_bits(),
                expected[index % expected.len()].to_bits()
            );
            assert_eq!(frame[1], 0.0);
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
}
