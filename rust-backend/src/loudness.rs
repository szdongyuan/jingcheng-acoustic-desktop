//! Free-field Zwicker loudness with the application's reduced 150 Hz dynamics.
//!
//! The third-octave and Bark model are adapted from MoSQITo v1.2.1. See
//! `licenses/MoSQITo-Apache-2.0.txt` for the upstream license. This streaming
//! implementation evaluates causal band envelopes at each reporting instant.

use std::fmt;

use crate::dsp::REF_PRESSURE;

mod live;
mod model;
mod model_tables;
#[cfg(test)]
mod tests;

pub use live::{LiveLoudness, LiveLoudnessError};

use model::{critical_band_core, spread_on_bark, BANDS, CORE_BANDS};
use model_tables::{FILTER_FEEDBACK_DELTAS, FILTER_GAIN};

/// Input rate in frames per second. Each frame is one calibrated pressure value.
pub const LOUDNESS_SAMPLE_RATE: u32 = 48_000;
/// Output rate in observations per second.
pub const LOUDNESS_TRACE_RATE: u32 = 150;
const TRACE_PERIOD_FRAMES: u64 = (LOUDNESS_SAMPLE_RATE / LOUDNESS_TRACE_RATE) as u64;
const TEMPORAL_SUBSTEPS: u32 = 12;
const BAND_POWER_FLOOR: f64 = 1e-12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoudnessError {
    NonFinitePressure,
    LowFrequencyLevelOutOfRange,
    NumericalOverflow,
    FrameOverflow,
}

impl fmt::Display for LoudnessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NonFinitePressure => "loudness input contains non-finite pressure",
            Self::LowFrequencyLevelOutOfRange => {
                "loudness model supports levels up to 120 dB in its 25–250 Hz bands"
            }
            Self::NumericalOverflow => "loudness calculation overflowed",
            Self::FrameOverflow => "loudness input frame count overflowed",
        })
    }
}

impl std::error::Error for LoudnessError {}

/// One channel of calibrated, contiguous 48 kHz pressure samples in pascals.
///
/// State and work per frame have fixed bounds. Construct a new meter after a
/// discontinuity. Feed it the prefix of a recording before evaluating a
/// selection to preserve the filter state at the start of the selection.
pub struct LoudnessMeter {
    band_envelopes: [BandEnvelope; BANDS],
    temporal: TemporalModel,
    reference_db: f64,
    next_frame: u64,
    error: Option<LoudnessError>,
}

impl LoudnessMeter {
    pub fn new() -> Self {
        Self {
            band_envelopes: std::array::from_fn(BandEnvelope::new),
            temporal: TemporalModel::new(),
            reference_db: 20.0 * REF_PRESSURE.log10(),
            next_frame: 0,
            error: None,
        }
    }

    /// Emits sones at zero-based input frames 0, 320, 640, and so on, as
    /// soon as the corresponding sample has been processed. No flush is needed.
    /// An error invalidates the stream, including any results of that call.
    pub fn push(
        &mut self,
        pressure: &[f64],
        emit: impl FnMut(u64, f64),
    ) -> Result<(), LoudnessError> {
        if let Some(error) = self.error {
            return Err(error);
        }
        let result = self.process(pressure, emit);
        if let Err(error) = result {
            self.error = Some(error);
        }
        result
    }

    fn process(
        &mut self,
        pressure: &[f64],
        mut emit: impl FnMut(u64, f64),
    ) -> Result<(), LoudnessError> {
        let end = self
            .next_frame
            .checked_add(pressure.len() as u64)
            .ok_or(LoudnessError::FrameOverflow)?;
        for (frame, &sample) in (self.next_frame..end).zip(pressure) {
            if !sample.is_finite() {
                return Err(LoudnessError::NonFinitePressure);
            }
            for band in &mut self.band_envelopes {
                band.push(sample)?;
            }
            if frame % TRACE_PERIOD_FRAMES == 0 {
                let levels_db = self.band_envelopes.each_ref().map(|band| {
                    10.0 * (band.power[2] + BAND_POWER_FLOOR).log10() - self.reference_db
                });
                let core = critical_band_core(&levels_db)?;
                let sones = self.temporal.push(core)?;
                emit(frame, sones);
            }
        }
        self.next_frame = end;
        Ok(())
    }
}

impl Default for LoudnessMeter {
    fn default() -> Self {
        Self::new()
    }
}

struct BandEnvelope {
    gain: f64,
    sections: [Biquad; 3],
    envelope_decay: f64,
    power: [f64; 3],
}

impl BandEnvelope {
    fn new(band: usize) -> Self {
        let center_hz = 1000.0 * 10.0_f64.powf((band as f64 - 16.0) / 10.0);
        let envelope_tau = 2.0 / (3.0 * center_hz.min(1000.0));
        let envelope_decay = (-1.0 / (f64::from(LOUDNESS_SAMPLE_RATE) * envelope_tau)).exp();
        Self {
            gain: FILTER_GAIN[band],
            sections: std::array::from_fn(|section| {
                let [a1_delta, a2_delta] = FILTER_FEEDBACK_DELTAS[band][section];
                Biquad {
                    b1: [2.0, 0.0, -2.0][section],
                    b2: [1.0, -1.0, 1.0][section],
                    a1: -2.0 - a1_delta,
                    a2: 1.0 - a2_delta,
                    delay: [0.0; 2],
                }
            }),
            envelope_decay,
            power: [0.0; 3],
        }
    }

