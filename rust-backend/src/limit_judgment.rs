//! Partial, bounded FFT/third-octave limit comparison for analysis workers.
//!
//! Only *already-calculated absolute SPL dB* values and typed limit points are
//! accepted by the comparison routines. The shared parser reads current and
//! legacy control-point formats. FFT/octave calculation, calibration, window
//! selection, reference loading, AI, and the
//! overall test verdict are outside this module. Run comparisons outside the
//! capture and WAV writer threads.
//!
//! The legacy engine filters non-finite measured bins. Here they are errors:
//! silently omitting a broken bin could otherwise produce a false pass.

use std::collections::{HashMap, HashSet};
use std::fmt;

use serde_json::Value;

const MAX_CHANNELS: usize = 256;
pub(crate) const MAX_TABLES: usize = 32;
pub(crate) const MAX_CONTROL_POINTS: usize = 4096;
const MAX_MEASUREMENTS: usize = 262_145;
const MAX_TABLE_EVALUATIONS: usize = 4_000_000;
const CANCELLATION_BINS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitError {
    Cancelled,
    InvalidMapping,
    MissingChannel,
    DuplicateChannel,
    TooManyChannels,
    UnsupportedGoldenMode,
    ReferenceAxisMismatch,
    AxisLengthMismatch,
    NonFiniteMeasurement,
    InvalidControlPoint,
    InsufficientControlPoints,
    CrossingLimits,
    NoEvaluablePoints,
    UncoveredLimitTable,
    ResourceLimit,
    NumericalInstability,
    AllocationFailed,
}

impl fmt::Display for LimitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Cancelled => "limit comparison was cancelled",
            Self::InvalidMapping => "invalid or ambiguous physical-channel mapping",
            Self::MissingChannel => "mapped channel is outside the audio buffer",
            Self::DuplicateChannel => "physical channels or buffer columns are duplicated",
            Self::TooManyChannels => "too many channels",
            Self::UnsupportedGoldenMode => "golden-reference mode requires verified reference bins",
            Self::ReferenceAxisMismatch => "measured and reference frequency axes differ",
            Self::AxisLengthMismatch => "frequency and level arrays have different lengths",
            Self::NonFiniteMeasurement => "frequency or level contains a non-finite value",
            Self::InvalidControlPoint => {
                "limit control points must be finite and frequencies positive"
            }
            Self::InsufficientControlPoints => "a nonempty table needs two distinct frequencies",
            Self::CrossingLimits => "lower limits must be strictly below upper limits",
            Self::NoEvaluablePoints => "no measured frequency is covered by the limit tables",
            Self::UncoveredLimitTable => {
                "at least one configured limit table has no measured frequency"
            }
            Self::ResourceLimit => "limit comparison exceeds its bounded work budget",
            Self::NumericalInstability => "limit interpolation is numerically unstable",
            Self::AllocationFailed => "cannot allocate limit-comparison buffers",
        })
    }
}
impl std::error::Error for LimitError {}
type Result<T> = std::result::Result<T, LimitError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedChannel {
    physical_index: usize,
    buffer_column: usize,
}
impl ResolvedChannel {
    pub fn physical_index(&self) -> usize {
        self.physical_index
    }
    pub fn buffer_column(&self) -> usize {
        self.buffer_column
    }
}

