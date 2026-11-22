//! Distribution of one historical metric across all selected models and channels.

#[derive(Debug, Default)]
pub(crate) struct Distribution {
    pub(crate) n: usize,
    pub(crate) mean: Option<f64>,
    pub(crate) std: Option<f64>,
    pub(crate) min: Option<f64>,
    pub(crate) max: Option<f64>,
    pub(crate) p5: Option<f64>,
    pub(crate) p50: Option<f64>,
    pub(crate) p95: Option<f64>,
    pub(crate) histogram_bins: Vec<f64>,
    pub(crate) histogram_counts: Vec<usize>,
    pub(crate) normal_x: Vec<f64>,
    pub(crate) normal_y: Vec<f64>,
    /// Positions in the input slice, in input order.
    pub(crate) outlier_indices: Vec<usize>,
}

/// The caller supplies only rows whose status is `ok` for this metric.
/// Non-finite samples are omitted from the distribution and outlier test.
pub(crate) fn compute(values: &[f64]) -> Distribution {
    let mut sorted: Vec<f64> = values
        .iter()
        .copied()
        .filter(|value| value.is_finite())
        .collect();
    let n = sorted.len();
    if n == 0 {
        return Distribution {
            histogram_bins: vec![0.0, 1.0],
            histogram_counts: vec![0],
            ..Distribution::default()
        };
    }
    sorted.sort_unstable_by(f64::total_cmp);
    let min = sorted[0];
    let max = sorted[n - 1];
    let (mean, std) = sample_moments(&sorted, min, max);
    let p5 = percentile(&sorted, 0.05);
    let p50 = percentile(&sorted, 0.50);
    let p95 = percentile(&sorted, 0.95);
    let (histogram_bins, histogram_counts) = histogram(&sorted, min, max);
    let (normal_x, normal_y) = normal_curve(n, mean, std, min, max, &histogram_bins);

    let std_bounds = std.map(|std| {
        let margin = 3.0 * std;
        if margin.is_finite() {
            (mean - margin, mean + margin)
        } else {
            (std.mul_add(-3.0, mean), std.mul_add(3.0, mean))
        }
    });
    let outlier_indices = values
        .iter()
        .enumerate()
        .filter_map(|(index, &value)| {
            let outside_std = std_bounds.is_some_and(|(low, high)| value < low || value > high);
            let outside_percentiles = n >= 20 && (value < p5 || value > p95);
            (value.is_finite() && (outside_std || outside_percentiles)).then_some(index)
        })
        .collect();

    Distribution {
        n,
        mean: Some(mean),
        std,
        min: Some(min),
        max: Some(max),
        p5: Some(p5),
        p50: Some(p50),
        p95: Some(p95),
        histogram_bins,
        histogram_counts,
        normal_x,
        normal_y,
        outlier_indices,
    }
}

fn sample_moments(values: &[f64], min: f64, max: f64) -> (f64, Option<f64>) {
    let n = values.len();
    if min == max {
        return (min, (n >= 2).then_some(0.0));
    }
    let scale = min.abs().max(max.abs());
    let mut mean = compensated_sum(values.iter().copied()) / n as f64;
    if !mean.is_finite() {
        let scaled_mean = compensated_sum(values.iter().map(|value| value / scale)) / n as f64;
        mean = scaled_mean.clamp(-1.0, 1.0) * scale;
    }
    mean = mean.clamp(min, max);

    let divisor = (n - 1) as f64;
    let variance = values
        .iter()
        .map(|value| (value - mean).powi(2))
        .sum::<f64>()
        / divisor;
    let std = if variance.is_finite() && variance >= f64::MIN_POSITIVE {
        variance.sqrt()
    } else {
        // Variance itself can overflow or underflow even when its root fits.
        let scaled_squares: f64 = values
            .iter()
            .map(|value| {
                let difference = value - mean;
                if difference.is_finite() {
                    difference / scale
                } else {
                    value / scale - mean / scale
                }
            })
            .map(|difference| difference * difference)
            .sum();
        (scaled_squares / divisor).sqrt() * scale
    };
    (mean, std.is_finite().then_some(std))
}

fn compensated_sum(values: impl Iterator<Item = f64>) -> f64 {
    let mut sum = 0.0_f64;
    let mut rounding_error = 0.0;
    for value in values {
        let next = sum + value;
        if !next.is_finite() {
            return next;
        }
        rounding_error += if sum.abs() >= value.abs() {
            (sum - next) + value
        } else {
            (value - next) + sum
        };
        sum = next;
    }
    sum + rounding_error
}

fn percentile(sorted: &[f64], fraction: f64) -> f64 {
    let position = (sorted.len() - 1) as f64 * fraction;
    let left = position as usize;
    let right = (left + 1).min(sorted.len() - 1);
    let weight = position - left as f64;
    let low = sorted[left];
    let high = sorted[right];
    let span = high - low;
    if !span.is_finite() {
        low * (1.0 - weight) + high * weight
    } else if weight < 0.5 {
        low + span * weight
    } else {
        high - span * (1.0 - weight)
    }
}

