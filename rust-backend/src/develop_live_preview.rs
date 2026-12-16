//! Lossy live display for develop's resident capture. This never runs on the
//! device callback and never transfers custody of a recording buffer.
//!
//! One lowest-priority worker serves all windows. Each subscribed window has
//! four nonblocking try-lock slots, each retaining at most 256 KiB of already projected
//! PCM. A full slot, oversized packet, inactive display, or worker failure can
//! only discard preview. The original source, WAV and recovery paths do not
//! depend on this module. A/C SPL is the existing matched-z live estimate,
//! not the original offline result, a certified meter, or a pass/fail verdict.

use std::collections::{BTreeMap, VecDeque};
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

use jingchen_backend::develop_analysis_inputs::{FrozenDevelopAnalysis, RegisteredPcmFacts};
use jingchen_backend::develop_capture_source::ProjectedBlock;
use jingchen_backend::develop_goldens::DevelopGoldenEvidence;
use jingchen_backend::dsp::{DspEngine, StftWindow, OCTAVE_CENTER_FREQS};
use jingchen_backend::legacy_config::parse_config_channel_roles;
use jingchen_backend::limit_judgment::{
    parse_json_tables, project_bounds, GoldenMode, LimitTable, ReferenceBins,
};
use jingchen_backend::live_spl::LiveSpl;
use jingchen_backend::loudness::LiveLoudness;
use jingchen_backend::loudness_units::LoudnessUnit;
use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};
use serde::Serialize;
use serde_json::{json, Value};

use crate::develop_capture_plan::CapturePlan;
use crate::develop_resident_actor::MAX_RECORDINGS;

const MAX_LANES: usize = 8;
const PACKET_SLOTS: usize = 4;
const MAX_PACKET_BYTES: usize = 256 * 1024;
const MAX_WAVE_FRAMES: usize = 24_576;
const MAX_WAVE_POINTS: usize = 160;
const MAX_STFT_FREQS: usize = 72;
const MAX_STFT_TIMES: usize = 480;
const MAX_STFT_NFFT: usize = 2048;
const MAX_STFT_PENDING: usize = 32_768;
const MIN_SPECTRAL_NFFT: usize = 1024;
const SPECTRAL_POW2_SLOTS: usize = 7; // 1024, 2048, 4096, 8192, 16384, 32768, 65536
const MAX_SPECTRUM_POINTS: usize = 160;
const MAX_TRACE_POINTS: usize = 240;
const DISPLAY_FLOOR_DB: f64 = -140.0;
const SPECTRAL_MIN_FREQ_HZ: f64 = 20.0;
const REF_PRESSURE: f64 = 20e-6;
const MAX_LOUDNESS_WINDOW_FRAMES: usize = 65_536;
const LOUDNESS_REFRESH: Duration = Duration::from_millis(250);
const REFRESH: Duration = Duration::from_millis(125);
const INTEREST: Duration = Duration::from_secs(2);
const MAX_AGE: Duration = Duration::from_millis(750);
const IDLE: Duration = Duration::from_millis(8);

static GOLDEN_LIMIT_WORKERS: AtomicUsize = AtomicUsize::new(0);

struct GoldenLimitWorkerGuard;

impl Drop for GoldenLimitWorkerGuard {
    fn drop(&mut self) {
        GOLDEN_LIMIT_WORKERS.fetch_sub(1, Ordering::AcqRel);
    }
}

fn lower_preview_thread_priority() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST,
        };
        // SAFETY: this pseudo-handle belongs to the current thread.
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST);
    }
}

fn spectral_max_nfft(sample_rate: u32) -> usize {
    if sample_rate <= 65_536 {
        16_384
    } else if sample_rate <= 192_000 {
        32_768
    } else {
        65_536
    }
}

fn active_spectral_nfft(available_frames: usize, max_nfft: usize) -> Option<usize> {
    if available_frames < MIN_SPECTRAL_NFFT {
        return None;
    }
    let capped = available_frames.min(max_nfft);
    Some(1usize << capped.ilog2())
}

fn pow2_slot(nfft: usize) -> Option<usize> {
    (nfft.is_power_of_two() && (MIN_SPECTRAL_NFFT..=65_536).contains(&nfft))
        .then(|| (nfft.trailing_zeros() - MIN_SPECTRAL_NFFT.trailing_zeros()) as usize)
}

fn power_to_db_clamped(power: f64) -> f64 {
    if power.is_finite() && power > 0.0 {
        (10.0 * power.log10()).max(DISPLAY_FLOOR_DB)
    } else {
        DISPLAY_FLOOR_DB
    }
}

fn parse_golden_mode(raw: Option<&Value>) -> GoldenMode {
    match raw.and_then(Value::as_str).map(str::trim) {
        Some(mode) if mode.eq_ignore_ascii_case("absolute") => GoldenMode::Absolute,
        Some(mode) if mode.eq_ignore_ascii_case("delta") => GoldenMode::Delta,
        _ => GoldenMode::Off,
    }
}

fn spectrum_buckets(sample_rate: u32, nfft: usize) -> (Vec<f64>, Vec<Range<usize>>) {
    if sample_rate == 0 || nfft < 2 {
        return (Vec::new(), Vec::new());
    }
    let nyquist_bin = nfft / 2;
    let df = f64::from(sample_rate) / nfft as f64;
    if !df.is_finite() || df <= 0.0 {
        return (Vec::new(), Vec::new());
    }
    let k_start = ((SPECTRAL_MIN_FREQ_HZ / df).ceil() as usize).clamp(1, nyquist_bin);
    let k_end = nyquist_bin + 1;
    let count = k_end.saturating_sub(k_start);
    if count == 0 {
        return (Vec::new(), Vec::new());
    }
    if count <= MAX_SPECTRUM_POINTS {
        let freqs = (k_start..k_end).map(|k| k as f64 * df).collect();
        let ranges = (k_start..k_end).map(|k| k..k + 1).collect();
        return (freqs, ranges);
    }
    let f_min = k_start as f64 * df;
    let f_max = nyquist_bin as f64 * df;
    let ratio = f_max / f_min;
    let mut freqs = Vec::with_capacity(MAX_SPECTRUM_POINTS);
    let mut ranges = Vec::with_capacity(MAX_SPECTRUM_POINTS);
    let mut cursor = k_start;
    for m in 0..MAX_SPECTRUM_POINTS {
        let next = if m + 1 == MAX_SPECTRUM_POINTS {
            k_end
        } else {
            let edge_hz = f_min * ratio.powf((m + 1) as f64 / MAX_SPECTRUM_POINTS as f64);
            ((edge_hz / df).round() as usize).clamp(cursor, k_end)
        };
        if next > cursor {
            let center_hz = if next - cursor == 1 {
                cursor as f64 * df
            } else {
                ((cursor as f64 * (next - 1) as f64).sqrt()) * df
            };
            freqs.push(center_hz);
            ranges.push(cursor..next);
            cursor = next;
            if cursor >= k_end {
                break;
            }
        }
    }
    (freqs, ranges)
}

fn octave_bands(sample_rate: u32, nfft: usize) -> (Vec<f64>, Vec<Range<usize>>) {
    if sample_rate == 0 || nfft < 2 {
        return (Vec::new(), Vec::new());
    }
    let factor = 2.0_f64.powf(1.0 / 6.0);
    let nyquist = f64::from(sample_rate) * 0.5;
    let nyquist_bin = nfft / 2;
    let df = f64::from(sample_rate) / nfft as f64;
    let mut centers = Vec::with_capacity(OCTAVE_CENTER_FREQS.len());
    let mut ranges = Vec::with_capacity(OCTAVE_CENTER_FREQS.len());
    for &center in &OCTAVE_CENTER_FREQS {
        if center * factor >= nyquist {
            continue;
        }
        let low = center / factor;
        let high = center * factor;
        let mut start = ((low / df).floor().max(1.0) as usize).min(nyquist_bin + 1);
        while start <= nyquist_bin && (start as f64 * df) < low {
            start += 1;
        }
        let mut end = start;
        while end <= nyquist_bin && (end as f64 * df) < high {
            end += 1;
        }
        centers.push(center);
        ranges.push(start..end);
    }
    (centers, ranges)
}

#[derive(Clone, Default)]
struct ProjectedBounds {
    lower: Option<Vec<Option<f64>>>,
    upper: Option<Vec<Option<f64>>>,
}

#[derive(Clone, Default)]
struct LaneLiveLimits {
    spectrum_by_pow2: [ProjectedBounds; SPECTRAL_POW2_SLOTS],
    octave: ProjectedBounds,
}

#[derive(Clone, Default)]
struct PerChannelLiveLimits {
    by_source: BTreeMap<u16, LaneLiveLimits>,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Unavailable {
    Uncalibrated,
    InvalidSettings,
    AwaitingSamples,
    NoSignal,
    Stale,
    CalculationFailed,
}

#[derive(Clone, Copy)]
struct SplConfig {
    weighting: &'static str,
    time_constant: f64,
    gain_pa_per_unit: f64,
}

#[derive(Clone, Copy)]
struct LoudnessSetup {
    unit: LoudnessUnit,
    gain_pa_per_unit: f64,
}

fn loudness_window_frames(rate: u32) -> Option<usize> {
    LiveLoudness::window_frames(rate).filter(|&frames| (1..=MAX_LOUDNESS_WINDOW_FRAMES).contains(&frames))
}

#[derive(Clone, Copy)]
struct StftSetup {
    nfft: usize,
    overlap: f64,
    gain_pa_per_unit: f64,
    color_scale_db: Option<[f64; 2]>,
}

struct LaneSetup {
    source: u16,
    // None is a vibration lane, not an acoustic pressure reading.
    spl: Option<Result<SplConfig, Unavailable>>,
    loudness: Option<Result<LoudnessSetup, Unavailable>>,
    stft: StftSetup,
    spectral_power_scale: f64,
    vib_gain: f64,
}

struct Setup {
    sample_rate: u32,
    generation: u64,
    start: u64,
    lanes: Vec<LaneSetup>,
}

fn calibrated_gain_for_source(plan: &CapturePlan, source: u16) -> Option<f64> {
    use jingchen_backend::develop_analysis_inputs::{
        managed_correction_pa_per_v, voltage_correction_pa_per_v,
    };
    let gain_from_db = if plan.hardware.calibration.version == 2 {
        voltage_correction_pa_per_v
    } else {
        managed_correction_pa_per_v
    };
    plan.hardware
        .calibration
        .channels
        .get(usize::from(source))
        .filter(|channel| channel.channel_index == source && channel.trusted)
        .and_then(|channel| channel.correction_db)
        .and_then(gain_from_db)
        .filter(|v| v.is_finite() && *v != 0.0)
}

impl Setup {
    fn from_plan(plan: &CapturePlan, generation: u64, start: u64) -> Result<Self, &'static str> {
        if generation == 0 || plan.spec.sample_rate == 0
            || plan.physical_columns.is_empty() || plan.physical_columns.len() > MAX_LANES
        {
            return Err("unsupported_geometry");
        }
        let config = &plan.config_snapshot["config"];
        let rows = config["channels"].as_array();
        let roles = parse_config_channel_roles(config)?;
        let loudness_frames = loudness_window_frames(plan.spec.sample_rate);
        let mut lanes = Vec::new();
        lanes.try_reserve_exact(plan.physical_columns.len()).map_err(|_| "memory")?;
        for &source in &plan.physical_columns {
            let row = rows.and_then(|rows| rows.iter().find(|row| row["channel_index"].as_u64() == Some(u64::from(source))));
            let gain = calibrated_gain_for_source(plan, source);
            let weighting = row.and_then(|row| match row["spl_weighting"].as_str() {
                Some("A") => Some("A"), Some("C") => Some("C"), Some("Z") => Some("Z"), _ => None,
            });
            let time_constant = row.and_then(|row| row["spl_time_constant"].as_f64())
                .filter(|value| value.is_finite() && *value > 0.0);
            let acoustic = !roles.vibration_channels.contains(&source);
            let spl = if !acoustic {
                None
            } else if let Some(gain_pa_per_unit) = gain {
                Some(match (weighting, time_constant) {
                    (Some(weighting), Some(time_constant)) => Ok(SplConfig { weighting, time_constant, gain_pa_per_unit }),
                    _ => Err(Unavailable::InvalidSettings),
                })
            } else {
                Some(Err(Unavailable::Uncalibrated))
            };
            let loudness = acoustic.then(|| {
                let gain_pa_per_unit = gain.ok_or(Unavailable::Uncalibrated)?;
                loudness_frames.ok_or(Unavailable::InvalidSettings)?;
                let unit = match row.and_then(|row| row.get("loudness_unit")) {
                    None | Some(Value::Null) => Some(LoudnessUnit::Sone),
                    Some(Value::String(unit)) => LoudnessUnit::parse(unit),
                    _ => None,
                }.ok_or(Unavailable::InvalidSettings)?;
                Ok(LoudnessSetup { unit, gain_pa_per_unit })
            });
            let nfft = row
                .and_then(|row| row["stft_nfft"].as_u64())
                .and_then(|value| usize::try_from(value).ok())
                .filter(|&value| value >= 256)
                .map(|value| value.min(MAX_STFT_NFFT))
                .unwrap_or(1024);
            let overlap = row
                .and_then(|row| row["stft_overlap"].as_f64())
                .filter(|value| value.is_finite() && (0.0..1.0).contains(value))
                .unwrap_or(0.5);
            let scale_enabled = row.is_some_and(|row| {
                row["stft_color_scale_enabled"].as_bool() == Some(true)
                    || row["stft_color_scale_enabled"].as_i64() == Some(1)
            });
            let color_scale_db = if scale_enabled {
                let min_db = row.and_then(|row| row["stft_color_scale_min_db"].as_f64());
                let max_db = row.and_then(|row| row["stft_color_scale_max_db"].as_f64());
                match (min_db, max_db) {
                    (Some(min), Some(max))
                        if min.is_finite()
                            && max.is_finite()
                            && (-300.0..max).contains(&min)
                            && max <= 300.0 =>
                    {
                        Some([min, max])
                    }
                    _ => None,
                }
            } else {
                None
            };
            let linear_gain = gain.unwrap_or(1.0);
            let spectral_power_scale = if acoustic {
                gain.map_or(1.0, |g| {
                    let s = (g / REF_PRESSURE).powi(2);
                    if s.is_finite() && s > 0.0 { s } else { 1.0 }
                })
            } else {
                1.0
            };
            lanes.push(LaneSetup {
                source,
                spl,
                loudness,
                stft: StftSetup {
                    nfft,
                    overlap,
                    gain_pa_per_unit: linear_gain,
                    color_scale_db,
                },
                spectral_power_scale,
                vib_gain: linear_gain,
            });
        }
        Ok(Self { sample_rate: plan.spec.sample_rate, generation, start, lanes })
    }
}

fn build_standalone_live_limits(plan: &CapturePlan) -> Option<PerChannelLiveLimits> {
    let sample_rate = plan.spec.sample_rate;
    if sample_rate == 0 || plan.physical_columns.is_empty() || plan.physical_columns.len() > MAX_LANES {
        return None;
    }
    let config = &plan.config_snapshot["config"];
    let rows = config["channels"].as_array()?;
    let roles = parse_config_channel_roles(config).ok()?;
    let max_nfft = spectral_max_nfft(sample_rate);
    let max_slot = pow2_slot(max_nfft)?;
    let (oct_freqs, _) = octave_bands(sample_rate, max_nfft);
    let mut by_source = BTreeMap::new();
    for &source in &plan.physical_columns {
        let Some(row) = rows.iter().find(|row| row["channel_index"].as_u64() == Some(u64::from(source))) else {
            continue;
        };
        let acoustic = !roles.vibration_channels.contains(&source);
        let calibrated = calibrated_gain_for_source(plan, source).is_some();
        if acoustic && !calibrated {
            continue;
        }
        let mut lane_limits = LaneLiveLimits::default();
        let mut any = false;
        if parse_golden_mode(row.get("fft_golden_mode")) == GoldenMode::Off {
            if let Ok(tables) = parse_json_tables(row.get("fft_band_limits")) {
                if !tables.is_empty() {
                    for slot in 0..=max_slot {
                        let nfft = MIN_SPECTRAL_NFFT << slot;
                        let (freqs, _) = spectrum_buckets(sample_rate, nfft);
                        if !freqs.is_empty() {
                            if let Ok((lower, upper)) = project_bounds(GoldenMode::Off, &freqs, None, &tables) {
                                any |= lower.is_some() || upper.is_some();
                                lane_limits.spectrum_by_pow2[slot] = ProjectedBounds { lower, upper };
                            }
                        }
                    }
                }
            }
        }
        if parse_golden_mode(row.get("oct_golden_mode")) == GoldenMode::Off && !oct_freqs.is_empty() {
            if let Ok(tables) = parse_json_tables(row.get("oct_band_limits")) {
                if !tables.is_empty() {
                    if let Ok((lower, upper)) = project_bounds(GoldenMode::Off, &oct_freqs, None, &tables) {
                        any |= lower.is_some() || upper.is_some();
                        lane_limits.octave = ProjectedBounds { lower, upper };
                    }
                }
            }
        }
        if any {
            by_source.insert(source, lane_limits);
        }
    }
    (!by_source.is_empty()).then_some(PerChannelLiveLimits { by_source })
}

