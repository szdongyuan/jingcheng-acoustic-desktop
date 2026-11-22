//! The active STFT health score uses raw STFT frame centers and a full
//! calibrated loudness trace. FFT magnitudes are not part of the score.

use std::{collections::VecDeque, ops::Range};

use serde::Serialize;
use serde_json::Value;

use crate::dsp::stft_hop;
use crate::loudness::LOUDNESS_TRACE_RATE;

use super::{
    check_cancelled, stft_parameters, value_number, AnalysisError, ChannelContext, MAX_FFT_SIZE,
};

const CHANGE_WINDOW_SECONDS: f64 = 0.15;
const TRACE_PERIOD_SECONDS: f64 = 1.0 / LOUDNESS_TRACE_RATE as f64;
const TRACE_TOLERANCE_SECONDS: f64 = 1e-9;
const MAX_SIDE_OBSERVATIONS: usize =
    (CHANGE_WINDOW_SECONDS * LOUDNESS_TRACE_RATE as f64) as usize + 2;
const MAX_TRACE_OBSERVATIONS: usize = 3_600 * LOUDNESS_TRACE_RATE as usize + 1;
const CHECK_INTERVAL: usize = 128;
const PLOT_POINTS: usize = 512;
// The analysis window can be long even when the configured hop keeps this
// work small. Bound the number of scored centers independently of PCM length.
const MAX_SCORE_CENTERS: usize = 2_000_000;
const ARCHIVE_RING_POINTS: usize = 64;
const ARCHIVE_RETENTION_SECONDS: f64 =
    2.0 * CHANGE_WINDOW_SECONDS + 2.0 * TRACE_PERIOD_SECONDS + TRACE_TOLERANCE_SECONDS;
const ARCHIVE_TRACE_UNAVAILABLE: &str = "历史 STFT 评分缺少完整有效的响度时序";

#[derive(Debug, Serialize)]
pub struct ScoreTrace {
    pub times_sec: Vec<f64>,
    pub scores: Vec<f64>,
    pub summary_score: f64,
    pub summary_mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub percentile: Option<f64>,
}

#[derive(Clone, Copy)]
pub(super) enum SummaryPolicy {
    Configured,
    HistoricalMinimum,
}

#[derive(Clone, Copy)]
enum Summary {
    Min,
    Mean,
    Percentile(f64),
}

struct Settings {
    summary: Summary,
    loudness_reference: f64,
    change_reference: f64,
}

impl Settings {
    fn parse(settings: Option<&Value>, policy: SummaryPolicy) -> Option<Self> {
        let historical = matches!(policy, SummaryPolicy::HistoricalMinimum);
        let field = |name| settings.and_then(|settings| settings.get(name));
        match field("stft_score_enabled") {
            Some(Value::Bool(false)) => return None,
            None | Some(Value::Null | Value::Bool(true)) => {}
            _ if historical => {}
            _ => return None,
        }
        let positive = |key, default, maximum| match field(key) {
            None | Some(Value::Null) => Some(default),
            Some(value) => value_number(Some(value))
                .filter(|&value| value > 0.0 && value <= maximum)
                .or(historical.then_some(default)),
        };
        let summary = if historical {
            Summary::Min
        } else {
            match field("stft_score_summary_mode") {
                Some(Value::String(mode)) if mode == "min" => Summary::Min,
                Some(Value::String(mode)) if mode == "mean" => Summary::Mean,
                None | Some(Value::Null) => {
                    Summary::Percentile(positive("stft_score_percentile", 10.0, 100.0)?)
                }
                Some(Value::String(mode)) if mode == "percentile" => {
                    Summary::Percentile(positive("stft_score_percentile", 10.0, 100.0)?)
                }
                _ => return None,
            }
        };
        Some(Self {
            summary,
            loudness_reference: positive("stft_score_loudness_reference_sone", 10.0, f64::MAX)?,
            change_reference: positive("stft_score_modulation_reference", 0.20, f64::MAX)?,
        })
    }
}

pub(super) struct Plan {
    grid: FrameGrid,
    settings: Settings,
    plot_points: usize,
}

impl Plan {
    pub(super) fn new(
        context: &ChannelContext<'_>,
        window: Range<u64>,
        policy: SummaryPolicy,
    ) -> Option<Self> {
        let settings = Settings::parse(context.settings, policy)?;
        let (size, overlap) = stft_parameters(context.settings)?;
        let grid = FrameGrid::new(window, context.sample_rate, size, overlap)?;
        if grid.count > MAX_SCORE_CENTERS {
            return None;
        }
        let plot_points = match policy {
            SummaryPolicy::Configured => (PLOT_POINTS / context.plot_reduction).max(1),
            SummaryPolicy::HistoricalMinimum => 0,
        };
        Some(Self {
            grid,
            settings,
            plot_points,
        })
    }

