//! Project time/frequency views from bounded reads and transform work.

use std::collections::BTreeMap;
use std::io::{Read, Seek};
use std::ops::Range;

use serde::Serialize;

use crate::dsp::DspEngine;
use crate::playback_wav::WavStream;

use super::{
    check_cancelled, AnalysisError, TimeFrequencySeries, MAX_FFT_SIZE, STFT_FREQUENCY_BINS,
    STFT_TIME_BINS,
};

const DISPLAY_CELLS: usize = 64 * 1024;
const DECODED_SAMPLES: u64 = 64 * 1024 * 1024;
const FFT_WORK: u64 = 64 * 1024 * 1024;
const WINDOWS: u64 = 2048;
const READ_SAMPLES: usize = 8192;

#[derive(Debug, Clone, Serialize)]
pub struct ImportedOverview {
    pub wav_channel: u16,
    pub sampled: bool,
    pub stft: TimeFrequencySeries,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct OverviewLane {
    pub wav_channel: u16,
    pub size: usize,
    pub hop: usize,
    pub gain: f64,
    pub color_scale_db: Option<[f64; 2]>,
}

struct Plan<'a> {
    first_frame: u64,
    projection: Projection,
    size: usize,
    hop: u64,
    native_windows: u64,
    windows: u64,
    last_start: u64,
    decode_cost: u64,
    fft_cost: u64,
    lanes: Vec<&'a OverviewLane>,
}

#[derive(Clone, Copy)]
enum Projection {
    WholeFile,
    Selected,
}

impl Projection {
    fn capacity_error(self) -> AnalysisError {
        AnalysisError::Unavailable(match self {
            Self::WholeFile => "全文件时频概览超出处理容量",
            Self::Selected => "分析区间的时频图超出处理容量",
        })
    }
}

impl<'a> Plan<'a> {
    fn new(
        size: usize,
        hop: usize,
        window: &Range<u64>,
        channels: u16,
        lanes: Vec<&'a OverviewLane>,
        projection: Projection,
    ) -> Self {
        let last_start = window.end - window.start - size as u64;
        let hop = hop as u64;
        let native_windows = 1 + last_start / hop;
        // An overview can show the last complete FFT at EOF. An analysis
        // window uses only the centers on its own configured hop grid.
        let tail = matches!(projection, Projection::WholeFile) && last_start % hop != 0;
        let windows = native_windows + u64::from(tail);
        Self {
            first_frame: window.start,
            projection,
            size,
            hop,
            native_windows,
            windows,
            last_start,
            decode_cost: size as u64 * u64::from(channels),
            fft_cost: size as u64 * u64::from(size.ilog2() + 1) * lanes.len() as u64,
            lanes,
        }
    }

    fn minimum(&self) -> u64 {
        self.windows.min(2)
    }

    fn start(&self, index: u64, count: u64) -> u64 {
        let hop_index = if count > 1 {
            (u128::from(index) * u128::from(self.windows - 1) / u128::from(count - 1)) as u64
        } else {
            0
        };
        if hop_index < self.native_windows {
            hop_index * self.hop
        } else {
            self.last_start
        }
    }
}

pub(super) fn compute(
    wav: &mut WavStream<impl Read + Seek>,
    lanes: &[OverviewLane],
    cancelled: &impl Fn() -> bool,
) -> Result<Vec<ImportedOverview>, AnalysisError> {
    let window = 0..wav.info().frames;
    compute_projection(
        wav,
        window,
        lanes,
        Projection::WholeFile,
        STFT_TIME_BINS,
        cancelled,
    )
}

/// Sparse plotting of a selected interval. The primary WAV cursor remains
/// available if the optional chart encounters an unreadable sample.
pub(super) fn compute_in_window(
    wav: &mut WavStream<impl Read + Seek>,
    window: Range<u64>,
    lanes: &[OverviewLane],
    time_bins: usize,
    cancelled: &impl Fn() -> bool,
) -> Result<Vec<ImportedOverview>, AnalysisError> {
    check_cancelled(cancelled)?;
    if lanes.is_empty() {
        return Ok(Vec::new());
    }
    wav.with_prefix_cursor(|wav| {
        compute_projection(
            wav,
            window,
            lanes,
            Projection::Selected,
            time_bins,
            cancelled,
        )
    })?
}

