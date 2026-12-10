//! A best-effort PCM tap after the recorder accepts a projected writer block.
//! Preview buffers have their own fixed capacity. They never retain the
//! recorder's recovery payloads or run from the device callback.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::legacy_config::MAX_SELECTED_CHANNELS;

pub const LIVE_PREVIEW_PACKET_FRAMES: usize = 1024;
const SLOTS: usize = 8;

struct Block {
    start_frame: u64,
    samples: Vec<f32>,
}

struct Buffers {
    free: Vec<Block>,
    ready: VecDeque<(Instant, Block)>,
}

struct Shared {
    sample_rate: u32,
    packet_frames: usize,
    source_channels: Box<[usize]>,
    buffers: Mutex<Buffers>,
    receiver_alive: AtomicBool,
}

pub struct LivePreviewSender {
    shared: Arc<Shared>,
    pending: Option<Block>,
}

pub struct LivePreviewReceiver {
    shared: Arc<Shared>,
}

/// One full packet in the WAV channel order. Dropping it returns its buffer to
/// the preview pool. Release each packet before waiting for the next one.
pub struct LivePreviewChunk<'a> {
    shared: &'a Shared,
    published_at: Instant,
    block: Block,
}

/// Allocate the visualization buffers before enabling the recording stream.
/// A lost packet is visible as a gap in retained-window frame positions.
/// A terminal fraction of a packet can remain unreported.
pub fn live_preview_channel(
    sample_rate: u32,
    source_channels: &[usize],
) -> Result<(LivePreviewSender, LivePreviewReceiver), &'static str> {
    if sample_rate == 0
        || !(1..=MAX_SELECTED_CHANNELS).contains(&source_channels.len())
        || source_channels.iter().enumerate()
            .any(|(i, channel)| source_channels[..i].contains(channel))
    {
        return Err("invalid live preview source");
    }
    // Keep the time between full packets at most a quarter second on slow
    // inputs while retaining the original bound at ordinary device rates.
    let packet_frames = (sample_rate as usize / 4).clamp(1, LIVE_PREVIEW_PACKET_FRAMES);
    let mut free = Vec::with_capacity(SLOTS);
    for _ in 0..SLOTS {
        let mut samples = Vec::new();
        samples
            .try_reserve_exact(packet_frames * source_channels.len())
            .map_err(|_| "cannot allocate live preview buffers")?;
        free.push(Block {
            start_frame: 0,
            samples,
        });
    }
    let shared = Arc::new(Shared {
        sample_rate,
        packet_frames,
        source_channels: source_channels.into(),
        buffers: Mutex::new(Buffers {
            free,
            ready: VecDeque::with_capacity(SLOTS),
        }),
        receiver_alive: AtomicBool::new(true),
    });
    Ok((
        LivePreviewSender {
            shared: Arc::clone(&shared),
            pending: None,
        },
        LivePreviewReceiver { shared },
    ))
}

impl LivePreviewSender {
    pub(super) fn matches_source(&self, sample_rate: u32, channels: &[usize]) -> bool {
        self.shared.sample_rate == sample_rate && self.shared.source_channels.as_ref() == channels
    }

    pub(super) fn publish(&mut self, start_frame: u64, samples: &[f32]) {
        if !self.shared.receiver_alive.load(Ordering::Relaxed) {
            return;
        }
        let channels = self.shared.source_channels.len();
        let packet_samples = self.shared.packet_frames * channels;
        if samples.len() % channels != 0 {
            return;
        }
        // Hard bound on work for one accept call, including when input has
        // larger callback blocks than the preview pool can accommodate.
        let mut samples = &samples[..samples.len().min(SLOTS * packet_samples)];
        let Some(end_frame) = start_frame.checked_add((samples.len() / channels) as u64) else {
            return;
        };
        let Ok(mut buffers) = self.shared.buffers.try_lock() else {
            return;
        };

        while !samples.is_empty() {
            let next_frame = end_frame - (samples.len() / channels) as u64;
            let mut block = match self.pending.take().or_else(|| buffers.free.pop()) {
                Some(block) => block,
                None => return,
            };
            if block.samples.is_empty()
                || block.start_frame + (block.samples.len() / channels) as u64 != next_frame
            {
                block.start_frame = next_frame;
                block.samples.clear();
            }
            let count = (packet_samples - block.samples.len()).min(samples.len());
            block.samples.extend_from_slice(&samples[..count]);
            samples = &samples[count..];
            if block.samples.len() == packet_samples {
                buffers.ready.push_back((Instant::now(), block));
            } else {
                self.pending = Some(block);
            }
        }
    }
}

impl LivePreviewReceiver {
    pub fn sample_rate(&self) -> u32 {
        self.shared.sample_rate
    }

    pub fn source_channels(&self) -> &[usize] {
        &self.shared.source_channels
    }

    pub fn packet_frames(&self) -> usize {
        self.shared.packet_frames
    }

    pub fn try_recv(&self) -> Option<LivePreviewChunk<'_>> {
        let (published_at, block) = self.shared.buffers.try_lock().ok()?.ready.pop_front()?;
        Some(LivePreviewChunk {
            shared: &self.shared,
            published_at,
            block,
        })
    }
}