    #[inline]
    fn push(&mut self, pressure: f64) -> Result<(), LoudnessError> {
        let mut band_pressure = pressure * self.gain;
        for section in &mut self.sections {
            band_pressure = section.push(band_pressure);
        }
        let mut power = band_pressure * band_pressure;
        let envelope_gain = 1.0 - self.envelope_decay;
        for previous in &mut self.power {
            power = envelope_gain * power + self.envelope_decay * *previous;
            *previous = power;
        }
        if power.is_finite() {
            Ok(())
        } else {
            Err(LoudnessError::NumericalOverflow)
        }
    }
}

struct Biquad {
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    delay: [f64; 2],
}

impl Biquad {
    #[inline]
    fn push(&mut self, input: f64) -> f64 {
        let output = input + self.delay[0];
        self.delay[0] = self.b1 * input - self.a1 * output + self.delay[1];
        self.delay[1] = self.b2 * input - self.a2 * output;
        output
    }
}

#[derive(Clone, Copy, Default)]
struct DecayState {
    output: f64,
    retention: f64,
}

struct DecayCoefficients {
    retained_from_output: f64,
    retained_from_retention: f64,
    output_from_output: f64,
    output_from_retention: f64,
    long_decay: f64,
    retention_decay: f64,
}

impl DecayCoefficients {
    fn new(dt: f64) -> Self {
        let short = 0.005_f64;
        let long = 0.015;
        let variable = 0.075;
        let p = (variable + long) / (variable * short);
        let q = 1.0 / (short * variable);
        let discriminant = (p * p / 4.0 - q).sqrt();
        let lambda_1 = -p / 2.0 + discriminant;
        let lambda_2 = -p / 2.0 - discriminant;
        let d = variable * (lambda_1 - lambda_2);
        let e1 = (lambda_1 * dt).exp();
        let e2 = (lambda_2 * dt).exp();
        let v1 = 1.0 + variable * lambda_1;
        let v2 = 1.0 + variable * lambda_2;
        let difference = (e1 - e2) / d;
        Self {
            retained_from_output: difference,
            retained_from_retention: (v2 * e1 - v1 * e2) / d,
            output_from_output: (v1 * e1 - v2 * e2) / d,
            output_from_retention: v1 * v2 * difference,
            long_decay: (-dt / long).exp(),
            retention_decay: (-dt / variable).exp(),
        }
    }
}

impl DecayState {
    fn push(&mut self, input: f64, coefficients: &DecayCoefficients) -> f64 {
        let Self { output, retention } = *self;
        let discharging = output > retention;
        let decayed = if discharging {
            output * coefficients.output_from_output
                - retention * coefficients.output_from_retention
        } else {
            output * coefficients.long_decay
        };
        self.output = input.max(decayed);
        self.retention = self.output;
        if discharging && input < output {
            let retained = output * coefficients.retained_from_output
                - retention * coefficients.retained_from_retention;
            self.retention = retained.min(self.output);
        }
        if input >= output && !((input - output) < 1e-5 && self.output <= retention) {
            self.retention = input + (retention - input) * coefficients.retention_decay;
        }
        self.output
    }
}

struct TemporalModel {
    bands: [DecayState; CORE_BANDS],
    previous_core: Option<[f64; CORE_BANDS]>,
    previous_spread: f64,
    coefficients: DecayCoefficients,
    fast_decay: f64,
    slow_decay: f64,
    fast: f64,
    slow: f64,
}

impl TemporalModel {
    fn new() -> Self {
        let dt = 1.0 / f64::from(LOUDNESS_TRACE_RATE * TEMPORAL_SUBSTEPS);
        Self {
            bands: [DecayState::default(); CORE_BANDS],
            previous_core: None,
            previous_spread: 0.0,
            coefficients: DecayCoefficients::new(dt),
            fast_decay: (-dt / 0.0035).exp(),
            slow_decay: (-dt / 0.070).exp(),
            fast: 0.0,
            slow: 0.0,
        }
    }

    fn push(&mut self, core: [f64; CORE_BANDS]) -> Result<f64, LoudnessError> {
        let previous_core = self.previous_core.replace(core);
        if let Some(mut interpolated) = previous_core {
            let steps: [f64; CORE_BANDS] = std::array::from_fn(|band| {
                (core[band] - interpolated[band]) / f64::from(TEMPORAL_SUBSTEPS)
            });
            for _ in 1..TEMPORAL_SUBSTEPS {
                for ((state, input), step) in
                    self.bands.iter_mut().zip(&mut interpolated).zip(steps)
                {
                    *input += step;
                    state.push(*input, &self.coefficients);
                }
            }
        }
        // The final substep is exactly on the reporting frame.
        let endpoint =
            std::array::from_fn(|band| self.bands[band].push(core[band], &self.coefficients));
        let spread = spread_on_bark(&endpoint);
        if previous_core.is_some() {
            let step = (spread - self.previous_spread) / f64::from(TEMPORAL_SUBSTEPS);
            let mut interpolated = self.previous_spread;
            for _ in 1..TEMPORAL_SUBSTEPS {
                interpolated += step;
                self.smooth(interpolated);
            }
        }
        self.smooth(spread);
        self.previous_spread = spread;
        let weighted = 0.47 * self.fast + 0.53 * self.slow;
        if weighted.is_finite() && weighted >= 0.0 {
            Ok(weighted)
        } else {
            Err(LoudnessError::NumericalOverflow)
        }
    }

    fn smooth(&mut self, sones: f64) {
        self.fast = (1.0 - self.fast_decay) * sones + self.fast_decay * self.fast;
        self.slow = (1.0 - self.slow_decay) * sones + self.slow_decay * self.slow;
    }
}