fn compute_projection(
    wav: &mut WavStream<impl Read + Seek>,
    window: Range<u64>,
    lanes: &[OverviewLane],
    projection: Projection,
    time_bins: usize,
    cancelled: &impl Fn() -> bool,
) -> Result<Vec<ImportedOverview>, AnalysisError> {
    check_cancelled(cancelled)?;
    if lanes.is_empty() {
        return Ok(Vec::new());
    }
    let info = wav.info();
    if window.is_empty() || window.end > info.frames {
        return Err(AnalysisError::Unavailable("时频图的分析区间超出 WAV 范围"));
    }
    if lanes.len() > usize::from(info.channels) {
        return Err(AnalysisError::Unavailable("时频图的通道数量无效"));
    }
    let frames = window.end - window.start;
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for lane in lanes {
        if !(1..=MAX_FFT_SIZE).contains(&lane.size)
            || !(1..=lane.size).contains(&lane.hop)
            || lane.wav_channel >= info.channels
            || !lane.gain.is_finite()
        {
            return Err(AnalysisError::Unavailable("时频图的通道、窗长或增益无效"));
        }
        if lane.size as u64 > frames {
            continue;
        }
        groups.entry((lane.size, lane.hop)).or_default().push(lane);
    }
    let plans: Vec<_> = groups
        .into_iter()
        .map(|((size, hop), lanes)| Plan::new(size, hop, &window, info.channels, lanes, projection))
        .collect();
    let lane_count = plans.iter().map(|plan| plan.lanes.len()).sum::<usize>();
    if lane_count == 0 {
        return Ok(Vec::new());
    }
    let minimum_decode = plans
        .iter()
        .map(|plan| plan.minimum() * plan.decode_cost)
        .sum();
    let minimum_fft = plans
        .iter()
        .map(|plan| plan.minimum() * plan.fft_cost)
        .sum();
    let minimum_windows = plans.iter().map(Plan::minimum).sum();
    let (Some(mut decode), Some(mut fft), Some(mut seeks)) = (
        DECODED_SAMPLES.checked_sub(minimum_decode),
        FFT_WORK.checked_sub(minimum_fft),
        WINDOWS.checked_sub(minimum_windows),
    ) else {
        return Err(projection.capacity_error());
    };

    let cells_per_lane = DISPLAY_CELLS / lane_count;
    let mut dsp = DspEngine::new();
    let mut result = Vec::with_capacity(lane_count);
    for (index, plan) in plans.iter().enumerate() {
        check_cancelled(cancelled)?;
        let remaining_groups = (plans.len() - index) as u64;
        let extra = (decode / remaining_groups / plan.decode_cost)
            .min(fft / remaining_groups / plan.fft_cost)
            .min(seeks / remaining_groups)
            .min(plan.windows - plan.minimum());
        let count = plan.minimum() + extra;
        decode -= extra * plan.decode_cost;
        fft -= extra * plan.fft_cost;
        seeks -= extra;
        let columns = time_bins.min(cells_per_lane.isqrt()).min(count as usize);
        result.extend(project_group(
            wav,
            plan,
            count,
            columns,
            cells_per_lane / columns,
            &mut dsp,
            cancelled,
        )?);
    }
    result.sort_unstable_by_key(|lane| lane.wav_channel);
    check_cancelled(cancelled)?;
    Ok(result)
}

