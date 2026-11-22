//! Assemble a legacy-compatible vibration payload from calibrated samples.
//!
//! This offline primitive does not apply calibration, read WAV files or make
//! a judgment. A caller must arbitrate its CPU and memory against recording.
//! As in the other vibration primitives, uncertain numerical results are
//! errors instead of silently compressing non-finite input or guessing peaks.

use serde::Serialize;

use crate::vibration::{
    amplitude_summary, frequency_summary, AmplitudeSummary, FrequencySummary, VibrationError,
};
use crate::vibration_trend::{frequency_trend, FrequencyTrend};

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct VibrationPayload {
    pub channel_index: i64,
    pub sample_rate: f64,
    pub calibration_value: Option<f64>,
    pub overall_rms: f64,
    pub overall_peak: f64,
    pub overall_crest_factor: f64,
    pub low_frequency_energy_share: Option<f64>,
    pub dominant_frequency_hz: Option<f64>,
    pub times_sec: Vec<f64>,
    pub rms_values: Vec<f64>,
    pub peak_values: Vec<f64>,
    pub crest_factors: Vec<f64>,
    pub frequency_times_sec: Vec<f64>,
    pub fundamental_frequency_values_hz: Vec<f64>,
    pub dominant_frequency_values_hz: Vec<f64>,
    pub spectral_centroid_values_hz: Vec<f64>,
    pub frequency_bandwidth_values_hz: Vec<f64>,
}

/// Samples must already be calibrated, as in the legacy payload builder.
/// Empty input returns None; non-finite calibration metadata is represented
/// by None, matching the old display payload without modifying audio samples.
pub fn build_vibration_payload(
    channel_index: i64,
    samples: &[f64],
    sample_rate: f64,
    calibration_value: Option<f64>,
) -> Result<Option<VibrationPayload>, VibrationError> {
    // A physical input channel is bounded independently of the JSON number
    // representation; callers must still validate it against their device.
    if !(0..=i64::from(u16::MAX)).contains(&channel_index) {
        return Err(VibrationError::InvalidChannel);
    }
    let Some(amplitude) = amplitude_summary(samples, sample_rate)? else {
        return Ok(None);
    };
    let frequency = frequency_summary(samples, sample_rate)?
        .expect("nonempty samples have a frequency summary");
    let trend =
        frequency_trend(samples, sample_rate)?.expect("nonempty samples have a frequency trend");
    Ok(Some(VibrationPayload::from_measurements(
        channel_index,
        sample_rate,
        calibration_value,
        amplitude,
        Some(frequency),
        Some(trend),
    )))
}

impl VibrationPayload {
    pub(crate) fn from_measurements(
        channel_index: i64,
        sample_rate: f64,
        calibration_value: Option<f64>,
        amplitude: AmplitudeSummary,
        frequency: Option<FrequencySummary>,
        trend: Option<FrequencyTrend>,
    ) -> Self {
        let trend = trend.unwrap_or_else(|| FrequencyTrend {
            times_sec: Vec::new(),
            fundamental_frequency_values_hz: Vec::new(),
            dominant_frequency_values_hz: Vec::new(),
            spectral_centroid_values_hz: Vec::new(),
            frequency_bandwidth_values_hz: Vec::new(),
        });
        Self {
            channel_index,
            sample_rate,
            calibration_value: calibration_value.filter(|value| value.is_finite()),
            overall_rms: amplitude.overall_rms,
            overall_peak: amplitude.overall_peak,
            overall_crest_factor: amplitude.overall_crest_factor,
            low_frequency_energy_share: frequency
                .as_ref()
                .map(|measured| measured.low_frequency_energy_share),
            dominant_frequency_hz: frequency.and_then(|measured| measured.dominant_frequency_hz),
            times_sec: amplitude.times_sec,
            rms_values: amplitude.rms_values,
            peak_values: amplitude.peak_values,
            crest_factors: amplitude.crest_factors,
            frequency_times_sec: trend.times_sec,
            fundamental_frequency_values_hz: trend.fundamental_frequency_values_hz,
            dominant_frequency_values_hz: trend.dominant_frequency_values_hz,
            spectral_centroid_values_hz: trend.spectral_centroid_values_hz,
            frequency_bandwidth_values_hz: trend.frequency_bandwidth_values_hz,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn compare(actual: &Value, expected: &Value, context: &str) {
        match (actual, expected) {
            (Value::Null, Value::Null) => {}
            (Value::Number(actual), Value::Number(expected)) => {
                let actual = actual.as_f64().unwrap();
                let expected = expected.as_f64().unwrap();
                let tolerance = 2e-10 * actual.abs().max(expected.abs()).max(1.0);
                assert!(
                    (actual - expected).abs() <= tolerance,
                    "{context}: {actual} != {expected}"
                );
            }
            (Value::Array(actual), Value::Array(expected)) => {
                assert_eq!(actual.len(), expected.len(), "{context}");
                for (index, (actual, expected)) in actual.iter().zip(expected).enumerate() {
                    compare(actual, expected, &format!("{context}[{index}]"));
                }
            }
            (Value::Object(actual), Value::Object(expected)) => {
                assert_eq!(actual.len(), expected.len(), "{context}");
                for (key, expected) in expected {
                    compare(&actual[key], expected, &format!("{context}.{key}"));
                }
            }
            _ => panic!("{context}: unexpected values {actual:?} and {expected:?}"),
        }
    }

    #[test]
    fn full_payload_matches_legacy_numpy_references() {
        let cases: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/vibration_trend_reference.json"
        ))
        .unwrap();
        for case in cases.as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let samples: Vec<f64> = case["samples"]
                .as_array()
                .unwrap()
                .iter()
                .map(|sample| sample.as_f64().unwrap())
                .collect();
            let payload = build_vibration_payload(
                2,
                &samples,
                case["sample_rate"].as_f64().unwrap(),
                Some(0.12),
            )
            .unwrap_or_else(|error| panic!("{name}: {error:?}"));
            compare(
                &serde_json::to_value(payload).unwrap(),
                &case["payload"],
                name,
            );
        }
    }

    #[test]
    fn rejects_bad_samples_and_normalizes_only_calibration_metadata() {
        for channel in [-1, i64::from(u16::MAX) + 1, i64::MAX] {
            assert_eq!(
                build_vibration_payload(channel, &[0.0], 1000.0, None),
                Err(VibrationError::InvalidChannel)
            );
        }
        assert_eq!(build_vibration_payload(0, &[], 1000.0, None).unwrap(), None);
        assert_eq!(
            build_vibration_payload(0, &[1.0, f64::NAN], 1000.0, None),
            Err(VibrationError::NonFiniteSample)
        );
        let payload = build_vibration_payload(4, &[0.0; 20], 1000.0, Some(f64::NAN))
            .unwrap()
            .unwrap();
        assert_eq!(payload.channel_index, 4);
        assert_eq!(payload.calibration_value, None);
        assert_eq!(payload.overall_rms, 0.0);
    }
}
