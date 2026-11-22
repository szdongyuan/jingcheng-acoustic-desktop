//! Bounded exact real-input FFT for the isolated whole-window vibration task.

use std::f64::consts::TAU;
use std::mem::size_of;

use rustfft::{algorithm::Radix4, num_complex::Complex, Fft, FftDirection};

use super::{check_cancelled, reserved_vec, Result, VibrationError, CANCEL_CHECK_SAMPLES};

pub(super) const MAX_FRAMES: usize = 1 << 23;
const COLUMN_TILE: usize = 16;
const MAX_AXIS: usize = 1 << 12;
const AUXILIARY_BYTES: u64 = 4 * 1024 * 1024;

pub(super) fn workspace_bytes(frames: u64) -> Option<u64> {
    if frames > MAX_FRAMES as u64 {
        return None;
    }
    let fft_len = (frames * 4).next_power_of_two();
    // Caller input plus the sole large transform vector, with one complex
    // value per two real samples (including the specified zero padding).
    Some(
        frames * size_of::<f64>() as u64
            + fft_len / 2 * size_of::<Complex<f64>>() as u64
            + AUXILIARY_BYTES,
    )
}

pub(super) struct PackedRealFft {
    values: Vec<Complex<f64>>,
    columns: usize,
    rows: usize,
}

impl PackedRealFft {
    pub(super) fn zeroed(fft_len: usize, cancelled: &impl Fn() -> bool) -> Result<Self> {
        let packed_len = fft_len / 2;
        if fft_len < 2 || !fft_len.is_power_of_two() || fft_len > MAX_FRAMES * 4 {
            return Err(VibrationError::FftTooLarge);
        }
        let columns = 1 << (packed_len.trailing_zeros() / 2);
        let rows = packed_len / columns;
        let mut values = reserved_vec(packed_len)?;
        while values.len() < packed_len {
            check_cancelled(cancelled)?;
            let zero_end = (values.len() + CANCEL_CHECK_SAMPLES).min(packed_len);
            values.resize(zero_end, Complex::new(0.0, 0.0));
        }
        Ok(Self {
            values,
            columns,
            rows,
        })
    }

    pub(super) fn set_sample(&mut self, index: usize, sample: f64) {
        let value = &mut self.values[index / 2];
        if index % 2 == 0 {
            value.re = sample;
        } else {
            value.im = sample;
        }
    }

    pub(super) fn transform(&mut self, cancelled: &impl Fn() -> bool) -> Result<()> {
        check_cancelled(cancelled)?;
        let Self {
            values,
            columns,
            rows,
        } = self;
        let (columns, rows) = (*columns, *rows);
        if columns > MAX_AXIS || rows > MAX_AXIS {
            return Err(VibrationError::FftTooLarge);
        }
        // Select the explicit scalar recipe. In RustFFT 6.4.1 each Radix4
        // constructor reserves at most twice its axis in complex twiddles
        // (length below one axis) and uses a fixed-size base butterfly.
        // Include the temporary vector during conversion into a boxed slice.
        // Two plans, one axis of scratch and at most 16 columns of staging
        // at 4096 points fit in AUXILIARY_BYTES without CPU-specific recipes.
        let column_fft = Radix4::new(rows, FftDirection::Forward);
        let row_fft = Radix4::new(columns, FftDirection::Forward);
        let scratch_len = column_fft
            .get_inplace_scratch_len()
            .max(row_fft.get_inplace_scratch_len());
        if scratch_len > MAX_AXIS {
            return Err(VibrationError::FftTooLarge);
        }
        let mut scratch = reserved_vec(scratch_len)?;
        scratch.resize(scratch_len, Complex::new(0.0, 0.0));
        let tile_columns = columns.min(COLUMN_TILE);
        let tile_len = rows * tile_columns;
        let mut tile = reserved_vec(tile_len)?;
        tile.resize(tile_len, Complex::new(0.0, 0.0));
        // Input indices are p + columns*q. Transform q first, in small tiles
        // to reuse cache lines across adjacent columns and bound scratch.
        for first in (0..columns).step_by(tile_columns) {
            check_cancelled(cancelled)?;
            let end = (first + tile_columns).min(columns);
            let tile = &mut tile[..(end - first) * rows];
            for (q, row) in values.chunks_exact(columns).enumerate() {
                for (column, value) in row[first..end].iter().enumerate() {
                    tile[column * rows + q] = *value;
                }
            }
            column_fft.process_with_scratch(tile, &mut scratch);
            for (q, row) in values.chunks_exact_mut(columns).enumerate() {
                for (column, value) in row[first..end].iter_mut().enumerate() {
                    *value = tile[column * rows + q];
                }
            }
        }
        let angle_step = -TAU / values.len() as f64;
        // The k-th row holds the k-th frequency of each column. Multiply by
        // exp(-2*pi*i*p*k/(rows*columns)) and transform p. Row k, column j now
        // holds FFT bin k + rows*j, so no large transpose buffer is needed.
        for (k, row) in values.chunks_exact_mut(columns).enumerate() {
            check_cancelled(cancelled)?;
            for (p, value) in row.iter_mut().enumerate() {
                if k != 0 && p != 0 {
                    *value *= forward_twiddle((k * p) as f64 * angle_step);
                }
            }
            row_fft.process_with_scratch(row, &mut scratch);
        }
        check_cancelled(cancelled)
    }