fn project_group(
    wav: &mut WavStream<impl Read + Seek>,
    plan: &Plan<'_>,
    count: u64,
    columns: usize,
    frequency_budget: usize,
    dsp: &mut DspEngine,
    cancelled: &impl Fn() -> bool,
) -> Result<Vec<ImportedOverview>, AnalysisError> {
    let info = wav.info();
    let rate = f64::from(info.sample_rate);
    let origin = plan.first_frame as f64 / rate;
    let source_channels = usize::from(info.channels);
    let frequencies = plan.size / 2 + 1;
    let rows = STFT_FREQUENCY_BINS.min(frequency_budget).min(frequencies);
    let frequency_step = rate / plan.size as f64;
    let frequency_axis: Vec<_> = (0..rows)
        .map(|row| {
            let first = (row * frequencies).div_ceil(rows);
            let last = ((row + 1) * frequencies).div_ceil(rows) - 1;
            (first + last) as f64 * 0.5 * frequency_step
        })
        .collect();
    let count_usize = count as usize;
    let time_axis: Vec<_> = (0..columns)
        .map(|column| {
            let first = (column * count_usize).div_ceil(columns) as u64;
            let last = (((column + 1) * count_usize).div_ceil(columns) - 1) as u64;
            let start = match plan.projection {
                Projection::WholeFile => {
                    plan.start(first, count) as f64 * 0.5 + plan.start(last, count) as f64 * 0.5
                }
                Projection::Selected => {
                    let representative = if column == 0 {
                        first
                    } else if column + 1 == columns {
                        last
                    } else {
                        first + (last - first) / 2
                    };
                    plan.start(representative, count) as f64
                }
            };
            origin + (start + plan.size as f64 / 2.0) / rate
        })
        .collect();
    let mut projections: Vec<_> = plan
        .lanes
        .iter()
        .map(|lane| ImportedOverview {
            wav_channel: lane.wav_channel,
            sampled: plan.windows > count,
            stft: TimeFrequencySeries {
                times_sec: time_axis.clone(),
                frequencies_hz: frequency_axis.clone(),
                levels_db: vec![vec![None; columns]; rows],
                color_scale_db: lane.color_scale_db,
            },
        })
        .collect();

    let mut fft = dsp.stft_window(plan.size);
    let mut input = vec![vec![0.0; plan.size]; plan.lanes.len()];
    let mut read = vec![0.0; (READ_SAMPLES / source_channels).max(1) * source_channels];
    let mut previous = None;
    for index in 0..count {
        check_cancelled(cancelled)?;
        let start = plan.first_frame + plan.start(index, count);
        read_window(wav, plan, start, previous, &mut input, &mut read, cancelled)?;
        previous = Some(start);
        let column = index as usize * columns / count_usize;
        for (samples, projection) in input.iter().zip(&mut projections) {
            check_cancelled(cancelled)?;
            for (bin, level) in fft.levels(samples).enumerate() {
                if level.is_finite() {
                    let row = bin * rows / frequencies;
                    let cell = &mut projection.stft.levels_db[row][column];
                    *cell = Some(cell.map_or(level, |peak| peak.max(level)));
                }
            }
        }
    }
    Ok(projections)
}

