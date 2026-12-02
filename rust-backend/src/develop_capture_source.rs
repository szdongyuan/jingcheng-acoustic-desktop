//! One finite window from the first frame of a newly started CPAL stream.
//! The callback only feeds the existing preallocated CPAL queue. Projection,
//! backpressure, and native shutdown run on the source owner thread.

use crate::cpal_input::{InputChunk, InputConfig, InputStream, StopReport};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

#[derive(Clone)]
pub struct ProjectedBlock {
    pub start_frame: u64,
    pub frames: u64,
    pub samples: Arc<[f32]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceOutcome {
    Complete,
    Canceled,
    Failed(String),
}

pub struct SourceResult {
    pub outcome: SourceOutcome,
    pub handed_off_frames: u64,
    pub native_accepted_frames: u64,
    // If the writer has exited, preserve the already-owned samples until the
    // application can record the failure alongside the durable prefix.
    pub remaining: Vec<ProjectedBlock>,
    /// The original, unprojected CPAL slots when projection failed. Their
    /// original samples, source frame numbers, timestamps and all physical
    /// columns remain available through InputChunk. Retain them until safely
    /// preserved; dropping a slot returns it to its original pool.
    pub unprojected: Vec<InputChunk>,
}

pub struct FreshCaptureSource {
    input: InputStream,
    window: FrameWindow,
    inflight: Option<InputChunk>,
    unprojected: Vec<InputChunk>,
    remaining: Vec<ProjectedBlock>,
}

impl FreshCaptureSource {
    pub fn open(config: &InputConfig, columns: Vec<u16>, frames: u64) -> Result<Self, String> {
        let window = FrameWindow::new(config.channels, columns, frames)?;
        config.validate_buffers()?;
        // A raw in-flight slot plus all ready slots cannot exceed the input
        // pool's slot count. The projected pending block may exist in addition
        // to that pool, so its custody reserves one extra entry. Do this
        // before opening the device rather than allocating during failure.
        let mut unprojected = Vec::new();
        unprojected
            .try_reserve_exact(config.queue_capacity)
            .map_err(|error| format!("cannot reserve raw recovery custody: {error}"))?;
        let mut remaining = Vec::new();
        remaining
            .try_reserve_exact(config.queue_capacity + 1)
            .map_err(|error| format!("cannot reserve projected recovery custody: {error}"))?;
        let input = InputStream::open_for_recording(config)?;
        Ok(Self {
            input,
            window,
            inflight: None,
            unprojected,
            remaining,
        })
    }

    pub fn close_unstarted(&mut self) -> StopReport {
        self.input.stop(Duration::from_secs(2))
    }

    pub fn capture(
        mut self,
        sender: SyncSender<ProjectedBlock>,
        canceled: &AtomicBool,
        writer_failed: &AtomicBool,
    ) -> SourceResult {
        let mut outcome = if canceled.load(Ordering::Acquire) {
            SourceOutcome::Canceled
        } else {
            self.input
                .start()
                .map_or_else(SourceOutcome::Failed, |()| SourceOutcome::Complete)
        };
        let mut pending = None;
        let mut handed_off = 0;
        let mut writer_disconnected = false;

        while outcome == SourceOutcome::Complete && handed_off < self.window.target_frames {
            if writer_failed.load(Ordering::Acquire) {
                outcome = SourceOutcome::Failed("录音写入端已停止写入".into());
                break;
            }
            if canceled.load(Ordering::Acquire) {
                outcome = SourceOutcome::Canceled;
                break;
            }
            let fault = self.input.check_timeout(Duration::from_secs(3));
            let native_faults = self.input.backend_faults();
            if fault.is_some() || native_faults != 0 {
                outcome =
                    SourceOutcome::Failed(format!("音频输入中断 ({fault:?}, {native_faults})"));
                break;
            }
            match self.next_block(&mut pending, &sender, &mut handed_off) {
                Ok(true) => {}
                Ok(false) => thread::sleep(Duration::from_millis(1)),
                Err(NextBlockError::WriterDisconnected) => {
                    writer_disconnected = true;
                    outcome = SourceOutcome::Failed("录音写入端已停止".into());
                }
                Err(NextBlockError::Projection(message)) => {
                    outcome = SourceOutcome::Failed(message)
                }
            }
        }

        let stop = self.stop_and_seal();
        let accepted = self.input.accepted_through();
        if !stop.clean() {
            outcome.record_fault(format!(
                "无法确认音频输入完整并关闭 ({:?}, {}, {:?})",
                stop.fault, stop.backend_faults, stop.pause_error,
            ));
        } else if outcome == SourceOutcome::Complete
            && self.input.supports_clean_prefix()
            && self.input.clean_through_frames().unwrap_or(0) < self.window.target_frames
        {
            outcome = SourceOutcome::Failed("WASAPI 未确认整个采集窗口".into());
        }
        if outcome == SourceOutcome::Complete {
            return SourceResult {
                outcome,
                handed_off_frames: handed_off,
                native_accepted_frames: accepted,
                remaining: self.remaining,
                unprojected: self.unprojected,
            };
        }

        // Shutdown precedes the blocking drain. No disk wait can keep the
        // microphone/driver recording past an explicit stop. A fault's PCM
        // prefix is only offered for recovery. It cannot qualify as complete.
        loop {
            // A previous projection error already owns its raw input. Never
            // retry or skip that block just to reach later source data.
            let block = match pending.take() {
                Some(block) => Ok(Some(block)),
                None if self.inflight.is_some() => break,
                None => self.project_next(),
            };
            let block = match block {
                Ok(Some(block)) => block,
                Ok(None) => break,
                Err(message) => {
                    outcome.record_fault(message);
                    break;
                }
            };
            let end_frame = block.start_frame + block.frames;
            if writer_disconnected {
                self.remaining.push(block);
            } else {
                match sender.send(block) {
                    Ok(()) => handed_off = end_frame,
                    Err(error) => {
                        writer_disconnected = true;
                        self.remaining.push(error.0);
                    }
                }
            }
        }
        if self.inflight.is_some() {
            self.retain_unprojected_tail();
        }
        SourceResult {
            outcome,
            handed_off_frames: handed_off,
            native_accepted_frames: accepted,
            remaining: self.remaining,
            unprojected: self.unprojected,
        }
    }

