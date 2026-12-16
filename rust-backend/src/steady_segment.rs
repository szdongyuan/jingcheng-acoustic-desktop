//! Four-segment acoustic detection and per-channel configuration.

use std::{fmt, sync::Arc};

use rustfft::{num_complex::Complex64, Fft, FftPlanner};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{dsp::a_weighting, loudness_units::LoudnessUnit};

pub const CONFIG_KEY: &str = "steady_segment_config";
pub const CONFIG_COLUMN: &str = "steady_segment_config_json";
const HOP_SEC: f64 = 0.010;
const CONFIG_FIELDS: &[&str] = &[
    "enabled",
    "duration_sec",
    "start_offset_min_sec",
    "start_offset_max_sec",
    "aggregation_mode",
    "segment3_limits",
    "segment4_limits",
];
const LIMIT_FIELDS: &[&str] = &[
    "spl_lower_enabled",
    "spl_lower_limit",
    "spl_upper_enabled",
    "spl_upper_limit",
    "spl_average_lower_enabled",
    "spl_average_lower_limit",
    "spl_average_upper_enabled",
    "spl_average_upper_limit",
    "loudness_lower_enabled",
    "loudness_lower_limit",
    "loudness_upper_enabled",
    "loudness_upper_limit",
    "loudness_average_lower_enabled",
    "loudness_average_lower_limit",
    "loudness_average_upper_enabled",
    "loudness_average_upper_limit",
];

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AggregationMode {
    #[default]
    MaxOfSegments,
    CombinedAverage,
    SeparateSegments,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SegmentLimitSet {
    pub spl_lower_enabled: bool,
    pub spl_lower_limit: f64,
    pub spl_upper_enabled: bool,
    pub spl_upper_limit: f64,
    pub spl_average_lower_enabled: bool,
    pub spl_average_lower_limit: f64,
    pub spl_average_upper_enabled: bool,
    pub spl_average_upper_limit: f64,
    pub loudness_lower_enabled: bool,
    pub loudness_lower_limit: f64,
    pub loudness_upper_enabled: bool,
    pub loudness_upper_limit: f64,
    pub loudness_average_lower_enabled: bool,
    pub loudness_average_lower_limit: f64,
    pub loudness_average_upper_enabled: bool,
    pub loudness_average_upper_limit: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SteadySegmentConfig {
    pub enabled: bool,
    pub duration_sec: f64,
    pub start_offset_min_sec: f64,
    pub start_offset_max_sec: f64,
    pub aggregation_mode: AggregationMode,
    pub segment3_limits: SegmentLimitSet,
    pub segment4_limits: SegmentLimitSet,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SteadySegmentMode {
    LegacyAbsent,
    ExplicitlyDisabled(SteadySegmentConfig),
    Enabled(SteadySegmentConfig),
}

impl Default for SegmentLimitSet {
    fn default() -> Self {
        Self {
            spl_lower_enabled: false,
            spl_lower_limit: 40.0,
            spl_upper_enabled: false,
            spl_upper_limit: 85.0,
            spl_average_lower_enabled: false,
            spl_average_lower_limit: 40.0,
            spl_average_upper_enabled: false,
            spl_average_upper_limit: 85.0,
            loudness_lower_enabled: false,
            loudness_lower_limit: 0.0,
            loudness_upper_enabled: false,
            loudness_upper_limit: 60.0,
            loudness_average_lower_enabled: false,
            loudness_average_lower_limit: 0.0,
            loudness_average_upper_enabled: false,
            loudness_average_upper_limit: 60.0,
        }
    }
}

impl Default for SteadySegmentConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            duration_sec: 1.2,
            start_offset_min_sec: 0.4,
            start_offset_max_sec: 0.6,
            aggregation_mode: AggregationMode::MaxOfSegments,
            segment3_limits: SegmentLimitSet::default(),
            segment4_limits: SegmentLimitSet::default(),
        }
    }
}

pub fn default_enabled_config() -> Value {
    serde_json::to_value(SteadySegmentConfig::default())
        .expect("serializable steady segment defaults")
}

/// Check object shape before merging a partial settings patch. Value and
/// cross-field validation must then run on the merged configuration.
pub fn validate_config_shape(raw: &Value) -> Result<(), String> {
    let check_keys = |value: &Value, label: &str, allowed: &[&str]| {
        let object = value
            .as_object()
            .ok_or_else(|| format!("{label} must be an object"))?;
        if let Some(unknown) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
            return Err(format!("{label} contains an unknown field: {unknown}"));
        }
        Ok(())
    };
    check_keys(raw, CONFIG_KEY, CONFIG_FIELDS)?;
    for key in ["segment3_limits", "segment4_limits"] {
        if let Some(limits) = raw.get(key) {
            check_keys(limits, key, LIMIT_FIELDS)?;
        }
    }
    Ok(())
}

pub fn parse_and_validate_config(
    raw: &Value,
    loudness_unit: LoudnessUnit,
) -> Result<SteadySegmentConfig, String> {
    validate_config_shape(raw)?;
    let config =
        SteadySegmentConfig::deserialize(raw).map_err(|error| format!("{CONFIG_KEY}: {error}"))?;
    config.validate_geometry()?;
    config
        .segment3_limits
        .validate(loudness_unit)
        .map_err(|error| format!("segment3_limits: {error}"))?;
    config
        .segment4_limits
        .validate(loudness_unit)
        .map_err(|error| format!("segment4_limits: {error}"))?;
    Ok(config)
}

impl SteadySegmentConfig {
    fn validate_geometry(&self) -> Result<(), &'static str> {
        if !(0.2..=10.0).contains(&self.duration_sec) {
            return Err("duration_sec must be within [0.2, 10.0]");
        }
        if !(0.0..=5.0).contains(&self.start_offset_min_sec)
            || !(0.0..=5.0).contains(&self.start_offset_max_sec)
            || self.start_offset_min_sec > self.start_offset_max_sec
        {
            return Err("start offsets must be within [0.0, 5.0] and min must not exceed max");
        }
        Ok(())
    }
}

