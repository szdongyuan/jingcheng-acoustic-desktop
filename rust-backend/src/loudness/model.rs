//! Zwicker core loudness in a free field and upward spreading on the Bark scale.
//!
//! Adapted from MoSQITo v1.2.1, Apache-2.0. This scalar implementation
//! integrates the specific loudness pattern and returns overall loudness.

use super::model_tables::{
    BARK_EDGES, CRITICAL_BAND_ADAPTATION, EAR_TRANSMISSION, LOW_BAND_CORRECTION,
    LOW_BAND_LEVEL_RANGES, SPECIFIC_LOUDNESS_RANGES, SPREADING_SLOPES, THRESHOLD_OF_HEARING,
};
use super::LoudnessError;

pub(super) const BANDS: usize = 28;
pub(super) const CORE_BANDS: usize = 20;

pub(super) fn critical_band_core(
    levels: &[f64; BANDS],
) -> Result<[f64; CORE_BANDS], LoudnessError> {
    if levels[..11].iter().any(|&level| level > 120.0) {
        return Err(LoudnessError::LowFrequencyLevelOutOfRange);
    }
    let corrected = std::array::from_fn::<_, 11, _>(|band| {
        let level = levels[band];
        let correction = LOW_BAND_LEVEL_RANGES
            .iter()
            .zip(LOW_BAND_CORRECTION.iter())
            .find(|(&upper, row)| level <= upper - row[band])
            .map_or(LOW_BAND_CORRECTION[7][band], |(_, row)| row[band]);
        10.0_f64.powf((level + correction) / 10.0)
    });
    let mut critical_levels: [f64; CORE_BANDS] = levels[8..]
        .try_into()
        .expect("28 third-octave levels map to 20 critical bands");
    for (band, span) in [0..6, 6..9, 9..11].into_iter().enumerate() {
        critical_levels[band] = 10.0 * corrected[span].iter().sum::<f64>().log10();
    }
    let mut core = std::array::from_fn(|band| {
        let level = critical_levels[band] - EAR_TRANSMISSION[band];
        let threshold = THRESHOLD_OF_HEARING[band];
        if level <= threshold {
            return 0.0;
        }
        let exponent = (level - CRITICAL_BAND_ADAPTATION[band] - threshold) / 10.0;
        let excitation = 0.75 + 0.25 * 10.0_f64.powf(exponent);
        let loudness = 0.0635 * 10.0_f64.powf(0.025 * threshold) * (excitation.powf(0.25) - 1.0);
        if loudness < 0.0 {
            0.0
        } else {
            loudness
        }
    });
    core[0] *= (0.4 + 0.32 * core[0].powf(0.2)).min(1.0);
    if core.iter().all(|value| value.is_finite()) {
        Ok(core)
    } else {
        Err(LoudnessError::NumericalOverflow)
    }
}

pub(super) fn spread_on_bark(core: &[f64; CORE_BANDS]) -> f64 {
    let mut total = 0.0;
    let mut lower_edge = 0.0;
    let mut previous = 0.0;
    for (band, upper_edge) in BARK_EDGES.into_iter().enumerate() {
        // The extra band brings the last slope down toward zero before 24 Bark.
        let base = core.get(band).copied().unwrap_or(0.0);
        let mut width = upper_edge - lower_edge;
        let slope_group = band.saturating_sub(1).min(7);
        for (range_lower, slopes) in SPECIFIC_LOUDNESS_RANGES.iter().zip(&SPREADING_SLOPES) {
            let end = base.max(*range_lower);
            if previous <= end {
                continue;
            }
            let slope = slopes[slope_group];
            let distance = (previous - end) / slope;
            if distance >= width {
                let at_edge = previous - slope * width;
                total += 0.5 * (previous + at_edge) * width;
                previous = at_edge;
                width = 0.0;
                break;
            }
            total += 0.5 * (previous + end) * distance;
            previous = end;
            width -= distance;
        }
        if width > 0.0 {
            total += base * width;
            previous = base;
        }
        lower_edge = upper_edge;
    }
    let resolution = if total <= 16.0 { 1000.0 } else { 100.0 };
    (total * resolution + 0.5).floor() / resolution
}