fn read_window(
    wav: &mut WavStream<impl Read + Seek>,
    plan: &Plan<'_>,
    start: u64,
    previous: Option<u64>,
    input: &mut [Vec<f64>],
    read: &mut [f64],
    cancelled: &impl Fn() -> bool,
) -> Result<(), AnalysisError> {
    let source_channels = usize::from(wav.info().channels);
    let kept = previous.map_or(0, |previous| {
        plan.size
            .saturating_sub(usize::try_from(start - previous).unwrap_or(usize::MAX))
    });
    if kept > 0 {
        for channel in input.iter_mut() {
            channel.copy_within(plan.size - kept.., 0);
        }
    }
    let mut filled = kept;
    if wav.frames_read() != start + filled as u64 {
        wav.seek_frame(start + filled as u64)?;
    }
    while filled < plan.size {
        check_cancelled(cancelled)?;
        let frames = (plan.size - filled).min(read.len() / source_channels);
        let read_frames = wav.read_frames(&mut read[..frames * source_channels])?;
        if read_frames == 0 {
            return Err(AnalysisError::Unavailable(match plan.projection {
                Projection::WholeFile => "WAV 在全文件时频概览内提前结束",
                Projection::Selected => "WAV 在分析区间的时频视图内提前结束",
            }));
        }
        for (channel, lane) in input.iter_mut().zip(&plan.lanes) {
            for (index, frame) in read[..read_frames * source_channels]
                .chunks_exact(source_channels)
                .enumerate()
            {
                let sample = frame[usize::from(lane.wav_channel)] * lane.gain;
                if !sample.is_finite() {
                    return Err(AnalysisError::Unavailable(match plan.projection {
                        Projection::WholeFile => "全文件时频概览的校准样本无效",
                        Projection::Selected => "分析区间时频图的校准样本无效",
                    }));
                }
                channel[filled + index] = sample;
            }
        }
        filled += read_frames;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, io::Cursor};

    fn wav_for(samples: &[i16]) -> WavStream<Cursor<Vec<u8>>> {
        let data_size = samples.len() as u32 * 2;
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&(36 + data_size).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1_u16.to_le_bytes()); // mono
        wav.extend_from_slice(&8_000_u32.to_le_bytes());
        wav.extend_from_slice(&16_000_u32.to_le_bytes());
        wav.extend_from_slice(&2_u16.to_le_bytes());
        wav.extend_from_slice(&16_u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_size.to_le_bytes());
        for &sample in samples {
            wav.extend_from_slice(&sample.to_le_bytes());
        }
        WavStream::open(Cursor::new(wav)).unwrap()
    }

    #[test]
    fn selected_projection_respects_absolute_offset_and_excludes_the_unaligned_tail() {
        let mut samples = [0_i16; 64];
        samples[6] = 30_000;
        samples[8] = 64;
        samples[14] = 128;
        samples[21] = 512;
        samples[27] = 30_000; // In the selection, but past its last regular window.
        samples[29] = 30_000;
        let mut wav = wav_for(&samples);
        wav.seek_frame(2).unwrap();
        let lanes = [OverviewLane {
            wav_channel: 0,
            size: 8,
            hop: 5,
            gain: 2.0,
            color_scale_db: Some([-100.0, -8.0]),
        }];
        let selected = compute_in_window(&mut wav, 7..29, &lanes, STFT_TIME_BINS, &|| false)
            .unwrap()
            .pop()
            .unwrap();
        let input: Vec<_> = samples[7..29]
            .iter()
            .map(|&sample| f64::from(sample) / 16_384.0)
            .collect();
        let expected = DspEngine::new()
            .stft_cancellable(&input, 8_000.0, 8, 0.375, &|| false)
            .unwrap();
        assert!(!selected.sampled);
        assert_eq!(selected.stft.color_scale_db, Some([-100.0, -8.0]));
        assert_eq!(selected.stft.frequencies_hz, expected.frequencies);
        assert_eq!(
            selected.stft.times_sec,
            expected
                .times
                .iter()
                .map(|time| 7.0 / 8_000.0 + time)
                .collect::<Vec<_>>()
        );
        assert_eq!(selected.stft.times_sec.len(), 3);
        for (projected, original) in selected.stft.levels_db.iter().zip(&expected.levels_db) {
            assert_eq!(
                *projected,
                original.iter().copied().map(Some).collect::<Vec<_>>()
            );
        }
        assert_eq!(wav.frames_read(), 2);
    }

    #[test]
    fn sampled_selection_keeps_native_centers_and_restores_cursor_on_cancellation() {
        let mut wav = wav_for(&vec![7; 6_500]);
        wav.seek_frame(12).unwrap();
        let lanes = [OverviewLane {
            wav_channel: 0,
            size: 16,
            hop: 2,
            gain: 1.0,
            color_scale_db: None,
        }];
        let selection = 17..6_018;
        let selected =
            compute_in_window(&mut wav, selection.clone(), &lanes, STFT_TIME_BINS, &|| {
                false
            })
            .unwrap()
            .pop()
            .unwrap();
        assert!(selected.sampled);
        assert!(selected.stft.times_sec.len() <= STFT_TIME_BINS);
        let origin = selection.start as f64 / 8_000.0;
        assert_eq!(selected.stft.times_sec[0], origin + 8.0 / 8_000.0);
        assert_eq!(
            selected.stft.times_sec.last().copied(),
            Some(origin + (5_984.0 + 8.0) / 8_000.0)
        );
        for time in selected.stft.times_sec {
            let index = ((time - origin) * 8_000.0 - 8.0) / 2.0;
            assert!((index - index.round()).abs() < 1e-9);
        }
        let checks = Cell::new(0);
        assert!(matches!(
            compute_in_window(&mut wav, selection, &lanes, STFT_TIME_BINS, &|| {
                checks.set(checks.get() + 1);
                checks.get() >= 10
            }),
            Err(AnalysisError::Cancelled)
        ));
        assert_eq!(wav.frames_read(), 12);
    }
}