impl SegmentLimitSet {
    fn validate(&self, unit: LoudnessUnit) -> Result<(), String> {
        for (name, lower_enabled, lower, upper_enabled, upper, loudness) in [
            (
                "spl",
                self.spl_lower_enabled,
                self.spl_lower_limit,
                self.spl_upper_enabled,
                self.spl_upper_limit,
                false,
            ),
            (
                "spl_average",
                self.spl_average_lower_enabled,
                self.spl_average_lower_limit,
                self.spl_average_upper_enabled,
                self.spl_average_upper_limit,
                false,
            ),
            (
                "loudness",
                self.loudness_lower_enabled,
                self.loudness_lower_limit,
                self.loudness_upper_enabled,
                self.loudness_upper_limit,
                true,
            ),
            (
                "loudness_average",
                self.loudness_average_lower_enabled,
                self.loudness_average_lower_limit,
                self.loudness_average_upper_enabled,
                self.loudness_average_upper_limit,
                true,
            ),
        ] {
            if loudness && (unit.to_sone(lower).is_none() || unit.to_sone(upper).is_none()) {
                return Err(format!(
                    "{name} limits must be nonnegative and convertible to finite sones"
                ));
            }
            if !lower.is_finite() || !upper.is_finite() {
                return Err(format!("{name} limits must be finite"));
            }
            if lower_enabled && upper_enabled && lower >= upper {
                return Err(format!(
                    "{name} lower limit must be less than the upper limit"
                ));
            }
        }
        Ok(())
    }
}

/// Legacy channels without a saved unit use sones.
pub fn channel_loudness_unit(unit: Option<&Value>) -> Result<LoudnessUnit, String> {
    match unit {
        None | Some(Value::Null) => Ok(LoudnessUnit::Sone),
        Some(Value::String(unit)) if unit.is_empty() => Ok(LoudnessUnit::Sone),
        Some(unit) => unit
            .as_str()
            .and_then(LoudnessUnit::parse)
            .ok_or_else(|| "响度单位须为 sone 或 phon".into()),
    }
}

/// Parse a non-NULL SQLite cell while retaining its exact JSON value for snapshots.
pub fn parse_stored_config(
    text: &str,
    unit: LoudnessUnit,
) -> Result<(Value, SteadySegmentConfig), String> {
    let raw = serde_json::from_str(text).map_err(|error| format!("{CONFIG_COLUMN}: {error}"))?;
    let config = parse_and_validate_config(&raw, unit)
        .map_err(|error| format!("{CONFIG_COLUMN}: {error}"))?;
    Ok((raw, config))
}

pub fn resolve_mode(channel: &Value) -> Result<SteadySegmentMode, String> {
    Ok(match resolve_config_and_unit(channel)? {
        None => SteadySegmentMode::LegacyAbsent,
        Some((config, _)) if config.enabled => SteadySegmentMode::Enabled(config),
        Some((config, _)) => SteadySegmentMode::ExplicitlyDisabled(config),
    })
}

pub(crate) fn resolve_config_and_unit(
    channel: &Value,
) -> Result<Option<(SteadySegmentConfig, LoudnessUnit)>, String> {
    let fields = channel
        .as_object()
        .ok_or("channel configuration must be an object")?;
    let Some(raw) = fields.get(CONFIG_KEY) else {
        return Ok(None);
    };
    let unit = channel_loudness_unit(fields.get("loudness_unit"))?;
    Ok(Some((parse_and_validate_config(raw, unit)?, unit)))
}

/// Freeze active configuration without changing the provenance of stored values.
pub fn materialize_channel_config(channel: &mut Value) -> Result<(), String> {
    let fields = channel
        .as_object_mut()
        .ok_or("channel configuration must be an object")?;
    let unit = channel_loudness_unit(fields.get("loudness_unit"))?;
    if let Some(raw) = fields.get(CONFIG_KEY) {
        parse_and_validate_config(raw, unit)?;
    } else {
        let resolved = default_enabled_config();
        // Validate the resolved default under the actual channel unit before
        // publishing it, so an invalid legacy unit cannot slip into a freeze.
        parse_and_validate_config(&resolved, unit)?;
        fields.insert(CONFIG_KEY.into(), resolved);
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq)]
pub struct DetectedWindow {
    pub segment_index: usize,
    pub start_sec: f64,
    pub end_sec: f64,
    pub offset_from_onset_sec: f64,
    pub start_frame_in_window: usize,
    pub end_frame_in_window: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SteadySegmentDetection {
    pub segment3: DetectedWindow,
    pub segment4: DetectedWindow,
    pub detected_segment_count: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SteadySegmentError {
    InsufficientContrast,
    InsufficientSegments {
        detected_segment_count: usize,
    },
    SegmentTooShort {
        segment_index: usize,
        duration_sec: f64,
        detected_segment_count: usize,
    },
}

impl SteadySegmentError {
    pub fn detected_segment_count(&self) -> usize {
        match *self {
            Self::InsufficientContrast => 0,
            Self::InsufficientSegments {
                detected_segment_count,
            }
            | Self::SegmentTooShort {
                detected_segment_count,
                ..
            } => detected_segment_count,
        }
    }
}

impl fmt::Display for SteadySegmentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::InsufficientContrast => f.write_str("未检测到明显的段间停顿（信号能量对比不足）"),
            Self::InsufficientSegments {
                detected_segment_count,
            } => write!(
                f,
                "仅检测到 {detected_segment_count} 段连续音频，需要至少 4 段"
            ),
            Self::SegmentTooShort {
                segment_index,
                duration_sec,
                ..
            } => write!(
                f,
                "第 {segment_index} 段在起始偏移后剩余长度不足 {duration_sec:.2} s"
            ),
        }
    }
}

impl std::error::Error for SteadySegmentError {}

struct FrameFeature {
    mid_db: f64,
    a_db: f64,
}