    fn stop_and_seal(&mut self) -> StopReport {
        loop {
            let report = self.input.stop(Duration::from_millis(250));
            if report.quiescent
                || (!self.input.stop_waiting() && self.input.application_prefix_sealed())
            {
                return report;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn next_block(
        &mut self,
        pending: &mut Option<ProjectedBlock>,
        sender: &SyncSender<ProjectedBlock>,
        handed_off: &mut u64,
    ) -> Result<bool, NextBlockError> {
        let Some(block) = pending
            .take()
            .map_or_else(|| self.project_next(), |block| Ok(Some(block)))
            .map_err(NextBlockError::Projection)?
        else {
            return Ok(false);
        };
        let end_frame = block.start_frame + block.frames;
        match sender.try_send(block) {
            Ok(()) => {
                *handed_off = end_frame;
                Ok(true)
            }
            Err(TrySendError::Full(block)) => {
                *pending = Some(block);
                Ok(false)
            }
            Err(TrySendError::Disconnected(block)) => {
                *pending = Some(block);
                Err(NextBlockError::WriterDisconnected)
            }
        }
    }

    fn project_next(&mut self) -> Result<Option<ProjectedBlock>, String> {
        self.project_next_using(|window, start, samples| window.project(start, samples))
    }

    fn project_next_using(
        &mut self,
        project: impl FnOnce(&mut FrameWindow, u64, &[f32]) -> Result<ProjectedBlock, String>,
    ) -> Result<Option<ProjectedBlock>, String> {
        if self.inflight.is_some() {
            return Err("an unprojected input block is already retained".into());
        }
        if self.window.next_frame == self.window.target_frames {
            return Ok(None);
        }
        self.inflight = self.input.try_recv();
        let Some(chunk) = self.inflight.as_ref() else {
            return Ok(None);
        };
        let projected = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let block = chunk.as_audio_block();
            project(&mut self.window, block.sample_start, block.data)
        }));
        match projected {
            Ok(Ok(block)) => {
                self.inflight.take(); // release the pool slot only after projection succeeds
                Ok(Some(block))
            }
            Ok(Err(error)) => Err(error),
            Err(_) => Err("input projection panicked; raw block retained".into()),
        }
    }

    /// Called only after acceptance is sealed, with an existing failed
    /// in-flight block. No projection or new PCM allocation occurs here.
    fn retain_unprojected_tail(&mut self) {
        if let Some(chunk) = self.inflight.take() {
            self.unprojected.push(chunk);
        }
        while let Some(chunk) = self.input.try_recv() {
            self.unprojected.push(chunk);
        }
    }
}

impl SourceOutcome {
    fn record_fault(&mut self, detail: String) {
        match self {
            Self::Failed(reason) => {
                reason.push_str("。关闭或排空时发现：");
                reason.push_str(&detail);
            }
            _ => *self = Self::Failed(detail),
        }
    }
}

enum NextBlockError {
    WriterDisconnected,
    Projection(String),
}

struct FrameWindow {
    source_channels: usize,
    columns: Vec<u16>,
    next_frame: u64,
    target_frames: u64,
}

impl FrameWindow {
    fn new(source_channels: u16, columns: Vec<u16>, target_frames: u64) -> Result<Self, String> {
        let mut unique = columns.clone();
        unique.sort_unstable();
        if columns.is_empty()
            || target_frames == 0
            || unique
                .last()
                .is_some_and(|channel| *channel >= source_channels)
            || unique.windows(2).any(|pair| pair[0] == pair[1])
        {
            return Err("采集窗口的目标帧或输入通道无效".into());
        }
        Ok(Self {
            source_channels: usize::from(source_channels),
            columns,
            next_frame: 0,
            target_frames,
        })
    }