fn histogram(sorted: &[f64], min: f64, max: f64) -> (Vec<f64>, Vec<usize>) {
    if min == max {
        let mut low = min - 0.5;
        let mut high = max + 0.5;
        // At large magnitudes a half-unit expansion can round back to min.
        if low == high {
            low = min.next_down().max(f64::MIN);
            high = max.next_up().min(f64::MAX);
        }
        return (vec![low, high], vec![sorted.len()]);
    }

    let q1 = percentile(sorted, 0.25);
    let q3 = percentile(sorted, 0.75);
    let mut span = max - min;
    let mut iqr = q3 - q1;
    if !span.is_finite() {
        // A common rescaling keeps the width selection unchanged.
        span = max * 0.5 - min * 0.5;
        iqr = q3 * 0.5 - q1 * 0.5;
    }
    let n = sorted.len() as f64;
    // NumPy 2.4.2 auto bins use a floor on the Freedman–Diaconis width so
    // a narrow cluster plus a distant point cannot create billions of bins.
    let fd_width = iqr * (2.0 * n.powf(-1.0 / 3.0));
    let sturges_width = span / (n.log2() + 1.0);
    let auto_width = sturges_width.min(fd_width.max((span / n.sqrt()) * 0.5));
    let mut bins = if auto_width > 0.0 {
        (span / auto_width).ceil() as usize
    } else {
        1
    };

    // Adjacent f64 values can leave too few distinct edges for this estimate.
    let edges = loop {
        let edges = linspace(min, max, bins);
        if edges.windows(2).all(|edge| edge[0] < edge[1]) {
            break edges;
        }
        bins = (bins / 2).max(1);
    };
    let mut counts = vec![0; bins];
    let mut bin = 0;
    for &value in sorted {
        // All intervals are left-closed and right-open except the last one.
        while bin + 1 < bins && value >= edges[bin + 1] {
            bin += 1;
        }
        counts[bin] += 1;
    }
    (edges, counts)
}

fn linspace(low: f64, high: f64, intervals: usize) -> Vec<f64> {
    let span = high - low;
    let step = span / intervals as f64;
    let mut result = Vec::with_capacity(intervals + 1);
    result.push(low);
    for index in 1..intervals {
        let weight = index as f64 / intervals as f64;
        let value = if !span.is_finite() {
            low * (1.0 - weight) + high * weight
        } else if step == 0.0 {
            low + span * weight
        } else {
            low + step * index as f64
        };
        result.push(value);
    }
    result.push(high);
    result
}