fn plan_needs_golden_absolute_limits(plan: &CapturePlan) -> Result<bool, &'static str> {
    let config = &plan.config_snapshot["config"];
    let roles = parse_config_channel_roles(config)?;
    let Some(rows) = config["channels"].as_array() else { return Ok(false) };
    for &source in &plan.physical_columns {
        let Some(row) = rows.iter().find(|row| row["channel_index"].as_u64() == Some(u64::from(source))) else {
            continue;
        };
        let acoustic = !roles.vibration_channels.contains(&source);
        if acoustic && calibrated_gain_for_source(plan, source).is_none() {
            continue;
        }
        for (mode_key, limits_key) in [
            ("fft_golden_mode", "fft_band_limits"),
            ("oct_golden_mode", "oct_band_limits"),
        ] {
            if parse_golden_mode(row.get(mode_key)) == GoldenMode::Absolute
                && parse_json_tables(row.get(limits_key)).is_ok_and(|tables| !tables.is_empty())
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn average_parseval_powers(
    samples: &[f64],
    target_nfft: usize,
    power_scale: f64,
    planner: &mut FftPlanner<f64>,
    cancelled: &impl Fn() -> bool,
) -> Option<Vec<f64>> {
    if samples.len() < 2 || target_nfft < 2 || cancelled() {
        return None;
    }
    let fft = planner.plan_fft_forward(target_nfft);
    let mut scratch = Vec::new();
    scratch.try_reserve_exact(fft.get_inplace_scratch_len()).ok()?;
    scratch.resize(fft.get_inplace_scratch_len(), Complex::new(0.0, 0.0));
    let mut buffer = Vec::new();
    buffer.try_reserve_exact(target_nfft).ok()?;
    buffer.resize(target_nfft, Complex::new(0.0, 0.0));
    let bins = target_nfft / 2 + 1;
    let mut acc = Vec::new();
    acc.try_reserve_exact(bins).ok()?;
    acc.resize(bins, 0.0);

    if samples.len() >= target_nfft {
        let weights: Vec<f64> = (0..target_nfft)
            .map(|i| 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / target_nfft as f64).cos())
            .collect();
        let sum_w2: f64 = weights.iter().map(|w| w * w).sum();
        let denom = target_nfft as f64 * sum_w2;
        if !denom.is_finite() || denom <= 0.0 {
            return None;
        }
        let hop = (target_nfft / 2).max(1);
        let mut starts = Vec::new();
        let mut s = 0usize;
        while s + target_nfft <= samples.len() {
            starts.push(s);
            s += hop;
        }
        if starts.last().copied() != Some(samples.len() - target_nfft) {
            starts.push(samples.len() - target_nfft);
        }
        for &start in &starts {
            if cancelled() {
                return None;
            }
            for ((slot, &sample), &w) in buffer
                .iter_mut()
                .zip(&samples[start..start + target_nfft])
                .zip(&weights)
            {
                if !sample.is_finite() {
                    return None;
                }
                *slot = Complex::new(sample * w, 0.0);
            }
            fft.process_with_scratch(&mut buffer, &mut scratch);
            for (k, bin) in buffer[..bins].iter().enumerate() {
                let mult = if k == 0 || k == target_nfft / 2 { 1.0 } else { 2.0 };
                let p = mult * bin.norm_sqr() / denom * power_scale;
                if !p.is_finite() {
                    return None;
                }
                acc[k] += p;
            }
        }
        let inv = 1.0 / starts.len() as f64;
        for p in &mut acc {
            *p *= inv;
        }
    } else {
        let win_len = samples.len();
        let weights: Vec<f64> = (0..win_len)
            .map(|i| 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / win_len as f64).cos())
            .collect();
        let sum_w2: f64 = weights.iter().map(|w| w * w).sum();
        let denom = target_nfft as f64 * sum_w2;
        if !denom.is_finite() || denom <= 0.0 {
            return None;
        }
        buffer.fill(Complex::new(0.0, 0.0));
        for ((slot, &sample), &w) in buffer[..win_len].iter_mut().zip(samples).zip(&weights) {
            if !sample.is_finite() {
                return None;
            }
            *slot = Complex::new(sample * w, 0.0);
        }
        fft.process_with_scratch(&mut buffer, &mut scratch);
        for (k, bin) in buffer[..bins].iter().enumerate() {
            let mult = if k == 0 || k == target_nfft / 2 { 1.0 } else { 2.0 };
            let p = mult * bin.norm_sqr() / denom * power_scale;
            if !p.is_finite() {
                return None;
            }
            acc[k] = p;
        }
    }
    Some(acc)
}

fn evaluate_golden_live_limits(
    data: &Path,
    run_id: &str,
    plan: &CapturePlan,
    evidence: &DevelopGoldenEvidence,
    base: Option<&PerChannelLiveLimits>,
    cancelled: &impl Fn() -> bool,
) -> Option<PerChannelLiveLimits> {
    let facts = RegisteredPcmFacts {
        audio_id: run_id,
        config_id: plan.config_id,
        hardware_id: plan.hardware.hardware_id,
        sample_rate: plan.spec.sample_rate,
        channel_count: plan.spec.channels,
        frame_count: plan.spec.expected_frames,
    };
    let analysis = FrozenDevelopAnalysis::decode(
        facts,
        &plan.config_snapshot.to_string(),
        &plan.calibration_snapshot.to_string(),
    )
    .ok()?;
    let window_frames = usize::try_from(analysis.golden_window_frames()).ok()?;
    let mut goldens = analysis
        .reopen_goldens(&data.join("golden_samples"), evidence, cancelled)
        .ok()?;

    let sample_rate = plan.spec.sample_rate;
    let max_nfft = spectral_max_nfft(sample_rate);
    let max_slot = pow2_slot(max_nfft)?;
    let (oct_freqs, oct_ranges) = octave_bands(sample_rate, max_nfft);
    let config = &plan.config_snapshot["config"];
    let rows = config["channels"].as_array()?;
    let roles = parse_config_channel_roles(config).ok()?;

    let mut merged = base.cloned().unwrap_or_default();
    let mut planner = FftPlanner::<f64>::new();
    let mut updated = false;

    for &source in &plan.physical_columns {
        if cancelled() {
            return None;
        }
        let Some(row) = rows.iter().find(|row| row["channel_index"].as_u64() == Some(u64::from(source))) else {
            continue;
        };
        let acoustic = !roles.vibration_channels.contains(&source);
        let gain = calibrated_gain_for_source(plan, source);
        if acoustic && gain.is_none() {
            continue;
        }
        let power_scale = if acoustic {
            gain.map_or(1.0, |g| (g / REF_PRESSURE).powi(2))
        } else {
            1.0
        };
        let fft_abs = parse_golden_mode(row.get("fft_golden_mode")) == GoldenMode::Absolute;
        let oct_abs = parse_golden_mode(row.get("oct_golden_mode")) == GoldenMode::Absolute;
        let fft_tables: Vec<LimitTable> = if fft_abs {
            parse_json_tables(row.get("fft_band_limits")).unwrap_or_default()
        } else {
            Vec::new()
        };
        let oct_tables: Vec<LimitTable> = if oct_abs {
            parse_json_tables(row.get("oct_band_limits")).unwrap_or_default()
        } else {
            Vec::new()
        };
        if fft_tables.is_empty() && oct_tables.is_empty() {
            continue;
        }
        let Ok(samples) = goldens.load(row, config, sample_rate, window_frames, cancelled) else {
            continue;
        };
        let lane_entry = merged.by_source.entry(source).or_default();

        if !oct_tables.is_empty() && !oct_freqs.is_empty() {
            if let Some(powers) = average_parseval_powers(&samples, max_nfft, power_scale, &mut planner, cancelled) {
                let ref_levels: Vec<f64> = oct_ranges
                    .iter()
                    .map(|r| power_to_db_clamped(powers[r.clone()].iter().sum()))
                    .collect();
                let ref_bins = ReferenceBins {
                    frequencies: &oct_freqs,
                    levels_db: &ref_levels,
                };
                if let Ok((lower, upper)) = project_bounds(GoldenMode::Absolute, &oct_freqs, Some(ref_bins), &oct_tables) {
                    updated |= lower.is_some() || upper.is_some();
                    lane_entry.octave = ProjectedBounds { lower, upper };
                }
            }
        }
        if !fft_tables.is_empty() {
            for slot in 0..=max_slot {
                if cancelled() {
                    return None;
                }
                let nfft = MIN_SPECTRAL_NFFT << slot;
                let (spec_freqs, spec_ranges) = spectrum_buckets(sample_rate, nfft);
                if spec_freqs.is_empty() {
                    continue;
                }
                let Some(powers) = average_parseval_powers(&samples, nfft, power_scale, &mut planner, cancelled) else {
                    continue;
                };
                let ref_levels: Vec<f64> = spec_ranges
                    .iter()
                    .map(|r| power_to_db_clamped(powers[r.clone()].iter().sum()))
                    .collect();
                let ref_bins = ReferenceBins {
                    frequencies: &spec_freqs,
                    levels_db: &ref_levels,
                };
                if let Ok((lower, upper)) = project_bounds(GoldenMode::Absolute, &spec_freqs, Some(ref_bins), &fft_tables) {
                    updated |= lower.is_some() || upper.is_some();
                    lane_entry.spectrum_by_pow2[slot] = ProjectedBounds { lower, upper };
                }
            }
        }
    }
    updated.then_some(merged)
}

struct Packet {
    start: u64,
    frames: u64,
    samples: Arc<[f32]>,
    at: Instant,
}

/// Per-run bounded tap. No method called by the recorder waits for a lock or
/// copies PCM. Each entry holds only an Arc to the already accepted payload.
pub(super) struct View {
    setup: OnceLock<Result<Setup, &'static str>>,
    worker_alive: OnceLock<Arc<AtomicBool>>,
    registered: AtomicBool,
    full_requested: AtomicBool,
    full_interested: AtomicBool,
    first_read_seen: AtomicBool,
    startup_until: OnceLock<Instant>,
    #[cfg(test)]
    poll_gate: OnceLock<Box<dyn Fn(PollStep) + Send + Sync>>,
    metrics_requested: AtomicBool,
    metrics_interested: AtomicBool,
    finished: AtomicBool,
    loss: AtomicU64,
    packets: Mutex<VecDeque<Packet>>,
    packet_storage_ready: bool,
    latest: Mutex<Option<Arc<Snapshot>>>,
    latest_summary: Mutex<Option<LiveSummary>>,
    live_limits: Mutex<Option<Arc<PerChannelLiveLimits>>>,
    limits_revision: AtomicU64,
    golden_dispatched: OnceLock<()>,
}

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
enum PollStep {
    BeforeSetup,
    BeforeReadPulse,
}

impl View {
    pub(super) fn new() -> Self {
        let mut packets = VecDeque::new();
        let packet_storage_ready = packets.try_reserve_exact(PACKET_SLOTS).is_ok();
        Self {
            setup: OnceLock::new(),
            worker_alive: OnceLock::new(),
            registered: AtomicBool::new(false),
            full_requested: AtomicBool::new(false),
            full_interested: AtomicBool::new(false),
            first_read_seen: AtomicBool::new(false),
            startup_until: OnceLock::new(),
            #[cfg(test)]
            poll_gate: OnceLock::new(),
            metrics_requested: AtomicBool::new(false),
            metrics_interested: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            loss: AtomicU64::new(0),
            packets: Mutex::new(packets),
            packet_storage_ready,
            latest: Mutex::new(None),
            latest_summary: Mutex::new(None),
            live_limits: Mutex::new(None),
            limits_revision: AtomicU64::new(0),
            golden_dispatched: OnceLock::new(),
        }
    }

    pub(super) fn configure(&self, plan: &CapturePlan, generation: u64, start: u64) {
        if self.registered.load(Ordering::Acquire) && self.setup.get().is_none() {
            let setup = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                Setup::from_plan(plan, generation, start)
            })).unwrap_or(Err("preview_panic"));
            if setup.is_ok() {
                if let Ok(Some(initial)) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    build_standalone_live_limits(plan)
                })) {
                    if let Ok(mut guard) = self.live_limits.try_lock() {
                        *guard = Some(Arc::new(initial));
                        self.limits_revision.fetch_add(1, Ordering::Release);
                    }
                }
            }
            // A worker that observes setup must also see the initial offer window.
            self.startup_until.get_or_init(|| Instant::now() + INTEREST);
            let _ = self.setup.set(setup);
        }
    }

    pub(super) fn spawn_golden_limits(
        self: &Arc<Self>,
        data: &Path,
        run_id: &str,
        plan: &CapturePlan,
        golden_references: Option<&Value>,
        canceled: &Arc<AtomicBool>,
    ) {
        if !self.registered.load(Ordering::Acquire) || self.finished.load(Ordering::Acquire) {
            return;
        }
        let Some(golden_refs) = golden_references.filter(|refs| refs["state"].as_str() == Some("frozen")) else {
            return;
        };
        if !matches!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| plan_needs_golden_absolute_limits(plan))),
            Ok(Ok(true))
        ) {
            return;
        }
        let Ok(evidence) = serde_json::from_value::<DevelopGoldenEvidence>(golden_refs["evidence"].clone()) else {
            return;
        };
        if self.golden_dispatched.set(()).is_err() {
            return;
        }
        if GOLDEN_LIMIT_WORKERS
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |active| {
                (active < MAX_RECORDINGS).then_some(active + 1)
            })
            .is_err()
        {
            return;
        }
        let worker_guard = GoldenLimitWorkerGuard;
        let weak_view = Arc::downgrade(self);
        let data = data.to_path_buf();
        let run_id = run_id.to_owned();
        let plan = plan.clone();
        let canceled = Arc::clone(canceled);
        let _ = thread::Builder::new()
            .name("develop-preview-golden-limits".into())
            .spawn(move || {
                let _guard = worker_guard;
                lower_preview_thread_priority();
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let Some(view) = weak_view.upgrade() else { return };
                    let base = view.live_limits.lock().ok().and_then(|g| g.clone());
                    let is_canceled = || {
                        canceled.load(Ordering::Acquire)
                            || weak_view.upgrade().is_none_or(|v| v.finished.load(Ordering::Acquire))
                    };
                    let Some(resolved) = evaluate_golden_live_limits(
                        &data,
                        &run_id,
                        &plan,
                        &evidence,
                        base.as_deref(),
                        &is_canceled,
                    ) else {
                        return;
                    };
                    if let Some(view) = weak_view.upgrade() {
                        if !view.finished.load(Ordering::Acquire) {
                            if let Ok(mut guard) = view.live_limits.lock() {
                                *guard = Some(Arc::new(resolved));
                                view.limits_revision.fetch_add(1, Ordering::Release);
                            }
                        }
                    }
                }));
            });
    }

    fn startup_active(&self, now: Instant) -> bool {
        !self.first_read_seen.load(Ordering::Acquire)
            && self.startup_until.get().is_some_and(|until| now < *until)
    }

    pub(super) fn offer(&self, block: &ProjectedBlock) {
        // The caller already owns this block. Even a preview invariant panic
        // must return it to the original capture/writer path intact.
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.offer_inner(block))).is_err() {
            self.registered.store(false, Ordering::Release);
            self.stop_offers();
        }
    }

    fn offer_inner(&self, block: &ProjectedBlock) {
        if !matches!(self.setup.get(), Some(Ok(_)))
            || !(self.startup_active(Instant::now()) || self.full_interested.load(Ordering::Acquire)
                || self.metrics_interested.load(Ordering::Relaxed))
            || self.finished.load(Ordering::Acquire)
            || !self.registered.load(Ordering::Acquire)
            || !self.worker_alive.get().is_some_and(|alive| alive.load(Ordering::Acquire))
        {
            return;
        }
        if std::mem::size_of_val(block.samples.as_ref()) > MAX_PACKET_BYTES {
            self.lost();
            return;
        }
        let packet = Packet { start: block.start_frame, frames: block.frames,
            samples: Arc::clone(&block.samples), at: Instant::now() };
        // A consumer descheduled while holding the slot lock cannot stall
        // this thread. Capacity was reserved before the capture was spawned.
        if let Ok(mut packets) = self.packets.try_lock() {
            if packets.len() < PACKET_SLOTS {
                packets.push_back(packet);
                return;
            }
        }
        self.lost();
    }

    fn take_packet(&self) -> Option<Packet> {
        self.packets.try_lock().ok()?.pop_front()
    }

    fn discard_packets(&self) -> bool {
        if let Ok(mut packets) = self.packets.try_lock() {
            packets.clear();
            true
        } else {
            false
        }
    }

    fn lost(&self) {
        // Fixed attempts: even an adversarially scheduled preview consumer
        // cannot make the recording thread spin on a statistics counter.
        let mut value = self.loss.load(Ordering::Acquire);
        for _ in 0..2 {
            if value == u64::MAX { break; }
            match self.loss.compare_exchange(value, value + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return,
                Err(actual) => value = actual,
            }
        }
        self.registered.store(false, Ordering::Release);
        self.stop_offers();
    }

    fn stop_offers(&self) {
        self.full_interested.store(false, Ordering::Release);
        self.metrics_interested.store(false, Ordering::Release);
    }

    pub(super) fn finish(&self) {
        self.finished.store(true, Ordering::Release);
        self.stop_offers();
    }

    fn available(&self) -> bool {
        self.registered.load(Ordering::Acquire)
            && self.worker_alive.get().is_some_and(|alive| alive.load(Ordering::Acquire))
            && !matches!(self.setup.get(), Some(Err(_)))
    }

    pub(super) fn read(&self, run_id: &str, config_id: i64, after: Option<u64>, active: bool) -> Value {
        if !active || self.finished.load(Ordering::Acquire) {
            return json!({"run_id":run_id,"config_id":config_id.to_string(),"phase":"ended","revision":null,"snapshot":null,"loudness":[]});
        }
        if !self.available() {
            return json!({"run_id":run_id,"config_id":config_id.to_string(),"phase":"unavailable","revision":null,"snapshot":null,"loudness":[]});
        }
        self.full_interested.store(true, Ordering::Release);
        self.full_requested.store(true, Ordering::Release);
        self.first_read_seen.store(true, Ordering::Release);
        let latest = self.latest.try_lock().ok().and_then(|value| value.clone());
        let loss = self.loss.load(Ordering::Acquire);
        let stale = latest.as_ref().is_some_and(|value| is_stale(value.loss, loss, value.at));
        let current = latest.as_deref().filter(|value| !stale && Some(value.revision) != after);
        let loudness = latest.iter()
            .flat_map(|snapshot| &snapshot.loudness)
            .map(|entry| {
                if stale && matches!(entry.reading, LoudnessReading::Measured { .. }) {
                    LoudnessEntry {
                        source_channel: entry.source_channel,
                        reading: LoudnessReading::Unavailable { reason: Unavailable::Stale },
                    }
                } else {
                    entry.clone()
                }
            })
            .collect::<Vec<_>>();
        json!({"run_id":run_id,"config_id":config_id.to_string(),"phase":"capturing",
            "measurement":"provisional_preview", "clock_verified":false,
            "revision":latest.as_ref().map(|value| value.revision.to_string()),
            "snapshot":current,"audio_stale":stale,"dropped_blocks":loss.to_string(),"loudness":loudness})
    }

    pub(super) fn read_live_summary(&self, active: bool) -> Option<Value> {
        if !active || self.finished.load(Ordering::Acquire) {
            return None;
        }
        self.metrics_interested.store(true, Ordering::Release);
        self.metrics_requested.store(true, Ordering::Release);
        if !self.available() {
            return None;
        }
        let summary = self.latest_summary.try_lock().ok()?.clone()?;
        let loss = self.loss.load(Ordering::Acquire);
        (!is_stale(summary.loss, loss, summary.at)).then(|| json!(summary))
    }
}