    fn project(&mut self, start: u64, samples: &[f32]) -> Result<ProjectedBlock, String> {
        if start != self.next_frame
            || samples.is_empty()
            || samples.len() % self.source_channels != 0
        {
            return Err(format!(
                "录音帧不连续，期望 {}，实际 {start}",
                self.next_frame
            ));
        }
        let available = samples.len() / self.source_channels;
        let take = (self.target_frames - self.next_frame).min(available as u64) as usize;
        let mut projected = Vec::new();
        let sample_count = take
            .checked_mul(self.columns.len())
            .ok_or("projected block size overflow")?;
        projected
            .try_reserve_exact(sample_count)
            .map_err(|error| error.to_string())?;
        for frame in samples.chunks_exact(self.source_channels).take(take) {
            projected.extend(
                self.columns
                    .iter()
                    .map(|channel| frame[usize::from(*channel)]),
            );
        }
        self.next_frame += take as u64;
        Ok(ProjectedBlock {
            start_frame: start,
            frames: take as u64,
            samples: Arc::from(projected),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpal_input::HostKind;

    fn synthetic_source() -> FreshCaptureSource {
        let config = InputConfig {
            dyblue: None,
            host: HostKind::Wasapi,
            device_id: "synthetic".into(),
            sample_rate: 48_000,
            channels: 2,
            channel_scales_v: vec![1.0; 2],
            max_callback_frames: 4,
            queue_capacity: 4,
        };
        let input = InputStream::synthetic(&config).unwrap();
        FreshCaptureSource {
            input,
            window: FrameWindow::new(2, vec![1], 8).unwrap(),
            inflight: None,
            unprojected: Vec::with_capacity(config.queue_capacity),
            remaining: Vec::with_capacity(config.queue_capacity + 1),
        }
    }

    #[test]
    fn finite_window_collects_frame_zero_and_preserves_nondestructive_channel_order() {
        let mut window = FrameWindow::new(3, vec![2, 0], 3).unwrap();
        let first = window.project(0, &[0.0, 0.1, 0.2, 0.5, 0.6, 0.7]).unwrap();
        assert_eq!(
            (first.start_frame, first.frames, &*first.samples),
            (0, 2, &[0.2, 0.0, 0.7, 0.5][..])
        );
        let last = window.project(2, &[0.8, 0.1, 0.9, 1.0, 0.0, 1.0]).unwrap();
        assert_eq!(
            (last.start_frame, last.frames, &*last.samples),
            (2, 1, &[0.9, 0.8][..])
        );
    }

    #[test]
    fn missing_frames_are_never_reindexed_or_filled() {
        let mut window = FrameWindow::new(2, vec![1], 3).unwrap();
        window.project(0, &[0.0, 0.5]).unwrap();
        assert!(window.project(2, &[0.0, 1.0]).is_err());
        assert_eq!(window.next_frame, 1);
    }

    #[test]
    fn failed_projection_retains_current_and_all_later_original_slots() {
        let mut source = synthetic_source();
        source.input.synthetic_push(&[0.1, 0.2, 0.3, 0.4], None);
        source.input.synthetic_push(&[0.5, 0.6, 0.7, 0.8], None);
        assert!(source
            .project_next_using(|_, _, _| Err("allocation failed".into()))
            .is_err());
        assert_eq!(
            source
                .inflight
                .as_ref()
                .unwrap()
                .as_audio_block()
                .sample_start,
            0
        );
        source.retain_unprojected_tail();
        let FreshCaptureSource {
            input, unprojected, ..
        } = source;
        drop(input);
        assert_eq!(unprojected.len(), 2);
        let first = unprojected[0].as_audio_block();
        let second = unprojected[1].as_audio_block();
        assert_eq!(
            (first.sample_start, first.data),
            (0, &[0.1, 0.2, 0.3, 0.4][..])
        );
        assert_eq!(
            (second.sample_start, second.data),
            (2, &[0.5, 0.6, 0.7, 0.8][..])
        );
    }

    #[test]
    fn projection_unwind_retains_the_original_input_and_does_not_retry_it() {
        let mut source = synthetic_source();
        source.input.synthetic_push(&[0.1, 0.2], None);
        source.input.synthetic_push(&[0.3, 0.4], None);
        let error = source
            .project_next_using(|_, _, _| panic!("synthetic projection failure"))
            .err()
            .unwrap();
        assert!(error.contains("raw block retained"));
        assert!(source.project_next().is_err());
        source.retain_unprojected_tail();
        assert_eq!(source.unprojected.len(), 2);
        assert_eq!(source.unprojected[0].as_audio_block().sample_start, 0);
        assert_eq!(source.unprojected[1].as_audio_block().sample_start, 1);
    }

    #[test]
    fn unwind_after_window_cursor_reaches_target_still_exposes_raw() {
        let mut source = synthetic_source();
        source.input.synthetic_push(&[0.1, 0.2], None);
        let _ = source.project_next_using(|window, _, _| {
            window.next_frame = window.target_frames;
            panic!("synthetic panic after advancing cursor");
        });
        assert!(source.project_next().is_err());
        source.retain_unprojected_tail();
        assert_eq!(source.unprojected.len(), 1);
        assert_eq!(source.unprojected[0].as_audio_block().sample_start, 0);
    }
}