    fn packed_bin(&self, index: usize) -> Complex<f64> {
        self.values[(index % self.rows) * self.columns + index / self.rows]
    }

    pub(super) fn bin(&self, index: usize) -> Complex<f64> {
        let half_len = self.values.len();
        // The packed zero bin holds the sum of the even and odd real samples.
        // Their sum and difference give the two self-conjugate real bins.
        if index == 0 || index == half_len {
            let first = self.values[0];
            let signed_imaginary = if index == 0 { first.im } else { -first.im };
            return Complex::new(first.re + signed_imaginary, 0.0);
        }
        let positive = self.packed_bin(index);
        if index == half_len / 2 {
            return positive.conj(); // exp(-2*pi*i*k/N) is exactly -i.
        }
        // Split the packed transform into even and odd sub-transforms using
        // conjugate symmetry, then combine on the original real FFT grid.
        let left = positive * 0.5;
        let right = self.packed_bin(half_len - index).conj() * 0.5;
        let difference = left - right;
        let odd = Complex::new(difference.im, -difference.re);
        let twiddle = forward_twiddle(-TAU * index as f64 / (2 * half_len) as f64);
        left + right + twiddle * odd
    }
}

fn forward_twiddle(angle: f64) -> Complex<f64> {
    let (sin, cos) = angle.sin_cos();
    Complex::new(cos, sin)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustfft::FftPlanner;

    #[test]
    fn packed_grid_matches_every_positive_bin_of_the_direct_fft() {
        let mut direct = FftPlanner::<f64>::new();
        for fft_len in [8, 16, 32, 64, 128, 512, 2048] {
            let mut packed = PackedRealFft::zeroed(fft_len, &|| false).unwrap();
            let mut expected = vec![Complex::new(0.0, 0.0); fft_len];
            // An odd number of real samples exercises the last packed slot.
            for (index, value) in expected.iter_mut().enumerate().take(fft_len / 4 - 1) {
                let index_as_float = index as f64;
                let sample = 0.25 + (index_as_float * 0.717).sin() + (index_as_float * 1.741).cos();
                packed.set_sample(index, sample);
                value.re = sample;
            }
            packed.transform(&|| false).unwrap();
            direct.plan_fft_forward(fft_len).process(&mut expected);
            for (index, &expected) in expected.iter().take(fft_len / 2 + 1).enumerate() {
                let error = (packed.bin(index) - expected).norm();
                assert!(
                    error <= 1e-11 * expected.norm().max(1.0),
                    "{fft_len} bin {index}: error {error}"
                );
            }
        }
    }

    #[test]
    fn packed_transform_cancels_between_column_tiles() {
        let mut packed = PackedRealFft::zeroed(2048, &|| false).unwrap();
        let calls = std::cell::Cell::new(0);
        let cancel_on_second_tile = || {
            calls.set(calls.get() + 1);
            calls.get() > 2
        };
        assert_eq!(
            packed.transform(&cancel_on_second_tile),
            Err(VibrationError::Cancelled)
        );
    }
}