fn is_stale(published_loss: u64, current_loss: u64, at: Instant) -> bool {
    current_loss == u64::MAX || published_loss != current_loss || at.elapsed() > MAX_AGE
}

struct Shared {
    incoming: Mutex<VecDeque<Weak<View>>>,
    closed: AtomicBool,
    alive: Arc<AtomicBool>,
}

struct SpectralPlan {
    nfft: usize,
    fft: Arc<dyn Fft<f64>>,
    weights: Vec<f64>,
    norm_denom: f64,
    scratch_len: usize,
}

static SPECTRAL_PLANS: [OnceLock<SpectralPlan>; SPECTRAL_POW2_SLOTS] =
    [const { OnceLock::new() }; SPECTRAL_POW2_SLOTS];

fn cached_spectral_plan(nfft: usize) -> Option<&'static SpectralPlan> {
    let slot = pow2_slot(nfft)?;
    Some(SPECTRAL_PLANS[slot].get_or_init(|| {
        let mut planner = FftPlanner::<f64>::new();
        let fft = planner.plan_fft_forward(nfft);
        let scratch_len = fft.get_inplace_scratch_len();
        let weights: Vec<f64> = (0..nfft)
            .map(|i| 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / nfft as f64).cos())
            .collect();
        let sum_w2: f64 = weights.iter().map(|w| w * w).sum();
        SpectralPlan {
            nfft,
            fft,
            weights,
            norm_denom: nfft as f64 * sum_w2,
            scratch_len,
        }
    }))
}

/// The thread owns only preview data and is never joined on the capture path.
pub(super) struct Hub { shared: Arc<Shared> }

impl Hub {
    pub(super) fn start() -> std::io::Result<Self> {
        let mut incoming = VecDeque::new();
        incoming.try_reserve_exact(MAX_RECORDINGS * 2)
            .map_err(|_| std::io::Error::other("cannot allocate preview registrations"))?;
        let shared = Arc::new(Shared { incoming: Mutex::new(incoming),
            closed: AtomicBool::new(false), alive: Arc::new(AtomicBool::new(true)) });
        let worker = Arc::clone(&shared);
        thread::Builder::new().name("develop-live-preview".into()).spawn(move || {
            lower_preview_thread_priority();
            let alive = Arc::clone(&worker.alive);
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(worker)));
            alive.store(false, Ordering::Release);
        })?;
        Ok(Self { shared })
    }

    pub(super) fn register(&self, view: &Arc<View>) {
        if view.packet_storage_ready && view.worker_alive.set(Arc::clone(&self.shared.alive)).is_ok()
            && self.shared.alive.load(Ordering::Acquire) {
            if let Ok(mut incoming) = self.shared.incoming.try_lock() {
                if incoming.len() < MAX_RECORDINGS * 2 {
                    view.registered.store(true, Ordering::Release);
                    incoming.push_back(Arc::downgrade(view));
                }
            }
        }
    }
}

impl Drop for Hub {
    fn drop(&mut self) { self.shared.closed.store(true, Ordering::Release); }
}

struct Slot {
    view: Weak<View>,
    input: Option<Rolling>,
    last_full_request: Option<Instant>,
    last_metrics_request: Option<Instant>,
    next_snapshot: Instant,
    revision: u64,
    loss: u64,
    full_dirty: bool,
    summary_dirty: bool,
    applied_limits_revision: u64,
    cached_limits: Option<Arc<PerChannelLiveLimits>>,
}

impl Slot {
    fn new(view: Weak<View>, now: Instant) -> Self {
        Self {
            view,
            input: None,
            last_full_request: None,
            last_metrics_request: None,
            next_snapshot: now,
            revision: 0,
            loss: 0,
            full_dirty: false,
            summary_dirty: false,
            applied_limits_revision: 0,
            cached_limits: None,
        }
    }

    fn poll(&mut self, view: &View, now: Instant, dsp: &mut DspEngine) {
        #[cfg(test)]
        if let Some(gate) = view.poll_gate.get() {
            gate(PollStep::BeforeSetup);
        }
        let Some(Ok(setup)) = view.setup.get() else { return };
        // Sample startup before consuming the read pulse. A concurrent first
        // read is covered either by startup or by the pulse that renews interest.
        let startup = view.startup_active(now);
        #[cfg(test)]
        if let Some(gate) = view.poll_gate.get() {
            gate(PollStep::BeforeReadPulse);
        }
        let full_preview = update_interest(
            &view.full_requested, &view.full_interested, &mut self.last_full_request, now, startup,
        );
        let metrics = update_interest(
            &view.metrics_requested, &view.metrics_interested, &mut self.last_metrics_request, now, false,
        );
        if !full_preview {
            if let Ok(mut latest) = view.latest.try_lock() { *latest = None; }
            self.full_dirty = false;
            self.applied_limits_revision = 0;
            self.cached_limits = None;
        }
        if !full_preview && !metrics {
            view.discard_packets();
            if let Ok(mut latest) = view.latest_summary.try_lock() { *latest = None; }
            self.input = None;
            self.summary_dirty = false;
            return;
        }
        if self.input.is_none() {
            self.input = Rolling::new(setup);
        }
        let Some(input) = &mut self.input else {
            view.registered.store(false, Ordering::Release);
            return;
        };
        if !full_preview { input.pause_stft(); }
        let loss = view.loss.load(Ordering::Acquire);
        if loss != self.loss || loss == u64::MAX {
            input.reset();
            self.full_dirty = false;
            self.summary_dirty = false;
            self.applied_limits_revision = 0;
            if !view.discard_packets() || loss == u64::MAX { return; }
            self.loss = loss;
        }
        let mut changed = false;
        // A busy window cannot starve the other five windows.
        for _ in 0..PACKET_SLOTS {
            let Some(packet) = view.take_packet() else { break };
            if packet.at.elapsed() > MAX_AGE || !input.push(&packet, full_preview, Some(dsp)) {
                input.reset();
                view.lost();
                view.discard_packets();
                self.full_dirty = false;
                self.summary_dirty = false;
                self.applied_limits_revision = 0;
                return;
            }
            changed = true;
        }
        if input.at.is_some_and(|at| at.elapsed() <= MAX_AGE) {
            changed |= input.refresh_loudness(now);
        }
        let limits_rev = view.limits_revision.load(Ordering::Acquire);
        let limits_changed = full_preview
            && input.end.is_some()
            && limits_rev != self.applied_limits_revision;
        self.full_dirty |= (full_preview && changed) || limits_changed;
        self.summary_dirty |= changed;
        if !(self.full_dirty || self.summary_dirty)
            || now < self.next_snapshot || view.loss.load(Ordering::Acquire) != self.loss
        {
            return;
        }
        self.next_snapshot = now + REFRESH;
        if self.summary_dirty {
            let summary = input.live_summary(self.loss);
            if let Ok(mut latest) = view.latest_summary.try_lock() {
                *latest = summary;
                self.summary_dirty = false;
            }
        }
        if self.full_dirty {
            if let Ok(guard) = view.live_limits.try_lock() {
                self.cached_limits = guard.clone();
                self.applied_limits_revision = limits_rev;
            }
            input.refresh_spectral(self.cached_limits.as_deref());
            let revision = self.revision.saturating_add(1);
            if let Some(snapshot) = input.snapshot(revision, self.loss) {
                if let Ok(mut latest) = view.latest.try_lock() {
                    *latest = Some(Arc::new(snapshot));
                    self.revision = revision;
                    self.full_dirty = false;
                }
            }
        }
    }
}

fn update_interest(
    requested: &AtomicBool,
    interested: &AtomicBool,
    last_request: &mut Option<Instant>,
    now: Instant,
    startup: bool,
) -> bool {
    if requested.swap(false, Ordering::AcqRel) {
        *last_request = Some(now);
    }
    if last_request.is_some_and(|last| now.duration_since(last) <= INTEREST) {
        interested.store(true, Ordering::Release);
    } else if !startup {
        interested.store(false, Ordering::Release);
        // Don't erase a read that arrived between the first swap and expiry.
        if requested.swap(false, Ordering::AcqRel) {
            *last_request = Some(now);
            interested.store(true, Ordering::Release);
        }
    }
    interested.load(Ordering::Acquire) || startup
}

fn run(shared: Arc<Shared>) {
    let mut slots: Vec<Slot> = Vec::new();
    let mut dsp = DspEngine::new();
    while !shared.closed.load(Ordering::Acquire) {
        slots.retain(|slot| slot.view.upgrade().is_some_and(|view| !view.finished.load(Ordering::Acquire)));
        for _ in 0..MAX_RECORDINGS * 2 {
            let Some(view) = shared.incoming.try_lock().ok().and_then(|mut incoming| incoming.pop_front()) else { break };
            if slots.len() >= MAX_RECORDINGS {
                if let Some(view) = view.upgrade() { view.registered.store(false, Ordering::Release); }
                continue;
            }
            slots.push(Slot::new(view, Instant::now()));
        }
        for slot in &mut slots {
            let Some(view) = slot.view.upgrade() else { continue };
            slot.poll(&view, Instant::now(), &mut dsp);
        }
        thread::sleep(IDLE);
    }
}

fn bin_groups(len: usize, limit: usize) -> Vec<Range<usize>> {
    let count = len.min(limit);
    (0..count).map(|index| index * len / count..(index + 1) * len / count).collect()
}

struct LiveStft {
    rate: u32,
    nfft: usize,
    hop: usize,
    gain_pa_per_unit: f64,
    color_scale_db: Option<[f64; 2]>,
    pending: Vec<f64>,
    cursor_frame: u64,
    freq_groups: Vec<Range<usize>>,
    frequencies_hz: Vec<f64>,
    times_sec: Vec<f64>,
    columns: Vec<Vec<f64>>,
    time_stride: usize,
    stride_count: usize,
    stride_acc_time: f64,
    stride_acc_col: Vec<f64>,
    window: Option<StftWindow>,
    levels_scratch: Vec<f64>,
}

impl LiveStft {
    fn new(rate: u32, setup: StftSetup) -> Option<Self> {
        let hop = (setup.nfft - (setup.nfft as f64 * setup.overlap) as usize).max(1);
        let mut times_sec = Vec::new();
        times_sec.try_reserve_exact(MAX_STFT_TIMES).ok()?;
        let mut columns = Vec::new();
        columns.try_reserve_exact(MAX_STFT_TIMES).ok()?;
        Some(Self {
            rate,
            nfft: setup.nfft,
            hop,
            gain_pa_per_unit: setup.gain_pa_per_unit,
            color_scale_db: setup.color_scale_db,
            pending: Vec::new(),
            cursor_frame: 0,
            freq_groups: Vec::new(),
            frequencies_hz: Vec::new(),
            times_sec,
            columns,
            time_stride: 1,
            stride_count: 0,
            stride_acc_time: 0.0,
            stride_acc_col: Vec::new(),
            window: None,
            levels_scratch: Vec::new(),
        })
    }

    fn reset(&mut self) {
        self.pending.clear();
        self.cursor_frame = 0;
        self.times_sec.clear();
        self.columns.clear();
        self.time_stride = 1;
        self.stride_count = 0;
        self.stride_acc_time = 0.0;
        self.stride_acc_col.clear();
    }

    fn trim_pending(&mut self) {
        if self.pending.len() > MAX_STFT_PENDING {
            let drop_frames = self.pending.len() - self.nfft;
            self.pending.drain(..drop_frames);
            self.cursor_frame += drop_frames as u64;
        }
    }

    fn push_column(&mut self, time_sec: f64, col: Vec<f64>) {
        if self.columns.len() >= MAX_STFT_TIMES {
            let pairs = self.columns.len() / 2;
            let mut compressed_times = Vec::with_capacity(pairs);
            let mut compressed_cols = Vec::with_capacity(pairs);
            for i in 0..pairs {
                compressed_times.push(self.times_sec[i * 2]);
                let merged = self.columns[i * 2]
                    .iter()
                    .zip(&self.columns[i * 2 + 1])
                    .map(|(&a, &b)| a.max(b))
                    .collect();
                compressed_cols.push(merged);
            }
            self.times_sec = compressed_times;
            self.columns = compressed_cols;
            self.time_stride = self.time_stride.saturating_mul(2);
        }
        if self.time_stride <= 1 {
            self.times_sec.push(time_sec);
            self.columns.push(col);
            return;
        }
        if self.stride_count == 0 {
            self.stride_acc_time = time_sec;
            self.stride_acc_col = col;
        } else {
            for (acc, value) in self.stride_acc_col.iter_mut().zip(&col) {
                *acc = acc.max(*value);
            }
        }
        self.stride_count += 1;
        if self.stride_count >= self.time_stride {
            self.stride_count = 0;
            self.times_sec.push(self.stride_acc_time);
            self.columns.push(std::mem::take(&mut self.stride_acc_col));
        }
    }

    fn flush(&mut self, dsp: &mut DspEngine) {
        self.trim_pending();
        if self.pending.len() < self.nfft || self.pending.iter().any(|value| !value.is_finite()) {
            return;
        }
        let mut window = self.window.take().unwrap_or_else(|| dsp.stft_window(self.nfft));
        let bins = self.nfft / 2 + 1;
        let rate = f64::from(self.rate);
        if self.freq_groups.is_empty() {
            self.freq_groups = bin_groups(bins, MAX_STFT_FREQS);
            let nfft_f = self.nfft as f64;
            self.frequencies_hz = self
                .freq_groups
                .iter()
                .map(|group| group.start as f64 * rate / nfft_f)
                .collect();
        }
        let origin_sec = self.cursor_frame as f64 / rate;
        let half_win = self.nfft as f64 / 2.0;
        let mut start = 0usize;
        let mut time_count = 0usize;
        while start + self.nfft <= self.pending.len() {
            window.levels_into(&self.pending[start..start + self.nfft], &mut self.levels_scratch);
            let mut col = Vec::with_capacity(self.freq_groups.len());
            for group in &self.freq_groups {
                let peak = self.levels_scratch[group.clone()]
                    .iter()
                    .copied()
                    .filter(|value| value.is_finite())
                    .fold(f64::NEG_INFINITY, f64::max);
                col.push(if peak.is_finite() { peak.max(-140.0) } else { -140.0 });
            }
            self.push_column(origin_sec + (start as f64 + half_win) / rate, col);
            time_count += 1;
            let Some(next) = start.checked_add(self.hop) else {
                break;
            };
            start = next;
        }
        self.window = Some(window);
        let consumed = time_count.saturating_mul(self.hop).min(self.pending.len());
        self.pending.drain(..consumed);
        self.cursor_frame += consumed as u64;
    }

    fn snapshot_value(&self) -> Option<LiveStftSnapshot> {
        if self.times_sec.is_empty() || self.frequencies_hz.is_empty() {
            return None;
        }
        let freq_count = self.frequencies_hz.len();
        let time_count = self.times_sec.len();
        let mut levels_db = vec![Vec::with_capacity(time_count); freq_count];
        for col in &self.columns {
            for (freq_idx, value) in col.iter().enumerate() {
                if let Some(row) = levels_db.get_mut(freq_idx) {
                    row.push(*value);
                }
            }
        }
        Some(LiveStftSnapshot {
            times_sec: self.times_sec.clone(),
            frequencies_hz: self.frequencies_hz.clone(),
            levels_db,
            color_scale_db: self.color_scale_db,
        })
    }
}

#[derive(Clone, Copy)]
enum TraceCombine {
    Max,
    Mean,
}

struct DecimatedScalarTrace {
    combine: TraceCombine,
    times_sec: Vec<f64>,
    values: Vec<f64>,
    stride: usize,
    stride_count: usize,
    acc_time: f64,
    acc_value: f64,
}

impl DecimatedScalarTrace {
    fn new(combine: TraceCombine) -> Option<Self> {
        let mut times_sec = Vec::new();
        times_sec.try_reserve_exact(MAX_TRACE_POINTS).ok()?;
        let mut values = Vec::new();
        values.try_reserve_exact(MAX_TRACE_POINTS).ok()?;
        Some(Self {
            combine,
            times_sec,
            values,
            stride: 1,
            stride_count: 0,
            acc_time: 0.0,
            acc_value: 0.0,
        })
    }

    fn reset(&mut self) {
        self.times_sec.clear();
        self.values.clear();
        self.stride = 1;
        self.stride_count = 0;
        self.acc_time = 0.0;
        self.acc_value = 0.0;
    }

    fn merge(combine: TraceCombine, a: f64, b: f64, count_so_far: usize) -> f64 {
        match combine {
            TraceCombine::Max => a.max(b),
            TraceCombine::Mean => a + (b - a) / (count_so_far as f64 + 1.0),
        }
    }

    fn push(&mut self, time_sec: f64, value: f64) {
        if !time_sec.is_finite() || !value.is_finite() {
            return;
        }
        if self.stride_count == 0 {
            self.acc_time = time_sec;
            self.acc_value = value;
        } else {
            self.acc_time = time_sec;
            self.acc_value = Self::merge(self.combine, self.acc_value, value, self.stride_count);
        }
        self.stride_count += 1;
        if self.stride_count < self.stride {
            return;
        }
        self.stride_count = 0;
        if self.times_sec.len() >= MAX_TRACE_POINTS {
            let pairs = self.times_sec.len() / 2;
            for i in 0..pairs {
                self.times_sec[i] = self.times_sec[i * 2 + 1];
                let a = self.values[i * 2];
                let b = self.values[i * 2 + 1];
                self.values[i] = match self.combine {
                    TraceCombine::Max => a.max(b),
                    TraceCombine::Mean => 0.5 * (a + b),
                };
            }
            self.times_sec.truncate(pairs);
            self.values.truncate(pairs);
            self.stride = self.stride.saturating_mul(2);
        }
        self.times_sec.push(self.acc_time);
        self.values.push(self.acc_value);
    }
}

