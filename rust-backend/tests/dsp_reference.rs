//! Comparison against deterministic reference values produced by the existing
//! Python/NumPy/SciPy implementation, not by the Rust implementation itself.
use jingchen_backend::dsp::{
    a_weighting, apply_mic_calibration, c_weighting, DspEngine, DspError, OctaveFilterBank,
    SplDetector,
};
use serde_json::Value;

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/dsp_reference.json")).unwrap()
}

fn numbers(value: &Value) -> Vec<f64> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item.as_f64().unwrap())
        .collect()
}

fn close(actual: f64, expected: f64, tolerance: f64, context: &str) {
    assert!(
        (actual - expected).abs() <= tolerance,
        "{context}: actual={actual:.12}, expected={expected:.12}, error={:.12}",
        (actual - expected).abs()
    );
}

fn array_close(actual: &[f64], expected: &[f64], tolerance: f64, context: &str) {
    assert_eq!(actual.len(), expected.len(), "{context}: length mismatch");
    for (index, (&got, &want)) in actual.iter().zip(expected).enumerate() {
        close(got, want, tolerance, &format!("{context}[{index}]"));
    }
}

fn levels_close(actual: &[f64], expected: &[f64], context: &str) {
    assert_eq!(actual.len(), expected.len(), "{context}: length mismatch");
    for (index, (&got, &want)) in actual.iter().zip(expected).enumerate() {
        // Differences in floating-point cancellation near numerical zero can
        // span many dB even when their physical magnitudes are equivalent.
        if want > -200.0 {
            close(got, want, 1e-7, &format!("{context}[{index}]"));
        } else {
            close(
                10_f64.powf(got / 20.0),
                10_f64.powf(want / 20.0),
                1e-10,
                &format!("{context}[{index}] linear magnitude"),
            );
        }
    }
}

#[test]
fn fft_matches_python_for_padding_odd_sizes_tail_windows_and_weighting() {
    let fixture = fixture();
    let mut engine = DspEngine::new();
    for case in fixture["fft"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let actual = engine
            .fft_spectrum(
                &numbers(&case["signal"]),
                case["sample_rate"].as_f64().unwrap(),
                case["nfft"].as_u64().unwrap() as usize,
                case["weighting"].as_str().unwrap(),
            )
            .unwrap();
        array_close(
            &actual.frequencies,
            &numbers(&case["frequencies"]),
            1e-9,
            name,
        );
        levels_close(&actual.levels_db, &numbers(&case["levels_db"]), name);
    }
}

#[test]
fn stft_matches_scipy_for_periodic_hann_short_odd_and_overlapping_windows() {
    let fixture = fixture();
    let mut engine = DspEngine::new();
    for case in fixture["stft"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let actual = engine
            .stft(
                &numbers(&case["signal"]),
                case["sample_rate"].as_f64().unwrap(),
                case["nfft"].as_u64().unwrap() as usize,
                case["overlap"].as_f64().unwrap(),
            )
            .unwrap();
        array_close(&actual.times, &numbers(&case["times"]), 1e-12, name);
        array_close(
            &actual.frequencies,
            &numbers(&case["frequencies"]),
            1e-9,
            name,
        );
        let rows = case["levels_db"].as_array().unwrap();
        assert_eq!(actual.levels_db.len(), rows.len(), "{name}");
        for (index, row) in rows.iter().enumerate() {
            levels_close(
                &actual.levels_db[index],
                &numbers(row),
                &format!("{name} bin {index}"),
            );
        }
    }
}

#[test]
fn spl_state_leq_and_trace_match_python_for_each_frequency_weighting() {
    let fixture = fixture();
    for case in fixture["spl"].as_array().unwrap() {
        let weighting = case["weighting"].as_str().unwrap();
        let rate = case["sample_rate"].as_f64().unwrap();
        let constant = case["time_constant"].as_f64().unwrap();
        let mut detector = SplDetector::new(rate, weighting, constant).unwrap();
        let mut all = Vec::new();
        let mut actual = Vec::new();
        for chunk in case["chunks"].as_array().unwrap() {
            let values = numbers(chunk);
            actual.push(detector.process(&values).unwrap());
            all.extend(values);
        }
        array_close(&actual, &numbers(&case["levels_db"]), 1e-8, weighting);
        let leq = DspEngine::new().spl_leq(&all, rate, weighting).unwrap();
        close(leq, case["leq_db"].as_f64().unwrap(), 1e-8, weighting);
        let (times, trace) =
            DspEngine::spl_trace(&all, rate, weighting, constant, 16.0 / rate).unwrap();
        array_close(&times, &numbers(&case["trace_times"]), 1e-12, weighting);
        array_close(&trace, &numbers(&case["trace_levels_db"]), 1e-8, weighting);
    }
}