/// Accumulate frame summaries with at most one FFT window of raw samples.
pub struct FrameFeatureExtractor {
    sample_rate: u32,
    hop: usize,
    samples_seen: usize,
    skip: usize,
    pending: Vec<f64>,
    hann: Vec<f64>,
    a_power: Vec<f64>,
    mid_bins: std::ops::RangeInclusive<usize>,
    fft: Arc<dyn Fft<f64>>,
    spectrum: Vec<Complex64>,
    scratch: Vec<Complex64>,
    features: Vec<FrameFeature>,
}

impl FrameFeatureExtractor {
    pub fn new(sample_rate: u32) -> Result<Self, SteadySegmentError> {
        if sample_rate == 0 {
            return Err(SteadySegmentError::InsufficientContrast);
        }
        let rate = f64::from(sample_rate);
        let hop = ((rate * HOP_SEC).round() as usize).max(1);
        let nfft = ((rate * 0.040).round() as usize)
            .next_power_of_two()
            .clamp(256, 4096);
        let nyquist = rate * 0.5;
        let bin_hz = rate / nfft as f64;
        let lo = (1000.0_f64.min(nyquist * 0.2) / bin_hz).ceil() as usize;
        let hi = (12000.0_f64.min(nyquist * 0.9) / bin_hz).floor() as usize;
        let fft = FftPlanner::new().plan_fft_forward(nfft);
        Ok(Self {
            sample_rate,
            hop,
            samples_seen: 0,
            skip: 0,
            pending: Vec::with_capacity(nfft),
            hann: (0..nfft)
                .map(|i| 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / (nfft - 1) as f64).cos())
                .collect(),
            a_power: (0..=nfft / 2)
                .map(|i| 10.0_f64.powf(a_weighting(i as f64 * bin_hz) / 10.0))
                .collect(),
            mid_bins: lo..=hi,
            scratch: vec![Complex64::default(); fft.get_inplace_scratch_len()],
            spectrum: vec![Complex64::default(); nfft],
            fft,
            features: Vec::new(),
        })
    }

    pub fn push(&mut self, mut samples: &[f64]) -> Result<(), SteadySegmentError> {
        if samples.iter().any(|sample| !sample.is_finite()) {
            return Err(SteadySegmentError::InsufficientContrast);
        }
        self.samples_seen = self
            .samples_seen
            .checked_add(samples.len())
            .ok_or(SteadySegmentError::InsufficientContrast)?;
        let nfft = self.hann.len();
        while !samples.is_empty() {
            let skipped = self.skip.min(samples.len());
            self.skip -= skipped;
            samples = &samples[skipped..];
            let used = (nfft - self.pending.len()).min(samples.len());
            self.pending.extend_from_slice(&samples[..used]);
            samples = &samples[used..];
            if self.pending.len() == nfft {
                for ((out, sample), taper) in
                    self.spectrum.iter_mut().zip(&self.pending).zip(&self.hann)
                {
                    *out = Complex64::new(sample * taper, 0.0);
                }
                self.fft
                    .process_with_scratch(&mut self.spectrum, &mut self.scratch);
                let mut mid = 0.0;
                let mut weighted = 0.0;
                for (bin, (sample, weight)) in self.spectrum.iter().zip(&self.a_power).enumerate() {
                    let power = sample.norm_sqr();
                    if self.mid_bins.contains(&bin) {
                        mid += power;
                    }
                    weighted += power * weight;
                }
                // Do not let f64::max mask a NaN from overflowing FFT input.
                let power_db = |power: f64| {
                    if power.is_finite() {
                        10.0 * power.max(1e-20).log10()
                    } else {
                        f64::INFINITY
                    }
                };
                self.features.push(FrameFeature {
                    mid_db: power_db(mid),
                    a_db: power_db(weighted),
                });
                let next = self.hop.min(nfft);
                self.pending.copy_within(next.., 0);
                self.pending.truncate(nfft - next);
                self.skip = self.hop - next;
            }
        }
        Ok(())
    }

    /// Select relative sample ranges and timestamps measured from audio frame 0.
    pub fn finish(
        self,
        cfg: &SteadySegmentConfig,
        window_start_frame: usize,
    ) -> Result<SteadySegmentDetection, SteadySegmentError> {
        if self.features.len() < 5
            || self
                .features
                .iter()
                .any(|f| !f.mid_db.is_finite() || !f.a_db.is_finite())
        {
            return Err(SteadySegmentError::InsufficientContrast);
        }
        let smoothed = centered_average(&self.features, |f| f.mid_db);
        let mut sorted = smoothed.clone();
        sorted.sort_unstable_by(f64::total_cmp);
        let p1_floor = percentile(&sorted, 0.01);
        // Require 15 low-energy hops to establish contrast, not to gate short pauses.
        let contrast_floor = if sorted.len() > 20 {
            p1_floor.max(sorted[14])
        } else {
            p1_floor
        };
        let reference = percentile(&sorted, 0.70);
        if reference - contrast_floor < 6.0 {
            return Err(SteadySegmentError::InsufficientContrast);
        }
        let p1_contrast = reference - p1_floor;
        let global_floor_gate =
            (p1_floor + 4.0).max((p1_floor + 0.35 * p1_contrast).min(reference - 15.0));

        const SIDE: usize = 80;
        const EDGE_MIN: usize = 25;
        let n = smoothed.len();
        let mut scratch = sorted;
        let mut local_p70 = |window: &[f64]| {
            scratch.clear();
            scratch.extend_from_slice(window);
            scratch.sort_unstable_by(f64::total_cmp);
            percentile(&scratch, 0.70)
        };
        let mut active: Vec<_> = smoothed
            .iter()
            .enumerate()
            .map(|(i, &level)| {
                let left = &smoothed[i.saturating_sub(SIDE)..=i];
                let right = &smoothed[i..(i + SIDE + 1).min(n)];
                // The quieter side protects quiet phases next to louder ones.
                let local_ref = match (i >= EDGE_MIN, n - 1 - i >= EDGE_MIN) {
                    (true, true) => local_p70(left).min(local_p70(right)),
                    (true, false) => local_p70(left),
                    (false, true) => local_p70(right),
                    (false, false) => reference,
                };
                level > global_floor_gate && level > local_ref - 8.0
            })
            .collect();
        let mut start = 0;
        while start < active.len() {
            let end = start
                + active[start..]
                    .iter()
                    .take_while(|&&state| state == active[start])
                    .count();
            if !active[start] && start > 0 && end < active.len() && end - start < 3 {
                active[start..end].fill(true);
            }
            start = end;
        }
        let mut segments = Vec::new();
        let mut start = 0;
        for (end, state) in active.into_iter().chain([false]).enumerate() {
            if !state {
                if end - start >= 50 {
                    let seg_ref = local_p70(&smoothed[start..end]);
                    let (mut rs, mut re) = (start, end);
                    while rs < re && smoothed[rs] <= seg_ref - 8.0 {
                        rs += 1;
                    }
                    while re > rs && smoothed[re - 1] <= seg_ref - 8.0 {
                        re -= 1;
                    }
                    if re - rs >= 50 {
                        segments.push(rs..re);
                    }
                }
                start = end + 1;
            }
        }
        let detected_segment_count = segments.len();
        if detected_segment_count < 4 {
            return Err(SteadySegmentError::InsufficientSegments {
                detected_segment_count,
            });
        }

        let too_short = |segment_index| SteadySegmentError::SegmentTooShort {
            segment_index,
            duration_sec: cfg.duration_sec,
            detected_segment_count,
        };
        cfg.validate_geometry().map_err(|_| too_short(3))?;
        let hops = |seconds: f64| (seconds / HOP_SEC).round() as usize;
        let win = hops(cfg.duration_sec);
        let offset_min = hops(cfg.start_offset_min_sec);
        let offset_max = hops(cfg.start_offset_max_sec);
        let a_sm = centered_average(&self.features, |f| f.a_db);
        let rate = f64::from(self.sample_rate);
        let choose = |segment_index: usize| {
            let run = &segments[segment_index - 1];
            let lo = run.start + offset_min;
            let hi = (run.start + offset_max).min(run.end.saturating_sub(win));
            if run.len() < win || hi < lo {
                return Err(too_short(segment_index));
            }
            let st = (lo..=hi)
                .map(|st| (st, stability_score(&a_sm[st..st + win])))
                .min_by(|(a, left), (b, right)| left.total_cmp(right).then_with(|| a.cmp(b)))
                .expect("at least one usable steady window")
                .0;
            let start_frame_in_window = st * self.hop;
            let end_frame_in_window = (st + win).saturating_mul(self.hop).min(self.samples_seen);
            let seconds = |frame| (window_start_frame as f64 + frame as f64) / rate;
            Ok(DetectedWindow {
                segment_index,
                start_sec: seconds(start_frame_in_window),
                end_sec: seconds(end_frame_in_window),
                offset_from_onset_sec: ((st - run.start) * self.hop) as f64 / rate,
                start_frame_in_window,
                end_frame_in_window,
            })
        };
        Ok(SteadySegmentDetection {
            segment3: choose(3)?,
            segment4: choose(4)?,
            detected_segment_count,
        })
    }
}

