//! Whole-window A/C Leq using the original DFT geometry and Parseval's theorem.
//!
//! This is a mathematically equivalent form of applying the legacy frequency
//! weighting to an entire window, inverse-transforming it and averaging its
//! squared samples. It is not the same as averaging independent block Leqs or
//! using the live causal weighting filter. Floating-point rounding can differ
//! from NumPy or from the forward-plus-inverse implementation.
//! Very small weighted energy relative to the input is rejected as numerically
//! uncertain: in this regime different FFT backends can measure only their
//! own rounding noise. The threshold is a conservative heuristic, not a proof
//! of a bound for every device or FFT size.
//!
//! The caller owns the calibrated, finite input and must arbitrate CPU, memory
//! and I/O against recording. One invocation owns one FFT plan and drops it
//! before returning; there is no cache across channels or recordings. Our
//! estimate covers the large workspaces, not allocator overhead, the caller's
//! input, other analysis resources or the rest of the application. RustFFT 6.4.1's
//! automatic planner and Bluestein implementation are part of this estimate and
//! must be re-audited when upgrading that dependency. Their internal plan
//! allocations are infallible; this estimate is not an allocator reservation.
//!
//! Cancellation is checked while validating, allocating and reducing, and
//! immediately before and after the plan and transform. RustFFT does not offer
//! cancellation *within* its planner or a single FFT. A caller requiring a
//! bounded capture-preemption latency must provide stronger isolation; this
//! primitive alone does not guarantee one.

use std::mem::size_of;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

use rustfft::{num_complex::Complex, Fft, FftPlanner};

use crate::dsp::{a_weighting, c_weighting, DspError, REF_PRESSURE};

// Preserve the previous arbitrary-length mono bound. Longer windows are only
// admitted when planning can use small-radix building blocks; this
// includes 48 kHz x 120 s without allowing an unbounded prime-sized plan.
const GENERAL_FRAMES: usize = 2_000_000;
const SMOOTH_FRAMES: usize = 6_000_000;
const WORKSPACE_BYTES: usize = 512 * 1024 * 1024;
const ISOLATED_WORKSPACE_BYTES: u64 = 736 * 1024 * 1024;
const CHECK_SAMPLES: usize = 4096;
const MIN_RELATIVE_WEIGHTED_RMS: f64 = 1e-12;
const SMALL_PRIMES: [usize; 5] = [2, 3, 5, 7, 11];
static FFT_OWNER: AtomicBool = AtomicBool::new(false);