impl Drop for LivePreviewReceiver {
    fn drop(&mut self) {
        self.shared.receiver_alive.store(false, Ordering::Relaxed);
    }
}

impl LivePreviewChunk<'_> {
    pub fn start_frame(&self) -> u64 {
        self.block.start_frame
    }

    pub fn frames(&self) -> usize {
        self.shared.packet_frames
    }

    /// Monotonic host time when the complete packet entered the preview queue.
    pub fn published_at(&self) -> Instant {
        self.published_at
    }

    pub fn samples(&self) -> &[f32] {
        &self.block.samples
    }
}

impl Drop for LivePreviewChunk<'_> {
    fn drop(&mut self) {
        self.block.samples.clear();
        let samples = std::mem::take(&mut self.block.samples);
        // This runs on the consumer. The recorder always uses try_lock and
        // skips a buffer if recycling happens to be in progress.
        let mut buffers = self
            .shared
            .buffers
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        buffers.free.push(Block {
            start_frame: 0,
            samples,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn low_rate_preview_publishes_quarter_second_packets_with_enqueue_time() {
        let (mut sender, receiver) = live_preview_channel(1_000, &[0]).unwrap();
        let frames = 250;
        assert_eq!(receiver.packet_frames(), frames);
        sender.publish(0, &[0.25; 249]);
        assert!(receiver.try_recv().is_none());
        let filling_at = Instant::now();
        sender.publish(249, &[0.5]);
        let queued_at = Instant::now();
        thread::sleep(Duration::from_millis(1));

        let packet = receiver.try_recv().unwrap();
        assert_eq!(packet.frames(), frames);
        assert_eq!(packet.samples()[249], 0.5);
        assert!((filling_at..=queued_at).contains(&packet.published_at()));
    }

    #[test]
    fn high_rate_preview_preserves_nonzero_stereo_samples_across_packet_batches() {
        let (mut sender, receiver) = live_preview_channel(384_000, &[5, 0]).unwrap();
        let packet = receiver.packet_frames();
        assert_eq!(packet, LIVE_PREVIEW_PACKET_FRAMES);
        let mut input = Vec::with_capacity(4 * packet);
        for first in (0..256 * packet).step_by(2 * packet) {
            input.clear();
            for frame in first..first + 2 * packet {
                let value = (frame + 1) as f32;
                input.extend([value, -value]);
            }
            sender.publish(first as u64, &input);
            for (index, expected) in input.chunks_exact(2 * packet).enumerate() {
                let chunk = receiver.try_recv().unwrap();
                assert_eq!(chunk.start_frame(), (first + index * packet) as u64);
                assert_eq!(chunk.samples(), expected);
            }
        }
    }

    #[test]
    fn preview_packets_preserve_six_ordered_lanes_and_reject_duplicate_maps() {
        let channels = [7, 3, 6, 2, 1, 0];
        let (mut sender, receiver) = live_preview_channel(48_000, &channels).unwrap();
        assert_eq!(receiver.source_channels(), channels);
        assert!(sender.matches_source(48_000, &channels));
        assert!(!sender.matches_source(48_000, &[7, 3, 2, 6, 1, 0]));
        for invalid in [&[][..], &[7, 3, 6, 2, 1, 3], &[7, 3, 6, 2, 1, 0, 4]] {
            assert!(live_preview_channel(48_000, invalid).is_err(), "{invalid:?}");
        }
        let count = receiver.packet_frames();
        let samples: Vec<_> = (0..2 * count).flat_map(|frame| {
            channels.map(|channel| (10 * frame + channel) as f32)
        }).collect();
        sender.publish(17, &samples[..42]);
        sender.publish(24, &samples[42..]);
        for (i, expected) in samples.chunks_exact(count * channels.len()).enumerate() {
            let packet = receiver.try_recv().unwrap();
            assert_eq!(packet.start_frame(), (17 + i * count) as u64);
            assert_eq!(packet.samples(), expected);
        }
    }

    #[test]
    fn contended_live_preview_drops_input_without_splicing_partial_packets() {
        let (mut sender, receiver) = live_preview_channel(48_000, &[0]).unwrap();
        sender.publish(0, &[0.0; 512]);
        let guard = receiver.shared.buffers.lock().unwrap();
        let (sent, received) = mpsc::channel();
        let thread = thread::spawn(move || {
            sender.publish(512, &[2.0; LIVE_PREVIEW_PACKET_FRAMES]);
            sent.send(sender).ok();
        });
        let returned = received.recv_timeout(Duration::from_secs(2));
        drop(guard);
        thread.join().unwrap();
        let mut sender = returned.expect("capture side waited for the preview buffers");
        sender.publish(1536, &[1.0; LIVE_PREVIEW_PACKET_FRAMES]);
        let chunk = receiver.try_recv().unwrap();
        assert_eq!(chunk.start_frame(), 1536);
        assert_eq!(chunk.samples(), &[1.0; LIVE_PREVIEW_PACKET_FRAMES]);
    }
}