fn merge_opt_hz(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(0.5 * (x + y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

struct DecimatedVibrationTrace {
    times_sec: Vec<f64>,
    rms_values: Vec<f64>,
    peak_values: Vec<f64>,
    fundamental_hz: Vec<Option<f64>>,
    dominant_hz: Vec<Option<f64>>,
    stride: usize,
    stride_count: usize,
    acc_time: f64,
    acc_rms_sq_sum: f64,
    acc_peak: f64,
    acc_fund_sum: f64,
    acc_fund_count: usize,
    acc_dom_sum: f64,
    acc_dom_count: usize,
}

impl DecimatedVibrationTrace {
    fn new() -> Option<Self> {
        let mut times_sec = Vec::new();
        times_sec.try_reserve_exact(MAX_TRACE_POINTS).ok()?;
        let mut rms_values = Vec::new();
        rms_values.try_reserve_exact(MAX_TRACE_POINTS).ok()?;
        let mut peak_values = Vec::new();
        peak_values.try_reserve_exact(MAX_TRACE_POINTS).ok()?;
        let mut fundamental_hz = Vec::new();
        fundamental_hz.try_reserve_exact(MAX_TRACE_POINTS).ok()?;
        let mut dominant_hz = Vec::new();
        dominant_hz.try_reserve_exact(MAX_TRACE_POINTS).ok()?;
        Some(Self {
            times_sec,
            rms_values,
            peak_values,
            fundamental_hz,
            dominant_hz,
            stride: 1,
            stride_count: 0,
            acc_time: 0.0,
            acc_rms_sq_sum: 0.0,
            acc_peak: 0.0,
            acc_fund_sum: 0.0,
            acc_fund_count: 0,
            acc_dom_sum: 0.0,
            acc_dom_count: 0,
        })
    }

    fn reset(&mut self) {
        self.times_sec.clear();
        self.rms_values.clear();
        self.peak_values.clear();
        self.fundamental_hz.clear();
        self.dominant_hz.clear();
        self.stride = 1;
        self.stride_count = 0;
        self.acc_time = 0.0;
        self.acc_rms_sq_sum = 0.0;
        self.acc_peak = 0.0;
        self.acc_fund_sum = 0.0;
        self.acc_fund_count = 0;
        self.acc_dom_sum = 0.0;
        self.acc_dom_count = 0;
    }

    fn push(&mut self, time_sec: f64, rms: f64, peak: f64, fund: Option<f64>, dom: Option<f64>) {
        if !time_sec.is_finite() || !rms.is_finite() || !peak.is_finite() {
            return;
        }
        if self.stride_count == 0 {
            self.acc_time = time_sec;
            self.acc_rms_sq_sum = rms * rms;
            self.acc_peak = peak;
            self.acc_fund_sum = 0.0;
            self.acc_fund_count = 0;
            self.acc_dom_sum = 0.0;
            self.acc_dom_count = 0;
        } else {
            self.acc_time = time_sec;
            self.acc_rms_sq_sum += rms * rms;
            self.acc_peak = self.acc_peak.max(peak);
        }
        if let Some(f) = fund.filter(|v| v.is_finite() && *v > 0.0) {
            self.acc_fund_sum += f;
            self.acc_fund_count += 1;
        }
        if let Some(d) = dom.filter(|v| v.is_finite() && *v > 0.0) {
            self.acc_dom_sum += d;
            self.acc_dom_count += 1;
        }
        self.stride_count += 1;
        if self.stride_count < self.stride {
            return;
        }
        let n = self.stride_count as f64;
        let merged_rms = (self.acc_rms_sq_sum / n).sqrt();
        let merged_peak = self.acc_peak;
        let merged_fund = (self.acc_fund_count > 0).then(|| self.acc_fund_sum / self.acc_fund_count as f64);
        let merged_dom = (self.acc_dom_count > 0).then(|| self.acc_dom_sum / self.acc_dom_count as f64);
        self.stride_count = 0;

        if self.times_sec.len() >= MAX_TRACE_POINTS {
            let pairs = self.times_sec.len() / 2;
            for i in 0..pairs {
                self.times_sec[i] = self.times_sec[i * 2 + 1];
                let r0 = self.rms_values[i * 2];
                let r1 = self.rms_values[i * 2 + 1];
                self.rms_values[i] = (0.5 * (r0 * r0 + r1 * r1)).sqrt();
                self.peak_values[i] = self.peak_values[i * 2].max(self.peak_values[i * 2 + 1]);
                self.fundamental_hz[i] = merge_opt_hz(self.fundamental_hz[i * 2], self.fundamental_hz[i * 2 + 1]);
                self.dominant_hz[i] = merge_opt_hz(self.dominant_hz[i * 2], self.dominant_hz[i * 2 + 1]);
            }
            self.times_sec.truncate(pairs);
            self.rms_values.truncate(pairs);
            self.peak_values.truncate(pairs);
            self.fundamental_hz.truncate(pairs);
            self.dominant_hz.truncate(pairs);
            self.stride = self.stride.saturating_mul(2);
        }
        self.times_sec.push(self.acc_time);
        self.rms_values.push(merged_rms);
        self.peak_values.push(merged_peak);
        self.fundamental_hz.push(merged_fund);
        self.dominant_hz.push(merged_dom);
    }

    fn snapshot_value(&self) -> Option<LiveVibrationSnapshot> {
        (!self.times_sec.is_empty()).then(|| LiveVibrationSnapshot {
            times_sec: self.times_sec.clone(),
            rms_values: self.rms_values.clone(),
            peak_values: self.peak_values.clone(),
            fundamental_hz: self.fundamental_hz.clone(),
            dominant_hz: self.dominant_hz.clone(),
        })
    }
}

fn hann_interpolated_hz(magnitudes: &[f64], k: usize, nyquist_bin: usize, df: f64) -> f64 {
    if k > 0 && k < nyquist_bin {
        let m_prev = magnitudes[k - 1];
        let m_curr = magnitudes[k];
        let m_next = magnitudes[k + 1];
        let denom = m_prev + 2.0 * m_curr + m_next;
        let delta = if denom > 0.0 {
            (2.0 * (m_next - m_prev) / denom).clamp(-0.5, 0.5)
        } else {
            0.0
        };
        ((k as f64 + delta) * df).max(df)
    } else {
        (k as f64 * df).max(df)
    }
}

fn estimate_vibration_frequencies(
    powers: &[f64],
    magnitudes: &[f64],
    rate: u32,
    nfft: usize,
) -> (Option<f64>, Option<f64>) {
    let nyquist_bin = nfft / 2;
    if nyquist_bin < 4 || powers.len() <= nyquist_bin || magnitudes.len() <= nyquist_bin {
        return (None, None);
    }
    let df = f64::from(rate) / nfft as f64;
    if !df.is_finite() || df <= 0.0 {
        return (None, None);
    }
    let k_min = ((10.0 / df).ceil() as usize).clamp(2, nyquist_bin);
    let mut k_dom = k_min;
    let mut p_dom = 0.0f64;
    let mut total_ac = 0.0f64;
    for k in k_min..=nyquist_bin {
        let p = powers[k];
        if p.is_finite() && p > 0.0 {
            total_ac += p;
            if p > p_dom {
                p_dom = p;
                k_dom = k;
            }
        }
    }
    if total_ac <= 1e-24 || p_dom <= 1e-24 {
        return (None, None);
    }
    let dominant = hann_interpolated_hz(magnitudes, k_dom, nyquist_bin, df);
    let mut fundamental = dominant;
    for div in (2usize..=8).rev() {
        let cand_hz = dominant / div as f64;
        if cand_hz < 20.0 {
            continue;
        }
        let k_center = (cand_hz / df).round() as usize;
        let lo = k_center.saturating_sub(2).max(k_min);
        let hi = (k_center + 2).min(nyquist_bin);
        if lo > hi {
            continue;
        }
        let mut k_sub = lo;
        let mut p_sub = 0.0f64;
        for k in lo..=hi {
            if powers[k] > p_sub {
                p_sub = powers[k];
                k_sub = k;
            }
        }
        let left_ref = powers[k_sub.saturating_sub(2).max(1)];
        let right_ref = powers[(k_sub + 2).min(nyquist_bin)];
        if p_sub >= p_dom * 0.05 && p_sub > left_ref * 1.5 && p_sub > right_ref * 1.5 {
            fundamental = hann_interpolated_hz(magnitudes, k_sub, nyquist_bin, df);
            break;
        }
    }
    (Some(fundamental), Some(dominant))
}

struct Lane {
    source: u16,
    spl: Option<Result<Monitor, Unavailable>>,
    loudness: Option<Result<LoudnessMonitor, Unavailable>>,
    stft: LiveStft,
    spectral_power_scale: f64,
    vib_gain: f64,
    spl_trace: Option<DecimatedScalarTrace>,
    loudness_trace: Option<DecimatedScalarTrace>,
    vibration_trace: DecimatedVibrationTrace,
    vib_acc_sq_sum: f64,
    vib_acc_peak: f64,
    vib_acc_frames: u64,
    latest_spectrum_nfft: Option<usize>,
    latest_spectrum: Option<LiveSpectrumSnapshot>,
    latest_octave: Option<LiveOctaveSnapshot>,
}

struct Monitor { weighting: &'static str, detector: LiveSpl }

struct LoudnessMonitor {
    config: LoudnessSetup,
    value: Result<f64, Unavailable>,
}

struct LoudnessWindow {
    meter: LiveLoudness,
    scratch: Vec<f32>,
}

impl LoudnessWindow {
    fn new(rate: u32, frames: usize) -> Option<Self> {
        let mut scratch = Vec::new();
        scratch.try_reserve_exact(frames).ok()?;
        scratch.resize(frames, 0.0);
        Some(Self { meter: LiveLoudness::new(rate).ok()?, scratch })
    }
}

impl Lane {
    fn spl_reading(&self, end: u64) -> Option<Spl> {
        Some(match self.spl.as_ref()? {
            Err(reason) => Spl::Unavailable { reason: *reason },
            Ok(monitor) => match monitor.detector.level_db() {
                Some(level_db) => Spl::Measured { weighting: monitor.weighting, level_db, end_frame: end.to_string() },
                None => Spl::Unavailable {
                    reason: if monitor.detector.has_observation() { Unavailable::NoSignal } else { Unavailable::AwaitingSamples },
                },
            },
        })
    }

    fn loudness_reading(&self, end: Option<u64>) -> Option<LoudnessReading> {
        let reading = match self.loudness.as_ref()? {
            Err(reason) => LoudnessReading::Unavailable { reason: *reason },
            Ok(monitor) => match monitor.value {
                Err(reason) => LoudnessReading::Unavailable { reason },
                Ok(value) => LoudnessReading::Measured {
                    unit: monitor.config.unit.as_str(), value, end_frame: end?.to_string(),
                },
            },
        };
        Some(reading)
    }

    fn spl_trace_snapshot(&self) -> Option<LiveSplTraceSnapshot> {
        let Ok(monitor) = self.spl.as_ref()? else { return None };
        let trace = self.spl_trace.as_ref().filter(|t| !t.times_sec.is_empty())?;
        Some(LiveSplTraceSnapshot {
            times_sec: trace.times_sec.clone(),
            levels_db: trace.values.clone(),
            weighting: monitor.weighting,
        })
    }

    fn loudness_trace_snapshot(&self) -> Option<LiveLoudnessTraceSnapshot> {
        let Ok(monitor) = self.loudness.as_ref()? else { return None };
        let trace = self.loudness_trace.as_ref().filter(|t| !t.times_sec.is_empty())?;
        Some(LiveLoudnessTraceSnapshot {
            times_sec: trace.times_sec.clone(),
            values: trace.values.clone(),
            unit: monitor.config.unit.as_str(),
        })
    }

    fn reset_full_preview(&mut self) {
        self.stft.reset();
        self.vibration_trace.reset();
        self.vib_acc_sq_sum = 0.0;
        self.vib_acc_peak = 0.0;
        self.vib_acc_frames = 0;
        self.latest_spectrum_nfft = None;
        self.latest_spectrum = None;
        self.latest_octave = None;
    }
}

struct SpectralWorkspace {
    max_nfft: usize,
    buffer: Vec<Complex<f64>>,
    scratch: Vec<Complex<f64>>,
    powers: Vec<f64>,
    magnitudes: Vec<f64>,
}

impl SpectralWorkspace {
    fn new(sample_rate: u32) -> Option<Self> {
        let max_nfft = spectral_max_nfft(sample_rate);
        let max_slot = pow2_slot(max_nfft)?;
        let mut max_scratch = 0usize;
        for slot in 0..=max_slot {
            let plan = cached_spectral_plan(MIN_SPECTRAL_NFFT << slot)?;
            max_scratch = max_scratch.max(plan.scratch_len);
        }
        let bins = max_nfft / 2 + 1;
        let mut buffer = Vec::new();
        buffer.try_reserve_exact(max_nfft).ok()?;
        buffer.resize(max_nfft, Complex::new(0.0, 0.0));
        let mut scratch = Vec::new();
        scratch.try_reserve_exact(max_scratch).ok()?;
        scratch.resize(max_scratch, Complex::new(0.0, 0.0));
        let mut powers = Vec::new();
        powers.try_reserve_exact(bins).ok()?;
        powers.resize(bins, 0.0);
        let mut magnitudes = Vec::new();
        magnitudes.try_reserve_exact(bins).ok()?;
        magnitudes.resize(bins, 0.0);
        Some(Self {
            max_nfft,
            buffer,
            scratch,
            powers,
            magnitudes,
        })
    }
}

struct Rolling {
    rate: u32,
    generation: u64,
    start: u64,
    lanes: Vec<Lane>,
    samples: VecDeque<f32>,
    capacity_frames: usize,
    wave_capacity: usize,
    spl_step_frames: u64,
    spectral: SpectralWorkspace,
    spectral_end_frame: Option<u64>,
    loudness: Option<LoudnessWindow>,
    loudness_end_frame: Option<u64>,
    next_loudness_at: Option<Instant>,
    stft_active: bool,
    end: Option<u64>,
    at: Option<Instant>,
}

impl Rolling {
    fn new(setup: &Setup) -> Option<Self> {
        let wave_capacity = (setup.sample_rate as usize / 2).clamp(1, MAX_WAVE_FRAMES);
        let loudness_frames = loudness_window_frames(setup.sample_rate);
        let spectral = SpectralWorkspace::new(setup.sample_rate)?;
        let capacity_frames = wave_capacity
            .max(loudness_frames.unwrap_or(0))
            .max(spectral.max_nfft);
        let spl_step_frames = u64::from(setup.sample_rate.div_ceil(20).max(1));
        let loudness = loudness_frames
            .filter(|_| setup.lanes.iter().any(|lane| matches!(lane.loudness, Some(Ok(_)))))
            .and_then(|frames| LoudnessWindow::new(setup.sample_rate, frames));
        let mut samples = VecDeque::new();
        samples.try_reserve_exact(capacity_frames.checked_mul(setup.lanes.len())?).ok()?;
        let mut lanes = Vec::new();
        lanes.try_reserve_exact(setup.lanes.len()).ok()?;
        for lane in &setup.lanes {
            let spl = lane.spl.map(|spl| spl.and_then(|config| {
                LiveSpl::new(setup.sample_rate, config.weighting, config.time_constant, config.gain_pa_per_unit)
                    .map(|detector| Monitor { weighting:config.weighting, detector })
                    .map_err(|_| Unavailable::InvalidSettings)
            }));
            let spl_trace = match &spl {
                Some(Ok(_)) => Some(DecimatedScalarTrace::new(TraceCombine::Max)?),
                _ => None,
            };
            let loudness_monitor = lane.loudness.map(|settings| settings.and_then(|config| {
                loudness.as_ref().ok_or(Unavailable::CalculationFailed)?;
                Ok(LoudnessMonitor { config, value: Err(Unavailable::AwaitingSamples) })
            }));
            let loudness_trace = match &loudness_monitor {
                Some(Ok(_)) => Some(DecimatedScalarTrace::new(TraceCombine::Mean)?),
                _ => None,
            };
            let stft = LiveStft::new(setup.sample_rate, lane.stft)?;
            let vibration_trace = DecimatedVibrationTrace::new()?;
            lanes.push(Lane {
                source: lane.source,
                spl,
                loudness: loudness_monitor,
                stft,
                spectral_power_scale: lane.spectral_power_scale,
                vib_gain: lane.vib_gain,
                spl_trace,
                loudness_trace,
                vibration_trace,
                vib_acc_sq_sum: 0.0,
                vib_acc_peak: 0.0,
                vib_acc_frames: 0,
                latest_spectrum_nfft: None,
                latest_spectrum: None,
                latest_octave: None,
            });
        }
        Some(Self {
            rate: setup.sample_rate,
            generation: setup.generation,
            start: setup.start,
            lanes,
            samples,
            capacity_frames,
            wave_capacity,
            spl_step_frames,
            spectral,
            spectral_end_frame: None,
            loudness,
            loudness_end_frame: None,
            next_loudness_at: None,
            stft_active: false,
            end: None,
            at: Option::None,
        })
    }

    fn pause_stft(&mut self) {
        if self.stft_active {
            for lane in &mut self.lanes {
                lane.reset_full_preview();
            }
            self.spectral_end_frame = None;
            self.stft_active = false;
        }
    }

    fn reset(&mut self) {
        self.samples.clear();
        self.end = None;
        self.at = None;
        self.spectral_end_frame = None;
        self.loudness_end_frame = None;
        self.next_loudness_at = None;
        self.pause_stft();
        for lane in &mut self.lanes {
            lane.reset_full_preview();
            if let Some(Ok(monitor)) = &mut lane.spl { monitor.detector.reset(); }
            if let Some(trace) = &mut lane.spl_trace { trace.reset(); }
            if let Some(Ok(monitor)) = &mut lane.loudness { monitor.value = Err(Unavailable::AwaitingSamples); }
            if let Some(trace) = &mut lane.loudness_trace { trace.reset(); }
        }
    }

    fn push(&mut self, packet: &Packet, full_preview: bool, dsp: Option<&mut DspEngine>) -> bool {
        let Some(frames) = usize::try_from(packet.frames).ok().filter(|frames| *frames > 0) else { return false };
        let Some(end) = packet.start.checked_add(packet.frames) else { return false };
        if packet.start < self.start || frames.checked_mul(self.lanes.len()) != Some(packet.samples.len())
            || packet.samples.iter().any(|sample| !sample.is_finite())
        { return false; }
        if self.end != Some(packet.start) { self.reset(); }
        let dsp = dsp.filter(|_| full_preview);
        if dsp.is_none() {
            self.pause_stft();
        } else if !self.stft_active {
            // No STFT samples were retained while the full preview was idle.
            // Start the next window on the original capture time axis.
            for lane in &mut self.lanes {
                lane.reset_full_preview();
                lane.stft.cursor_frame = packet.start - self.start;
            }
            self.spectral_end_frame = None;
            self.stft_active = true;
        }
        let rate_f = f64::from(self.rate);
        let spl_step = self.spl_step_frames;
        for (frame_offset, frame) in packet.samples.chunks_exact(self.lanes.len()).enumerate() {
            let rel_end = packet.start - self.start + frame_offset as u64 + 1;
            let emit_spl_tick = rel_end % spl_step == 0;
            for (column, lane) in self.lanes.iter_mut().enumerate() {
                let raw = frame[column];
                if let Some(Ok(monitor)) = &mut lane.spl {
                    monitor.detector.push(raw);
                    if emit_spl_tick && monitor.detector.has_observation() {
                        if let Some(trace) = &mut lane.spl_trace {
                            let level_db = monitor
                                .detector
                                .level_db()
                                .unwrap_or(DISPLAY_FLOOR_DB)
                                .max(DISPLAY_FLOOR_DB);
                            trace.push(rel_end as f64 / rate_f, level_db);
                        }
                    }
                }
                if self.stft_active {
                    let scaled = f64::from(raw) * lane.stft.gain_pa_per_unit;
                    lane.stft.pending.push(scaled);
                    let vib_val = f64::from(raw) * lane.vib_gain;
                    lane.vib_acc_sq_sum += vib_val * vib_val;
                    lane.vib_acc_peak = lane.vib_acc_peak.max(vib_val.abs());
                    lane.vib_acc_frames += 1;
                }
            }
        }
        if let Some(dsp) = dsp {
            for lane in &mut self.lanes {
                lane.stft.flush(dsp);
            }
        }
        let retained = frames.min(self.capacity_frames);
        let remove = (self.samples.len() / self.lanes.len() + retained).saturating_sub(self.capacity_frames);
        self.samples.drain(..remove * self.lanes.len());
        self.samples.extend(&packet.samples[(frames - retained) * self.lanes.len()..]);
        self.end = Some(end);
        self.at = Some(packet.at);
        true
    }

    fn refresh_loudness(&mut self, now: Instant) -> bool {
        let Some(end) = self.end else { return false };
        if self.loudness_end_frame == Some(end)
            || self.next_loudness_at.is_some_and(|due| now < due)
        {
            return false;
        }
        let Some(window) = &mut self.loudness else { return false };
        let columns = self.lanes.len();
        let Some(tail) = self.samples.len().checked_sub(window.scratch.len() * columns) else { return false };
        let time_sec = (end - self.start) as f64 / f64::from(self.rate);
        // Reuse the same contiguous native-rate window for each interleaved lane.
        for (column, lane) in self.lanes.iter_mut().enumerate() {
            let Some(Ok(monitor)) = &mut lane.loudness else { continue };
            let source = self.samples.range(tail + column..).step_by(columns);
            for (sample, &input) in window.scratch.iter_mut().zip(source) { *sample = input; }
            monitor.value = window.meter
                .measure(&window.scratch, monitor.config.gain_pa_per_unit)
                .ok()
                .and_then(|sone| monitor.config.unit.from_sone(sone))
                .ok_or(Unavailable::CalculationFailed);
            if let (Ok(val), Some(trace)) = (monitor.value, &mut lane.loudness_trace) {
                trace.push(time_sec, val);
            }
        }
        self.loudness_end_frame = Some(end);
        self.next_loudness_at = Some(now + LOUDNESS_REFRESH);
        true
    }

    fn refresh_spectral(&mut self, live_limits: Option<&PerChannelLiveLimits>) {
        if !self.stft_active {
            return;
        }
        let Some(end) = self.end else { return };
        let columns = self.lanes.len();
        if columns == 0 {
            return;
        }
        let available_frames = self.samples.len() / columns;
        let new_frames_arrived = self.spectral_end_frame != Some(end);
        if !new_frames_arrived {
            // Only live limits changed: update limit overlays on already computed spectra without advancing traces.
            for lane in &mut self.lanes {
                let lane_limits = live_limits.and_then(|all| all.by_source.get(&lane.source));
                if let (Some(spec), Some(nfft)) = (&mut lane.latest_spectrum, lane.latest_spectrum_nfft) {
                    if let Some((bounds, true)) = pow2_slot(nfft)
                        .and_then(|slot| lane_limits.map(|l| &l.spectrum_by_pow2[slot]))
                        .map(|b| {
                            let ok_lo = b.lower.as_ref().is_none_or(|v| v.len() == spec.frequencies_hz.len());
                            let ok_hi = b.upper.as_ref().is_none_or(|v| v.len() == spec.frequencies_hz.len());
                            (b, ok_lo && ok_hi)
                        })
                    {
                        spec.lower_limits_db = bounds.lower.clone();
                        spec.upper_limits_db = bounds.upper.clone();
                    } else {
                        spec.lower_limits_db = None;
                        spec.upper_limits_db = None;
                    }
                }
                if let Some(oct) = &mut lane.latest_octave {
                    if let Some(bounds) = lane_limits
                        .map(|l| &l.octave)
                        .filter(|b| {
                            b.lower.as_ref().is_none_or(|v| v.len() == oct.frequencies_hz.len())
                                && b.upper.as_ref().is_none_or(|v| v.len() == oct.frequencies_hz.len())
                        })
                    {
                        oct.lower_limits_db = bounds.lower.clone();
                        oct.upper_limits_db = bounds.upper.clone();
                    } else {
                        oct.lower_limits_db = None;
                        oct.upper_limits_db = None;
                    }
                }
            }
            return;
        }

        let time_sec = (end - self.start) as f64 / f64::from(self.rate);
        let nfft_opt = active_spectral_nfft(available_frames, self.spectral.max_nfft);
        let plan_opt = nfft_opt.and_then(cached_spectral_plan);
        let spec_layout = plan_opt.map(|p| spectrum_buckets(self.rate, p.nfft));
        let oct_layout = plan_opt.map(|p| octave_bands(self.rate, p.nfft));

        for (column, lane) in self.lanes.iter_mut().enumerate() {
            let lane_limits = live_limits.and_then(|all| all.by_source.get(&lane.source));
            let mut vib_freqs = (None, None);

            if let (Some(plan), Some((spec_freqs, spec_ranges)), Some((oct_freqs, oct_ranges))) =
                (plan_opt, &spec_layout, &oct_layout)
            {
                let nfft = plan.nfft;
                let tail_start = (available_frames - nfft) * columns + column;
                let buf = &mut self.spectral.buffer[..nfft];
                for ((slot, &sample), &w) in buf
                    .iter_mut()
                    .zip(self.samples.range(tail_start..).step_by(columns))
                    .zip(&plan.weights)
                {
                    *slot = Complex::new(f64::from(sample) * w, 0.0);
                }
                plan.fft
                    .process_with_scratch(buf, &mut self.spectral.scratch[..plan.scratch_len]);

                let bins = nfft / 2 + 1;
                let denom = plan.norm_denom;
                let scale = lane.spectral_power_scale;
                for (k, bin) in buf[..bins].iter().enumerate() {
                    let norm_sq = bin.norm_sqr();
                    let mult = if k == 0 || k == nfft / 2 { 1.0 } else { 2.0 };
                    let p = mult * norm_sq / denom * scale;
                    self.spectral.powers[k] = if p.is_finite() && p > 0.0 { p } else { 0.0 };
                    self.spectral.magnitudes[k] = norm_sq.sqrt();
                }

                if !spec_freqs.is_empty() {
                    let levels_db: Vec<f64> = spec_ranges
                        .iter()
                        .map(|r| power_to_db_clamped(self.spectral.powers[r.clone()].iter().sum()))
                        .collect();
                    let (lower_limits_db, upper_limits_db) = pow2_slot(nfft)
                        .and_then(|slot| lane_limits.map(|l| &l.spectrum_by_pow2[slot]))
                        .filter(|b| {
                            b.lower.as_ref().is_none_or(|v| v.len() == spec_freqs.len())
                                && b.upper.as_ref().is_none_or(|v| v.len() == spec_freqs.len())
                        })
                        .map(|b| (b.lower.clone(), b.upper.clone()))
                        .unwrap_or((None, None));
                    lane.latest_spectrum_nfft = Some(nfft);
                    lane.latest_spectrum = Some(LiveSpectrumSnapshot {
                        frequencies_hz: spec_freqs.clone(),
                        levels_db,
                        lower_limits_db,
                        upper_limits_db,
                    });
                }

                if !oct_freqs.is_empty() {
                    let levels_db: Vec<Option<f64>> = oct_ranges
                        .iter()
                        .map(|r| {
                            (!r.is_empty()).then(|| {
                                power_to_db_clamped(self.spectral.powers[r.clone()].iter().sum())
                            })
                        })
                        .collect();
                    let (lower_limits_db, upper_limits_db) = lane_limits
                        .map(|l| &l.octave)
                        .filter(|b| {
                            b.lower.as_ref().is_none_or(|v| v.len() == oct_freqs.len())
                                && b.upper.as_ref().is_none_or(|v| v.len() == oct_freqs.len())
                        })
                        .map(|b| (b.lower.clone(), b.upper.clone()))
                        .unwrap_or((None, None));
                    lane.latest_octave = Some(LiveOctaveSnapshot {
                        frequencies_hz: oct_freqs.clone(),
                        levels_db,
                        lower_limits_db,
                        upper_limits_db,
                    });
                }

                vib_freqs = estimate_vibration_frequencies(
                    &self.spectral.powers[..bins],
                    &self.spectral.magnitudes[..bins],
                    self.rate,
                    nfft,
                );
            }

            if lane.vib_acc_frames > 0 {
                let rms = (lane.vib_acc_sq_sum / lane.vib_acc_frames as f64).sqrt();
                let peak = lane.vib_acc_peak;
                lane.vib_acc_sq_sum = 0.0;
                lane.vib_acc_peak = 0.0;
                lane.vib_acc_frames = 0;
                lane.vibration_trace.push(time_sec, rms, peak, vib_freqs.0, vib_freqs.1);
            }
        }
        self.spectral_end_frame = Some(end);
    }

    fn live_summary(&self, loss: u64) -> Option<LiveSummary> {
        let lane = self.lanes.iter().find(|lane| lane.spl.is_some())?;
        Some(LiveSummary {
            at: self.at?,
            loss,
            source_channel: lane.source,
            spl: lane.spl_reading(self.end?)?,
            loudness: lane.loudness_reading(self.loudness_end_frame)?,
        })
    }

    fn snapshot(&self, revision: u64, loss: u64) -> Option<Snapshot> {
        let end = self.end?;
        let at = self.at?;
        let available = self.samples.len() / self.lanes.len();
        let frames = available.min(self.wave_capacity);
        let offset = available - frames;
        let first = end.checked_sub(frames as u64)?;
        let groups = frames.min(MAX_WAVE_POINTS);
        let mut channels = Vec::new();
        channels.try_reserve_exact(self.lanes.len()).ok()?;
        for (column, lane) in self.lanes.iter().enumerate() {
            let mut waveform = Vec::new();
            waveform.try_reserve_exact(groups).ok()?;
            for group in 0..groups {
                let from = group * frames / groups;
                let to = (group + 1) * frames / groups;
                let mut min = f32::INFINITY;
                let mut max = f32::NEG_INFINITY;
                for frame in from..to {
                    let sample = self.samples[(offset + frame) * self.lanes.len() + column];
                    min = min.min(sample); max = max.max(sample);
                }
                waveform.push(WavePoint { time_sec: (first - self.start + from as u64) as f64 / f64::from(self.rate), min, max });
            }
            let spl = lane.spl_reading(end);
            let stft = lane.stft.snapshot_value();
            channels.push(Channel {
                source_channel: lane.source,
                waveform,
                stft,
                spl,
                spectrum: lane.latest_spectrum.clone(),
                octave: lane.latest_octave.clone(),
                spl_trace: lane.spl_trace_snapshot(),
                loudness_trace: lane.loudness_trace_snapshot(),
                vibration: lane.vibration_trace.snapshot_value(),
            });
        }
        let loudness = self.lanes.iter().filter_map(|lane| {
            Some(LoudnessEntry {
                source_channel: lane.source,
                reading: lane.loudness_reading(self.loudness_end_frame)?,
            })
        }).collect();
        Some(Snapshot { revision, loss, at, sample_rate:self.rate,
            source_generation:self.generation.to_string(), source_start_frame:self.start.to_string(),
            start_frame:first.to_string(), end_frame:end.to_string(), channels, loudness })
    }
}

#[derive(Serialize)]
struct Snapshot {
    #[serde(skip)] revision: u64,
    #[serde(skip)] loss: u64,
    #[serde(skip)] at: Instant,
    sample_rate: u32,
    source_generation: String,
    source_start_frame: String,
    start_frame: String,
    end_frame: String,
    channels: Vec<Channel>,
    #[serde(skip)] loudness: Vec<LoudnessEntry>,
}

#[derive(Clone, Serialize)]
struct LiveSummary {
    #[serde(skip)] loss: u64,
    #[serde(skip)] at: Instant,
    source_channel: u16,
    spl: Spl,
    loudness: LoudnessReading,
}

#[derive(Clone, Serialize)]
struct LoudnessEntry {
    source_channel: u16,
    #[serde(flatten)] reading: LoudnessReading,
}

#[derive(Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum LoudnessReading {
    Measured { unit: &'static str, value: f64, end_frame: String },
    Unavailable { reason: Unavailable },
}

#[derive(Clone, Serialize)]
struct LiveStftSnapshot {
    times_sec: Vec<f64>,
    frequencies_hz: Vec<f64>,
    levels_db: Vec<Vec<f64>>,
    color_scale_db: Option<[f64; 2]>,
}

#[derive(Clone, Serialize)]
struct LiveSpectrumSnapshot {
    frequencies_hz: Vec<f64>,
    levels_db: Vec<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lower_limits_db: Option<Vec<Option<f64>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    upper_limits_db: Option<Vec<Option<f64>>>,
}

#[derive(Clone, Serialize)]
struct LiveOctaveSnapshot {
    frequencies_hz: Vec<f64>,
    levels_db: Vec<Option<f64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lower_limits_db: Option<Vec<Option<f64>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    upper_limits_db: Option<Vec<Option<f64>>>,
}

#[derive(Clone, Serialize)]
struct LiveSplTraceSnapshot {
    times_sec: Vec<f64>,
    levels_db: Vec<f64>,
    weighting: &'static str,
}

#[derive(Clone, Serialize)]
struct LiveLoudnessTraceSnapshot {
    times_sec: Vec<f64>,
    values: Vec<f64>,
    unit: &'static str,
}

#[derive(Clone, Serialize)]
struct LiveVibrationSnapshot {
    times_sec: Vec<f64>,
    rms_values: Vec<f64>,
    peak_values: Vec<f64>,
    fundamental_hz: Vec<Option<f64>>,
    dominant_hz: Vec<Option<f64>>,
}

#[derive(Serialize)]
struct Channel {
    source_channel: u16,
    waveform: Vec<WavePoint>,
    stft: Option<LiveStftSnapshot>,
    spl: Option<Spl>,
    #[serde(skip_serializing_if = "Option::is_none")]
    spectrum: Option<LiveSpectrumSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    octave: Option<LiveOctaveSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    spl_trace: Option<LiveSplTraceSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    loudness_trace: Option<LiveLoudnessTraceSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    vibration: Option<LiveVibrationSnapshot>,
}

#[derive(Serialize)]
struct WavePoint { time_sec: f64, min: f32, max: f32 }

#[derive(Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Spl {
    Measured { weighting: &'static str, level_db: f64, end_frame: String },
    Unavailable { reason: Unavailable },
}

#[cfg(test)]
mod tests {
    use super::*;
    use jingchen_backend::develop_analysis_inputs::managed_correction_pa_per_v;

    fn setup() -> Setup {
        let lanes = [(5, 94.0), (1, 0.0)].into_iter().map(|(source, correction)| {
            let gain_pa_per_unit = managed_correction_pa_per_v(correction).unwrap();
            LaneSetup {
                source,
                spl: Some(Ok(SplConfig { weighting: "Z", time_constant: 0.125, gain_pa_per_unit })),
                loudness: Some(Ok(LoudnessSetup { unit: LoudnessUnit::Sone, gain_pa_per_unit })),
                stft: StftSetup { nfft: 1024, overlap: 0.5, gain_pa_per_unit, color_scale_db: None },
                spectral_power_scale: (gain_pa_per_unit / REF_PRESSURE).powi(2),
                vib_gain: gain_pa_per_unit,
            }
        }).collect();
        Setup { sample_rate: 48_000, generation: 73, start: 1000, lanes }
    }

    fn packet(start: u64, frames: usize) -> Packet {
        Packet { start, frames:frames as u64, samples:vec![1.0;frames * 2].into(), at:Instant::now() }
    }

    fn loudness_plan() -> CapturePlan {
        use crate::develop_managed_inputs::{parse_calibration_json, ManagedInputAsset, StoredEndpointDescriptor};
        use jingchen_backend::wav_store::WavSpec;

        let calibration = parse_calibration_json(
            r#"{"version":1,"channels":[{"channel_index":0,"trusted":true,"channel_calibration_revision":1,"correction_db":94.0},{"channel_index":1,"trusted":true,"channel_calibration_revision":1,"correction_db":94.0}]}"#,
            2,
        ).unwrap();
        CapturePlan {
            config_id: 5,
            filter_policy: jingchen_backend::audio::CaptureFilterPolicy::disabled(),
            hardware: ManagedInputAsset {
                hardware_id: 7,
                alias: "Test microphone".into(),
                hardware_revision: 1,
                calibration_revision: 1,
                stable_backend_uid: None,
                descriptor: StoredEndpointDescriptor {
                    device_name: "USB".into(), hostapi_name: "Windows WASAPI".into(),
                    sample_rate_hz: 48_000.0, input_channels: 2,
                },
                calibration,
                calibration_sha256: String::new(),
            },
            physical_columns: vec![1, 0],
            spec: WavSpec { sample_rate: 48_000, channels: 2, expected_frames: 48_000 },
            config_snapshot: json!({"config":{"channels":[
                {"channel_index": 0, "spl_weighting": "Z", "spl_time_constant": 0.125, "loudness_unit": "phon"},
                {"channel_index": 1, "spl_weighting": "Z", "spl_time_constant": 0.125}
            ]}}),
            calibration_snapshot: Value::Null,
            frozen_output: None,
            current_meter: Ok(None),
        }
    }

    fn tone_packet(start: u64, frames: usize) -> Packet {
        let samples = (0..frames).flat_map(|index| {
            let phase = std::f64::consts::TAU * 1000.0 * index as f64 / 48_000.0;
            let value = (std::f64::consts::SQRT_2 * phase.sin()) as f32;
            [value, value]
        }).collect::<Vec<_>>();
        Packet { start, frames: frames as u64, samples: samples.into(), at: Instant::now() }
    }

    fn ready_view(setup: Setup) -> View {
        let view = View::new();
        view.worker_alive.set(Arc::new(AtomicBool::new(true))).unwrap();
        view.registered.store(true, Ordering::Release);
        assert!(view.setup.set(Ok(setup)).is_ok());
        view
    }

    fn publish(view: &View, rolling: &Rolling, revision: u64) {
        *view.latest.lock().unwrap() = Some(Arc::new(rolling.snapshot(revision, 0).unwrap()));
        *view.latest_summary.lock().unwrap() = rolling.live_summary(0);
    }

    #[test]
    fn worker_tick_straddles_configuration_and_first_read_without_losing_early_stft() {
        use std::sync::mpsc;
        let view = Arc::new(View::new());
        view.worker_alive.set(Arc::new(AtomicBool::new(true))).unwrap();
        view.registered.store(true, Ordering::Release);
        let (entered, step) = mpsc::sync_channel(1);
        let (proceed, resume) = mpsc::channel();
        let resume = Mutex::new(resume);
        let wait = Duration::from_secs(2);
        assert!(view.poll_gate.set(Box::new(move |stage| {
            entered.send(stage).unwrap();
            resume.lock().unwrap().recv_timeout(wait).unwrap();
        })).is_ok());
        let worker_view = Arc::clone(&view);
        let worker = thread::spawn(move || {
            let now = Instant::now();
            let mut slot = Slot::new(Arc::downgrade(&worker_view), now);
            slot.poll(&worker_view, now, &mut DspEngine::new());
            assert_eq!(slot.last_full_request, Some(now));
            assert!(slot.input.is_some());
        });

        assert_eq!(step.recv_timeout(wait).unwrap(), PollStep::BeforeSetup);
        let plan = loudness_plan();
        view.configure(&plan, 73, 1000);
        let deadline = *view.startup_until.get().unwrap();
        view.configure(&plan, 74, 2000);
        assert_eq!(*view.startup_until.get().unwrap(), deadline);
        let packet = packet(1000, 4096);
        view.offer(&ProjectedBlock { start_frame: 1000, frames: packet.frames, samples: packet.samples });
        assert_eq!(view.packets.lock().unwrap().len(), 1);
        proceed.send(()).unwrap();

        assert_eq!(step.recv_timeout(wait).unwrap(), PollStep::BeforeReadPulse);
        assert!(view.read("run", 5, None, true)["snapshot"].is_null());
        assert!(!view.startup_active(Instant::now()));
        proceed.send(()).unwrap();
        worker.join().unwrap();
        assert!(!view.full_requested.load(Ordering::Acquire));
        let reply = view.read("run", 5, None, true);
        assert_eq!(reply["snapshot"]["end_frame"], "5096");
        assert!(reply["snapshot"]["channels"][0]["stft"]["times_sec"].is_array());
    }

    #[test]
    fn startup_priming_expires_without_a_reader() {
        let view = Arc::new(View::new());
        view.worker_alive.set(Arc::new(AtomicBool::new(true))).unwrap();
        view.registered.store(true, Ordering::Release);
        let mut slot = Slot::new(Arc::downgrade(&view), Instant::now());
        let mut dsp = DspEngine::new();
        view.configure(&loudness_plan(), 73, 1000);
        slot.poll(&view, Instant::now(), &mut dsp);
        assert!(slot.input.is_some());
        let deadline = *view.startup_until.get().unwrap();
        slot.poll(&view, deadline + IDLE, &mut dsp);
        assert!(slot.input.is_none());
        assert!(!view.full_interested.load(Ordering::Acquire));
        assert!(slot.last_full_request.is_none());
    }

    #[test]
    fn pre_setup_worker_does_not_consume_first_read_pulse() {
        let view = Arc::new(View::new());
        view.worker_alive.set(Arc::new(AtomicBool::new(true))).unwrap();
        view.registered.store(true, Ordering::Release);
        let mut slot = Slot::new(Arc::downgrade(&view), Instant::now());
        let mut dsp = DspEngine::new();
        view.read("run", 5, None, true);
        slot.poll(&view, Instant::now(), &mut dsp);
        assert!(view.full_requested.load(Ordering::Acquire));
        view.configure(&loudness_plan(), 73, 1000);
        slot.poll(&view, Instant::now(), &mut dsp);
        assert!(slot.last_full_request.is_some());
    }

    #[test]
    fn live_loudness_reports_calibrated_sone_and_phon_and_resets_on_a_gap() {
        let view = ready_view(Setup::from_plan(&loudness_plan(), 73, 1000).unwrap());
        let mut rolling = Rolling::new(view.setup.get().unwrap().as_ref().unwrap()).unwrap();
        assert!(rolling.push(&tone_packet(1000, 8192), false, None));
        let now = Instant::now();
        assert!(rolling.refresh_loudness(now));
        publish(&view, &rolling, 1);
        let reply = view.read("run", 5, None, true);
        let readings = reply["loudness"].as_array().expect("live loudness array");
        assert_eq!(readings.len(), 2);
        for (reading, channel, unit) in [(&readings[0], 1, "sone"), (&readings[1], 0, "phon")] {
            assert_eq!(reading["source_channel"], channel);
            assert_eq!(reading["status"], "measured");
            assert_eq!(reading["unit"], unit);
            assert_eq!(reading["end_frame"], "9192");
        }
        let sones = readings[0]["value"].as_f64().unwrap();
        assert!((sones - 43.410).abs() < 0.1, "{sones}");
        assert!((readings[1]["value"].as_f64().unwrap() - (40.0 + 10.0 * sones.log2())).abs() < 1e-10);

        assert!(rolling.push(&tone_packet(9192, 100), false, None));
        assert!(!rolling.refresh_loudness(now + LOUDNESS_REFRESH - IDLE));
        assert!(rolling.refresh_loudness(now + LOUDNESS_REFRESH));
        assert!(!rolling.refresh_loudness(now + LOUDNESS_REFRESH * 2));
        publish(&view, &rolling, 2);
        assert_eq!(view.read("run", 5, None, true)["loudness"][0]["end_frame"], "9292");

        assert!(rolling.push(&tone_packet(9500, 100), false, None));
        publish(&view, &rolling, 3);
        let reply = view.read("run", 5, None, true);
        assert_eq!(reply["loudness"][0], json!({"source_channel":1,"status":"unavailable","reason":"awaiting_samples"}));
    }

    #[test]
    fn live_snapshot_preserves_six_ordered_waveforms_and_both_vibration_roles() {
        let mut plan = loudness_plan();
        let ordered = [7, 3, 6, 2, 1, 0];
        plan.spec.channels = 6;
        plan.physical_columns = ordered.to_vec();
        plan.hardware.descriptor.input_channels = 8;
        let trusted = plan.hardware.calibration.channels[0].clone();
        plan.hardware.calibration.channels.extend((2..8).map(|channel_index| {
            crate::develop_managed_inputs::CalibrationChannel { channel_index, ..trusted.clone() }
        }));
        let config = &mut plan.config_snapshot["config"];
        config["vibration_channel_indices"] = json!([3, 2]);
        config["vibration_view_channel_index"] = json!(2);
        config["channels"] = json!(ordered.map(|source| json!({
            "channel_index":source, "spl_weighting":"Z", "spl_time_constant":0.125
        })));
        let view = ready_view(Setup::from_plan(&plan, 73, 1000).unwrap());
        let mut rolling = Rolling::new(view.setup.get().unwrap().as_ref().unwrap()).unwrap();
        let amplitudes = ordered.map(|source| (source + 1) as f32 / 16.0);
        let frames = 8192;
        let samples: Vec<_> = (0..frames).flat_map(|i| {
            let tone = (std::f64::consts::TAU * i as f64 / 48.0).cos() as f32;
            amplitudes.map(|amplitude| amplitude * tone)
        }).collect();
        let now = Instant::now();
        let mut dsp = DspEngine::new();
        assert!(rolling.push(
            &Packet { start: 1000, frames, samples: samples.into(), at: now },
            true,
            Some(&mut dsp),
        ));
        rolling.refresh_spectral(None);
        assert!(rolling.refresh_loudness(now));
        publish(&view, &rolling, 1);
        let reply = view.read("run", 5, None, true);
        let lanes = reply["snapshot"]["channels"].as_array().unwrap();
        assert_eq!(lanes.len(), 6);
        for ((lane, source), amplitude) in lanes.iter().zip(ordered).zip(amplitudes) {
            let vibration = [3, 2].contains(&source);
            assert_eq!(lane["source_channel"], source);
            let waveform = lane["waveform"].as_array().unwrap();
            assert!(waveform.iter().any(|point| point["max"] == amplitude));
            assert_eq!(lane["spl"].is_null(), vibration, "CH{}", source + 1);
            assert!(lane["vibration"]["rms_values"].is_array());
        }
        let loudness_sources: Vec<_> = reply["loudness"].as_array().unwrap().iter().map(|reading| {
            assert_eq!(reading["status"], "measured");
            reading["source_channel"].as_u64().unwrap()
        }).collect();
        assert_eq!(loudness_sources, [7, 6, 1, 0]);
        plan.config_snapshot["config"]["vibration_channel_indices"] = json!("malformed");
        assert!(Setup::from_plan(&plan, 73, 1000).is_err());
    }

    #[test]
    fn loudness_settings_exclude_vibration_and_require_trusted_valid_config() {
        let mut plan = loudness_plan();
        plan.config_snapshot["config"]["vibration_view_channel_index"] = json!(1);
        plan.hardware.calibration.channels[0].trusted = false;
        let reading = |plan: &CapturePlan| {
            let view = ready_view(Setup::from_plan(plan, 73, 1000).unwrap());
            let mut rolling = Rolling::new(view.setup.get().unwrap().as_ref().unwrap()).unwrap();
            assert!(rolling.push(&packet(1000, 1), false, None));
            publish(&view, &rolling, 1);
            view.read("run", 5, None, true)["loudness"].clone()
        };
        assert_eq!(reading(&plan), json!([{"source_channel":0,"status":"unavailable","reason":"uncalibrated"}]));
        plan.hardware.calibration.channels[0].trusted = true;
        plan.config_snapshot["config"]["channels"][0]["loudness_unit"] = json!("unknown");
        let invalid = json!([{"source_channel":0,"status":"unavailable","reason":"invalid_settings"}]);
        assert_eq!(reading(&plan), invalid);
        plan.config_snapshot["config"]["channels"][0]["loudness_unit"] = Value::Null;
        plan.spec.sample_rate = 384_001;
        assert_eq!(reading(&plan), invalid);
    }

    #[test]
    fn waveform_uses_only_its_tail_when_the_loudness_window_is_larger() {
        let mut plan = loudness_plan();
        plan.spec.sample_rate = 192_000;
        let mut rolling = Rolling::new(&Setup::from_plan(&plan, 73, 1000).unwrap()).unwrap();
        let frames = 32_768;
        assert!(rolling.push(&packet(1000, frames), false, None));
        assert_eq!(rolling.samples.len(), frames * 2);
        let snapshot = rolling.snapshot(1, 0).unwrap();
        let first = frames - MAX_WAVE_FRAMES;
        assert_eq!(snapshot.start_frame, (1000 + first).to_string());
        assert_eq!(snapshot.channels[0].waveform[0].time_sec, first as f64 / 192_000.0);
    }

    #[test]
    fn stale_preview_downgrades_loudness_and_live_summary_requires_fresh_active_input() {
        let view = ready_view(Setup::from_plan(&loudness_plan(), 73, 1000).unwrap());
        let mut rolling = Rolling::new(view.setup.get().unwrap().as_ref().unwrap()).unwrap();
        let mut packet = tone_packet(1000, 8192);
        assert!(rolling.push(&packet, false, None));
        assert!(rolling.refresh_loudness(Instant::now()));
        publish(&view, &rolling, 1);
        assert_eq!(view.read("run", 5, Some(1), true)["loudness"][0]["status"], "measured");
        assert!(view.read_live_summary(false).is_none());
        assert!(!view.metrics_requested.load(Ordering::Acquire));
        let summary = view.read_live_summary(true).unwrap();
        assert_eq!(summary["source_channel"], 1);
        assert_eq!(summary["spl"]["status"], "measured");
        assert_eq!(summary["loudness"]["status"], "measured");
        {
            let _held = view.latest_summary.lock().unwrap();
            assert!(view.read_live_summary(true).is_none());
        }

        view.lost();
        assert!(view.read_live_summary(true).is_none());
        let dropped = view.read("run", 5, None, true);
        view.loss.store(0, Ordering::Release);
        packet.at = Instant::now() - MAX_AGE - IDLE;
        assert!(rolling.push(&packet, false, None));
        assert!(rolling.refresh_loudness(Instant::now()));
        publish(&view, &rolling, 2);
        assert!(view.read_live_summary(true).is_none());
        let expired = view.read("run", 5, None, true);
        for reply in [dropped, expired] {
            assert_eq!(reply["audio_stale"], true);
            assert!(reply["snapshot"].is_null());
            assert_eq!(reply["loudness"][0], json!({"source_channel":1,"status":"unavailable","reason":"stale"}));
        }
        assert!(rolling.push(&tone_packet(1000, 8192), false, None));
        publish(&view, &rolling, 3);
        assert!(view.read_live_summary(true).is_some());
        view.finish();
        assert!(view.read_live_summary(true).is_none());
    }

    #[test]
    fn metrics_only_rolling_does_not_buffer_stft() {
        let mut rolling = Rolling::new(&setup()).unwrap();
        for chunk in 0..(48_000 * (INTEREST.as_secs() + 1) / 2048) {
            assert!(rolling.push(&packet(1000 + chunk * 2048, 2048), true, None));
            assert!(rolling.lanes.iter().all(|lane| lane.stft.pending.is_empty()));
        }
    }

    #[test]
    fn metrics_interest_outlives_full_preview_and_stft_resumes_at_the_source_cursor() {
        let view = Arc::new(ready_view(setup()));
        let start = Instant::now() - Duration::from_secs(4);
        let mut slot = Slot::new(Arc::downgrade(&view), start);
        let mut dsp = DspEngine::new();
        let mut push = |slot: &mut Slot, start_frame, now| {
            let packet = packet(start_frame, 2048);
            view.offer(&ProjectedBlock { start_frame, frames: packet.frames, samples: packet.samples });
            slot.poll(&view, now, &mut dsp);
        };
        view.read("run", 5, None, true);
        push(&mut slot, 1000, start);
        assert_eq!(slot.input.as_ref().unwrap().lanes[0].stft.times_sec[0], 512.0 / 48_000.0);

        // Advance worker time along the PCM clock without wall-clock sleeps.
        // The status consumer keeps polling but the full preview stops polling.
        for chunk in 1..94 {
            view.read_live_summary(true);
            let offset = chunk * 2048;
            let elapsed = Duration::from_secs_f64(offset as f64 / 48_000.0);
            push(&mut slot, 1000 + offset, start + elapsed);
            if elapsed > INTEREST {
                assert!(view.latest.lock().unwrap().is_none());
                let input = slot.input.as_ref().expect("metrics keep the input running");
                assert_eq!(input.end, Some(1000 + offset + 2048));
                assert!(input.lanes.iter().all(|lane| lane.stft.pending.is_empty() && lane.stft.times_sec.is_empty()));
            }
        }
        let active = view.read_live_summary(true).unwrap();
        assert_eq!(active["source_channel"], 5);
        assert_eq!(active["spl"]["status"], "measured");
        assert_eq!(active["loudness"]["status"], "measured");

        let resume_offset = 94 * 2048;
        view.read("run", 5, None, true);
        let resumed = start + Duration::from_secs(4) + REFRESH;
        push(&mut slot, 1000 + resume_offset, resumed);
        let reply = view.read("run", 5, None, true);
        let times = reply["snapshot"]["channels"][0]["stft"]["times_sec"].as_array().unwrap();
        assert!((times[0].as_f64().unwrap() - (resume_offset as f64 + 512.0) / 48_000.0).abs() < 1e-12);
        let input = slot.input.as_ref().unwrap();
        assert!(input.lanes.iter().all(|lane| lane.stft.pending.len() < lane.stft.nfft));
        assert_eq!(view.loss.load(Ordering::Acquire), 0);

        slot.poll(&view, resumed + IDLE, &mut dsp);
        slot.poll(&view, resumed + INTEREST + IDLE * 2, &mut dsp);
        assert!(slot.input.is_none());
        assert!(view.latest.lock().unwrap().is_none());
        assert!(view.latest_summary.lock().unwrap().is_none());
    }

    #[test]
    fn capture_snapshot_omits_live_metrics_after_the_job_worker_finishes() {
        use super::super::{CaptureTrigger, Control, Job};
        let control = Arc::new(Control::new(Arc::new(AtomicBool::new(false))));
        let view = &control.preview;
        view.worker_alive.set(Arc::new(AtomicBool::new(true))).unwrap();
        view.registered.store(true, Ordering::Release);
        view.configure(&loudness_plan(), 73, 1000);
        let mut rolling = Rolling::new(view.setup.get().unwrap().as_ref().unwrap()).unwrap();
        assert!(rolling.push(&tone_packet(1000, 8192), false, None));
        assert!(rolling.refresh_loudness(Instant::now()));
        publish(view, &rolling, 1);

        let (release, resume) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || { let _ = resume.recv(); });
        control.update(|status| status.run_id = "run".into());
        let job = Job { session:1, config_id:5, trigger:CaptureTrigger::Manual, capture_id:"cap".into(), control, worker };
        for phase in ["preparing", "capturing", "saving"] {
            job.control.update(|status| status.phase = phase);
            let active = job.snapshot().unwrap();
            assert_eq!(active["live_metrics"]["source_channel"], 1);
            assert_eq!(active["live_metrics"]["spl"]["status"], "measured");
            assert_eq!(active["live_metrics"]["loudness"]["status"], "measured");
        }
        job.control.update(|status| status.phase = "commit_pending");
        assert!(job.snapshot().unwrap().get("live_metrics").is_none());
        job.control.update(|status| status.phase = "saving");
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !job.worker.is_finished() {
            assert!(Instant::now() < deadline, "worker did not finish");
            thread::yield_now();
        }
        assert!(job.snapshot().unwrap().get("live_metrics").is_none());
        job.worker.join().unwrap();
    }

    #[test]
    fn calibrated_levels_and_physical_channels_are_frozen() {
        let mut rolling = Rolling::new(&setup()).unwrap();
        let mut dsp = DspEngine::new();
        assert!(rolling.push(&packet(1000, 2400), true, Some(&mut dsp)));
        let snapshot = rolling.snapshot(1, 0).unwrap();
        assert_eq!((snapshot.source_generation.as_str(), snapshot.source_start_frame.as_str()), ("73", "1000"));
        assert_eq!((snapshot.channels[0].source_channel, snapshot.channels[1].source_channel), (5, 1));
        assert_eq!(snapshot.channels[0].waveform.len(), MAX_WAVE_POINTS);
        assert_eq!(snapshot.channels[0].waveform[0].time_sec, 0.0);
        let stft = snapshot.channels[0].stft.as_ref().expect("cumulative live stft");
        let freqs = stft.frequencies_hz.len();
        let times = stft.times_sec.len();
        assert!(freqs > 0 && freqs <= MAX_STFT_FREQS);
        assert!(times > 0);
        assert_eq!(stft.levels_db.len(), freqs);
        assert_eq!(stft.levels_db[0].len(), times);
        for (index, expected) in [(0, 94.0), (1, 0.0)] {
            match snapshot.channels[index].spl.as_ref().unwrap() {
                Spl::Measured { weighting, level_db, .. } => {
                    assert_eq!(*weighting, "Z");
                    assert!((level_db - expected).abs() < 1e-8, "{level_db} vs {expected}");
                }
                _ => panic!("expected calibrated SPL"),
            }
        }
    }

    #[test]
    fn a_gap_discards_old_waveform_and_resets_the_spl_detector() {
        let mut rolling = Rolling::new(&setup()).unwrap();
        assert!(rolling.push(&packet(1000, 2400), false, None));
        assert!(rolling.push(&packet(3600, 100), false, None));
        let snapshot = rolling.snapshot(2, 0).unwrap();
        assert_eq!(snapshot.start_frame, "3600");
        assert_eq!(snapshot.end_frame, "3700");
        assert!(matches!(snapshot.channels[0].spl, Some(Spl::Unavailable { reason: Unavailable::AwaitingSamples })));
    }

    #[test]
    fn full_queue_drops_only_preview_and_invalidates_the_old_view() {
        let view = View::new();
        view.worker_alive.set(Arc::new(AtomicBool::new(true))).unwrap();
        view.registered.store(true, Ordering::Release);
        view.full_interested.store(true, Ordering::Release);
        assert!(view.setup.set(Ok(setup())).is_ok());
        let source: Arc<[f32]> = Arc::from([1.0, -0.0]);
        let block = ProjectedBlock { start_frame:1000, frames:1, samples:Arc::clone(&source) };
        for _ in 0..PACKET_SLOTS + 1 { view.offer(&block); }
        assert_eq!(view.packets.lock().unwrap().len(), PACKET_SLOTS);
        assert_eq!(view.loss.load(Ordering::Acquire), 1);
        assert_eq!(source[0].to_bits(), 1.0_f32.to_bits());
        assert_eq!(source[1].to_bits(), (-0.0_f32).to_bits());
        let mut rolling = Rolling::new(view.setup.get().unwrap().as_ref().unwrap()).unwrap();
        assert!(rolling.push(&packet(1000, 2400), false, None));
        *view.latest.lock().unwrap() = Some(Arc::new(rolling.snapshot(1, 0).unwrap()));
        let reply = view.read("original-run", 5, None, true);
        assert_eq!(reply["run_id"], "original-run");
        assert_eq!(reply["audio_stale"], true);
        assert!(reply["snapshot"].is_null());
    }

    #[test]
    fn a_descheduled_preview_consumer_cannot_block_the_capture_producer() {
        let view = View::new();
        view.worker_alive.set(Arc::new(AtomicBool::new(true))).unwrap();
        view.registered.store(true, Ordering::Release);
        view.full_interested.store(true, Ordering::Release);
        assert!(view.setup.set(Ok(setup())).is_ok());
        let block = ProjectedBlock { start_frame:1000, frames:1, samples:Arc::from([1.0, -0.0]) };
        // Same-thread re-entry would deadlock if the producer waited.
        let held = view.packets.lock().unwrap();
        view.offer(&block);
        assert!(held.is_empty());
        assert_eq!(view.loss.load(Ordering::Acquire), 1);
        assert_eq!(block.samples[1].to_bits(), (-0.0_f32).to_bits());
    }

    #[test]
    fn a_busy_registration_does_not_delay_capture_admission() {
        let hub = Hub::start().unwrap();
        let held = hub.shared.incoming.lock().unwrap();
        let view = Arc::new(View::new());
        hub.register(&view);
        assert!(held.is_empty());
        assert!(!view.registered.load(Ordering::Acquire));
    }

    #[test]
    fn independent_runs_publish_without_waiting_for_the_display_lock() {
        let hub = Hub::start().unwrap();
        let first = Arc::new(View::new());
        let second = Arc::new(View::new());
        hub.register(&first);
        hub.register(&second);
        assert!(first.setup.set(Ok(setup())).is_ok());
        let mut second_setup = setup();
        second_setup.generation = 74;
        second_setup.start = 9000;
        assert!(second.setup.set(Ok(second_setup)).is_ok());
        first.read("run-a", 5, None, true);
        second.read("run-b", 6, None, true);
        let one = ProjectedBlock { start_frame:1000, frames:2400, samples:vec![1.0;4800].into() };
        let two = ProjectedBlock { start_frame:9000, frames:2400, samples:vec![0.5;4800].into() };
        {
            let _held = first.latest.lock().unwrap();
            first.offer(&one);
            second.offer(&two);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        let (a, b) = loop {
            let a = first.read("run-a", 5, None, true);
            let b = second.read("run-b", 6, None, true);
            if a["snapshot"].is_object() && b["snapshot"].is_object() { break (a,b); }
            assert!(Instant::now() < deadline, "preview worker did not publish both runs");
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(a["snapshot"]["source_generation"], "73");
        assert_eq!(a["snapshot"]["start_frame"], "1000");
        assert_eq!(b["snapshot"]["source_generation"], "74");
        assert_eq!(b["snapshot"]["start_frame"], "9000");
        assert!((a["snapshot"]["channels"][0]["spl"]["level_db"].as_f64().unwrap() - 94.0).abs() < 1e-8);
        assert!((b["snapshot"]["channels"][0]["spl"]["level_db"].as_f64().unwrap() - (94.0 - 20.0 * 2.0_f64.log10())).abs() < 1e-8);
    }

    #[test]
    fn v2_preview_uses_extended_calibration_and_preserves_voltage_peaks() {
        let mut plan = loudness_plan();
        plan.hardware.calibration.channels[1].correction_db = Some(520.0);
        plan.hardware.calibration.version = 1;
        assert!(Setup::from_plan(&plan, 73, 1000).unwrap().lanes[0].spl.as_ref().unwrap().is_err());
        plan.hardware.calibration.version = 2;
        let setup = Setup::from_plan(&plan, 73, 1000).unwrap();
        let gain = setup.lanes[0].spl.as_ref().unwrap().as_ref().ok().unwrap().gain_pa_per_unit;
        assert_eq!(gain, jingchen_backend::develop_analysis_inputs::voltage_correction_pa_per_v(520.0).unwrap());
        let mut rolling = Rolling::new(&setup).unwrap();
        let packet = Packet { start:1000, frames:2, samples:Arc::from([3.0, 0.0, -2.5, 0.0]), at: Instant::now() };
        assert!(rolling.push(&packet, true, None));
        let snapshot = rolling.snapshot(1, 0).unwrap();
        assert_eq!(snapshot.channels[0].waveform[0].max, 3.0);
        assert_eq!(snapshot.channels[0].waveform[1].min, -2.5);
    }

    #[test]
    fn live_stft_matches_offline_with_calibration_and_defaults_to_unity() {
        let mut plan = loudness_plan();
        plan.hardware.calibration.channels[1].correction_db = Some(114.0);
        plan.hardware.calibration.channels[0].trusted = false;
        let setup = Setup::from_plan(&plan, 73, 1000).unwrap();
        let mut rolling = Rolling::new(&setup).unwrap();
        let packet = tone_packet(1000, 2048);
        let mut dsp = DspEngine::new();
        assert!(rolling.push(&packet, true, Some(&mut dsp)));
        let snapshot = rolling.snapshot(1, 0).unwrap();
        let gain = managed_correction_pa_per_v(114.0).unwrap();
        for (column, expected_gain) in [(0, gain), (1, 1.0)] {
            let live = snapshot.channels[column].stft.as_ref().unwrap();
            let stft = setup.lanes[column].stft;
            let samples = packet
                .samples
                .chunks_exact(2)
                .map(|frame| f64::from(frame[column]) * expected_gain)
                .collect::<Vec<_>>();
            let offline = dsp
                .stft(&samples, f64::from(setup.sample_rate), stft.nfft, stft.overlap)
                .unwrap();
            assert_eq!(live.times_sec, offline.times);
            let groups = bin_groups(offline.levels_db.len(), MAX_STFT_FREQS);
            assert_eq!(live.levels_db.len(), groups.len());
            for (levels, group) in live.levels_db.iter().zip(groups) {
                assert_eq!(levels.len(), offline.times.len());
                for (time, &actual) in levels.iter().enumerate() {
                    let expected = offline.levels_db[group.clone()]
                        .iter()
                        .map(|row| row[time])
                        .fold(-140.0, f64::max);
                    assert!((actual - expected).abs() < 1e-8, "lane {column}: {actual} vs {expected} dB");
                }
            }
        }
        let peak = |column: usize| {
            snapshot.channels[column]
                .stft.as_ref().unwrap()
                .levels_db.iter()
                .map(|level| level[0])
                .fold(f64::NEG_INFINITY, f64::max)
        };
        assert!((peak(0) - peak(1) - 20.0 * gain.log10()).abs() < 1e-8);
    }

    #[test]
    fn cumulative_live_stft_grows_across_packets_and_bounds_long_streams() {
        let mut rolling = Rolling::new(&setup()).unwrap();
        let mut dsp = DspEngine::new();
        rolling.push(&packet(1000, 2048), true, Some(&mut dsp));
        let first_len = rolling.snapshot(1, 0).unwrap().channels[0].stft.as_ref().unwrap().times_sec.len();
        rolling.push(&packet(3048, 2048), true, Some(&mut dsp));
        let second = rolling.snapshot(2, 0).unwrap().channels[0].stft.clone().unwrap();
        let second_len = second.times_sec.len();
        assert!(second_len > first_len);
        assert!(second.times_sec[0] >= 0.0);

        // Push > 500 hops to verify time-stride compression keeps time columns bounded.
        for chunk in 0..140 {
            rolling.push(&packet(5096 + chunk * 2048, 2048), true, Some(&mut dsp));
        }
        let bounded = rolling.snapshot(3, 0).unwrap().channels[0].stft.clone().unwrap();
        let times = &bounded.times_sec;
        assert!(times.len() <= MAX_STFT_TIMES);
        assert!(*times.last().unwrap() > 4.0);
    }

    fn feed_and_poll(
        view: &Arc<View>,
        slot: &mut Slot,
        dsp: &mut DspEngine,
        mut now: Instant,
        start_frame: u64,
        samples: &[f32],
        channels: usize,
    ) -> Instant {
        let chunk_frames = 4096usize;
        let total_frames = samples.len() / channels;
        let mut offset = 0usize;
        while offset < total_frames {
            let frames = (total_frames - offset).min(chunk_frames);
            let slice = &samples[offset * channels..(offset + frames) * channels];
            view.read("run", 5, None, true);
            view.offer(&ProjectedBlock {
                start_frame: start_frame + offset as u64,
                frames: frames as u64,
                samples: slice.to_vec().into(),
            });
            now += REFRESH;
            slot.poll(view, now, dsp);
            offset += frames;
        }
        now
    }

    #[test]
    fn parseval_sine_and_silent_frames_across_48k_51k2_and_192k() {
        for sample_rate in [48_000u32, 51_200, 192_000] {
            let n_max = if sample_rate <= 65_536 {
                16_384usize
            } else if sample_rate <= 192_000 {
                32_768usize
            } else {
                65_536usize
            };
            let mut plan = loudness_plan();
            plan.spec.sample_rate = sample_rate;
            plan.spec.expected_frames = u64::from(sample_rate);
            plan.hardware.descriptor.sample_rate_hz = f64::from(sample_rate);

            // 1. Silent warm-up (1024 frames) and full N_max silent frames.
            {
                let view = Arc::new(View::new());
                view.worker_alive.set(Arc::new(AtomicBool::new(true))).unwrap();
                view.registered.store(true, Ordering::Release);
                view.configure(&plan, 73, 1000);
                let mut now = Instant::now();
                let mut slot = Slot::new(Arc::downgrade(&view), now);
                let mut dsp = DspEngine::new();

                view.read("run", 5, None, true);
                view.offer(&ProjectedBlock {
                    start_frame: 1000,
                    frames: 1024,
                    samples: vec![0.0f32; 1024 * 2].into(),
                });
                now += REFRESH;
                slot.poll(&view, now, &mut dsp);
                let warmup = view.read("run", 5, None, true);
                let ch0 = &warmup["snapshot"]["channels"][0];
                let oct_freqs = ch0["octave"]["frequencies_hz"].as_array().expect("warmup octave freqs");
                let oct_levels = ch0["octave"]["levels_db"].as_array().expect("warmup octave levels");
                assert_eq!(oct_freqs.len(), oct_levels.len());
                // At 1024 samples and >= 48 kHz, df >= 46.875 Hz, so 25 Hz band [22.27, 28.06) has zero bin centers -> null!
                assert_eq!(oct_freqs[0].as_f64().unwrap(), 25.0);
                assert!(oct_levels[0].is_null(), "zero-bin band must be null at rate {sample_rate}: {:?}", oct_levels[0]);
                // Resolved bands on silent input must emit finite -140.0 dB.
                assert!(oct_levels.iter().any(|v| v.as_f64() == Some(-140.0)));
                for v in oct_levels {
                    assert!(v.is_null() || v.as_f64() == Some(-140.0), "unexpected silent octave value {v}");
                }
                let spec_levels = ch0["spectrum"]["levels_db"].as_array().expect("warmup spectrum levels");
                assert!(!spec_levels.is_empty() && spec_levels.len() <= 160);
                assert!(spec_levels.iter().all(|v| v.as_f64() == Some(-140.0)));

                // Feed remaining silent samples to reach N_max.
                let remaining = n_max - 1024;
                feed_and_poll(&view, &mut slot, &mut dsp, now, 2024, &vec![0.0f32; remaining * 2], 2);
                let full_silent = view.read("run", 5, None, true);
                let ch0 = &full_silent["snapshot"]["channels"][0];
                let oct_levels = ch0["octave"]["levels_db"].as_array().unwrap();
                assert_eq!(oct_levels.len(), 30);
                // At N_max, every ISO 1/3-octave band >= 25 Hz has >= 1 FFT bin center, so zero nulls!
                for (idx, v) in oct_levels.iter().enumerate() {
                    assert_eq!(
                        v.as_f64(),
                        Some(-140.0),
                        "rate {sample_rate} band {idx} should be finite -140.0, got {v}"
                    );
                }
                let vib = &ch0["vibration"];
                assert!(vib["rms_values"].as_array().unwrap().iter().all(|v| v.as_f64() == Some(0.0)));
                assert!(vib["peak_values"].as_array().unwrap().iter().all(|v| v.as_f64() == Some(0.0)));
                assert!(vib["fundamental_hz"].as_array().unwrap().iter().all(Value::is_null));
                assert!(vib["dominant_hz"].as_array().unwrap().iter().all(Value::is_null));
            }

            // 2. Calibrated 94 dB SPL sine wave for on-bin (exact integer bin near 1000 Hz & 1000.0 Hz) and off-bin (997.0 Hz).
            let on_bin_hz = ((1000.0 * n_max as f64 / f64::from(sample_rate)).round())
                * f64::from(sample_rate)
                / n_max as f64;
            for freq_hz in [on_bin_hz, 1000.0, 997.0] {
                let view = Arc::new(View::new());
                view.worker_alive.set(Arc::new(AtomicBool::new(true))).unwrap();
                view.registered.store(true, Ordering::Release);
                view.configure(&plan, 73, 1000);
                let now = Instant::now();
                let mut slot = Slot::new(Arc::downgrade(&view), now);
                let mut dsp = DspEngine::new();
                let samples = (0..n_max)
                    .flat_map(|index| {
                        let phase = std::f64::consts::TAU * freq_hz * index as f64 / f64::from(sample_rate);
                        let value = (std::f64::consts::SQRT_2 * phase.sin()) as f32;
                        [value, value]
                    })
                    .collect::<Vec<_>>();
                feed_and_poll(&view, &mut slot, &mut dsp, now, 1000, &samples, 2);
                let reply = view.read("run", 5, None, true);
                let ch0 = &reply["snapshot"]["channels"][0];
                let oct_freqs = ch0["octave"]["frequencies_hz"].as_array().unwrap();
                let oct_levels = ch0["octave"]["levels_db"].as_array().unwrap();
                let idx_1k = oct_freqs
                    .iter()
                    .position(|f| (f.as_f64().unwrap() - 1000.0).abs() < 1e-6)
                    .expect("1000 Hz ISO band");
                let bar_1k = oct_levels[idx_1k].as_f64().expect("finite 1000 Hz bar");
                assert!(
                    (bar_1k - 94.0).abs() <= 0.5,
                    "rate={sample_rate} freq={freq_hz}: 1000 Hz bar={bar_1k} dB (expected 94.0 ± 0.5)"
                );
                for (f_val, l_val) in oct_freqs.iter().zip(oct_levels) {
                    let center = f_val.as_f64().unwrap();
                    let level = l_val.as_f64().expect("all bands >= 25 Hz resolved at N_max");
                    if center <= 500.0 || center >= 2000.0 {
                        assert!(
                            level <= 94.0 - 35.0,
                            "rate={sample_rate} freq={freq_hz} band={center} Hz leaked to {level} dB"
                        );
                    }
                }
                let spec_freqs = ch0["spectrum"]["frequencies_hz"].as_array().unwrap();
                let spec_levels = ch0["spectrum"]["levels_db"].as_array().unwrap();
                assert!(!spec_freqs.is_empty() && spec_freqs.len() <= 160);
                assert_eq!(spec_freqs.len(), spec_levels.len());
                let peak_spec = spec_levels
                    .iter()
                    .map(|v| v.as_f64().unwrap())
                    .fold(f64::NEG_INFINITY, f64::max);
                assert!(
                    peak_spec >= 90.5 && peak_spec <= 94.5,
                    "rate={sample_rate} freq={freq_hz}: spectrum peak={peak_spec}"
                );
                let dom = ch0["vibration"]["dominant_hz"]
                    .as_array()
                    .unwrap()
                    .last()
                    .unwrap()
                    .as_f64()
                    .expect("dominant_hz");
                assert!(
                    (dom - freq_hz).abs() <= 1.5,
                    "rate={sample_rate} freq={freq_hz}: dominant_hz={dom}"
                );
            }
        }
    }

    #[test]
    fn rolling_traces_decimate_cleanly_within_240_points() {
        let mut plan = loudness_plan();
        plan.spec.sample_rate = 8_000;
        plan.hardware.descriptor.sample_rate_hz = 8_000.0;
        let view = Arc::new(View::new());
        view.worker_alive.set(Arc::new(AtomicBool::new(true))).unwrap();
        view.registered.store(true, Ordering::Release);
        view.configure(&plan, 73, 0);
        let mut now = Instant::now();
        let mut slot = Slot::new(Arc::downgrade(&view), now);
        let mut dsp = DspEngine::new();

        let chunk_frames = 1000usize; // 125 ms at 8 kHz
        for tick in 0..300u64 {
            let samples = (0..chunk_frames)
                .flat_map(|i| {
                    let frame = tick * chunk_frames as u64 + i as u64;
                    let phase = std::f64::consts::TAU * 1000.0 * frame as f64 / 8_000.0;
                    let v = (std::f64::consts::SQRT_2 * phase.sin()) as f32;
                    [v, v]
                })
                .collect::<Vec<_>>();
            view.read("run", 5, None, true);
            view.offer(&ProjectedBlock {
                start_frame: tick * chunk_frames as u64,
                frames: chunk_frames as u64,
                samples: samples.into(),
            });
            now += Duration::from_millis(250);
            slot.poll(&view, now, &mut dsp);
        }
        let reply = view.read("run", 5, None, true);
        let ch0 = &reply["snapshot"]["channels"][0];
        let spl_times = ch0["spl_trace"]["times_sec"].as_array().expect("spl_trace times");
        let spl_levels = ch0["spl_trace"]["levels_db"].as_array().expect("spl_trace levels");
        assert!(spl_times.len() > 120 && spl_times.len() <= 240, "spl len={}", spl_times.len());
        assert_eq!(spl_times.len(), spl_levels.len());
        assert_eq!(ch0["spl_trace"]["weighting"], "Z");
        assert!(spl_times[0].as_f64().unwrap() < 1.0);
        assert!(spl_times.last().unwrap().as_f64().unwrap() > 35.0);

        let loud_times = ch0["loudness_trace"]["times_sec"].as_array().expect("loudness_trace times");
        let loud_vals = ch0["loudness_trace"]["values"].as_array().expect("loudness_trace values");
        assert!(loud_times.len() > 120 && loud_times.len() <= 240, "loudness len={}", loud_times.len());
        assert_eq!(loud_times.len(), loud_vals.len());
        assert_eq!(ch0["loudness_trace"]["unit"], "sone");

        let vib = &ch0["vibration"];
        let vib_times = vib["times_sec"].as_array().expect("vib times");
        assert!(vib_times.len() > 120 && vib_times.len() <= 240, "vib len={}", vib_times.len());
        for key in ["rms_values", "peak_values", "fundamental_hz", "dominant_hz"] {
            assert_eq!(vib[key].as_array().unwrap().len(), vib_times.len(), "mismatch on {key}");
        }
    }

    #[test]
    fn live_limits_publish_off_immediately_omit_delta_and_project_verified_golden_async_in_absolute_mode() {
        use crate::develop_capture_plan::{frozen_golden_references, GoldenReferenceTiming};

        let dir = tempfile::tempdir().unwrap();
        let golden_root = dir.path().join("golden_samples");
        std::fs::create_dir_all(&golden_root).unwrap();
        let golden_wav_path = golden_root.join("ref_ch1.wav");

        let rate = 48_000u32;
        let frames = 48_000usize;
        // Write a 1.0s Float32 mono WAV at 80 dB SPL (20 dB below 100 dB, 14 dB below 94 dB SPL since correction_db = 94.0 -> 1.0 RMS = 94 dB SPL, so 10^(-14/20) = 0.199526 RMS -> 80.0 dB SPL).
        let target_ref_db = 80.0f64;
        let rms = 10.0_f64.powf((target_ref_db - 94.0) / 20.0);
        {
            let data_bytes = (frames * 4) as u32;
            let mut wav = b"RIFF".to_vec();
            wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
            wav.extend_from_slice(b"WAVEfmt ");
            wav.extend_from_slice(&16u32.to_le_bytes());
            wav.extend_from_slice(&3u16.to_le_bytes()); // IEEE float
            wav.extend_from_slice(&1u16.to_le_bytes()); // mono
            wav.extend_from_slice(&rate.to_le_bytes());
            wav.extend_from_slice(&(rate * 4).to_le_bytes());
            wav.extend_from_slice(&4u16.to_le_bytes());
            wav.extend_from_slice(&32u16.to_le_bytes());
            wav.extend_from_slice(b"data");
            wav.extend_from_slice(&data_bytes.to_le_bytes());
            for i in 0..frames {
                let phase = std::f64::consts::TAU * 1000.0 * i as f64 / f64::from(rate);
                let sample = (rms * std::f64::consts::SQRT_2 * phase.sin()) as f32;
                wav.extend_from_slice(&sample.to_le_bytes());
            }
            std::fs::write(&golden_wav_path, wav).unwrap();
        }

        let limits_json = json!([
            {"kind": "lower", "points": [{"freq": 500.0, "limit": -6.0}, {"freq": 2000.0, "limit": -6.0}]},
            {"kind": "upper", "points": [{"freq": 500.0, "limit": 6.0}, {"freq": 2000.0, "limit": 6.0}]}
        ]);
        let off_limits_json = json!([
            {"kind": "lower", "points": [{"freq": 500.0, "limit": 70.0}, {"freq": 2000.0, "limit": 70.0}]},
            {"kind": "upper", "points": [{"freq": 500.0, "limit": 100.0}, {"freq": 2000.0, "limit": 100.0}]}
        ]);

        let make_plan = |fft_mode: &str, oct_mode: &str, fft_limits: Value, oct_limits: Value| {
            let mut plan = loudness_plan();
            plan.hardware.calibration.version = 2;
            plan.calibration_snapshot = json!({
                "hardware_id": plan.hardware.hardware_id,
                "calibration_revision": plan.hardware.calibration_revision,
                "calibration_version": 2,
                "channels": [[0, true, 1, 94.0], [1, true, 1, 94.0]],
            });
            plan.config_snapshot = json!({
                "schema": "analysis-input/v1",
                "config": {
                    "config_id": plan.config_id,
                    "input_hardware_device_id": plan.hardware.hardware_id,
                    "input_device_samplerate": rate,
                    "record_duration": 1.0,
                    "analysis_duration": 1.0,
                    "analysis_window_offset_ms": 0,
                    "selected_channels": [1, 0],
                    "vibration_view_channel_index": null,
                    "channels": [
                        {
                            "channel_index": 1,
                            "spl_weighting": "Z",
                            "spl_time_constant": 0.125,
                            "loudness_unit": "sone",
                            "golden_sample_path": golden_wav_path,
                            "golden_sample_source_channel": 1,
                            "golden_sample_start_sample": 0,
                            "golden_sample_num_samples": frames,
                            "golden_sample_start_ms": 0,
                            "golden_sample_duration_ms": 1000,
                            "golden_sample_sample_rate": rate,
                            "fft_golden_mode": fft_mode,
                            "fft_show_golden_overlay": false,
                            "fft_band_limits": fft_limits,
                            "oct_golden_mode": oct_mode,
                            "oct_show_golden_overlay": false,
                            "oct_band_limits": oct_limits,
                        },
                        {
                            "channel_index": 0,
                            "spl_weighting": "Z",
                            "spl_time_constant": 0.125,
                            "loudness_unit": "phon",
                            "fft_golden_mode": "delta",
                            "fft_show_golden_overlay": false,
                            "fft_band_limits": limits_json,
                            "oct_golden_mode": "delta",
                            "oct_show_golden_overlay": false,
                            "oct_band_limits": limits_json,
                            "golden_sample_path": golden_wav_path,
                            "golden_sample_source_channel": 0,
                            "golden_sample_start_sample": 0,
                            "golden_sample_num_samples": frames,
                            "golden_sample_start_ms": 0,
                            "golden_sample_duration_ms": 1000,
                            "golden_sample_sample_rate": rate,
                        }
                    ]
                },
                "workorder": {},
                "channel_mapping": {"schema": "audio-channel-map/v1", "channel_order": [1, 0]},
                "analysis": {
                    "window_start_seconds": 0.0,
                    "window_end_seconds": 1.0,
                    "algorithm_revision": "legacy-judgment/v1",
                    "execution_timeout_seconds": 30.0,
                    "queue_timeout_seconds": null,
                    "toolchain": null,
                }
            });
            plan
        };

        // Case 1: golden_mode == "off" on ch1, "delta" on ch0 -> ch1 gets immediate limits, ch0 omits limits.
        {
            let plan = make_plan("off", "off", off_limits_json.clone(), off_limits_json.clone());
            let view = Arc::new(View::new());
            view.worker_alive.set(Arc::new(AtomicBool::new(true))).unwrap();
            view.registered.store(true, Ordering::Release);
            view.configure(&plan, 73, 1000);
            let now = Instant::now();
            let mut slot = Slot::new(Arc::downgrade(&view), now);
            let mut dsp = DspEngine::new();
            let tone = tone_packet(1000, 16_384);
            feed_and_poll(&view, &mut slot, &mut dsp, now, 1000, &tone.samples, 2);
            let reply = view.read("run", 5, None, true);
            let ch_off = &reply["snapshot"]["channels"][0]; // source_channel 1
            let ch_delta = &reply["snapshot"]["channels"][1]; // source_channel 0
            let oct_freqs = ch_off["octave"]["frequencies_hz"].as_array().unwrap();
            let idx_1k = oct_freqs.iter().position(|f| (f.as_f64().unwrap() - 1000.0).abs() < 1e-6).unwrap();
            assert_eq!(ch_off["octave"]["lower_limits_db"][idx_1k].as_f64(), Some(70.0));
            assert_eq!(ch_off["octave"]["upper_limits_db"][idx_1k].as_f64(), Some(100.0));
            assert!(ch_off["spectrum"]["lower_limits_db"].is_array());
            assert!(ch_off["spectrum"]["upper_limits_db"].is_array());

            assert!(ch_delta["octave"].get("lower_limits_db").is_none_or(Value::is_null));
            assert!(ch_delta["octave"].get("upper_limits_db").is_none_or(Value::is_null));
            assert!(ch_delta["spectrum"].get("lower_limits_db").is_none_or(Value::is_null));
            assert!(ch_delta["spectrum"].get("upper_limits_db").is_none_or(Value::is_null));
        }

        // Case 2: golden_mode == "absolute" on an ALREADY-RUNNING Hub preview!
        {
            let plan = make_plan("absolute", "absolute", limits_json.clone(), limits_json.clone());
            let hub = Hub::start().unwrap();
            let view = Arc::new(View::new());
            hub.register(&view);
            view.configure(&plan, 73, 1000);
            view.read("run-abs", 5, None, true);

            let tone = tone_packet(1000, 16_384);
            for chunk in 0..4 {
                let slice = &tone.samples[chunk * 4096 * 2..(chunk + 1) * 4096 * 2];
                view.offer(&ProjectedBlock {
                    start_frame: 1000 + (chunk * 4096) as u64,
                    frames: 4096,
                    samples: slice.to_vec().into(),
                });
                thread::sleep(Duration::from_millis(20));
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            let before = loop {
                let r = view.read("run-abs", 5, None, true);
                if r["snapshot"].is_object()
                    && r["snapshot"]["end_frame"] == "17384"
                {
                    break r;
                }
                assert!(Instant::now() < deadline, "preview did not publish initial snapshot");
                thread::sleep(Duration::from_millis(15));
            };
            // Before Golden evidence arrives, absolute limits MUST be omitted (never raw -6/+6)!
            let ch_before = &before["snapshot"]["channels"][0];
            assert!(ch_before["octave"].get("lower_limits_db").is_none_or(Value::is_null));
            assert!(ch_before["octave"].get("upper_limits_db").is_none_or(Value::is_null));
            assert!(ch_before["spectrum"].get("lower_limits_db").is_none_or(Value::is_null));
            assert!(ch_before["spectrum"].get("upper_limits_db").is_none_or(Value::is_null));
            let rev_before = before["revision"].as_str().unwrap().parse::<u64>().unwrap();

            // Freeze real Golden evidence and dispatch async live limit evaluation onto the running preview.
            let goldens = plan.freeze_goldens(dir.path(), "run-abs", &|| false).unwrap();
            let evidence = frozen_golden_references(&goldens, GoldenReferenceTiming::AfterAdmission);
            let canceled = Arc::new(AtomicBool::new(false));
            view.spawn_golden_limits(dir.path(), "run-abs", &plan, Some(&evidence), &canceled);

            let deadline = Instant::now() + Duration::from_secs(3);
            let after = loop {
                let r = view.read("run-abs", 5, Some(rev_before), true);
                if r["snapshot"].is_object()
                    && r["snapshot"]["channels"][0]["octave"]["lower_limits_db"].is_array()
                {
                    break r;
                }
                assert!(Instant::now() < deadline, "golden absolute live limits did not publish");
                thread::sleep(Duration::from_millis(20));
            };
            let ch_after = &after["snapshot"]["channels"][0];
            let oct_freqs = ch_after["octave"]["frequencies_hz"].as_array().unwrap();
            let idx_1k = oct_freqs.iter().position(|f| (f.as_f64().unwrap() - 1000.0).abs() < 1e-6).unwrap();
            let lower_1k = ch_after["octave"]["lower_limits_db"][idx_1k].as_f64().expect("lower 1k");
            let upper_1k = ch_after["octave"]["upper_limits_db"][idx_1k].as_f64().expect("upper 1k");
            assert!((lower_1k - 74.0).abs() <= 0.6, "expected ~74.0 dB (80 - 6), got {lower_1k}");
            assert!((upper_1k - 86.0).abs() <= 0.6, "expected ~86.0 dB (80 + 6), got {upper_1k}");

            let spec_freqs = ch_after["spectrum"]["frequencies_hz"].as_array().unwrap();
            let spec_lowers = ch_after["spectrum"]["lower_limits_db"].as_array().unwrap();
            let spec_uppers = ch_after["spectrum"]["upper_limits_db"].as_array().unwrap();
            assert_eq!(spec_freqs.len(), spec_lowers.len());
            assert_eq!(spec_freqs.len(), spec_uppers.len());
            let peak_upper = spec_uppers
                .iter()
                .filter_map(Value::as_f64)
                .fold(f64::NEG_INFINITY, f64::max);
            assert!(peak_upper >= 82.5 && peak_upper <= 86.6, "expected spectrum peak upper ~86 dB, got {peak_upper}");

            // Channel 0 is in delta mode -> still omits live limit curves!
            let ch_delta = &after["snapshot"]["channels"][1];
            assert!(ch_delta["octave"].get("lower_limits_db").is_none_or(Value::is_null));
            assert!(ch_delta["spectrum"].get("lower_limits_db").is_none_or(Value::is_null));
        }
    }
}