struct Owner;
impl Owner {
    /// Only call from a background worker. A waiter does not hold a recording
    /// or storage lease, and gives up when capture requests cancellation.
    fn acquire(cancelled: &impl Fn() -> bool) -> Result<Self, DspError> {
        loop {
            check(cancelled)?;
            if FFT_OWNER
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Ok(Self);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        FFT_OWNER.store(false, Ordering::Release);
    }
}

fn is_smooth(mut length: usize) -> bool {
    if length == 0 {
        return true;
    }
    for prime in SMALL_PRIMES {
        while length % prime == 0 {
            length /= prime;
        }
    }
    length == 1
}

fn convolution_len(length: usize) -> Option<usize> {
    length
        .checked_mul(2)?
        .checked_sub(1)?
        .checked_next_power_of_two()
}

fn workspace_estimate(length: usize) -> Option<usize> {
    let complexes = if is_smooth(length) {
        // Small-radix plans retain at most about two lengths of
        // twiddles. Budget another two lengths for scratch and one for input.
        length.checked_mul(5)?
    } else {
        // Budget for a Bluestein multiplier, chirp and smooth inner plan,
        // as well as transform input and scratch. M bounds the inner size in
        // RustFFT 6.4.1; the automatic planner may choose a smaller one.
        convolution_len(length)?
            .checked_mul(5)?
            .checked_add(length.checked_mul(2)?)?
    };
    complexes.checked_mul(size_of::<Complex<f64>>())
}

/// Return the exact supported length, without allocating or rounding it.
pub(super) fn supported_frames(frames: u64) -> Option<usize> {
    let length = usize::try_from(frames).ok()?;
    if length == 0 {
        return Some(0);
    }
    if length > GENERAL_FRAMES && (length > SMOOTH_FRAMES || !is_smooth(length)) {
        return None;
    }
    (workspace_estimate(length)? <= WORKSPACE_BYTES).then_some(length)
}

/// The process limit supplies separate runtime headroom. This estimate
/// includes the original calibrated samples and admits any FFT geometry that
/// fits, including some non-smooth lengths above the in-process ceiling.
pub(crate) fn isolated_workspace_bytes(frames: u64) -> Option<u64> {
    let length = usize::try_from(frames).ok()?;
    let bytes = u64::try_from(workspace_estimate(length)?)
        .ok()?
        .checked_add(frames.checked_mul(size_of::<f64>() as u64)?)?;
    (frames > 0 && bytes <= ISOLATED_WORKSPACE_BYTES).then_some(bytes)
}

fn check(cancelled: &impl Fn() -> bool) -> Result<(), DspError> {
    if cancelled() {
        Err(DspError::Cancelled)
    } else {
        Ok(())
    }
}

fn reserve_complex(length: usize) -> Result<Vec<Complex<f64>>, DspError> {
    let mut values = Vec::new();
    values
        .try_reserve_exact(length)
        .map_err(|_| DspError::AllocationFailed)?;
    Ok(values)
}

fn plan(length: usize) -> Result<Arc<dyn Fft<f64>>, DspError> {
    // Use the same automatic planner as the existing DspEngine, including
    // its CPU-specific path. Different FFT decompositions can turn rounding
    // noise from a strong DC component into materially different dB values.
    let mut planner = FftPlanner::<f64>::new();
    let fft = planner.plan_fft_forward(length);
    // The plan retains its own algorithm Arcs; the planner's cache does not
    // survive this call or accumulate other frame lengths.
    drop(planner);
    Ok(fft)
}

/// Compute A/C weighted Leq for one calibrated lane over its exact whole
/// interval. Only `A` and `C` are accepted; Z can stream energy separately.
pub(super) fn compute(
    samples: &[f64],
    rate: f64,
    weighting: &str,
    cancelled: &impl Fn() -> bool,
) -> Result<f64, DspError> {
    compute_bounded(
        samples,
        rate,
        weighting,
        supported_frames(samples.len() as u64),
        cancelled,
    )
}

pub(crate) fn compute_isolated(
    samples: &[f64],
    rate: f64,
    weighting: &str,
    cancelled: &impl Fn() -> bool,
) -> Result<f64, DspError> {
    let admitted = isolated_workspace_bytes(samples.len() as u64).map(|_| samples.len());
    compute_bounded(samples, rate, weighting, admitted, cancelled)
}

fn compute_bounded(
    samples: &[f64],
    rate: f64,
    weighting: &str,
    admitted: Option<usize>,
    cancelled: &impl Fn() -> bool,
) -> Result<f64, DspError> {
    check(cancelled)?;
    if samples.is_empty() {
        return Ok(f64::NEG_INFINITY);
    }
    if !rate.is_finite() || rate <= 0.0 {
        return Err(DspError::InvalidSampleRate);
    }
    let weight: fn(f64) -> f64 = match weighting {
        "A" => a_weighting,
        "C" => c_weighting,
        _ => return Err(DspError::InvalidWeighting),
    };
    let length = admitted.ok_or(DspError::InvalidFftSize)?;
    let mut peak = 0.0_f64;
    let mut constant = true;
    for chunk in samples.chunks(CHECK_SAMPLES) {
        check(cancelled)?;
        for &sample in chunk {
            if !sample.is_finite() {
                return Err(DspError::NonFiniteSample);
            }
            peak = peak.max(sample.abs());
            constant &= sample == samples[0];
        }
    }
    check(cancelled)?;
    if peak == 0.0 {
        return Ok(f64::NEG_INFINITY);
    }
    // The legacy weighting has a finite DC gain floor and FFT rounding can
    // dominate the measured level of a nonzero constant. That level cannot
    // authorize a definitive verdict.
    if constant {
        return Err(DspError::NumericalInstability);
    }

    let _owner = Owner::acquire(cancelled)?;
    check(cancelled)?;
    let fft = plan(length)?;
    check(cancelled)?;
    let scratch_len = fft.get_inplace_scratch_len();
    // Defend against dependency changes increasing reported working storage.
    let max_scratch = if is_smooth(length) {
        length.checked_mul(2)
    } else {
        convolution_len(length).and_then(|inner| inner.checked_mul(2))
    }
    .ok_or(DspError::InvalidFftSize)?;
    if scratch_len > max_scratch {
        return Err(DspError::InvalidFftSize);
    }

    let mut input = reserve_complex(length)?;
    for chunk in samples.chunks(CHECK_SAMPLES) {
        check(cancelled)?;
        input.extend(chunk.iter().map(|&value| Complex::new(value, 0.0)));
    }
    let mut scratch = reserve_complex(scratch_len)?;
    while scratch.len() < scratch_len {
        check(cancelled)?;
        scratch.resize(
            (scratch.len() + CHECK_SAMPLES).min(scratch_len),
            Complex::new(0.0, 0.0),
        );
    }
    check(cancelled)?;
    fft.process_with_scratch(&mut input, &mut scratch);
    check(cancelled)?;

    // The legacy inverse returns its real part, so project the two rounded
    // FFT halves onto a conjugate-symmetric spectrum before Parseval. They
    // need not be bit-identical after floating-point transforms. DC and the
    // even-length Nyquist bin occur once; other projected bins occur twice.
    let mut power = 0.0;
    let mut correction = 0.0;
    let scale = 1.0 / length as f64;
    for frequency_bin in 0..=length / 2 {
        if frequency_bin % CHECK_SAMPLES == 0 {
            check(cancelled)?;
        }
        let frequency = frequency_bin as f64 * rate / length as f64;
        let gain = 10.0_f64.powf(weight(frequency) / 20.0);
        let mirror = (length - frequency_bin) % length;
        let original = input[frequency_bin];
        let reflected = input[mirror];
        let (re, im, multiplicity) = if mirror == frequency_bin {
            (original.re * scale * gain, 0.0, 1.0)
        } else {
            (
                (original.re * 0.5 + reflected.re * 0.5) * scale * gain,
                (original.im * 0.5 - reflected.im * 0.5) * scale * gain,
                2.0,
            )
        };
        let value = (re * re + im * im) * multiplicity;
        if !value.is_finite() {
            return Err(DspError::NumericalInstability);
        }
        let adjusted = value - correction;
        let next = power + adjusted;
        correction = (next - power) - adjusted;
        power = next;
    }
    check(cancelled)?;
    if !power.is_finite() {
        return Err(DspError::NumericalInstability);
    }
    if power <= 0.0 || power.sqrt() <= peak * MIN_RELATIVE_WEIGHTED_RMS {
        return Err(DspError::NumericalInstability);
    }
    let value = 10.0 * (power / REF_PRESSURE.powi(2)).log10();
    if value.is_nan() || value == f64::INFINITY {
        Err(DspError::NumericalInstability)
    } else {
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::DspEngine;
    use std::cell::Cell;
    use std::f64::consts::PI;

    #[test]
    fn agrees_with_existing_whole_window_leq_for_odd_even_and_prime_lengths() {
        for length in [2, 3, 8, 17, 32, 37, 128, 257, 1000, 1031] {
            let samples: Vec<_> = (0..length)
                .map(|index| {
                    0.17 * (2.0 * PI * 43.0 * index as f64 / length as f64).sin()
                        + 0.08 * (2.0 * PI * 71.0 * index as f64 / length as f64).cos()
                        + (index % 7) as f64 * 0.0001
                })
                .collect();
            for weighting in ["A", "C"] {
                let expected = DspEngine::new()
                    .spl_leq(&samples, 48_000.0, weighting)
                    .unwrap();
                let actual = compute(&samples, 48_000.0, weighting, &|| false).unwrap();
                assert!(
                    (actual - expected).abs() < 1e-7,
                    "n={length}, {weighting}: {actual} vs {expected}"
                );
            }
        }
    }

    #[test]
    fn matches_python_numpy_whole_window_references() {
        // Generated by app.service.analysis.dsp.compute_spl_leq at 44.1 kHz
        // from x[i] = (((i * 7919) % 65521) - 32760) / 32768.0.
        for (length, a, c) in [
            (37, 88.937_685_607_079_15, 87.139_976_700_945_37),
            (256, 88.437_326_969_762_62, 86.604_648_909_667_16),
            (257, 88.465_631_980_934_06, 86.627_959_026_948_79),
            (1000, 88.437_027_060_646_73, 86.605_280_686_344_32),
            (1031, 88.445_361_352_302_4, 86.619_555_632_012_66),
        ] {
            let samples: Vec<_> = (0..length)
                .map(|index| (((index * 7919) % 65521) as f64 - 32760.0) / 32768.0)
                .collect();
            for (weight, expected) in [("A", a), ("C", c)] {
                let actual = compute(&samples, 44_100.0, weight, &|| false).unwrap();
                assert!(
                    (actual - expected).abs() < 1e-8,
                    "n={length} {weight}: {actual} vs {expected}"
                );
            }
        }
    }

    #[test]
    fn one_sided_edges_are_counted_once_and_silence_is_negative_infinity() {
        for length in [7, 8, 37, 64] {
            for samples in [
                vec![0.0; length],
                (0..length)
                    .map(|index| if index % 2 == 0 { 0.2 } else { -0.2 })
                    .collect(),
            ] {
                for weighting in ["A", "C"] {
                    let expected = DspEngine::new()
                        .spl_leq(&samples, 48_000.0, weighting)
                        .unwrap();
                    let actual = compute(&samples, 48_000.0, weighting, &|| false).unwrap();
                    if expected == f64::NEG_INFINITY {
                        assert_eq!(actual, expected);
                    } else {
                        assert!(
                            (actual - expected).abs() < 1e-7,
                            "n={length}: {actual} vs {expected}"
                        );
                    }
                }
            }
        }
        assert_eq!(compute(&[], 0.0, "A", &|| false), Ok(f64::NEG_INFINITY));
    }

    #[test]
    fn near_dc_is_unavailable_instead_of_treating_fft_noise_as_sound() {
        for length in [3, 7, 17, 37, 257, 1031] {
            for fluctuation in [0.0, 1e-12] {
                let samples: Vec<_> = (0..length)
                    .map(|index| 1.0 + fluctuation * (index as f64 * 0.37).sin())
                    .collect();
                for weighting in ["A", "C"] {
                    assert_eq!(
                        compute(&samples, 48_000.0, weighting, &|| false),
                        Err(DspError::NumericalInstability),
                        "n={length} f={fluctuation} {weighting}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_waiting_background_owner_can_be_cancelled() {
        let owner = Owner::acquire(&|| false).unwrap();
        let checks = Cell::new(0);
        let cancelled = || {
            checks.set(checks.get() + 1);
            checks.get() >= 2
        };
        assert!(matches!(
            Owner::acquire(&cancelled),
            Err(DspError::Cancelled)
        ));
        drop(owner);
        assert!(Owner::acquire(&|| false).is_ok());
    }

    #[test]
    fn refuses_unbounded_geometry_and_invalid_or_cancelled_samples() {
        assert_eq!(supported_frames(0), Some(0));
        assert_eq!(supported_frames(2_000_000), Some(2_000_000));
        assert_eq!(supported_frames(5_760_000), Some(5_760_000));
        assert_eq!(supported_frames(5_760_001), None);
        assert_eq!(supported_frames(u64::MAX), None);
        assert!(isolated_workspace_bytes(2_160_001).is_some());
        assert!(isolated_workspace_bytes(5_760_000).is_some());
        assert!(isolated_workspace_bytes(5_760_001).is_none());
        assert_eq!(
            compute(&[1.0, f64::NAN], 48_000.0, "A", &|| false),
            Err(DspError::NonFiniteSample)
        );
        assert_eq!(
            compute(&[1.0], 0.0, "A", &|| false),
            Err(DspError::InvalidSampleRate)
        );
        assert_eq!(
            compute(&[1.0], 48_000.0, "Z", &|| false),
            Err(DspError::InvalidWeighting)
        );
        assert_eq!(
            compute(&[1.0], 48_000.0, "A", &|| true),
            Err(DspError::Cancelled)
        );
        let checks = Cell::new(0);
        let cancelled = || {
            checks.set(checks.get() + 1);
            checks.get() >= 4
        };
        assert_eq!(
            compute(&[1.0; 8192], 48_000.0, "A", &cancelled),
            Err(DspError::Cancelled)
        );
    }
}
