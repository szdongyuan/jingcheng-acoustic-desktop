//! Automatic limits for the frozen analysis window. Chart projections are
//! deliberately excluded from the input so a plotted subset cannot pass a limit.

use serde::Serialize;
use serde_json::Value;

use crate::dsp::Spectrum;
use crate::legacy_channel::float_value;
use crate::limit_judgment::{self, GoldenMode, LimitTable, Metric, ReferenceBins};

use super::loudness_input::{LoudnessStatistics, Measurement};
use super::{golden, AggregationMode, SegmentSelection, SteadySpl};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JudgmentStatus {
    Ok,
    Ng,
    NotConfigured,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Ok,
    Ng,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JudgmentMetric {
    Spl,
    SplAverage,
    Fft,
    Octave,
    Loudness,
    LoudnessAverage,
    Ai,
    SteadySegment,
    SplSegment3,
    SplSegment4,
    SplAverageSegment3,
    SplAverageSegment4,
    LoudnessSegment3,
    LoudnessSegment4,
    LoudnessAverageSegment3,
    LoudnessAverageSegment4,
}

#[derive(Debug, Clone, Serialize)]
pub struct JudgmentCheck {
    pub source_channel: Option<u16>,
    pub metric: JudgmentMetric,
    pub status: CheckStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecordJudgment {
    pub status: JudgmentStatus,
    pub checks: Vec<JudgmentCheck>,
}

impl RecordJudgment {
    pub(super) fn finish(mut checks: Vec<JudgmentCheck>, ai_required: Option<bool>) -> Self {
        let ai_block = match ai_required {
            Some(false) => None,
            Some(true) => Some("配置启用了 AI，当前无法完成 AI 判定"),
            None => Some("录音未冻结 AI 启用状态"),
        };
        if let Some(reason) = ai_block {
            checks.push(JudgmentCheck {
                source_channel: None,
                metric: JudgmentMetric::Ai,
                status: CheckStatus::Unavailable,
                detail: Some(reason.into()),
            });
        }
        Self {
            status: Self::status_for(&checks),
            checks,
        }
    }

    #[cfg(windows)]
    pub(super) fn apply_required_ai(&mut self, status: CheckStatus, detail: Option<String>) {
        if let Some(check) = self
            .checks
            .iter_mut()
            .find(|check| check.metric == JudgmentMetric::Ai)
        {
            check.status = status;
            check.detail = detail;
            self.status = Self::status_for(&self.checks);
        }
    }

    #[cfg(windows)]
    pub fn review_with_ai(&self, status: CheckStatus, detail: Option<String>) -> Self {
        let mut judgment = self.clone();
        judgment.apply_required_ai(status, detail);
        judgment
    }

    #[cfg(windows)]
    pub fn has_unavailable_acoustic_checks(&self) -> bool {
        self.checks.iter().any(|check| {
            check.metric != JudgmentMetric::Ai && check.status == CheckStatus::Unavailable
        })
    }

    pub fn has_steady_segment_failure(&self) -> bool {
        Self::steady_segment_failed(&self.checks)
    }

    fn steady_segment_failed(checks: &[JudgmentCheck]) -> bool {
        checks.iter().any(|check| {
            check.metric == JudgmentMetric::SteadySegment && check.status == CheckStatus::Ng
        })
    }

    fn status_for(checks: &[JudgmentCheck]) -> JudgmentStatus {
        if checks.is_empty() {
            JudgmentStatus::NotConfigured
        } else if checks.iter().any(|check| {
            check.metric == JudgmentMetric::Ai && check.status == CheckStatus::Unavailable
        }) {
            JudgmentStatus::Unavailable
        } else if Self::steady_segment_failed(checks) {
            JudgmentStatus::Ng
        } else if checks
            .iter()
            .any(|check| check.status == CheckStatus::Unavailable)
        {
            JudgmentStatus::Unavailable
        } else if checks.iter().any(|check| check.status == CheckStatus::Ng) {
            JudgmentStatus::Ng
        } else {
            JudgmentStatus::Ok
        }
    }
}

pub(super) struct ChannelMeasurements<'a> {
    pub calibrated: bool,
    pub spl_trace: Option<&'a [f64]>,
    pub spl_average: Option<f64>,
    pub fft: Option<&'a Spectrum>,
    pub octave: Option<&'a Spectrum>,
    pub fft_golden: Option<&'a Spectrum>,
    pub octave_golden: Option<&'a Spectrum>,
    pub loudness: Option<&'a Measurement>,
}

type Outcome = Result<Option<String>, String>;

/// This is only a shortcut for dropping the read guard before display-only
/// DSP. The full parser still owns limit validity and automatic outcomes.
#[cfg(windows)]
pub(super) fn has_supported_limit_candidate(config: &Value) -> bool {
    super::has_steady_segment_candidate(config)
        || config["channels"].as_array().is_some_and(|channels| {
            channels.iter().any(|channel| {
                [
                    "spl_lower_enabled",
                    "spl_upper_enabled",
                    "spl_average_lower_enabled",
                    "spl_average_upper_enabled",
                    "loudness_lower_enabled",
                    "loudness_upper_enabled",
                    "loudness_average_lower_enabled",
                    "loudness_average_upper_enabled",
                ]
                .iter()
                .any(|key| channel[*key].as_bool() == Some(true))
                    || ["fft_band_limits", "oct_band_limits"].iter().any(|key| {
                        channel[*key]
                            .as_array()
                            .is_some_and(|limits| !limits.is_empty())
                    })
            })
        })
}

pub(super) fn evaluate_channel(
    source_channel: u16,
    config: Option<&Value>,
    measurements: ChannelMeasurements<'_>,
    selection: &SegmentSelection,
    steady_spl: &SteadySpl,
    reference_db: f64,
) -> Vec<JudgmentCheck> {
    let Some(config) = config else {
        // The old loader uses default channel settings when the selected
        // physical channel has no own row. Those defaults enable no limits.
        return Vec::new();
    };

    let checks = [
        (
            JudgmentMetric::Fft,
            spectral(
                config,
                "fft",
                (measurements.fft, measurements.fft_golden),
                measurements.calibrated,
                source_channel,
                reference_db,
                Metric::Fft,
            ),
        ),
        (
            JudgmentMetric::Octave,
            spectral(
                config,
                "oct",
                (measurements.octave, measurements.octave_golden),
                measurements.calibrated,
                source_channel,
                reference_db,
                Metric::Octave,
            ),
        ),
    ];
    let mut result = Vec::new();
    let mut push = |metric, verdict: Option<Outcome>| {
        if let Some(verdict) = verdict {
            let (status, detail) = match verdict {
                Ok(None) => (CheckStatus::Ok, None),
                Ok(Some(detail)) => (CheckStatus::Ng, Some(detail)),
                Err(detail) => (CheckStatus::Unavailable, Some(detail)),
            };
            result.push(JudgmentCheck {
                source_channel: Some(source_channel),
                metric,
                status,
                detail,
            });
        }
    };
    use JudgmentMetric::*;
    let unit = selection.loudness_unit(Some(config));
    let failed = match selection {
        SegmentSelection::Enabled(_, Ok(_), _) => {
            push(SteadySegment, Some(Ok(None)));
            false
        }
        SegmentSelection::Enabled(_, Err(reason), _) => {
            push(SteadySegment, Some(Ok(Some(reason.to_string()))));
            true
        }
        _ => false,
    };
    let mut scalars = |settings: &Value,
                       metrics: [JudgmentMetric; 4],
                       spl: Option<&[f64]>,
                       leq: &[f64],
                       loudness: Option<LoudnessStatistics>,
                       average: Option<[f64; 2]>| {
        for (i, (metric, key)) in metrics
            .into_iter()
            .zip(["spl", "spl_average", "loudness", "loudness_average"])
            .enumerate()
        {
            let verdict = if failed
                && ["lower", "upper"]
                    .iter()
                    .any(|side| settings[format!("{key}_{side}_enabled")] == true)
            {
                Some(Ok(Some("4段平稳段分段失败".into())))
            } else {
                scalar(settings, key, |limits| match i {
                    0 => compare_scalar(limits, spl, measurements.calibrated),
                    1 => compare_scalar(limits, Some(leq), measurements.calibrated),
                    2 => compare_loudness(
                        limits,
                        unit,
                        measurements.calibrated,
                        loudness.map(|stats| [stats.min_sone, stats.max_sone]),
                    ),
                    _ => compare_loudness(limits, unit, measurements.calibrated, average),
                })
            };
            push(metric, verdict);
        }
    };
    let segments = measurements
        .loudness
        .map_or([None; 2], |loudness| loudness.segments);
    match selection {
        SegmentSelection::Enabled(steady, ..)
            if steady.aggregation_mode == AggregationMode::SeparateSegments =>
        {
            for (i, (limits, metrics)) in [
                (
                    &steady.segment3_limits,
                    [
                        SplSegment3,
                        SplAverageSegment3,
                        LoudnessSegment3,
                        LoudnessAverageSegment3,
                    ],
                ),
                (
                    &steady.segment4_limits,
                    [
                        SplSegment4,
                        SplAverageSegment4,
                        LoudnessSegment4,
                        LoudnessAverageSegment4,
                    ],
                ),
            ]
            .into_iter()
            .enumerate()
            {
                let limits = serde_json::to_value(limits).expect("validated finite segment limits");
                scalars(
                    &limits,
                    metrics,
                    steady_spl.extrema[i]
                        .as_ref()
                        .map(|bounds| bounds.as_slice()),
                    steady_spl.leq[i].as_slice(),
                    segments[i],
                    segments[i].map(|stats| [stats.average_sone; 2]),
                );
            }
        }
        _ => {
            let headline = measurements
                .loudness
                .and_then(|loudness| loudness.statistics);
            let mut average = headline.map(|stats| [stats.average_sone; 2]);
            let mut leq = measurements.spl_average.map(|leq| [leq; 2]);
            if matches!(selection, SegmentSelection::Enabled(steady, Ok(_), _) if steady.aggregation_mode == AggregationMode::MaxOfSegments)
            {
                leq = steady_spl.leq[0]
                    .zip(steady_spl.leq[1])
                    .map(|(a, b)| [a.min(b), a.max(b)]);
                average = segments[0].zip(segments[1]).map(|(a, b)| {
                    [
                        a.average_sone.min(b.average_sone),
                        a.average_sone.max(b.average_sone),
                    ]
                });
            }
            scalars(
                config,
                [Spl, SplAverage, Loudness, LoudnessAverage],
                measurements.spl_trace,
                leq.as_ref().map_or(&[], |bounds| bounds.as_slice()),
                headline,
                average,
            );
        }
    }
    for (metric, verdict) in checks {
        push(metric, verdict);
    }
    result.sort_by_key(|check| check.metric as u8);
    result
}

struct Bounds {
    lower: Option<f64>,
    upper: Option<f64>,
}

fn scalar(
    config: &Value,
    metric: &str,
    compare: impl FnOnce(Bounds) -> Outcome,
) -> Option<Outcome> {
    let enabled_bound = |direction| match config.get(format!("{metric}_{direction}_enabled")) {
        None | Some(Value::Bool(false) | Value::Null) => Ok(None),
        Some(Value::Bool(true)) => config
            .get(format!("{metric}_{direction}_limit"))
            .and_then(|value| float_value(value).ok().flatten())
            .filter(|bound| bound.is_finite())
            .map(Some)
            .ok_or("已启用的限值不是有限数字"),
        _ => Err("限值开关无效"),
    };
    let (lower, upper) = match (enabled_bound("lower"), enabled_bound("upper")) {
        (Ok(lower), Ok(upper)) => (lower, upper),
        (Err(error), _) | (_, Err(error)) => return Some(Err(error.into())),
    };
    if lower.is_none() && upper.is_none() {
        return None;
    }
    if matches!((lower, upper), (Some(lower), Some(upper)) if lower > upper) {
        return Some(Err("下限大于上限".into()));
    }
    Some(compare(Bounds { lower, upper }))
}

fn compare_scalar(limits: Bounds, samples: Option<&[f64]>, calibrated: bool) -> Outcome {
    if !calibrated {
        return Err("缺少有效的麦克风校准值，无法比较声压限值".into());
    }
    let samples = samples
        .filter(|samples| !samples.is_empty())
        .ok_or("没有可评估的声压值")?;
    // The SPL detector uses -infinity to represent zero mean square.
    if samples
        .iter()
        .any(|&value| !value.is_finite() && value != f64::NEG_INFINITY)
    {
        return Err("声压计算存在无效值".into());
    }
    let minimum = samples
        .iter()
        .copied()
        .reduce(f64::min)
        .expect("nonempty samples");
    let maximum = samples
        .iter()
        .copied()
        .reduce(f64::max)
        .expect("nonempty samples");
    if let Some(bound) = limits.lower.filter(|&bound| minimum < bound) {
        return Ok(Some(format!(
            "最低声压 {minimum:.2} dB SPL 低于下限 {bound:.2} dB SPL"
        )));
    }
    if let Some(bound) = limits.upper.filter(|&bound| maximum > bound) {
        return Ok(Some(format!(
            "最高声压 {maximum:.2} dB SPL 高于上限 {bound:.2} dB SPL"
        )));
    }
    Ok(None)
}

fn compare_loudness(
    limits: Bounds,
    unit: Option<crate::loudness_units::LoudnessUnit>,
    calibrated: bool,
    extrema: Option<[f64; 2]>,
) -> Outcome {
    if !calibrated {
        return Err("缺少有效的麦克风校准值，无法比较响度限值".into());
    }
    let unit = unit.ok_or("响度限值单位无效")?;
    let convert = |bound: Option<f64>| {
        bound
            .map(|bound| unit.to_sone(bound).ok_or("响度限值无法换算成 sone"))
            .transpose()
    };
    let lower = convert(limits.lower)?;
    let upper = convert(limits.upper)?;
    let [minimum, maximum] = extrema.ok_or("没有可评估的响度值")?;
    if let Some(bound) = lower.filter(|&bound| minimum < bound) {
        return Ok(Some(format!(
            "响度 {minimum:.2} sone 低于下限 {bound:.2} sone"
        )));
    }
    if let Some(bound) = upper.filter(|&bound| maximum > bound) {
        return Ok(Some(format!(
            "响度 {maximum:.2} sone 高于上限 {bound:.2} sone"
        )));
    }
    Ok(None)
}

fn spectral(
    config: &Value,
    prefix: &str,
    spectra: (Option<&Spectrum>, Option<&Spectrum>),
    calibrated: bool,
    source_channel: u16,
    reference_db: f64,
    metric: Metric,
) -> Option<Outcome> {
    let tables =
        match limit_judgment::parse_json_tables(config.get(format!("{prefix}_band_limits"))) {
            Ok(tables) if tables.is_empty() => return None,
            Ok(tables) => tables,
            Err(reason) => return Some(Err(reason)),
        };
    let mode = golden::mode(config.get(format!("{prefix}_golden_mode")));
    Some(compare_spectrum(
        spectra,
        mode,
        calibrated,
        source_channel,
        metric,
        reference_db,
        &tables,
    ))
}

fn compare_spectrum(
    (spectrum, golden): (Option<&Spectrum>, Option<&Spectrum>),
    mode: GoldenMode,
    calibrated: bool,
    source_channel: u16,
    metric: Metric,
    reference_db: f64,
    tables: &[LimitTable],
) -> Outcome {
    if !calibrated {
        return Err("缺少有效的麦克风校准值，无法比较绝对频带限值".into());
    }
    let spectrum = spectrum.ok_or("没有可评估的频带值")?;
    let physical_index = usize::from(source_channel);
    let channel = limit_judgment::resolve_channels(&[physical_index], &[(physical_index, 0)], 1)
        .map_err(|error| error.to_string())?[0];
    let levels: Vec<_> = spectrum
        .levels_db
        .iter()
        .map(|level| level - reference_db)
        .collect();
    let result = if mode == GoldenMode::Off {
        limit_judgment::compare(
            channel,
            metric,
            mode,
            &spectrum.frequencies,
            &levels,
            tables,
        )
    } else {
        let golden = golden.ok_or("无法使用已绑定的黄金样本计算参考限值")?;
        let golden_levels: Vec<_> = golden
            .levels_db
            .iter()
            .map(|level| level - reference_db)
            .collect();
        limit_judgment::compare_with_reference(
            channel,
            metric,
            mode,
            &spectrum.frequencies,
            &levels,
            ReferenceBins {
                frequencies: &golden.frequencies,
                levels_db: &golden_levels,
            },
            tables,
        )
    }
    .map_err(|error| error.to_string())?;
    let mut failures = result.bands.iter().filter(|band| !band.passed);
    let Some(first) = failures.next() else {
        return Ok(None);
    };
    let count = 1 + failures.count();
    let unit = if mode == GoldenMode::Delta {
        "dB"
    } else {
        "dB SPL"
    };
    Ok(Some(format!(
        "{count} 个频点超限，首个为 {:.2} Hz、{:.2} {unit}",
        first.frequency, first.level,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_curve_without_its_golden_reference_stays_unavailable() {
        let measured = Spectrum {
            frequencies: vec![100.0, 200.0],
            levels_db: vec![90.0, 93.0],
        };
        let mut config = serde_json::json!({
            "fft_band_limits": [{"kind":"upper", "points":[{"freq":100.0,"limit":6.0},{"freq":200.0,"limit":6.0}]}],
        });
        for mode in ["delta", "absolute"] {
            config["fft_golden_mode"] = serde_json::json!(mode);
            assert_eq!(
                spectral(
                    &config,
                    "fft",
                    (Some(&measured), None),
                    true,
                    0,
                    0.0,
                    Metric::Fft
                ),
                Some(Err("无法使用已绑定的黄金样本计算参考限值".into())),
            );
        }
    }

    #[test]
    fn a_valid_silent_spl_measurement_is_below_only_a_lower_bound() {
        let silence = [f64::NEG_INFINITY];
        assert_eq!(
            compare_scalar(
                Bounds {
                    lower: None,
                    upper: Some(50.0)
                },
                Some(&silence),
                true
            ),
            Ok(None)
        );
        assert!(compare_scalar(
            Bounds {
                lower: Some(0.0),
                upper: None
            },
            Some(&silence),
            true
        )
        .unwrap()
        .is_some());
        assert!(compare_scalar(
            Bounds {
                lower: None,
                upper: Some(50.0)
            },
            Some(&[f64::NAN]),
            true
        )
        .is_err());
    }
}