fn centered_average(features: &[FrameFeature], level: impl Fn(&FrameFeature) -> f64) -> Vec<f64> {
    (0..features.len())
        .map(|i| {
            let neighborhood = &features[i.saturating_sub(2)..(i + 3).min(features.len())];
            neighborhood.iter().map(&level).sum::<f64>() / neighborhood.len() as f64
        })
        .collect()
}

fn percentile(sorted: &[f64], fraction: f64) -> f64 {
    let index = (sorted.len() - 1) as f64 * fraction;
    let lo = sorted[index.floor() as usize];
    let hi = sorted[index.ceil() as usize];
    lo + index.fract() * (hi - lo)
}

fn stability_score(levels: &[f64]) -> f64 {
    let mean = levels.iter().sum::<f64>() / levels.len() as f64;
    let variance = levels
        .iter()
        .map(|value| (value - mean).powi(2))
        .sum::<f64>()
        / levels.len() as f64;
    let mut sorted = levels.to_vec();
    sorted.sort_unstable_by(f64::total_cmp);
    variance.sqrt() + 0.5 * (sorted[sorted.len() - 1] - percentile(&sorted, 0.5))
}

pub fn detect_in_samples(
    samples: &[f64],
    sr: u32,
    cfg: &SteadySegmentConfig,
) -> Result<SteadySegmentDetection, SteadySegmentError> {
    let mut extractor = FrameFeatureExtractor::new(sr)?;
    extractor.push(samples)?;
    extractor.finish(cfg, 0)
}

/// Headline Leq; `counts` are the sample counts in each steady window.
pub fn aggregate_leq(mode: AggregationMode, db: [f64; 2], counts: [usize; 2]) -> Option<f64> {
    aggregate(mode, db, counts, |max, weights| {
        // Scale by the higher energy so intermediate powers cannot overflow.
        let relative_energy = (0..2)
            .map(|i| weights[i] * 10.0_f64.powf((db[i] - max) / 10.0))
            .sum::<f64>();
        max + 10.0 * relative_energy.log10()
    })
}

/// Headline loudness average in sones, weighted by observation count in combined mode.
pub fn aggregate_loudness_average(
    mode: AggregationMode,
    sones: [f64; 2],
    counts: [usize; 2],
) -> Option<f64> {
    if sones.iter().any(|sone| *sone < 0.0) {
        return None;
    }
    aggregate(mode, sones, counts, |_, weights| {
        weights[0] * sones[0] + weights[1] * sones[1]
    })
}