#[test]
fn weighting_calibration_and_invalid_inputs_are_explicit() {
    let fixture = fixture();
    let frequencies = numbers(&fixture["weights"]["frequencies"]);
    let a: Vec<f64> = frequencies
        .iter()
        .map(|&frequency| a_weighting(frequency))
        .collect();
    let c: Vec<f64> = frequencies
        .iter()
        .map(|&frequency| c_weighting(frequency))
        .collect();
    array_close(
        &a,
        &numbers(&fixture["weights"]["a_db"]),
        1e-9,
        "A weighting",
    );
    array_close(
        &c,
        &numbers(&fixture["weights"]["c_db"]),
        1e-9,
        "C weighting",
    );
    assert_eq!(
        apply_mic_calibration(&[1.0, -2.0], None).unwrap(),
        [1.0, -2.0]
    );
    assert_eq!(
        apply_mic_calibration(&[1.0, -2.0], Some(0.0)).unwrap(),
        [1.0, -2.0]
    );
    assert_eq!(
        apply_mic_calibration(&[1.0, -2.0], Some(0.5)).unwrap(),
        [0.5, -1.0]
    );
    let mut engine = DspEngine::new();
    assert_eq!(
        engine.fft_spectrum(&[], 48_000.0, 16, "Z"),
        Err(DspError::EmptyInput)
    );
    assert_eq!(
        engine.fft_spectrum(&[1.0], f64::NAN, 16, "Z"),
        Err(DspError::InvalidSampleRate)
    );
    assert_eq!(
        engine.stft(&[1.0], 48_000.0, 16, 1.0),
        Err(DspError::InvalidOverlap)
    );
    assert_eq!(
        engine.stft(&[f64::NAN], 48_000.0, 16, 0.5),
        Err(DspError::NonFiniteSample)
    );
    assert_eq!(
        SplDetector::new(48_000.0, "Z", 0.125)
            .unwrap()
            .process(&[0.0; 4])
            .unwrap(),
        f64::NEG_INFINITY
    );
}

#[test]
fn octave_bands_match_scipy_sos_filtfilt_and_center_weighting() {
    for case in fixture()["octave"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let bank = OctaveFilterBank::new(case["sample_rate"].as_f64().unwrap()).unwrap();
        let output = bank
            .compute(
                &numbers(&case["signal"]),
                case["weighting"].as_str().unwrap(),
            )
            .unwrap();
        array_close(&output.frequencies, &numbers(&case["centers"]), 0.0, name);
        let expected = case["levels_db"].as_array().unwrap();
        assert_eq!(output.levels_db.len(), expected.len(), "{name}");
        for (index, (actual, expected)) in output.levels_db.iter().zip(expected).enumerate() {
            if expected.is_null() {
                if name == "silence" {
                    assert_eq!(*actual, f64::NEG_INFINITY, "{name}[{index}]");
                } else {
                    assert!(*actual <= -240.0, "{name}[{index}] near-zero: {actual}");
                }
                continue;
            }
            let expected = expected.as_f64().unwrap();
            let magnitude = 10f64.powf(expected / 20.0);
            close(
                10f64.powf(*actual / 20.0),
                magnitude,
                1e-12_f64.max(magnitude * 1e-5),
                &format!("{name}[{index}] RMS"),
            );
            if expected > -100.0 {
                close(*actual, expected, 0.0001, &format!("{name}[{index}] dB"));
            }
        }
    }
}

#[test]
fn octave_and_microphone_reject_nonfinite_or_invalid_values() {
    for case in fixture()["calibration"].as_array().unwrap() {
        let sensitivity = case["sensitivity"].as_f64();
        let actual = apply_mic_calibration(&numbers(&case["signal"]), sensitivity).unwrap();
        array_close(
            &actual,
            &numbers(&case["result"]),
            0.0,
            "microphone calibration",
        );
    }
    assert_eq!(
        apply_mic_calibration(&[f64::NAN], Some(1.0)),
        Err(DspError::NonFiniteSample)
    );
    assert_eq!(
        apply_mic_calibration(&[f64::NEG_INFINITY], None),
        Err(DspError::NonFiniteSample)
    );
    assert_eq!(
        apply_mic_calibration(&[1.0], Some(f64::INFINITY)),
        Err(DspError::InvalidSensitivity)
    );
    assert_eq!(
        apply_mic_calibration(&[1.0], Some(f64::NAN)),
        Err(DspError::InvalidSensitivity)
    );
    assert_eq!(
        apply_mic_calibration(&[f64::MAX], Some(2.0)),
        Err(DspError::NumericalInstability)
    );
    assert!(matches!(
        OctaveFilterBank::new(f64::NAN),
        Err(DspError::InvalidSampleRate)
    ));
    assert!(matches!(
        OctaveFilterBank::new(f64::INFINITY),
        Err(DspError::InvalidSampleRate)
    ));
    assert!(matches!(
        OctaveFilterBank::new(f64::MAX),
        Err(DspError::NumericalInstability)
    ));
    assert!(matches!(
        OctaveFilterBank::new(0.0),
        Err(DspError::InvalidSampleRate)
    ));
    let bank = OctaveFilterBank::new(48000.0).unwrap();
    assert_eq!(bank.compute(&[1.0], "bad"), Err(DspError::InvalidWeighting));
    assert_eq!(
        bank.compute(&[f64::NAN], "Z"),
        Err(DspError::NonFiniteSample)
    );
    assert_eq!(
        bank.compute(&[f64::INFINITY], "A"),
        Err(DspError::NonFiniteSample)
    );
    assert_eq!(
        bank.compute(&[f64::MAX; 3], "Z"),
        Err(DspError::NumericalInstability)
    );
    assert_eq!(
        bank.compute(&[], "Z").unwrap().frequencies,
        Vec::<f64>::new()
    );
}