/// Preserve the physical index for the result while locating its buffer column.
/// Missing map entries use the legacy identity fallback. Duplicate selected
/// channels/columns and out-of-range columns fail rather than guess.
pub fn resolve_channels(
    selected: &[usize],
    mapping: &[(usize, usize)],
    buffer_columns: usize,
) -> Result<Vec<ResolvedChannel>> {
    if selected.len() > MAX_CHANNELS
        || mapping.len() > MAX_CHANNELS
        || buffer_columns > MAX_CHANNELS
    {
        return Err(LimitError::TooManyChannels);
    }
    let mut map = HashMap::new();
    map.try_reserve(mapping.len())
        .map_err(|_| LimitError::AllocationFailed)?;
    for &(physical, column) in mapping {
        if physical >= MAX_CHANNELS
            || column >= buffer_columns
            || map.insert(physical, column).is_some()
        {
            return Err(LimitError::InvalidMapping);
        }
    }
    let mut seen_physical = HashSet::new();
    let mut seen_columns = HashSet::new();
    seen_physical
        .try_reserve(selected.len())
        .map_err(|_| LimitError::AllocationFailed)?;
    seen_columns
        .try_reserve(selected.len())
        .map_err(|_| LimitError::AllocationFailed)?;
    let mut resolved = reserved_vec(selected.len())?;
    for &physical in selected {
        if physical >= MAX_CHANNELS {
            return Err(LimitError::InvalidMapping);
        }
        if !seen_physical.insert(physical) {
            return Err(LimitError::DuplicateChannel);
        }
        let column = map.get(&physical).copied().unwrap_or(physical);
        if column >= buffer_columns {
            return Err(LimitError::MissingChannel);
        }
        if !seen_columns.insert(column) {
            return Err(LimitError::DuplicateChannel);
        }
        resolved.push(ResolvedChannel {
            physical_index: physical,
            buffer_column: column,
        });
    }
    Ok(resolved)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metric {
    Fft,
    Octave,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoldenMode {
    Off,
    Absolute,
    Delta,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitKind {
    Lower,
    Upper,
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LimitPoint {
    pub frequency: f64,
    pub limit: f64,
}
#[derive(Debug, Clone, PartialEq)]
pub struct LimitTable {
    pub kind: LimitKind,
    pub points: Vec<LimitPoint>,
}

/// Helper for old two-sided `{freq, lower, upper}` rows. Validation and
/// sorting are still performed by `compare` before these are used.
pub fn legacy_two_sided_tables(rows: &[(f64, f64, f64)]) -> Result<Vec<LimitTable>> {
    if rows.len() > MAX_CONTROL_POINTS / 2 {
        return Err(LimitError::ResourceLimit);
    }
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let mut lower = reserved_vec(rows.len())?;
    let mut upper = reserved_vec(rows.len())?;
    for &(frequency, low, high) in rows {
        lower.push(LimitPoint {
            frequency,
            limit: low,
        });
        upper.push(LimitPoint {
            frequency,
            limit: high,
        });
    }
    let mut tables = reserved_vec(2)?;
    tables.push(LimitTable {
        kind: LimitKind::Lower,
        points: lower,
    });
    tables.push(LimitTable {
        kind: LimitKind::Upper,
        points: upper,
    });
    Ok(tables)
}

#[derive(Debug, Clone, PartialEq)]
pub struct BandResult {
    pub frequency: f64,
    pub level: f64,
    pub lower: Option<f64>,
    pub upper: Option<f64>,
    pub passed: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LimitComparison {
    pub channel: ResolvedChannel,
    pub metric: Metric,
    pub constrained: bool,
    pub active_count: usize,
    /// FFT retains failed points only; octave retains every active point.
    pub bands: Vec<BandResult>,
}
impl LimitComparison {
    /// `None` means no limits were enabled, not a measured pass.
    pub fn passed(&self) -> Option<bool> {
        self.constrained
            .then(|| self.bands.iter().all(|band| band.passed))
    }
}

#[derive(Debug, Clone, Copy)]
struct FrequencyGroup {
    frequency: f64,
    first: f64,
    last: f64,
    conservative: f64,
}
#[derive(Debug)]
struct NormalizedTable {
    kind: LimitKind,
    points: Vec<FrequencyGroup>,
}

/// Read grouped curves or a legacy paired lower/upper table in source order.
pub fn parse_json_tables(raw: Option<&Value>) -> std::result::Result<Vec<LimitTable>, String> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let rows = raw.as_array().ok_or("频带限制表必须是列表")?;
    let Some(first) = rows.first() else {
        return Ok(Vec::new());
    };
    let legacy = |row: &Value| {
        row.get("freq").is_some()
            && row.get("lower").is_some()
            && row.get("upper").is_some()
            && row.get("kind").is_none()
            && row.get("points").is_none()
    };
    let number = |value: &Value| {
        value
            .as_f64()
            .filter(|value| value.is_finite())
            .ok_or("频带限值和频率必须是有限数字")
    };
    if legacy(first) {
        if rows.len() > MAX_CONTROL_POINTS / 2 {
            return Err("旧版频带限制表超出处理容量".into());
        }
        let points: std::result::Result<Vec<_>, &str> = rows
            .iter()
            .map(|row| {
                if !legacy(row) {
                    return Err("频带限制表混用了不同格式或缺少字段");
                }
                Ok((
                    number(&row["freq"])?,
                    number(&row["lower"])?,
                    number(&row["upper"])?,
                ))
            })
            .collect();
        return legacy_two_sided_tables(&points?).map_err(|error| error.to_string());
    }
    let mut count = 0;
    let mut tables = Vec::new();
    for row in rows {
        if ["freq", "lower", "upper"]
            .iter()
            .any(|key| row.get(key).is_some())
        {
            return Err("频带限制表混用了不同格式或缺少字段".into());
        }
        let kind = row.get("kind").ok_or("频带限制表缺少上下限类型")?;
        let points = row["points"].as_array().ok_or("频带限制表频点必须是列表")?;
        if points.is_empty() {
            continue;
        }
        let kind = match kind.as_str() {
            Some("lower") => LimitKind::Lower,
            Some("upper") => LimitKind::Upper,
            _ => return Err("频带限制表类型必须是上限或下限".into()),
        };
        count += points.len();
        if tables.len() == MAX_TABLES || count > MAX_CONTROL_POINTS {
            return Err("频带限制表超出处理容量".into());
        }
        let points: std::result::Result<Vec<_>, &str> = points
            .iter()
            .map(|point| {
                Ok(LimitPoint {
                    frequency: number(&point["freq"])?,
                    limit: number(&point["limit"])?,
                })
            })
            .collect();
        tables.push(LimitTable {
            kind,
            points: points?,
        });
    }
    Ok(tables)
}

fn reserved_vec<T>(capacity: usize) -> Result<Vec<T>> {
    let mut values = Vec::new();
    values
        .try_reserve_exact(capacity)
        .map_err(|_| LimitError::AllocationFailed)?;
    Ok(values)
}

fn normalize(tables: &[LimitTable]) -> Result<Vec<NormalizedTable>> {
    if tables.len() > MAX_TABLES {
        return Err(LimitError::ResourceLimit);
    }
    let mut total = 0usize;
    let mut normalized = reserved_vec(tables.len())?;
    for table in tables {
        total = total
            .checked_add(table.points.len())
            .ok_or(LimitError::ResourceLimit)?;
        if total > MAX_CONTROL_POINTS {
            return Err(LimitError::ResourceLimit);
        }
        if table.points.is_empty() {
            continue;
        }
        if table.points.iter().any(|point| {
            !point.frequency.is_finite() || point.frequency <= 0.0 || !point.limit.is_finite()
        }) {
            return Err(LimitError::InvalidControlPoint);
        }
        let mut sorted = reserved_vec(table.points.len())?;
        sorted.extend(table.points.iter().copied().enumerate());
        // Keep the original order of duplicates without stable sort's possible
        // heap allocation: the unique source index breaks frequency ties.
        sorted.sort_unstable_by(|(left_index, left), (right_index, right)| {
            left.frequency
                .total_cmp(&right.frequency)
                .then_with(|| left_index.cmp(right_index))
        });
        let mut groups: Vec<FrequencyGroup> = reserved_vec(sorted.len())?;
        for (_, point) in sorted {
            if let Some(last) = groups
                .last_mut()
                .filter(|last| last.frequency == point.frequency)
            {
                last.last = point.limit;
                last.conservative = match table.kind {
                    LimitKind::Lower => last.conservative.max(point.limit),
                    LimitKind::Upper => last.conservative.min(point.limit),
                };
            } else {
                groups.push(FrequencyGroup {
                    frequency: point.frequency,
                    first: point.limit,
                    last: point.limit,
                    conservative: point.limit,
                });
            }
        }
        if groups.len() < 2 {
            return Err(LimitError::InsufficientControlPoints);
        }
        normalized.push(NormalizedTable {
            kind: table.kind,
            points: groups,
        });
    }
    Ok(normalized)
}

fn table_limit(table: &NormalizedTable, frequency: f64) -> Result<Option<f64>> {
    let index = table
        .points
        .partition_point(|point| point.frequency < frequency);
    if let Some(point) = table
        .points
        .get(index)
        .filter(|point| point.frequency == frequency)
    {
        return Ok(Some(point.conservative));
    }
    if index == 0 || index == table.points.len() {
        return Ok(None);
    }
    let left = table.points[index - 1];
    let right = table.points[index];
    let ratio = (frequency - left.frequency) / (right.frequency - left.frequency);
    let value = left.last + ratio * (right.first - left.last);
    if !ratio.is_finite() || !value.is_finite() {
        return Err(LimitError::NumericalInstability);
    }
    Ok(Some(value))
}

fn bounds_at(
    tables: &[NormalizedTable],
    frequency: f64,
    mut coverage: Option<&mut [bool]>,
) -> Result<(Option<f64>, Option<f64>)> {
    let (mut lower, mut upper): (Option<f64>, Option<f64>) = (None, None);
    for (index, table) in tables.iter().enumerate() {
        if let Some(limit) = table_limit(table, frequency)? {
            if let Some(covered) = coverage.as_deref_mut() {
                covered[index] = true;
            }
            match table.kind {
                LimitKind::Lower => lower = Some(lower.map_or(limit, |value| value.max(limit))),
                LimitKind::Upper => upper = Some(upper.map_or(limit, |value| value.min(limit))),
            }
        }
    }
    if matches!((lower, upper), (Some(low), Some(high)) if low >= high) {
        return Err(LimitError::CrossingLimits);
    }
    Ok((lower, upper))
}

fn validate_crossing(tables: &[NormalizedTable], cancelled: &impl Fn() -> bool) -> Result<()> {
    if !tables.iter().any(|t| t.kind == LimitKind::Lower)
        || !tables.iter().any(|t| t.kind == LimitKind::Upper)
    {
        return Ok(());
    }
    let total: usize = tables.iter().map(|table| table.points.len()).sum();
    if total
        .checked_mul(tables.len())
        .is_none_or(|work| work > MAX_TABLE_EVALUATIONS)
    {
        return Err(LimitError::ResourceLimit);
    }
    let mut candidates = reserved_vec(total)?;
    for table in tables {
        candidates.extend(table.points.iter().map(|point| point.frequency));
    }
    candidates.sort_unstable_by(f64::total_cmp);
    candidates.dedup_by(|left, right| *left == *right);
    // Every pair of table segments is linear between their endpoints. Checking
    // the union of endpoints catches crossings; exact duplicate endpoints use
    // the stricter legacy value and also bound both adjacent one-sided limits.
    for frequencies in candidates.chunks(CANCELLATION_BINS) {
        check_cancelled(cancelled)?;
        for &frequency in frequencies {
            bounds_at(tables, frequency, None)?;
        }
    }
    Ok(())
}

/// Validate saved control points and lower/upper topology without measured
/// samples. Coverage and reference alignment are checked during evaluation.
pub fn validate_tables(tables: &[LimitTable]) -> Result<()> {
    validate_crossing(&normalize(tables)?, &|| false)
}

/// Compare already computed absolute dB bins with typed, untrusted limits.
/// No tables means disabled checks; every nonempty configured table needs at
/// least one covered bin. An uncovered table is unavailable, not a pass.
/// Use `compare_with_reference` for already verified reference bins.
pub fn compare(
    channel: ResolvedChannel,
    metric: Metric,
    golden_mode: GoldenMode,
    frequencies: &[f64],
    levels_db: &[f64],
    tables: &[LimitTable],
) -> Result<LimitComparison> {
    if golden_mode != GoldenMode::Off {
        return Err(LimitError::UnsupportedGoldenMode);
    }
    compare_bins(
        channel,
        metric,
        GoldenMode::Off,
        frequencies,
        levels_db,
        None,
        tables,
    )
}

/// Full-resolution reference levels on the same frequency bins as the
/// measurement. Callers validate the source binding and compute both spectra
/// using the same sample rate, transform settings and level reference.
pub struct ReferenceBins<'a> {
    pub frequencies: &'a [f64],
    pub levels_db: &'a [f64],
}

pub fn compare_with_reference(
    channel: ResolvedChannel,
    metric: Metric,
    golden_mode: GoldenMode,
    frequencies: &[f64],
    levels_db: &[f64],
    reference: ReferenceBins<'_>,
    tables: &[LimitTable],
) -> Result<LimitComparison> {
    compare_bins(
        channel,
        metric,
        golden_mode,
        frequencies,
        levels_db,
        Some(reference),
        tables,
    )
}

fn compare_bins(
    channel: ResolvedChannel,
    metric: Metric,
    golden_mode: GoldenMode,
    frequencies: &[f64],
    levels_db: &[f64],
    reference: Option<ReferenceBins<'_>>,
    tables: &[LimitTable],
) -> Result<LimitComparison> {
    let (active_count, bands) = evaluate_bins(
        golden_mode,
        frequencies,
        levels_db,
        reference,
        tables,
        metric == Metric::Octave,
        &|| false,
    )?;
    Ok(LimitComparison {
        channel,
        metric,
        constrained: active_count != 0,
        active_count,
        bands,
    })
}

/// Export the exact evaluated rows, including passing FFT bins. A failed or
/// unavailable comparison yields no rows, even if individual bins were covered.
pub(crate) fn compare_all_bins(
    golden_mode: GoldenMode,
    frequencies: &[f64],
    levels_db: &[f64],
    reference: Option<ReferenceBins<'_>>,
    tables: &[LimitTable],
    cancelled: &impl Fn() -> bool,
) -> Result<Vec<BandResult>> {
    evaluate_bins(
        golden_mode,
        frequencies,
        levels_db,
        reference,
        tables,
        true,
        cancelled,
    )
    .map(|(_, bands)| bands)
}

/// Project display-ready effective `(lower_limits_db, upper_limits_db)` onto `frequencies`.
/// In `GoldenMode::Absolute`, includes `limit + reference_db` at every covered bin even when
/// the Golden display overlay toggle is disabled.
pub(crate) fn project_bounds(
    golden_mode: GoldenMode,
    frequencies: &[f64],
    reference: Option<ReferenceBins<'_>>,
    tables: &[LimitTable],
) -> Result<(Option<Vec<Option<f64>>>, Option<Vec<Option<f64>>>)> {
    let tables = normalize(tables)?;
    validate_crossing(&tables, &|| false)?;
    if tables.is_empty() {
        return Ok((None, None));
    }
    if frequencies.len() > MAX_MEASUREMENTS
        || frequencies
            .len()
            .checked_mul(tables.len())
            .is_none_or(|work| work > MAX_TABLE_EVALUATIONS)
    {
        return Err(LimitError::ResourceLimit);
    }
    if frequencies.iter().any(|value| !value.is_finite()) {
        return Err(LimitError::NonFiniteMeasurement);
    }
    let reference_levels = if golden_mode == GoldenMode::Off {
        None
    } else {
        let reference = reference.ok_or(LimitError::UnsupportedGoldenMode)?;
        if reference.frequencies != frequencies || reference.levels_db.len() != frequencies.len() {
            return Err(LimitError::ReferenceAxisMismatch);
        }
        if !reference.levels_db.iter().any(|value| value.is_finite()) {
            return Err(LimitError::NonFiniteMeasurement);
        }
        Some(reference.levels_db)
    };
    let mut lowers = reserved_vec(frequencies.len())?;
    let mut uppers = reserved_vec(frequencies.len())?;
    let mut has_lower = false;
    let mut has_upper = false;
    for (index, &frequency) in frequencies.iter().enumerate() {
        let (mut lower, mut upper) = bounds_at(&tables, frequency, None)?;
        if lower.is_some() || upper.is_some() {
            if let (GoldenMode::Absolute, Some(reference)) = (golden_mode, reference_levels) {
                let ref_level = reference[index];
                if !ref_level.is_finite() {
                    return Err(LimitError::NonFiniteMeasurement);
                }
                lower = lower.map(|limit| limit + ref_level);
                upper = upper.map(|limit| limit + ref_level);
                if lower.is_some_and(|value| !value.is_finite())
                    || upper.is_some_and(|value| !value.is_finite())
                    || matches!((lower, upper), (Some(a), Some(b)) if a >= b)
                {
                    return Err(LimitError::NumericalInstability);
                }
            }
        }
        has_lower |= lower.is_some();
        has_upper |= upper.is_some();
        lowers.push(lower);
        uppers.push(upper);
    }
    Ok((has_lower.then_some(lowers), has_upper.then_some(uppers)))
}

fn check_cancelled(cancelled: &impl Fn() -> bool) -> Result<()> {
    if cancelled() {
        return Err(LimitError::Cancelled);
    }
    Ok(())
}

fn evaluate_bins(
    golden_mode: GoldenMode,
    frequencies: &[f64],
    levels_db: &[f64],
    reference: Option<ReferenceBins<'_>>,
    tables: &[LimitTable],
    retain_passed: bool,
    cancelled: &impl Fn() -> bool,
) -> Result<(usize, Vec<BandResult>)> {
    check_cancelled(cancelled)?;
    let tables = normalize(tables)?;
    validate_crossing(&tables, cancelled)?;
    check_cancelled(cancelled)?;
    if tables.is_empty() {
        return Ok((0, Vec::new()));
    }
    if frequencies.len() != levels_db.len() {
        return Err(LimitError::AxisLengthMismatch);
    }
    if frequencies.len() > MAX_MEASUREMENTS
        || frequencies
            .len()
            .checked_mul(tables.len())
            .is_none_or(|work| work > MAX_TABLE_EVALUATIONS)
    {
        return Err(LimitError::ResourceLimit);
    }
    if frequencies
        .iter()
        .chain(levels_db)
        .any(|value| !value.is_finite())
    {
        return Err(LimitError::NonFiniteMeasurement);
    }
    let reference_levels = if golden_mode == GoldenMode::Off {
        None
    } else {
        let reference = reference.ok_or(LimitError::UnsupportedGoldenMode)?;
        if reference.frequencies != frequencies || reference.levels_db.len() != frequencies.len() {
            return Err(LimitError::ReferenceAxisMismatch);
        }
        if reference.levels_db.iter().any(|value| !value.is_finite()) {
            return Err(LimitError::NonFiniteMeasurement);
        }
        Some(reference.levels_db)
    };
    let mut bands = reserved_vec(frequencies.len())?;
    let mut table_covered = reserved_vec(tables.len())?;
    table_covered.resize(tables.len(), false);
    let mut active_count = 0usize;
    for (index, (&frequency, &level)) in frequencies.iter().zip(levels_db).enumerate() {
        if index % CANCELLATION_BINS == 0 {
            check_cancelled(cancelled)?;
        }
        let (mut lower, mut upper) = bounds_at(&tables, frequency, Some(&mut table_covered))?;
        if lower.is_none() && upper.is_none() {
            continue;
        }
        let level = match (golden_mode, reference_levels) {
            (GoldenMode::Absolute, Some(reference)) => {
                lower = lower.map(|limit| limit + reference[index]);
                upper = upper.map(|limit| limit + reference[index]);
                if lower.is_some_and(|value| !value.is_finite())
                    || upper.is_some_and(|value| !value.is_finite())
                    || matches!((lower, upper), (Some(a), Some(b)) if a >= b)
                {
                    return Err(LimitError::NumericalInstability);
                }
                level
            }
            (GoldenMode::Delta, Some(reference)) => {
                let difference = level - reference[index];
                if !difference.is_finite() {
                    return Err(LimitError::NumericalInstability);
                }
                difference
            }
            _ => level,
        };
        active_count += 1;
        let passed =
            lower.is_none_or(|bound| level >= bound) && upper.is_none_or(|bound| level <= bound);
        if retain_passed || !passed {
            bands.push(BandResult {
                frequency,
                level,
                lower,
                upper,
                passed,
            });
        }
    }
    check_cancelled(cancelled)?;
    if active_count == 0 {
        return Err(LimitError::NoEvaluablePoints);
    }
    if table_covered.iter().any(|covered| !covered) {
        return Err(LimitError::UncoveredLimitTable);
    }
    Ok((active_count, bands))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn channel() -> ResolvedChannel {
        resolve_channels(&[3], &[(3, 0)], 1).unwrap()[0]
    }
    fn upper(points: &[(f64, f64)]) -> LimitTable {
        LimitTable {
            kind: LimitKind::Upper,
            points: points
                .iter()
                .map(|&(frequency, limit)| LimitPoint { frequency, limit })
                .collect(),
        }
    }
    fn lower(points: &[(f64, f64)]) -> LimitTable {
        LimitTable {
            kind: LimitKind::Lower,
            points: points
                .iter()
                .map(|&(frequency, limit)| LimitPoint { frequency, limit })
                .collect(),
        }
    }

    #[test]
    fn reference_offsets_follow_the_legacy_absolute_and_delta_equations() {
        let frequencies = [1000.0, 2000.0];
        let measured = [90.0, 72.0];
        let golden = [82.0, 64.0];
        let limit = [upper(&[(1000.0, 10.0), (2000.0, 4.0)])];
        let compare = |mode, reference_frequencies| {
            compare_with_reference(
                channel(),
                Metric::Octave,
                mode,
                &frequencies,
                &measured,
                ReferenceBins {
                    frequencies: reference_frequencies,
                    levels_db: &golden,
                },
                &limit,
            )
        };
        let absolute = compare(GoldenMode::Absolute, &frequencies).unwrap();
        let delta = compare(GoldenMode::Delta, &frequencies).unwrap();
        assert_eq!(absolute.bands[0].upper, Some(92.0));
        assert_eq!(absolute.bands[1].upper, Some(68.0));
        assert_eq!(absolute.bands[0].level, 90.0);
        assert_eq!(delta.bands[0].upper, Some(10.0));
        assert_eq!(delta.bands[1].upper, Some(4.0));
        assert_eq!(delta.bands[0].level, 8.0);
        assert!(absolute.bands[0].passed && delta.bands[0].passed);
        assert!(!absolute.bands[1].passed && !delta.bands[1].passed);
        assert!(matches!(
            compare(GoldenMode::Delta, &[1000.0, 2001.0]),
            Err(LimitError::ReferenceAxisMismatch)
        ));
    }
    fn numbers(values: &Value) -> Vec<f64> {
        values
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_f64().unwrap())
            .collect()
    }
    fn parse_raw_tables(raw: &Value) -> Vec<LimitTable> {
        let raw = raw.as_array().unwrap();
        if raw.is_empty() {
            return Vec::new();
        }
        if raw[0].get("kind").is_some() {
            raw.iter()
                .map(|table| LimitTable {
                    kind: if table["kind"] == "upper" {
                        LimitKind::Upper
                    } else {
                        LimitKind::Lower
                    },
                    points: table["points"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|point| LimitPoint {
                            frequency: point["freq"].as_f64().unwrap(),
                            limit: point["limit"].as_f64().unwrap(),
                        })
                        .collect(),
                })
                .collect()
        } else {
            let rows: Vec<_> = raw
                .iter()
                .map(|row| {
                    (
                        row["freq"].as_f64().unwrap(),
                        row["lower"].as_f64().unwrap(),
                        row["upper"].as_f64().unwrap(),
                    )
                })
                .collect();
            legacy_two_sided_tables(&rows).unwrap()
        }
    }
    fn same_optional(actual: Option<f64>, expected: &Value, label: &str) {
        match (actual, expected.as_f64()) {
            (None, None) => {}
            (Some(a), Some(b)) => assert!(
                (a - b).abs() <= 1e-10 * a.abs().max(b.abs()).max(1.0),
                "{label}: {a:?} != {b:?}"
            ),
            (a, b) => panic!("{label}: {a:?} != {b:?}"),
        }
    }

    #[test]
    fn fft_octave_and_channel_mapping_match_real_legacy_reference() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/limit_judgment_reference.json"
        ))
        .unwrap();
        for case in fixture["comparisons"].as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let metric = if case["metric"] == "fft" {
                Metric::Fft
            } else {
                Metric::Octave
            };
            let tables = parse_raw_tables(&case["raw_tables"]);
            let frequencies = numbers(&case["frequencies"]);
            let levels = numbers(&case["levels"]);
            let result = compare(
                channel(),
                metric,
                GoldenMode::Off,
                &frequencies,
                &levels,
                &tables,
            );
            let active_count = case["active_count"].as_u64().unwrap() as usize;
            let constrained = case["constrained"].as_bool().unwrap();
            if constrained && active_count == 0 {
                assert_eq!(result.unwrap_err(), LimitError::NoEvaluablePoints, "{name}");
                continue;
            }
            // The old program could silently pass while one configured table
            // covered no bin. The new result deliberately rejects that case.
            let uncovered = tables
                .iter()
                .filter(|table| !table.points.is_empty())
                .any(|table| {
                    let low = table
                        .points
                        .iter()
                        .map(|point| point.frequency)
                        .fold(f64::INFINITY, f64::min);
                    let high = table
                        .points
                        .iter()
                        .map(|point| point.frequency)
                        .fold(f64::NEG_INFINITY, f64::max);
                    !frequencies
                        .iter()
                        .any(|frequency| *frequency >= low && *frequency <= high)
                });
            if constrained && uncovered {
                assert_eq!(
                    result.unwrap_err(),
                    LimitError::UncoveredLimitTable,
                    "{name}"
                );
                continue;
            }
            let result = result.unwrap_or_else(|error| panic!("{name}: {error}"));
            assert_eq!(result.channel.physical_index(), 3, "{name}");
            assert_eq!(result.channel.buffer_column(), 0, "{name}");
            assert_eq!(result.active_count, active_count, "{name}");
            assert_eq!(result.constrained, constrained, "{name}");
            let expected = case["bands"].as_array().unwrap();
            assert_eq!(result.bands.len(), expected.len(), "{name}");
            for (band, original) in result.bands.iter().zip(expected) {
                same_optional(Some(band.frequency), &original["frequency"], name);
                same_optional(Some(band.level), &original["level"], name);
                same_optional(band.lower, &original["lower"], name);
                same_optional(band.upper, &original["upper"], name);
                assert_eq!(band.passed, original["passed"].as_bool().unwrap(), "{name}");
            }
            assert_eq!(
                result.passed(),
                constrained.then(|| expected.iter().all(|item| item["passed"] == true)),
                "{name}"
            );
        }
        for case in fixture["mappings"].as_array().unwrap() {
            let selected: Vec<usize> = case["selected"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_u64().unwrap() as usize)
                .collect();
            let mapping: Vec<(usize, usize)> = case["mapping"]
                .as_array()
                .unwrap()
                .iter()
                .map(|pair| {
                    (
                        pair[0].as_u64().unwrap() as usize,
                        pair[1].as_u64().unwrap() as usize,
                    )
                })
                .collect();
            let resolved = resolve_channels(
                &selected,
                &mapping,
                case["columns"].as_u64().unwrap() as usize,
            )
            .unwrap();
            for (i, channel) in resolved.iter().enumerate() {
                assert_eq!(channel.physical_index(), selected[i]);
                assert_eq!(
                    channel.buffer_column(),
                    case["expected"][i].as_u64().unwrap() as usize
                );
            }
        }
    }

    #[test]
    fn nonfinite_and_missing_data_never_create_a_false_pass() {
        let limit = [upper(&[(100.0, 60.0), (200.0, 60.0)])];
        for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                compare(
                    channel(),
                    Metric::Fft,
                    GoldenMode::Off,
                    &[100.0, invalid],
                    &[50.0, 50.0],
                    &limit
                )
                .unwrap_err(),
                LimitError::NonFiniteMeasurement
            );
            assert_eq!(
                compare(
                    channel(),
                    Metric::Octave,
                    GoldenMode::Off,
                    &[100.0, 150.0],
                    &[50.0, invalid],
                    &limit
                )
                .unwrap_err(),
                LimitError::NonFiniteMeasurement
            );
            assert_eq!(
                compare(
                    channel(),
                    Metric::Fft,
                    GoldenMode::Off,
                    &[100.0],
                    &[50.0],
                    &[upper(&[(100.0, 60.0), (200.0, invalid)])]
                )
                .unwrap_err(),
                LimitError::InvalidControlPoint
            );
        }
        assert_eq!(
            compare(
                channel(),
                Metric::Fft,
                GoldenMode::Off,
                &[100.0],
                &[],
                &limit
            )
            .unwrap_err(),
            LimitError::AxisLengthMismatch
        );
        assert_eq!(
            compare(
                channel(),
                Metric::Fft,
                GoldenMode::Off,
                &[250.0],
                &[50.0],
                &limit
            )
            .unwrap_err(),
            LimitError::NoEvaluablePoints
        );
        assert_eq!(
            compare(channel(), Metric::Fft, GoldenMode::Off, &[], &[], &limit).unwrap_err(),
            LimitError::NoEvaluablePoints
        );
        assert_eq!(
            compare(
                channel(),
                Metric::Fft,
                GoldenMode::Absolute,
                &[],
                &[],
                &limit
            )
            .unwrap_err(),
            LimitError::UnsupportedGoldenMode
        );
        assert_eq!(
            compare(channel(), Metric::Fft, GoldenMode::Delta, &[], &[], &limit).unwrap_err(),
            LimitError::UnsupportedGoldenMode
        );
    }

    #[test]
    fn every_configured_table_must_cover_a_measured_bin() {
        let limits = [
            upper(&[(100.0, 60.0), (200.0, 60.0)]),
            upper(&[(300.0, 60.0), (400.0, 60.0)]),
        ];
        for metric in [Metric::Fft, Metric::Octave] {
            assert_eq!(
                compare(
                    channel(),
                    metric,
                    GoldenMode::Off,
                    &[150.0],
                    &[50.0],
                    &limits
                )
                .unwrap_err(),
                LimitError::UncoveredLimitTable
            );
            let result = compare(
                channel(),
                metric,
                GoldenMode::Off,
                &[150.0, 350.0],
                &[50.0, 50.0],
                &limits,
            )
            .unwrap();
            assert_eq!(result.passed(), Some(true));
            assert_eq!(result.active_count, 2);
        }
    }

    #[test]
    fn conflicting_missing_or_duplicated_channel_assignments_are_rejected() {
        assert_eq!(
            resolve_channels(&[3], &[], 1).unwrap_err(),
            LimitError::MissingChannel
        );
        assert_eq!(
            resolve_channels(&[3, 3], &[(3, 0)], 1).unwrap_err(),
            LimitError::DuplicateChannel
        );
        assert_eq!(
            resolve_channels(&[0, 3], &[(3, 0)], 4).unwrap_err(),
            LimitError::DuplicateChannel
        );
        assert_eq!(
            resolve_channels(&[3], &[(3, 0), (3, 1)], 2).unwrap_err(),
            LimitError::InvalidMapping
        );
        assert_eq!(
            resolve_channels(&[MAX_CHANNELS], &[], 1).unwrap_err(),
            LimitError::InvalidMapping
        );
        assert_eq!(
            resolve_channels(&[], &[], MAX_CHANNELS + 1).unwrap_err(),
            LimitError::TooManyChannels
        );
    }

    #[test]
    fn maximum_bounded_mapping_preserves_each_physical_channel() {
        let selected: Vec<usize> = (0..MAX_CHANNELS).collect();
        let mapping: Vec<(usize, usize)> = selected
            .iter()
            .map(|&physical| (physical, MAX_CHANNELS - 1 - physical))
            .collect();
        let resolved = resolve_channels(&selected, &mapping, MAX_CHANNELS).unwrap();
        assert_eq!(resolved.len(), MAX_CHANNELS);
        for (index, channel) in resolved.iter().enumerate() {
            assert_eq!(channel.physical_index(), index);
            assert_eq!(channel.buffer_column(), MAX_CHANNELS - 1 - index);
        }
    }

    #[test]
    fn unsorted_duplicate_points_preserve_step_sides_and_strict_exact_value() {
        let limits = [
            lower(&[
                (200.0, 10.0),
                (100.0, 0.0),
                (200.0, 30.0),
                (300.0, 40.0),
                (200.0, 20.0),
            ]),
            upper(&[
                (200.0, 90.0),
                (100.0, 100.0),
                (200.0, 50.0),
                (300.0, 80.0),
                (200.0, 70.0),
            ]),
        ];
        let result = compare(
            channel(),
            Metric::Octave,
            GoldenMode::Off,
            &[150.0, 200.0, 250.0],
            &[50.0, 40.0, 60.0],
            &limits,
        )
        .unwrap();
        assert_eq!(result.active_count, 3);
        assert_eq!(result.passed(), Some(true));
        assert_eq!(
            result
                .bands
                .iter()
                .map(|band| (band.lower, band.upper))
                .collect::<Vec<_>>(),
            vec![
                (Some(5.0), Some(95.0)),
                (Some(30.0), Some(50.0)),
                (Some(30.0), Some(75.0))
            ]
        );
    }

    #[test]
    fn invalid_tables_crossings_and_unstable_interpolation_fail_closed() {
        let low = lower(&[(100.0, 0.0), (200.0, 70.0), (300.0, 0.0)]);
        let high = upper(&[(100.0, 60.0), (300.0, 60.0)]);
        assert_eq!(
            compare(
                channel(),
                Metric::Fft,
                GoldenMode::Off,
                &[100.0],
                &[20.0],
                &[low, high]
            )
            .unwrap_err(),
            LimitError::CrossingLimits
        );
        let equal = [
            lower(&[(100.0, 50.0), (200.0, 50.0)]),
            upper(&[(100.0, 50.0), (200.0, 60.0)]),
        ];
        assert_eq!(
            compare(
                channel(),
                Metric::Fft,
                GoldenMode::Off,
                &[150.0],
                &[55.0],
                &equal
            )
            .unwrap_err(),
            LimitError::CrossingLimits
        );
        assert_eq!(
            compare(
                channel(),
                Metric::Fft,
                GoldenMode::Off,
                &[100.0],
                &[0.0],
                &[upper(&[(100.0, 0.0), (100.0, 1.0)])]
            )
            .unwrap_err(),
            LimitError::InsufficientControlPoints
        );
        assert_eq!(
            compare(
                channel(),
                Metric::Fft,
                GoldenMode::Off,
                &[100.0],
                &[0.0],
                &[upper(&[(0.0, 0.0), (100.0, 1.0)])]
            )
            .unwrap_err(),
            LimitError::InvalidControlPoint
        );
        let unstable = [upper(&[(100.0, -f64::MAX), (200.0, f64::MAX)])];
        assert_eq!(
            compare(
                channel(),
                Metric::Fft,
                GoldenMode::Off,
                &[150.0],
                &[0.0],
                &unstable
            )
            .unwrap_err(),
            LimitError::NumericalInstability
        );
    }

    #[test]
    fn resource_limits_are_checked_before_unbounded_work() {
        assert_eq!(
            legacy_two_sided_tables(&vec![(100.0, 0.0, 1.0); MAX_CONTROL_POINTS / 2 + 1])
                .unwrap_err(),
            LimitError::ResourceLimit
        );
        let over_tables = vec![upper(&[(100.0, 1.0), (200.0, 1.0)]); MAX_TABLES + 1];
        assert_eq!(
            compare(
                channel(),
                Metric::Fft,
                GoldenMode::Off,
                &[100.0],
                &[0.0],
                &over_tables
            )
            .unwrap_err(),
            LimitError::ResourceLimit
        );
        let size = MAX_MEASUREMENTS + 1;
        assert_eq!(
            compare(
                channel(),
                Metric::Fft,
                GoldenMode::Off,
                &vec![100.0; size],
                &vec![0.0; size],
                &[upper(&[(100.0, 1.0), (200.0, 1.0)])]
            )
            .unwrap_err(),
            LimitError::ResourceLimit
        );
    }
}
