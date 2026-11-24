use super::*;
use crate::loudness_units::LoudnessUnit;
use std::f64::consts::TAU;

const SAMPLE_COUNT: usize = 24_000;

fn tone(hz: f64, level_at: impl Fn(usize) -> f64) -> Vec<f64> {
    (0..SAMPLE_COUNT)
        .map(|frame| {
            let amplitude =
                std::f64::consts::SQRT_2 * REF_PRESSURE * 10.0_f64.powf(level_at(frame) / 20.0);
            amplitude * (TAU * hz * frame as f64 / f64::from(LOUDNESS_SAMPLE_RATE)).sin()
        })
        .collect()
}

fn trace(signal: &[f64], chunk_size: usize) -> Vec<(u64, f64)> {
    let mut meter = LoudnessMeter::new();
    let mut results = Vec::new();
    for chunk in signal.chunks(chunk_size) {
        meter
            .push(chunk, |frame, sones| results.push((frame, sones)))
            .unwrap();
    }
    results
}

#[test]
fn zwicker_reference_tones_ramp_step_and_pulses() {
    // The expected sones are from the public MoSQITo 1.2.1 loudness_zwtv
    // implementation (free field, 48 kHz), interpolated to 25 Hz. The
    // corresponding legacy tests allow 0.5 phon for steady/ramp/step and
    // 1 phon for pulses. The initial sample is checked independently
    // because the reference nonlinear decay reads the end of the signal.
    let pulse = |start, end| {
        tone(1000.0, |i| {
            if (start..end).contains(&i) {
                94.0
            } else {
                f64::NEG_INFINITY
            }
        })
    };
    let cases = [
        (
            "94 dB calibrator",
            tone(1000.0, |_| 94.0),
            [
                32.080022, 36.896176, 39.582131, 41.115637, 41.997928, 42.503375, 42.788978,
                42.950356, 43.041542, 43.093066, 43.122179, 43.138630,
            ],
            0.5,
        ),
        (
            "60–94 dB ramp",
            tone(1000.0, |i| {
                60.0 + 34.0 * i as f64 / (SAMPLE_COUNT - 1) as f64
            }),
            [
                3.319890, 4.470297, 5.705077, 7.074302, 8.612332, 10.484851, 12.697859, 15.474908,
                18.672479, 22.620849, 27.196501, 32.817589,
            ],
            0.5,
        ),
        (
            "60–94 dB step",
            tone(1000.0, |i| if i < 12_000 { 60.0 } else { 94.0 }),
            [
                2.924573, 3.379533, 3.656550, 3.814191, 3.903274, 3.953609, 31.793722, 36.650546,
                39.460900, 41.039318, 41.950571, 42.476572,
            ],
            0.5,
        ),
        (
            "30 ms pulse",
            pulse(7200, 8640),
            [
                0.0, 0.0, 0.0, 23.665184, 18.310006, 8.304385, 4.563289, 2.529598, 1.408242,
                0.793378, 0.448037, 0.253161,
            ],
            1.0,
        ),
        (
            "100 ms pulse",
            pulse(7200, 12_000),
            [
                0.0, 0.0, 0.0, 23.665184, 33.512019, 37.712145, 21.981401, 10.994924, 6.092934,
                3.400574, 1.910471, 1.078361,
            ],
            1.0,
        ),
        (
            "31.5 Hz tone",
            tone(31.5, |_| 94.0),
            [
                3.010509, 3.131354, 3.643060, 4.471193, 5.243020, 6.003754, 6.520727, 6.767492,
                6.832910, 6.809195, 6.771352, 6.759270,
            ],
            0.5,
        ),
    ];
    let phon = |value| LoudnessUnit::Phon.from_sone(value).unwrap();
    for (name, signal, reference, tolerance) in cases {
        let actual = trace(&signal, 4096);
        assert_eq!(
            actual.len(),
            150 * SAMPLE_COUNT / LOUDNESS_SAMPLE_RATE as usize
        );
        assert_eq!(actual[0], (0, 0.0), "{name} startup");
        assert_eq!(actual[1].0, 320, "{name} second frame");
        for ((frame, sones), expected) in actual.into_iter().step_by(6).skip(1).zip(reference) {
            assert!(
                (phon(sones) - phon(expected)).abs() <= tolerance,
                "{name} at frame {frame}: {sones:.6} vs {expected:.6} sone, {} vs {} phon",
                phon(sones),
                phon(expected)
            );
        }
    }
}

#[test]
fn future_audio_cannot_change_the_prefix_and_packet_partitions_are_exact() {
    let input = tone(1000.0, |i| if i < 8000 { f64::NEG_INFINITY } else { 94.0 });
    let whole = trace(&input, input.len());
    assert_eq!(whole, trace(&input, 257));
    assert_eq!(whole, trace(&input, 1));
    let quiet = trace(&input[..8000], 1023);
    assert_eq!(quiet, whole[..quiet.len()]);
    assert!(quiet.iter().all(|&(_, level)| level == 0.0));
    assert!(whole[quiet.len()..].iter().any(|&(_, level)| level > 40.0));
}

#[test]
fn zero_length_push_preserves_the_clock_and_first_frame_is_immediate() {
    let mut meter = LoudnessMeter::default();
    meter
        .push(&[], |_, _| panic!("empty input emitted"))
        .unwrap();
    let mut observations = Vec::new();
    let mut emit = |frame, sones| observations.push((frame, sones));
    meter.push(&[0.0], &mut emit).unwrap();
    meter.push(&[0.0; 319], &mut emit).unwrap();
    meter.push(&[0.0], &mut emit).unwrap();
    assert_eq!(observations, [(0, 0.0), (320, 0.0)]);
}

#[test]
fn invalid_pressure_and_overflow_poison_the_measurement() {
    for (sample, error) in [
        (f64::NAN, LoudnessError::NonFinitePressure),
        (f64::INFINITY, LoudnessError::NonFinitePressure),
        (f64::MAX, LoudnessError::NumericalOverflow),
    ] {
        let mut meter = LoudnessMeter::new();
        assert_eq!(meter.push(&[0.0, sample], |_, _| {}), Err(error));
        assert_eq!(
            meter.push(&[0.0; 320], |_, _| panic!("failed meter emitted")),
            Err(error)
        );
    }
}

#[test]
fn low_frequency_levels_outside_the_model_report_an_error() {
    let input = tone(125.0, |_| 130.0);
    assert_eq!(
        LoudnessMeter::new().push(&input, |_, _| {}),
        Err(LoudnessError::LowFrequencyLevelOutOfRange)
    );
}

#[test]
fn band_outer_blocking_matches_single_sample_and_arbitrary_chunk_partitions_bit_exact() {
    let signal = tone(1000.0, |i| 55.0 + 35.0 * (i as f64 / SAMPLE_COUNT as f64));
    let expected = trace(&signal, 1);
    for chunk_size in [7, 137, 320, 1024, SAMPLE_COUNT] {
        let actual = trace(&signal, chunk_size);
        assert_eq!(actual.len(), expected.len());
        for ((af, av), (ef, ev)) in actual.into_iter().zip(&expected) {
            assert_eq!(af, *ef);
            assert_eq!(av.to_bits(), ev.to_bits(), "chunk_size={chunk_size} frame={af}");
        }
    }
}