    pub(super) fn compute(
        self,
        loudness: &[(f64, f64)],
        cancelled: &impl Fn() -> bool,
    ) -> Result<Option<ScoreTrace>, AnalysisError> {
        compute(
            self.grid.centers(),
            loudness,
            self.settings,
            self.plot_points,
            cancelled,
        )
    }
}

/// Run the same no-padding center grid used by the original SciPy STFT and
/// Rust's spectrogram. The legacy scorer requires at least one full FFT
/// window, even though a spectrogram can shrink its window for shorter input.
struct FrameGrid {
    origin: f64,
    rate: f64,
    size: usize,
    hop: usize,
    count: usize,
}

impl FrameGrid {
    fn new(window: Range<u64>, sample_rate: u32, size: usize, overlap: f64) -> Option<Self> {
        if sample_rate == 0 || !(1..=MAX_FFT_SIZE).contains(&size) || !(0.0..1.0).contains(&overlap)
        {
            return None;
        }
        let frames = usize::try_from(window.end.checked_sub(window.start)?).ok()?;
        if frames < size {
            return None;
        }
        let rate = f64::from(sample_rate);
        let hop = stft_hop(size, overlap);
        Some(Self {
            origin: window.start as f64 / rate,
            rate,
            size,
            hop,
            count: (frames - size) / hop + 1,
        })
    }

    fn center(&self, index: usize) -> f64 {
        self.origin + ((index * self.hop) as f64 + self.size as f64 / 2.0) / self.rate
    }

    fn centers(&self) -> impl ExactSizeIterator<Item = f64> + '_ {
        (0..self.count).map(|index| self.center(index))
    }
}

/// Historical reports reduce every center to one minimum. A center can be
/// scored once the next observation is past its right side window. Keep both
/// side windows and the neighboring samples used for interpolation.
pub(super) struct ArchiveMinimum {
    grid: FrameGrid,
    settings: Settings,
    samples: VecDeque<(f64, f64)>,
    first_time: Option<f64>,
    next_center: usize,
    previous_center: f64,
    minimum: f64,
    invalid: bool,
}