fn normal_curve(
    n: usize,
    mean: f64,
    std: Option<f64>,
    min: f64,
    max: f64,
    histogram_bins: &[f64],
) -> (Vec<f64>, Vec<f64>) {
    let Some(std) = std.filter(|&std| n >= 5 && std > 0.0) else {
        return (Vec::new(), Vec::new());
    };
    let width = histogram_bins
        .windows(2)
        .map(|edge| edge[1] - edge[0])
        .find(|width| width.is_finite() && *width > 0.0);
    let Some(width) = width else {
        return (Vec::new(), Vec::new());
    };
    let low = min.min(mean - 4.0 * std);
    let high = max.max(mean + 4.0 * std);
    let height = (width / std) * (n as f64 / (2.0 * std::f64::consts::PI).sqrt());
    if !low.is_finite() || !high.is_finite() || low >= high || !height.is_finite() {
        return (Vec::new(), Vec::new());
    }

    let x = linspace(low, high, 100);
    let y = x
        .iter()
        .map(|&value| {
            let difference = value - mean;
            let z = if difference.is_finite() {
                difference / std
            } else {
                value / std - mean / std
            };
            height * (-0.5 * z * z).exp()
        })
        .collect();
    (x, y)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn near(actual: f64, expected: f64) {
        assert!((actual - expected).abs() < 1e-12, "{actual} != {expected}");
    }

    #[test]
    fn empty_singleton_and_constant_match_the_legacy_histogram() {
        let empty = compute(&[f64::NAN, f64::INFINITY, f64::NEG_INFINITY]);
        assert_eq!(empty.n, 0);
        assert_eq!(
            (empty.mean, empty.std, empty.min, empty.max),
            (None, None, None, None)
        );
        assert_eq!((empty.p5, empty.p50, empty.p95), (None, None, None));
        assert_eq!(empty.histogram_bins, [0.0, 1.0]);
        assert_eq!(empty.histogram_counts, [0]);
        assert!(empty.normal_x.is_empty() && empty.normal_y.is_empty());
        assert!(empty.outlier_indices.is_empty());

        let one = compute(&[7.0, f64::NAN]);
        assert_eq!(one.n, 1);
        assert_eq!(one.mean, Some(7.0));
        assert_eq!(one.std, None);
        assert_eq!(
            (one.p5, one.p50, one.p95),
            (Some(7.0), Some(7.0), Some(7.0))
        );
        assert_eq!(one.histogram_bins, [6.5, 7.5]);
        assert_eq!(one.histogram_counts, [1]);

        let constant = compute(&[3.0; 21]);
        assert_eq!(constant.std, Some(0.0));
        assert_eq!(constant.histogram_bins, [2.5, 3.5]);
        assert_eq!(constant.histogram_counts, [21]);
        assert!(constant.normal_x.is_empty() && constant.normal_y.is_empty());
        assert!(constant.outlier_indices.is_empty());
    }

    #[test]
    fn linear_percentiles_sample_sd_and_fitted_normal_match_reference() {
        let report = compute(&(0..20).map(f64::from).collect::<Vec<_>>());
        assert_eq!(report.n, 20);
        assert_eq!((report.min, report.max), (Some(0.0), Some(19.0)));
        near(report.mean.unwrap(), 9.5);
        near(report.std.unwrap(), 5.916_079_783_099_616);
        near(report.p5.unwrap(), 0.95);
        near(report.p50.unwrap(), 9.5);
        near(report.p95.unwrap(), 18.05);
        assert_eq!(report.histogram_counts, [4, 3, 3, 3, 3, 4]);
        assert_eq!(report.histogram_bins.len(), 7);
        near(report.histogram_bins[1], 19.0 / 6.0);
        assert_eq!((report.normal_x.len(), report.normal_y.len()), (101, 101));
        near(report.normal_x[0], -14.164_319_132_398_465);
        near(report.normal_x[50], 9.5);
        near(report.normal_x[100], 33.164_319_132_398_46);
        near(report.normal_y[50], 4.270_791_698_516_659);
        assert_eq!(report.outlier_indices, [0, 19]);
    }

    #[test]
    fn auto_histogram_caps_freedman_diaconis_and_uses_half_open_bins() {
        let cluster = compute(&[0.0, 0.001, 0.002, 0.003, 500.0]);
        assert_eq!(
            cluster.histogram_bins,
            [0.0, 100.0, 200.0, 300.0, 400.0, 500.0]
        );
        assert_eq!(cluster.histogram_counts, [4, 0, 0, 0, 1]);

        let repeated = compute(&[0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 50.0]);
        assert_eq!(repeated.histogram_counts, [7, 0, 0, 0, 0, 1]);
        let on_edges = compute(&[0.0, 1.0, 2.0, 3.0, 4.0]);
        assert_eq!(on_edges.histogram_bins, [0.0, 1.0, 2.0, 3.0, 4.0]);
        assert_eq!(on_edges.histogram_counts, [1, 1, 1, 2]);
    }

    #[test]
    fn outlier_rules_use_strict_limits_and_retain_original_positions() {
        let mut exact_bounds = vec![0.0; 17];
        exact_bounds.extend([-3.0, 3.0]);
        let report = compute(&exact_bounds);
        assert_eq!(report.std, Some(1.0));
        assert!(report.outlier_indices.is_empty());

        let mut only_std = vec![0.0; 12];
        only_std.insert(3, 100.0);
        only_std.insert(0, f64::NAN);
        assert_eq!(compute(&only_std).outlier_indices, [4]);

        let mut outside_percentiles = vec![1.0; 18];
        outside_percentiles.insert(4, 2.0);
        outside_percentiles.insert(13, 0.0);
        let report = compute(&outside_percentiles);
        assert_eq!(report.outlier_indices, [4, 13]);
    }

    #[test]
    fn extreme_finite_inputs_keep_finite_stats_and_valid_histogram_edges() {
        let extremes = compute(&[f64::MIN, 0.0, f64::MAX]);
        assert_eq!(extremes.mean, Some(0.0));
        assert_eq!(extremes.std, Some(f64::MAX));
        assert_eq!(extremes.histogram_counts.iter().sum::<usize>(), 3);
        assert!(extremes
            .histogram_bins
            .iter()
            .all(|value| value.is_finite()));
        assert!(extremes
            .histogram_bins
            .windows(2)
            .all(|edge| edge[0] < edge[1]));
        assert_eq!(compute(&[f64::MIN, f64::MAX]).std, None);

        let near_max = compute(&[f64::MAX.next_down(), f64::MAX]);
        assert_eq!(near_max.histogram_counts, [2]);
        assert!(near_max.histogram_bins[0] < near_max.histogram_bins[1]);
        let constant = compute(&[f64::MAX; 5]);
        assert_eq!(constant.histogram_counts, [5]);
        assert!(constant.histogram_bins[0] < constant.histogram_bins[1]);

        let tiny = compute(&[-1e-275, 1e-275]);
        near(tiny.std.unwrap() / 1e-275, 2.0_f64.sqrt());
    }
}