fn aggregate(
    mode: AggregationMode,
    values: [f64; 2],
    counts: [usize; 2],
    combined: impl FnOnce(f64, [f64; 2]) -> f64,
) -> Option<f64> {
    if counts.contains(&0) || !values.iter().all(|value| value.is_finite()) {
        return None;
    }
    let max = values[0].max(values[1]);
    match mode {
        AggregationMode::MaxOfSegments | AggregationMode::SeparateSegments => Some(max),
        AggregationMode::CombinedAverage => {
            let counts = counts.map(|count| count as f64);
            let total = counts[0] + counts[1];
            let value = combined(max, counts.map(|count| count / total));
            value.is_finite().then_some(value)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn steady_segment_resolves_frozen_provenance_and_only_defaults_missing_keys() {
        let mut channel = json!({"loudness_unit":"phon"});
        assert_eq!(
            resolve_mode(&channel).unwrap(),
            SteadySegmentMode::LegacyAbsent
        );
        materialize_channel_config(&mut channel).unwrap();
        let SteadySegmentMode::Enabled(defaults) = resolve_mode(&channel).unwrap() else {
            panic!("missing enabled defaults: {channel}");
        };
        assert_eq!(defaults.duration_sec, 1.2);
        assert_eq!(
            (defaults.start_offset_min_sec, defaults.start_offset_max_sec),
            (0.4, 0.6)
        );
        assert_eq!(defaults.aggregation_mode, AggregationMode::MaxOfSegments);
        assert_eq!(defaults.segment3_limits.spl_lower_limit, 40.0);
        assert_eq!(defaults.segment3_limits.spl_average_upper_limit, 85.0);
        assert_eq!(defaults.segment4_limits.loudness_average_upper_limit, 60.0);
        assert!(!defaults.segment4_limits.loudness_average_upper_enabled);

        let mut disabled = json!({"steady_segment_config":{"enabled":false,"duration_sec":1.5}});
        let before = disabled.clone();
        materialize_channel_config(&mut disabled).unwrap();
        assert_eq!(disabled, before);
        assert!(
            matches!(resolve_mode(&disabled).unwrap(), SteadySegmentMode::ExplicitlyDisabled(config) if config.duration_sec == 1.5)
        );
        for raw in [
            Value::Null,
            json!([]),
            json!(true),
            json!({"segment3_limits":{"unknown":true}}),
        ] {
            let mut channel = json!({"steady_segment_config":raw});
            assert!(materialize_channel_config(&mut channel).is_err());
            assert_eq!(channel["steady_segment_config"], raw);
        }
        assert!(materialize_channel_config(&mut json!([])).is_err());
    }

    #[test]
    fn review_round1_default_materialization_rejects_an_invalid_unit_before_freeze() {
        let mut channel = json!({"channel_index":0,"loudness_unit":"bogus"});
        let before = channel.clone();
        assert_eq!(
            resolve_mode(&channel).unwrap(),
            SteadySegmentMode::LegacyAbsent
        );
        assert!(materialize_channel_config(&mut channel)
            .unwrap_err()
            .contains("响度单位"));
        assert_eq!(
            channel, before,
            "a rejected freeze must not change the channel"
        );
    }

    #[test]
    fn steady_segment_rejects_invalid_schema_geometry_and_limits_for_both_units() {
        for raw in [
            Value::Null,
            json!(false),
            json!([]),
            json!({"unexpected":2}),
            json!({"aggregation_mode":"mean"}),
            json!({"enabled":0}),
            json!({"duration_sec":0.199}),
            json!({"duration_sec":10.001}),
            json!({"duration_sec":"NaN"}),
            json!({"start_offset_min_sec":-0.0001}),
            json!({"start_offset_max_sec":5.001}),
            json!({"start_offset_min_sec":0.7}),
            json!({"start_offset_max_sec":0.3}),
            json!({"segment3_limits":null}),
            json!({"segment4_limits":[]}),
            json!({"segment4_limits":{"loudness_lower_enabled":true,"typo":0}}),
            json!({"segment3_limits":{"spl_lower_enabled":true,"spl_upper_enabled":true,"spl_lower_limit":85}}),
            json!({"enabled":false,"segment4_limits":{"spl_average_lower_enabled":true,"spl_average_upper_enabled":true,"spl_average_lower_limit":90}}),
            json!({"segment3_limits":{"loudness_upper_limit":-0.02}}),
            json!({"segment4_limits":{"loudness_average_lower_limit":-1}}),
        ] {
            assert!(
                parse_and_validate_config(&raw, LoudnessUnit::Sone).is_err(),
                "{raw}"
            );
        }
        for raw in [
            json!({"duration_sec":0.2,"start_offset_min_sec":0,"start_offset_max_sec":0}),
            json!({"duration_sec":10,"start_offset_min_sec":5,"start_offset_max_sec":5}),
            json!({"segment3_limits":{"spl_lower_limit":100}}),
        ] {
            assert!(
                parse_and_validate_config(&raw, LoudnessUnit::Phon).is_ok(),
                "{raw}"
            );
        }
        let huge = json!({"segment4_limits":{"loudness_average_upper_enabled":true,"loudness_average_upper_limit":999_999}});
        assert!(parse_and_validate_config(&huge, LoudnessUnit::Sone).is_ok());
        assert!(parse_and_validate_config(&huge, LoudnessUnit::Phon).is_err());
    }

    fn signal(sr: u32, ranges: &[(f64, f64, f64)]) -> Vec<f64> {
        (0..sr as usize * 10)
            .map(|index| {
                let time = index as f64 / sr as f64;
                let amplitude = ranges
                    .iter()
                    .find(|&&(start, end, _)| (start..end).contains(&time))
                    .map_or(0.0, |&(_, _, gain)| gain);
                amplitude * (std::f64::consts::TAU * 1500.0 * time).sin()
            })
            .collect()
    }

    const BENCH_RATE: u32 = 8_000;

    fn bench_signal(duration_sec: f64, ranges: &[(f64, f64, f64)], noise_gain: f64) -> Vec<f64> {
        let rate = f64::from(BENCH_RATE);
        let mut state = 0xa207_6e39_u32;
        (0..(duration_sec * rate).round() as usize)
            .map(|index| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = 2.0 * f64::from(state) / f64::from(u32::MAX) - 1.0;
                let time = index as f64 / rate;
                let gain = ranges
                    .iter()
                    .find(|&&(start, end, _)| (start..end).contains(&time))
                    .map_or(0.0, |&(_, _, gain)| gain);
                gain * [0.0, 1.0, 0.0, -1.0][index % 4] + noise_gain * noise
            })
            .collect()
    }

    fn assert_four_bench_segments(
        samples: &[f64],
        config: &SteadySegmentConfig,
        onsets: [f64; 2],
    ) -> SteadySegmentDetection {
        let detected = detect_in_samples(samples, BENCH_RATE, config).unwrap();
        assert_eq!(detected.detected_segment_count, 4, "{detected:?}");
        for (window, onset) in [&detected.segment3, &detected.segment4]
            .into_iter()
            .zip(onsets)
        {
            let detected_onset = window.start_sec - window.offset_from_onset_sec;
            // The detector timestamps the start of the FFT frame, not its center.
            assert!(
                (onset - 0.06..=onset + 0.02).contains(&detected_onset),
                "expected onset near {onset}s, got {detected_onset}s: {window:?}"
            );
        }
        detected
    }

    fn assert_windows_inside_phases(
        detected: &SteadySegmentDetection,
        phases: [std::ops::RangeInclusive<f64>; 2],
    ) {
        for (window, phase) in [&detected.segment3, &detected.segment4]
            .into_iter()
            .zip(phases)
        {
            assert!(
                phase.contains(&window.start_sec) && phase.contains(&window.end_sec),
                "expected window inside {phase:?}, got {window:?}"
            );
        }
    }

    fn short_uneven_pause_signal(first_gain: f64, noise_gain: f64) -> Vec<f64> {
        // All three pauses last 0.12 s. The last drops only about 13 dB
        // rather than the roughly 22 dB from full gain to noise only.
        bench_signal(
            8.85,
            &[
                (0.0, 2.03, first_gain),
                (2.15, 4.17, 0.5),
                (4.29, 6.50, 0.5),
                (6.50, 6.62, 0.105),
                (6.62, 8.85, 0.5),
            ],
            noise_gain,
        )
    }

    #[test]
    fn steady_segment_finds_four_phases_with_short_uneven_pauses() {
        let samples = short_uneven_pause_signal(0.5, 0.06);
        assert_four_bench_segments(&samples, &SteadySegmentConfig::default(), [4.29, 6.62]);
    }

    #[test]
    fn steady_segment_retains_quiet_first_phase_with_short_uneven_pauses() {
        // Phase 1 is 14.4 dB quieter in the same short-pause geometry. The
        // slightly higher noise makes the supported floor too high for gating.
        let samples = short_uneven_pause_signal(0.095, 0.068);
        let config = SteadySegmentConfig::default();
        let detected = assert_four_bench_segments(&samples, &config, [4.29, 6.62]);
        assert_windows_inside_phases(&detected, [4.29..=6.50, 6.62..=8.85]);
    }

    #[test]
    fn steady_segment_retains_quiet_first_phase() {
        // Phase 1 is about 14.4 dB quieter and only just above the minimum
        // run length, so the detector cannot substantially clip it and get four.
        let samples = bench_signal(
            7.60,
            &[
                (0.40, 0.95, 0.095),
                (1.10, 3.10, 0.5),
                (3.25, 5.25, 0.5),
                (5.40, 7.60, 0.5),
            ],
            0.02,
        );
        assert_four_bench_segments(&samples, &SteadySegmentConfig::default(), [3.25, 5.40]);
    }

    fn elevated_lead_in_with_shallow_pause() -> Vec<f64> {
        // The lead-in is louder than the noise-only pauses. The final pause
        // is only about 12 dB below its neighbors and 5 dB below the global
        // reference, so it needs the local baseline to split the loud phases.
        bench_signal(
            9.7,
            &[
                (0.0, 1.10, 0.034),
                (1.10, 3.60, 0.28),
                (3.80, 6.30, 0.28),
                (6.50, 7.65, 0.6),
                (7.65, 8.45, 0.15),
                (8.45, 9.70, 0.6),
            ],
            0.036,
        )
    }

    #[test]
    fn steady_segment_rejects_elevated_leading_silence_and_splits_long_shallow_pause() {
        let samples = elevated_lead_in_with_shallow_pause();
        let config = SteadySegmentConfig {
            duration_sec: 0.6,
            ..SteadySegmentConfig::default()
        };
        let detected = detect_in_samples(&samples, BENCH_RATE, &config).unwrap();
        assert_eq!(detected.detected_segment_count, 4, "{detected:?}");
        // At the default offsets, both windows must lie entirely within
        // their respective loud phases.
        assert_windows_inside_phases(&detected, [6.50..=7.65, 8.45..=9.70]);
    }

    #[test]
    fn steady_segment_zero_offset_starts_near_phase_four_onset() {
        let samples = elevated_lead_in_with_shallow_pause();
        let config = SteadySegmentConfig {
            duration_sec: 0.2,
            start_offset_min_sec: 0.0,
            start_offset_max_sec: 0.0,
            ..SteadySegmentConfig::default()
        };
        let detected = detect_in_samples(&samples, BENCH_RATE, &config).unwrap();
        assert_eq!(detected.detected_segment_count, 4);
        // A frame timestamp is its FFT window start, not the physical edge.
        assert!(
            (8.45 - 0.05..=8.45 + 0.05).contains(&detected.segment4.start_sec),
            "expected a start within 50 ms of Phase 4's onset, got {:?}",
            detected.segment4
        );
    }

    #[test]
    fn steady_segment_bridges_glitch_but_preserves_narrow_pause() {
        // FFT framing and smoothing leave a two-hop glitch inside phase 1
        // and a three-hop pause between phases 3 and 4.
        let samples = bench_signal(
            8.2,
            &[
                (0.0, 1.0, 0.5),
                (1.0, 1.06, 0.15),
                (1.06, 2.0, 0.5),
                (2.25, 4.0, 0.5),
                (4.25, 6.0, 0.5),
                (6.0, 6.07, 0.15),
                (6.07, 8.2, 0.5),
            ],
            0.04,
        );
        assert_four_bench_segments(&samples, &SteadySegmentConfig::default(), [4.25, 6.07]);
    }

    fn assert_flat_tone_with_one_zero_frame_has_insufficient_contrast(duration_sec: f64) {
        let mut samples = bench_signal(duration_sec, &[(0.0, duration_sec, 0.5)], 0.0);
        // Zero exactly one full 512-sample FFT window on a hop boundary.
        let midpoint = samples.len() / 2;
        samples[midpoint..midpoint + 512].fill(0.0);
        assert_eq!(
            detect_in_samples(&samples, BENCH_RATE, &SteadySegmentConfig::default()),
            Err(SteadySegmentError::InsufficientContrast)
        );
    }

    #[test]
    fn steady_segment_rejects_five_second_flat_tone_with_one_zero_frame() {
        assert_flat_tone_with_one_zero_frame_has_insufficient_contrast(5.0);
    }

    #[test]
    fn steady_segment_rejects_flat_tone_with_one_zero_frame() {
        assert_flat_tone_with_one_zero_frame_has_insufficient_contrast(10.0);
    }

    #[test]
    fn steady_segment_rejects_stationary_noise_without_contrast() {
        let samples = bench_signal(8.85, &[], 0.15);
        assert_eq!(
            detect_in_samples(&samples, BENCH_RATE, &SteadySegmentConfig::default()),
            Err(SteadySegmentError::InsufficientContrast)
        );
    }

    #[test]
    fn steady_segment_selects_third_and_fourth_runs_and_streams_identical_features() {
        for sr in [8_000, 44_100, 48_000] {
            let samples = signal(
                sr,
                &[
                    (0.2, 0.9, 0.3),
                    (1.3, 2.05, 0.3),
                    (2.6, 4.65, 0.3),
                    (5.1, 7.2, 0.3),
                    (8.0, 8.7, 1.0),
                ],
            );
            let config = SteadySegmentConfig::default();
            let detected = detect_in_samples(&samples, sr, &config).unwrap();
            assert_eq!(detected.detected_segment_count, 5);
            for (segment, (index, onset)) in [
                (&detected.segment3, (3, 2.6)),
                (&detected.segment4, (4, 5.1)),
            ] {
                assert_eq!(segment.segment_index, index);
                assert!((0.4..=0.6).contains(&segment.offset_from_onset_sec));
                assert!(
                    (onset + 0.30..=onset + 0.64).contains(&segment.start_sec),
                    "{segment:?}"
                );
                assert!((segment.end_sec - segment.start_sec - 1.2).abs() < 1e-12);
                assert_eq!(
                    segment.end_frame_in_window - segment.start_frame_in_window,
                    sr as usize * 12 / 10
                );
            }
            let mut extractor = FrameFeatureExtractor::new(sr).unwrap();
            for chunk in samples.chunks(127) {
                extractor.push(chunk).unwrap();
            }
            let mut shifted = detected.clone();
            for seg in [&mut shifted.segment3, &mut shifted.segment4] {
                seg.start_sec = (seg.start_frame_in_window + sr as usize) as f64 / sr as f64;
                seg.end_sec = (seg.end_frame_in_window + sr as usize) as f64 / sr as f64;
            }
            assert_eq!(extractor.finish(&config, sr as usize).unwrap(), shifted);
        }
    }

    #[test]
    fn steady_segment_selects_later_stable_window_and_breaks_exact_ties_earliest() {
        const RATE: u32 = 8_000;
        const HOP: usize = 80;
        const FFT_LEN: usize = 512;
        const WINDOW_HOPS: usize = 120;
        const STABLE_START: usize = 312;
        // Each score uses a centered five-frame average. Keep exactly the
        // raw samples needed by the 120 smoothed frames at STABLE_START flat.
        let flat_start = (STABLE_START - 2) * HOP;
        let flat_end = (STABLE_START + WINDOW_HOPS - 1 + 2) * HOP + FFT_LEN;
        let runs = [20..100, 140..220, 260..460, 500..700];
        let samples: Vec<_> = (0..750 * HOP)
            .map(|frame| {
                let hop = frame / HOP;
                let gain = if ((294 * HOP..flat_start).contains(&frame) && hop % 2 == 1)
                    || (flat_end..460 * HOP).contains(&frame)
                {
                    0.375
                } else if runs.iter().any(|run| run.contains(&hop)) {
                    0.25
                } else {
                    0.0
                };
                // Every hop is a multiple of the tone's period, so every
                // wholly flat FFT frame has bit-identical input and score.
                gain * [0.0, 1.0, 0.0, -1.0][frame % 4]
            })
            .collect();

        // With zero allowed offset the detector returns the two run onsets,
        // independent of which candidates the stability optimizer prefers.
        let onsets = detect_in_samples(
            &samples,
            RATE,
            &SteadySegmentConfig {
                start_offset_min_sec: 0.0,
                start_offset_max_sec: 0.0,
                ..SteadySegmentConfig::default()
            },
        )
        .unwrap();
        let selected = detect_in_samples(&samples, RATE, &SteadySegmentConfig::default()).unwrap();
        let seg3_earliest = onsets.segment3.start_frame_in_window + 40 * HOP;
        assert!(selected.segment3.start_frame_in_window > seg3_earliest);
        assert_eq!(selected.segment3.start_frame_in_window, STABLE_START * HOP);
        assert_eq!(
            selected.segment4.start_frame_in_window,
            onsets.segment4.start_frame_in_window + 40 * HOP
        );
    }

    #[test]
    fn steady_segment_reports_contrast_run_count_and_usable_length_failures() {
        let rate = 8_000;
        let config = SteadySegmentConfig::default();
        assert!(FrameFeatureExtractor::new(0).is_err());
        for input in [
            vec![0.0; 511],
            vec![0.0; 751],
            signal(rate, &[(0.0, 10.0, 0.3)]),
        ] {
            assert_eq!(
                detect_in_samples(&input, rate, &config),
                Err(SteadySegmentError::InsufficientContrast)
            );
        }
        let ranges = [
            (0.2, 1.4, 0.3),
            (2.0, 3.2, 0.3),
            (4.0, 5.2, 0.3),
            (6.0, 7.2, 0.3),
        ];
        assert_eq!(
            detect_in_samples(&signal(rate, &ranges[..3]), rate, &config),
            Err(SteadySegmentError::InsufficientSegments {
                detected_segment_count: 3
            })
        );
        assert_eq!(
            detect_in_samples(&signal(rate, &ranges), rate, &config),
            Err(SteadySegmentError::SegmentTooShort {
                segment_index: 3,
                duration_sec: 1.2,
                detected_segment_count: 4
            })
        );
    }

    #[test]
    #[ignore = "requires the staged 121-record production corpus"]
    fn verify_staged_production_corpus() {
        use std::{
            fs,
            io::BufReader,
            path::{Path, PathBuf},
        };

        use crate::playback_wav::WavStream;

        let root = PathBuf::from(
            std::env::var_os("JINGCHEN_CORPUS_DIR")
                .expect("set JINGCHEN_CORPUS_DIR to the staged records directory"),
        );
        let mut records = fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_dir())
            .collect::<Vec<_>>();
        records.sort();
        assert_eq!(records.len(), 121, "expected 121 record directories");
        let cfg = SteadySegmentConfig::default();
        let mut detected = 0;
        let mut offsets = (f64::INFINITY, f64::NEG_INFINITY);
        let mut tail_runs = 0;
        let mut tail_peaks = 0;
        let mut excluded_tail_peaks = 0;
        let mut failures = Vec::new();
        for record in records {
            let manifest: Value = serde_json::from_reader(BufReader::new(
                fs::File::open(record.join("manifest.json")).unwrap(),
            ))
            .unwrap();
            let mut primary = manifest["audio"]["channels"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|entry| entry["position"].as_u64() == Some(1));
            let file = primary.next().expect("record must have a primary WAV")["path"]
                .as_str()
                .unwrap();
            assert!(
                primary.next().is_none(),
                "duplicate primary WAV: {record:?}"
            );
            let file_name = Path::new(file).file_name().unwrap();
            let mut wav = WavStream::open(BufReader::new(
                fs::File::open(record.join("audio").join(file_name)).unwrap(),
            ))
            .unwrap();
            let info = wav.info();
            assert_eq!(info.channels, 1, "expected one acoustic lane per WAV");
            let mut extractor = FrameFeatureExtractor::new(info.sample_rate).unwrap();
            let mut buffer = vec![0.0; 8192];
            let mut frame = 0;
            let mut peak = (0.0, 0);
            loop {
                let count = wav.read_frames(&mut buffer).unwrap();
                if count == 0 {
                    break;
                }
                extractor.push(&buffer[..count]).unwrap();
                for (index, sample) in buffer[..count].iter().enumerate() {
                    if sample.abs() > peak.0 {
                        peak = (sample.abs(), frame + index);
                    }
                }
                frame += count;
            }
            let result = match extractor.finish(&cfg, 0) {
                Ok(result) => result,
                Err(error) => {
                    failures.push(format!("{record:?}: {error:?}"));
                    continue;
                }
            };
            detected += 1;
            tail_runs += usize::from(result.detected_segment_count > 4);
            let segments = [&result.segment3, &result.segment4];
            // 8.1 s identifies candidates for a tail shock, not a fixed end
            // time for segment 4. Verify against the actual PCM peak location.
            let peak_sec = peak.1 as f64 / f64::from(info.sample_rate);
            if peak_sec >= 8.1 {
                tail_peaks += 1;
                if segments
                    .iter()
                    .any(|s| (s.start_frame_in_window..s.end_frame_in_window).contains(&peak.1))
                {
                    failures.push(format!(
                        "{record:?}: tail peak at {peak_sec:.3}s included in steady window"
                    ));
                } else {
                    excluded_tail_peaks += 1;
                }
            }
            for segment in segments {
                let offset = segment.offset_from_onset_sec;
                offsets.0 = offsets.0.min(offset);
                offsets.1 = offsets.1.max(offset);
                if !(0.40..=0.60).contains(&offset) {
                    failures.push(format!(
                        "{record:?}: onset offset out of range: {segment:?}"
                    ));
                }
            }
        }
        println!("Seg 3/4 detected: {detected}/121; onset offsets: {:.2}–{:.2} s; records with ignored 5th+ runs: {tail_runs}; absolute PCM peaks >=8.1 s excluded: {excluded_tail_peaks}/{tail_peaks}", offsets.0, offsets.1);
        assert!(tail_peaks > 0, "corpus did not exercise tail exclusion");
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn steady_segment_aggregation_combines_spl_in_energy_and_loudness_by_count() {
        for mode in [
            AggregationMode::MaxOfSegments,
            AggregationMode::SeparateSegments,
        ] {
            assert_eq!(aggregate_leq(mode, [50.0, 60.0], [1, 3]), Some(60.0));
            assert_eq!(
                aggregate_loudness_average(mode, [2.0, 4.0], [1, 3]),
                Some(4.0)
            );
        }
        let mode = AggregationMode::CombinedAverage;
        assert!(
            (aggregate_leq(mode, [50.0, 60.0], [1, 3]).unwrap() - 50.0 - 10.0 * 7.75_f64.log10())
                .abs()
                < 1e-12
        );
        assert_eq!(
            aggregate_loudness_average(mode, [2.0, 4.0], [1, 3]),
            Some(3.5)
        );
        assert_eq!(aggregate_leq(mode, [50.0, 60.0], [0, 0]), None);
        assert_eq!(
            aggregate_loudness_average(mode, [f64::INFINITY, 0.0], [1, 1]),
            None
        );
    }
}