impl ArchiveMinimum {
    pub(super) fn new(
        context: &ChannelContext<'_>,
        window: Range<u64>,
    ) -> Result<Option<Self>, &'static str> {
        let Some(settings) = Settings::parse(context.settings, SummaryPolicy::HistoricalMinimum)
        else {
            return Ok(None); // This metric was explicitly disabled.
        };
        let (size, overlap) =
            stft_parameters(context.settings).ok_or("历史 STFT 点数或重叠设置无效")?;
        let grid = FrameGrid::new(window, context.sample_rate, size, overlap)
            .ok_or("历史分析范围内没有完整的 STFT 窗口")?;
        if grid.count > MAX_SCORE_CENTERS {
            return Err("历史 STFT 评分超过 200 万个窗口中心的计算容量");
        }
        Ok(Some(Self::from_grid(grid, settings)))
    }

    fn from_grid(grid: FrameGrid, settings: Settings) -> Self {
        Self {
            grid,
            settings,
            samples: VecDeque::with_capacity(ARCHIVE_RING_POINTS),
            first_time: None,
            next_center: 0,
            previous_center: f64::NEG_INFINITY,
            minimum: f64::INFINITY,
            invalid: false,
        }
    }

    pub(super) fn observe(
        &mut self,
        time: f64,
        sone: f64,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(), AnalysisError> {
        check_cancelled(cancelled)?;
        if self.invalid {
            return Ok(());
        }
        if !valid_observation(time, sone, self.samples.back().map(|&(time, _)| time))
            || self.samples.len() == ARCHIVE_RING_POINTS
        {
            self.invalid = true;
            return Ok(());
        }
        self.first_time.get_or_insert(time);
        self.samples.push_back((time, sone));
        self.score_ready(time, cancelled)?;
        while self
            .samples
            .front()
            .is_some_and(|&(old, _)| old < time - ARCHIVE_RETENTION_SECONDS)
        {
            self.samples.pop_front();
        }
        Ok(())
    }

    fn score_ready(
        &mut self,
        observed_through: f64,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(), AnalysisError> {
        let Some(first) = self.first_time else {
            return Ok(());
        };
        let trace = self.samples.make_contiguous();
        let last = trace[trace.len() - 1].0;
        let edge = TRACE_PERIOD_SECONDS + TRACE_TOLERANCE_SECONDS;
        let bounds = first - edge..=last + edge;
        let mut cursor = ScoreCursor::default();
        while self.next_center < self.grid.count {
            let center = self.grid.center(self.next_center);
            // Include all samples exactly at the right boundary. Infinity
            // is used at EOF to flush centers at the end of the selection.
            if center + CHANGE_WINDOW_SECONDS >= observed_through {
                break;
            }
            if self.next_center % CHECK_INTERVAL == 0 {
                check_cancelled(cancelled)?;
            }
            if center < 0.0 || !bounds.contains(&center) || center <= self.previous_center {
                self.invalid = true;
                break;
            }
            let Some(score) = cursor.score(trace, center, &self.settings, cancelled)? else {
                self.invalid = true;
                break;
            };
            self.minimum = self.minimum.min(score);
            self.previous_center = center;
            self.next_center += 1;
        }
        Ok(())
    }

    pub(super) fn finish(
        mut self,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(Option<ScoreTrace>, Option<&'static str>), AnalysisError> {
        check_cancelled(cancelled)?;
        if !self.invalid {
            self.score_ready(f64::INFINITY, cancelled)?;
        }
        check_cancelled(cancelled)?;
        if self.invalid || self.next_center != self.grid.count || !self.minimum.is_finite() {
            return Ok((None, Some(ARCHIVE_TRACE_UNAVAILABLE)));
        }
        Ok((
            Some(ScoreTrace {
                times_sec: Vec::new(),
                scores: Vec::new(),
                summary_score: self.minimum,
                summary_mode: "min",
                percentile: None,
            }),
            None,
        ))
    }
}

#[derive(Default)]
struct ScoreCursor {
    at: usize,
    through: usize,
    left: usize,
    end: usize,
    left_span: SideSpan,
    right_span: SideSpan,
}

impl ScoreCursor {
    fn score(
        &mut self,
        loudness: &[(f64, f64)],
        center: f64,
        settings: &Settings,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Option<f64>, AnalysisError> {
        // Both sides include a sample exactly at the center, as in the
        // original percentile masks. Interpolation holds an edge value.
        advance(loudness, &mut self.at, |time| time < center, cancelled)?;
        advance(
            loudness,
            &mut self.through,
            |time| time <= center,
            cancelled,
        )?;
        advance(
            loudness,
            &mut self.left,
            |time| time < center - CHANGE_WINDOW_SECONDS,
            cancelled,
        )?;
        advance(
            loudness,
            &mut self.end,
            |time| time <= center + CHANGE_WINDOW_SECONDS,
            cancelled,
        )?;
        let (Some(before), Some(after)) = (
            self.left_span.measure(loudness, self.left..self.through),
            self.right_span.measure(loudness, self.at..self.end),
        ) else {
            return Ok(None);
        };
        let sone = interpolate(loudness, self.at, center);
        let change = before * 0.5 + after * 0.5;
        let loudness_factor = (sone / settings.loudness_reference).clamp(0.0, 1.0);
        let change_factor = (change / settings.change_reference).clamp(0.0, 1.0);
        let score = 100.0 * (1.0 - loudness_factor * change_factor);
        Ok(score.is_finite().then_some(score))
    }
}

/// Score each exact STFT center with samples from a contiguous 150 Hz sone
/// trace on the same absolute recording axis. The trace covers the analyzed
/// interval only. Chart-decimated or nonfinite inputs are unavailable.
fn compute(
    frame_centers: impl ExactSizeIterator<Item = f64>,
    loudness: &[(f64, f64)],
    settings: Settings,
    plot_points: usize,
    cancelled: &impl Fn() -> bool,
) -> Result<Option<ScoreTrace>, AnalysisError> {
    check_cancelled(cancelled)?;
    let frames = frame_centers.len();
    if !(1..=MAX_SCORE_CENTERS).contains(&frames) || !valid_trace(loudness, cancelled)? {
        return Ok(None);
    }
    // A selected interval may begin or end between canonical observations.
    let edge_tolerance = TRACE_PERIOD_SECONDS + TRACE_TOLERANCE_SECONDS;
    let trace_bounds =
        loudness[0].0 - edge_tolerance..=loudness[loudness.len() - 1].0 + edge_tolerance;
    let mut previous_center = f64::NEG_INFINITY;
    let mut cursor = ScoreCursor::default();
    let mut summary = SummaryValues::new(settings.summary, frames);
    let mut plot = ScorePlot::new(frames, plot_points);
    for (index, center) in frame_centers.enumerate() {
        if index % CHECK_INTERVAL == 0 {
            check_cancelled(cancelled)?;
        }
        if !trace_bounds.contains(&center) || center < 0.0 || center <= previous_center {
            return Ok(None);
        }
        previous_center = center;
        let Some(score) = cursor.score(loudness, center, &settings, cancelled)? else {
            return Ok(None);
        };
        summary.push(score);
        plot.push(index, center, score);
    }
    check_cancelled(cancelled)?;
    let (summary_score, summary_mode, percentile) = summary.finish(frames, cancelled)?;
    Ok(Some(ScoreTrace {
        times_sec: plot.times_sec,
        scores: plot.scores,
        summary_score,
        summary_mode,
        percentile,
    }))
}

fn advance(
    loudness: &[(f64, f64)],
    position: &mut usize,
    before: impl Fn(f64) -> bool,
    cancelled: &impl Fn() -> bool,
) -> Result<(), AnalysisError> {
    while loudness
        .get(*position)
        .is_some_and(|&(time, _)| before(time))
    {
        *position += 1;
        // A sparse configured hop can cross many loudness observations
        // between checks in the center loop.
        if *position % CHECK_INTERVAL == 0 {
            check_cancelled(cancelled)?;
        }
    }
    Ok(())
}

fn valid_trace(trace: &[(f64, f64)], cancelled: &impl Fn() -> bool) -> Result<bool, AnalysisError> {
    if !(1..=MAX_TRACE_OBSERVATIONS).contains(&trace.len()) {
        return Ok(false);
    }
    let mut previous: Option<f64> = None;
    for (index, &(time, sone)) in trace.iter().enumerate() {
        if index % CHECK_INTERVAL == 0 {
            check_cancelled(cancelled)?;
        }
        if !valid_observation(time, sone, previous) {
            return Ok(false);
        }
        previous = Some(time);
    }
    Ok(true)
}

fn valid_observation(time: f64, sone: f64, previous: Option<f64>) -> bool {
    time.is_finite()
        && time >= 0.0
        && sone.is_finite()
        && sone >= 0.0
        && previous.is_none_or(|previous| {
            ((time - previous) - TRACE_PERIOD_SECONDS).abs() <= TRACE_TOLERANCE_SECONDS
        })
}

struct ScorePlot {
    stride: Option<usize>,
    times_sec: Vec<f64>,
    scores: Vec<f64>,
}

impl ScorePlot {
    fn new(frames: usize, limit: usize) -> Self {
        let capacity = frames.min(limit);
        Self {
            stride: (capacity != 0).then(|| frames.div_ceil(capacity)),
            times_sec: Vec::with_capacity(capacity),
            scores: Vec::with_capacity(capacity),
        }
    }

    fn push(&mut self, index: usize, center: f64, score: f64) {
        let Some(stride) = self.stride else { return };
        if index % stride == 0 {
            self.times_sec.push(center);
            self.scores.push(score);
        } else if let Some(last) = self.scores.last_mut().filter(|last| score < **last) {
            *last = score;
            // Keep the true native center of the lowest score in each bucket.
            *self.times_sec.last_mut().expect("score has a center") = center;
        }
    }
}

enum SummaryValues {
    Min(f64),
    Mean(f64),
    Percentile(f64, Vec<f64>),
}

impl SummaryValues {
    fn new(mode: Summary, frames: usize) -> Self {
        match mode {
            Summary::Min => Self::Min(100.0),
            Summary::Mean => Self::Mean(0.0),
            Summary::Percentile(percentile) => {
                Self::Percentile(percentile, Vec::with_capacity(frames))
            }
        }
    }

    fn push(&mut self, score: f64) {
        match self {
            Self::Min(value) => *value = value.min(score),
            Self::Mean(sum) => *sum += score,
            Self::Percentile(_, values) => values.push(score),
        }
    }

    fn finish(
        self,
        frames: usize,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(f64, &'static str, Option<f64>), AnalysisError> {
        match self {
            Self::Min(value) => Ok((value, "min", None)),
            Self::Mean(sum) => Ok((sum / frames as f64, "mean", None)),
            Self::Percentile(percentile, mut values) => {
                let rank = percentile / 100.0 * (frames - 1) as f64;
                let lower = score_at_rank(&mut values, rank.floor() as usize, cancelled)?;
                let fraction = rank.fract();
                let value = if fraction == 0.0 {
                    lower
                } else {
                    let upper = score_at_rank(&mut values, rank.ceil() as usize, cancelled)?;
                    lower + (upper - lower) * fraction
                };
                Ok((value, "percentile", Some(percentile)))
            }
        }
    }
}

/// For nonnegative finite scores, f64 bits sort in numeric order. Selecting
/// one byte at a time bounds the work and lets long percentile jobs yield.
fn score_at_rank(
    mut values: &mut [f64],
    mut rank: usize,
    cancelled: &impl Fn() -> bool,
) -> Result<f64, AnalysisError> {
    for shift in (0..64).step_by(8).rev() {
        let digit = |score: f64| ((score.to_bits() >> shift) & 255) as usize;
        let mut counts = [0usize; 256];
        for chunk in values.chunks(2048) {
            check_cancelled(cancelled)?;
            for &value in chunk {
                counts[digit(value)] += 1;
            }
        }
        let bucket = counts
            .iter()
            .position(|&count| {
                if rank < count {
                    true
                } else {
                    rank -= count;
                    false
                }
            })
            .expect("rank is inside the score population");
        if counts[bucket] != values.len() {
            let mut kept = 0;
            for index in 0..values.len() {
                if index % 2048 == 0 {
                    check_cancelled(cancelled)?;
                }
                if digit(values[index]) == bucket {
                    values.swap(kept, index);
                    kept += 1;
                }
            }
            values = &mut values[..kept];
        }
        if values.len() == 1 {
            break;
        }
    }
    check_cancelled(cancelled)?;
    Ok(values[0])
}

fn interpolate(trace: &[(f64, f64)], at: usize, center: f64) -> f64 {
    if at == 0 {
        return trace[0].1;
    }
    let (before, low) = trace[at - 1];
    let Some(&(after, high)) = trace.get(at) else {
        return low;
    };
    if center == after {
        return high;
    }
    low + (high - low) * ((center - before) / (after - before))
}

#[derive(Default)]
struct SideSpan {
    range: Range<usize>,
    span: f64,
}

impl SideSpan {
    fn measure(&mut self, trace: &[(f64, f64)], range: Range<usize>) -> Option<f64> {
        if self.range == range {
            return Some(self.span);
        }
        // Many adjacent STFT frames see the same 150 Hz observations. Sort
        // only on a changed interval and use a small, fixed scratch buffer.
        let mut scratch = [0.0; MAX_SIDE_OBSERVATIONS];
        let values = scratch.get_mut(..range.len())?;
        for (out, &(_, sone)) in values.iter_mut().zip(&trace[range.clone()]) {
            *out = sone;
        }
        self.range = range;
        self.span = if values.len() < 2 {
            0.0
        } else {
            values.sort_unstable_by(f64::total_cmp);
            linear_percentile(values, 0.9) - linear_percentile(values, 0.1)
        };
        Some(self.span)
    }
}

fn linear_percentile(sorted: &[f64], fraction: f64) -> f64 {
    let rank = fraction * (sorted.len() - 1) as f64;
    let low = rank.floor() as usize;
    let high = rank.ceil() as usize;
    sorted[low] + (sorted[high] - sorted[low]) * (rank - low as f64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record_analysis::ChannelRole;
    use serde_json::json;
    use std::cell::Cell;

    const FORMER_PCM_LIMIT: usize = 2_000_000;

    fn near(actual: f64, expected: f64) {
        assert!((actual - expected).abs() < 1e-9, "{actual} != {expected}");
    }

    fn configured(settings: Option<&Value>) -> Settings {
        Settings::parse(settings, SummaryPolicy::Configured).unwrap()
    }

    fn archive_context(sample_rate: u32, settings: Option<&Value>) -> ChannelContext<'_> {
        ChannelContext {
            index: 0,
            sample_rate,
            role: ChannelRole::Sound,
            settings,
            sensitivity: Some(1.0),
            warn_missing_calibration: true,
            plot_reduction: 1,
        }
    }

    #[test]
    fn frame_centers_match_full_scipy_windows_and_keep_odd_half_frames() {
        let grid = FrameGrid::new(10..27, 2_000, 5, 0.4).unwrap();
        let actual = grid.centers();
        let expected = [12.5, 15.5, 18.5, 21.5, 24.5];
        assert_eq!(actual.len(), expected.len());
        for (actual, expected) in actual.zip(expected) {
            near(actual, expected / 2_000.0);
        }
        assert!(FrameGrid::new(10..14, 2_000, 5, 0.4).is_none());
        assert!(FrameGrid::new(10..27, 2_000, 5, 1.0).is_none());
        assert!(FrameGrid::new(10..27, 0, 5, 0.4).is_none());
    }

    #[test]
    fn legacy_frame_scores_have_exact_configured_and_historical_summaries() {
        // Python compute_stft_score_payload with a native 1180-sample, 2 kHz
        // tone and this supplied 150 Hz trace. The fixture retains the legacy
        // absolute origin (137/2000 s) and tests both active reference knobs.
        let origin = 137.0 / 2_000.0;
        let grid = FrameGrid::new(137..1317, 2_000, 400, 0.625).unwrap();
        let trace: Vec<_> = (0..89)
            .map(|index| {
                (
                    origin + index as f64 * TRACE_PERIOD_SECONDS,
                    0.7 + (index % 11) as f64 * 0.034 + 0.2 * ((index / 9) % 3) as f64,
                )
            })
            .collect();
        let expected_times = [0.1685, 0.2435, 0.3185, 0.3935, 0.4685, 0.5435];
        let expected_scores = [
            67.30384,
            65.97783,
            60.22468,
            58.63121,
            69.6776,
            59.16334666666674,
        ];
        for (mode, expected_summary) in [
            ("mean", 63.496417777777786),
            ("percentile", 68.49072),
            ("min", 58.63121),
        ] {
            let config = json!({
                "stft_score_summary_mode":mode,
                "stft_score_percentile":90,
                "stft_score_loudness_reference_sone":2.0,
                "stft_score_modulation_reference":0.75,
            });
            let score = compute(
                grid.centers(),
                &trace,
                configured(Some(&config)),
                512,
                &|| false,
            )
            .unwrap()
            .unwrap();
            assert_eq!(score.times_sec.len(), expected_times.len());
            for ((&time, &value), (&expected_time, &expected_value)) in score
                .times_sec
                .iter()
                .zip(&score.scores)
                .zip(expected_times.iter().zip(&expected_scores))
            {
                near(time, expected_time);
                near(value, expected_value);
            }
            assert_eq!(score.summary_mode, mode);
            assert_eq!(score.percentile, (mode == "percentile").then_some(90.0));
            near(score.summary_score, expected_summary);
            let historical =
                Settings::parse(Some(&config), SummaryPolicy::HistoricalMinimum).unwrap();
            let archived = compute(grid.centers(), &trace, historical, 0, &|| false)
                .unwrap()
                .unwrap();
            assert!(archived.scores.is_empty());
            near(archived.summary_score, 58.63121);

            let references =
                Settings::parse(Some(&config), SummaryPolicy::HistoricalMinimum).unwrap();
            let mut streamed = ArchiveMinimum::from_grid(
                FrameGrid::new(137..1317, 2_000, 400, 0.625).unwrap(),
                references,
            );
            for &(time, sone) in &trace {
                streamed.observe(time, sone, &|| false).unwrap();
            }
            let (observed, issue) = streamed.finish(&|| false).unwrap();
            assert!(issue.is_none());
            assert_eq!(observed.unwrap().summary_score, archived.summary_score);
        }
    }

    #[test]
    fn archived_overlap_stream_agrees_with_batch_at_edges_and_sparse_centers() {
        for (rate, frames, size, overlap) in [
            (44_100_u32, 6183..8428, 17, 0.875),
            (2_000, 137..5237, 825, 0.0),
            (48_000, 382..52427, 98, 0.5),
        ] {
            let frame_to_tick =
                |frame: u64| (frame * u64::from(LOUDNESS_TRACE_RATE)).div_ceil(u64::from(rate));
            let trace: Vec<_> = (frame_to_tick(frames.start)..frame_to_tick(frames.end))
                .map(|tick| {
                    (
                        tick as f64 * TRACE_PERIOD_SECONDS,
                        ((tick * 29 + tick / 8) % 107) as f64 * 0.021,
                    )
                })
                .collect();
            let batch = compute(
                FrameGrid::new(frames.clone(), rate, size, overlap)
                    .unwrap()
                    .centers(),
                &trace,
                Settings::parse(None, SummaryPolicy::HistoricalMinimum).unwrap(),
                0,
                &|| false,
            )
            .unwrap()
            .unwrap();
            let mut streamed = ArchiveMinimum::from_grid(
                FrameGrid::new(frames, rate, size, overlap).unwrap(),
                Settings::parse(None, SummaryPolicy::HistoricalMinimum).unwrap(),
            );
            for (time, sone) in trace {
                streamed.observe(time, sone, &|| false).unwrap();
            }
            let (result, issue) = streamed.finish(&|| false).unwrap();
            assert!(issue.is_none());
            let result = result.unwrap();
            assert_eq!(result.summary_score, batch.summary_score);
            assert_eq!(result.summary_mode, "min");
            assert!(result.scores.is_empty() && result.times_sec.is_empty());
        }
    }

    #[test]
    fn archived_minimum_keeps_small_ring_beyond_pcm_budget_and_includes_late_changes() {
        let frames = 0..48_000 * 45;
        assert!(frames.end > FORMER_PCM_LIMIT as u64);
        let settings =
            json!({"stft_nfft":1024,"stft_overlap":0.5,"stft_score_summary_mode":"mean"});
        let mut streamed = ArchiveMinimum::new(&archive_context(48_000, Some(&settings)), frames)
            .unwrap()
            .unwrap();
        let original_capacity = streamed.samples.capacity();
        for tick in 0..45 * LOUDNESS_TRACE_RATE {
            let sone = if tick <= 43 * LOUDNESS_TRACE_RATE {
                0.0
            } else {
                (tick % 4) as f64 * 3.5
            };
            streamed
                .observe(tick as f64 * TRACE_PERIOD_SECONDS, sone, &|| false)
                .unwrap();
            assert!(streamed.samples.len() <= ARCHIVE_RING_POINTS);
            assert_eq!(streamed.samples.capacity(), original_capacity);
        }
        let (result, issue) = streamed.finish(&|| false).unwrap();
        assert!(issue.is_none());
        assert!(result.unwrap().summary_score < 25.0);
    }

    #[test]
    fn archived_dense_grid_yields_between_observations_after_pcm_budget_is_crossed() {
        let frames = 0..(FORMER_PCM_LIMIT as u64 + 250_000);
        let settings = json!({"stft_nfft":11,"stft_overlap":0.82});
        let mut streamed = ArchiveMinimum::new(&archive_context(48_000, Some(&settings)), frames)
            .unwrap()
            .unwrap();
        let tick = 43 * LOUDNESS_TRACE_RATE;
        for index in 0..tick {
            streamed
                .observe(index as f64 * TRACE_PERIOD_SECONDS, 0.5, &|| false)
                .unwrap();
        }
        let before = streamed.next_center;
        assert!(before * streamed.grid.hop > FORMER_PCM_LIMIT);
        let checks = Cell::new(0);
        let cancelled = || {
            checks.set(checks.get() + 1);
            checks.get() > 1
        };
        assert!(matches!(
            streamed.observe(tick as f64 * TRACE_PERIOD_SECONDS, 0.5, &cancelled),
            Err(AnalysisError::Cancelled)
        ));
        assert!(streamed.next_center < before + CHECK_INTERVAL);
    }

    #[test]
    fn archived_grid_distinguishes_disabled_capacity_and_invalid_sone_sequence() {
        let dense = json!({"stft_nfft":11,"stft_overlap":0.95});
        let too_many = 0..MAX_SCORE_CENTERS as u64 + 1024;
        assert!(
            ArchiveMinimum::new(&archive_context(48_000, Some(&dense)), too_many)
                .err()
                .unwrap()
                .contains("200 万")
        );
        let disabled = json!({"stft_score_enabled":false});
        assert!(
            ArchiveMinimum::new(&archive_context(48_000, Some(&disabled)), 0..1)
                .unwrap()
                .is_none()
        );
        let mut streamed = ArchiveMinimum::new(&archive_context(48_000, None), 0..48_000)
            .unwrap()
            .unwrap();
        streamed.observe(0.0, 1.0, &|| false).unwrap();
        streamed
            .observe(2.0 * TRACE_PERIOD_SECONDS, 1.0, &|| false)
            .unwrap();
        let (result, issue) = streamed.finish(&|| false).unwrap();
        assert!(result.is_none());
        assert_eq!(issue, Some(ARCHIVE_TRACE_UNAVAILABLE));
    }

    #[test]
    fn configured_long_window_summaries_use_native_centers_independently_of_plot_reduction() {
        let frames = 173..(173 + 48_000 * 45);
        assert!(frames.end - frames.start > FORMER_PCM_LIMIT as u64);
        let grid = FrameGrid::new(frames.clone(), 48_000, 1024, 0.875).unwrap();
        let trace: Vec<_> = (1..(45 * LOUDNESS_TRACE_RATE + 1))
            .map(|tick| {
                let sone = if tick < 43 * LOUDNESS_TRACE_RATE {
                    2.0
                } else {
                    (tick % 13) as f64 * 0.81
                };
                (tick as f64 * TRACE_PERIOD_SECONDS, sone)
            })
            .collect();
        let fully_plotted = compute(
            grid.centers(),
            &trace,
            Settings::parse(None, SummaryPolicy::HistoricalMinimum).unwrap(),
            grid.count,
            &|| false,
        )
        .unwrap()
        .unwrap();
        let mean = fully_plotted.scores.iter().sum::<f64>() / grid.count as f64;
        let mut chronological = fully_plotted.scores;
        chronological.sort_unstable_by(f64::total_cmp);
        let percentile = linear_percentile(&chronological, 0.025);
        assert!(fully_plotted.summary_score < 100.0); // The trough is past the old PCM cutoff.
        assert!(percentile > fully_plotted.summary_score && percentile < 100.0);
        for (mode, expected) in [
            ("min", fully_plotted.summary_score),
            ("mean", mean),
            ("percentile", percentile),
        ] {
            let settings = json!({"stft_nfft":1024,"stft_overlap":0.875,
                "stft_score_summary_mode":mode,"stft_score_percentile":2.5});
            let context = archive_context(48_000, Some(&settings));
            let result = Plan::new(&context, frames.clone(), SummaryPolicy::Configured)
                .unwrap()
                .compute(&trace, &|| false)
                .unwrap()
                .unwrap();
            let reduced = Plan::new(
                &ChannelContext {
                    plot_reduction: 16,
                    ..context
                },
                frames.clone(),
                SummaryPolicy::Configured,
            )
            .unwrap()
            .compute(&trace, &|| false)
            .unwrap()
            .unwrap();
            assert_eq!(result.summary_mode, mode);
            assert_eq!(result.summary_score, expected);
            assert_eq!(reduced.summary_score, expected);
            assert!(reduced.scores.len() < result.scores.len());
        }
        let dense = json!({"stft_nfft":8,"stft_overlap":0.875});
        assert!(Plan::new(
            &archive_context(48_000, Some(&dense)),
            frames,
            SummaryPolicy::Configured
        )
        .is_none());
    }

    #[test]
    fn scoring_can_yield_between_sparse_centers_while_advancing_the_trace() {
        let trace: Vec<_> = (0..6_000)
            .map(|tick| (tick as f64 * TRACE_PERIOD_SECONDS, 1.0))
            .collect();
        let checks = Cell::new(0);
        let mut cursor = ScoreCursor::default();
        assert!(matches!(
            cursor.score(&trace, 30.0, &configured(None), &|| {
                checks.set(checks.get() + 1);
                checks.get() >= 2
            }),
            Err(AnalysisError::Cancelled)
        ));
        assert_eq!(cursor.at, 2 * CHECK_INTERVAL);
    }

    #[test]
    fn disabled_and_invalid_input_have_no_score_and_silence_is_valid() {
        let centers = [0.002, 0.012];
        let trace = [
            (TRACE_PERIOD_SECONDS, 0.0),
            (2.0 * TRACE_PERIOD_SECONDS, 0.0),
        ];
        let silent = compute(centers.into_iter(), &trace, configured(None), 512, &|| {
            false
        })
        .unwrap()
        .unwrap();
        assert_eq!(silent.scores, [100.0, 100.0]);
        assert_eq!(silent.summary_score, 100.0);
        assert!(Settings::parse(
            Some(&json!({"stft_score_enabled":false})),
            SummaryPolicy::Configured,
        )
        .is_none());
        assert!(Settings::parse(
            Some(&json!({"stft_score_percentile":0})),
            SummaryPolicy::Configured
        )
        .is_none());
        for invalid in [
            vec![],
            vec![(0.0, 1.0), (0.04, 2.0)],
            vec![(0.006, f64::NAN)],
            vec![(0.006, -1.0)],
            vec![(0.9, 1.0)],
        ] {
            assert!(compute(
                centers.into_iter(),
                &invalid,
                configured(None),
                512,
                &|| false
            )
            .unwrap()
            .is_none());
        }
        assert!(compute(
            [0.01, 0.009].into_iter(),
            &trace,
            configured(None),
            512,
            &|| false
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn archived_invalid_references_keep_legacy_defaults() {
        let centers = [0.1, 0.3];
        let trace: Vec<_> = (0..81)
            .map(|index| {
                (
                    index as f64 * TRACE_PERIOD_SECONDS,
                    (index % 11) as f64 * 0.015 + 0.5,
                )
            })
            .collect();
        let default_settings = Settings::parse(None, SummaryPolicy::HistoricalMinimum).unwrap();
        let default = compute(centers.into_iter(), &trace, default_settings, 512, &|| {
            false
        })
        .unwrap()
        .unwrap();
        let invalid = json!({"stft_score_loudness_reference_sone":-1,"stft_score_modulation_reference":"unknown"});
        assert!(Settings::parse(Some(&invalid), SummaryPolicy::Configured).is_none());
        let legacy = Settings::parse(Some(&invalid), SummaryPolicy::HistoricalMinimum).unwrap();
        let fallback = compute(centers.into_iter(), &trace, legacy, 512, &|| false)
            .unwrap()
            .unwrap();
        assert_eq!(fallback.scores, default.scores);
    }

    #[test]
    fn score_projection_never_changes_the_full_percentile_and_long_work_yields() {
        let grid = FrameGrid::new(120..192_000, 48_000, 256, 0.995).unwrap();
        let trace: Vec<_> = (0..600)
            .map(|index| {
                (
                    index as f64 * TRACE_PERIOD_SECONDS,
                    (index % 23) as f64 * 0.09,
                )
            })
            .collect();
        let full_grid = FrameGrid::new(120..24_000, 48_000, 256, 0.98).unwrap();
        let full = compute(
            full_grid.centers(),
            &trace,
            configured(None),
            full_grid.count,
            &|| false,
        )
        .unwrap()
        .unwrap();
        let sampled = compute(full_grid.centers(), &trace, configured(None), 17, &|| false)
            .unwrap()
            .unwrap();
        assert_eq!(sampled.summary_score, full.summary_score);
        assert!(sampled.scores.len() <= 17);
        for (&time, &score) in sampled.times_sec.iter().zip(&sampled.scores) {
            let index = full
                .times_sec
                .binary_search_by(|value| value.total_cmp(&time))
                .unwrap();
            assert_eq!(score, full.scores[index]);
        }

        let checks = Cell::new(0);
        let cancelled = || {
            checks.set(checks.get() + 1);
            checks.get() > 15
        };
        assert!(matches!(
            compute(grid.centers(), &trace, configured(None), 512, &cancelled),
            Err(AnalysisError::Cancelled)
        ));
        checks.set(0);
        let mut values: Vec<_> = (0..40_000)
            .map(|index| f64::from(index % 1000) * 0.1)
            .collect();
        assert!(matches!(
            score_at_rank(&mut values, 10_001, &cancelled),
            Err(AnalysisError::Cancelled)
        ));
    }
}
