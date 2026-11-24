//! Centered Kaiser resampling for bounded analysis and finite audio streams.

use std::fmt;

const FILTER_HALF_WIDTH: u64 = 10;
// Common audio ratios use their exact discrete kernel. A fine interpolation
// grid bounds memory for unusual coprime sample rates.
const MAX_KERNEL_RESOLUTION: u64 = 4096;

// Covers the entire supported playback rate range (8–384 kHz).
const MAX_STREAM_RATIO: u64 = 48;
const READ_FRAMES: usize = 512;
// Keep the widest filter window (961 frames) plus one read of lookahead.
const MAX_FILTER_TAPS: usize = (2 * FILTER_HALF_WIDTH * MAX_STREAM_RATIO + 1) as usize;
const HISTORY_FRAMES: usize = (MAX_FILTER_TAPS + READ_FRAMES).next_power_of_two();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResampleError {
    Cancelled,
    InvalidParameters,
    TooManyOutputFrames,
    UnsupportedRatio,
    AllocationFailed,
    NonFiniteOutput,
}

impl fmt::Display for ResampleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Cancelled => "音频重采样已取消",
            Self::InvalidParameters => "音频重采样参数无效",
            Self::TooManyOutputFrames => "音频重采样帧数超出处理容量",
            Self::UnsupportedRatio => "音频重采样比值超出支持范围",
            Self::AllocationFailed => "无法分配音频重采样缓冲区",
            Self::NonFiniteOutput => "音频重采样计算结果无效",
        })
    }
}

impl std::error::Error for ResampleError {}

#[derive(Clone, Copy)]
pub(crate) struct RateRatio {
    up: u64,
    down: u64,
}

impl RateRatio {
    pub(crate) fn new(source_rate: u32, target_rate: u32) -> Result<Self, ResampleError> {
        if source_rate == 0 || target_rate == 0 {
            return Err(ResampleError::InvalidParameters);
        }
        let divisor = gcd(source_rate, target_rate);
        Ok(Self {
            up: u64::from(target_rate / divisor),
            down: u64::from(source_rate / divisor),
        })
    }

    pub(crate) fn output_frames(self, source_frames: u64) -> Result<u64, ResampleError> {
        let numerator = u128::from(source_frames) * u128::from(self.up);
        u64::try_from(numerator.div_ceil(u128::from(self.down)))
            .map_err(|_| ResampleError::TooManyOutputFrames)
    }

    pub(crate) fn unchanged(self) -> bool {
        self.up == self.down
    }

    fn supports_streaming(self) -> bool {
        self.up.max(self.down) <= MAX_STREAM_RATIO * self.up.min(self.down)
    }
}

pub(crate) struct PolyphaseKernel {
    ratio: RateRatio,
    half: u64,
    scale: u64,
    resolution: u64,
    weights: Vec<f64>,
    gain: f64,
}

/// Source indices that intersect one filter window, after zero extension.
pub(crate) struct FilterSupport {
    first: u64,
    last: u64,
    first_offset: i64,
}

impl PolyphaseKernel {
    pub(crate) fn new(
        ratio: RateRatio,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Self, ResampleError> {
        let scale = ratio.up.max(ratio.down);
        let half = FILTER_HALF_WIDTH * scale;
        let resolution = scale.min(MAX_KERNEL_RESOLUTION);
        let grid_half = FILTER_HALF_WIDTH * resolution;
        let mut weights = Vec::new();
        weights
            .try_reserve_exact(grid_half as usize + 1)
            .map_err(|_| ResampleError::AllocationFailed)?;
        let kaiser_normalization = bessel_i0(5.0);
        // Kaiser beta=5 and cutoff at the smaller Nyquist rate match the
        // existing offline filter.
        weights.push(1.0);
        for grid_index in 1..=grid_half {
            if grid_index % 1024 == 0 {
                check_cancelled(cancelled)?;
            }
            let relative_position = grid_index as f64 / grid_half as f64;
            let angle = std::f64::consts::PI * grid_index as f64 / resolution as f64;
            let window = bessel_i0(5.0 * (1.0 - relative_position * relative_position).sqrt())
                / kaiser_normalization;
            weights.push(window * angle.sin() / angle);
        }
        let sum = 1.0 + 2.0 * weights[1..].iter().sum::<f64>();
        let gain = (ratio.up as f64 / scale as f64) * (resolution as f64 / sum);
        Ok(Self {
            ratio,
            half,
            scale,
            resolution,
            weights,
            gain,
        })
    }

    /// `frame` is in the output timeline and `source_frames` is nonzero.
    pub(crate) fn support(&self, frame: u64, source_frames: u64) -> FilterSupport {
        let up = u128::from(self.ratio.up);
        let center = u128::from(frame) * u128::from(self.ratio.down);
        let half = u128::from(self.half);
        let first = center.saturating_sub(half).div_ceil(up);
        let last = ((center + half) / up).min(u128::from(source_frames - 1));
        // A valid output frame is before source_frames * up. Its support is
        // within the source count and each offset is at most `half`.
        FilterSupport {
            first: first as u64,
            last: last as u64,
            first_offset: ((first * up) as i128 - center as i128) as i64,
        }
    }

    pub(crate) fn filter(
        &self,
        support: FilterSupport,
        mut input: impl FnMut(u64) -> f64,
        cancelled: &impl Fn() -> bool,
    ) -> Result<f64, ResampleError> {
        let mut offset = support.first_offset;
        let mut level = 0.0;
        for sample in support.first..=support.last {
            if sample % 4096 == 0 {
                check_cancelled(cancelled)?;
            }
            let weight = if self.resolution == self.scale {
                self.weights[offset.unsigned_abs() as usize]
            } else {
                let position = offset.unsigned_abs() * self.resolution;
                let base = (position / self.scale) as usize;
                let value = self.weights[base];
                let remainder = position % self.scale;
                if remainder == 0 {
                    value
                } else {
                    value + (self.weights[base + 1] - value) * remainder as f64 / self.scale as f64
                }
            };
            // Preserve the exact multiplication order and ascending sum.
            level += input(sample) * weight * self.gain;
            offset += self.ratio.up as i64;
        }
        if !level.is_finite() {
            return Err(ResampleError::NonFiniteOutput);
        }
        Ok(level)
    }
}

/// Finite, one-pass mono resampler. The caller supplies only the samples of
/// its selected source interval, with source frame zero at that interval's
/// start. Filter lookahead stays in the interval; both ends are zero padded.
pub(crate) struct MonoResampler {
    output_frames: u64,
    produced_frames: u64,
    filter: Option<StreamFilter>,
    failed: bool,
}

struct StreamFilter {
    kernel: PolyphaseKernel,
    source_frames: u64,
    read_through: u64,
    history: Vec<f64>,
}

impl MonoResampler {
    pub(crate) fn new(
        source_rate: u32,
        device_rate: u32,
        source_frames: u64,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Self, ResampleError> {
        check_cancelled(cancelled)?;
        let ratio = RateRatio::new(source_rate, device_rate)?;
        if source_frames == 0 {
            return Err(ResampleError::InvalidParameters);
        }
        let output_frames = ratio.output_frames(source_frames)?;
        if !ratio.supports_streaming() {
            return Err(ResampleError::UnsupportedRatio);
        }
        let filter = if ratio.unchanged() {
            None
        } else {
            let kernel = PolyphaseKernel::new(ratio, cancelled)?;
            let mut history = Vec::new();
            history
                .try_reserve_exact(HISTORY_FRAMES)
                .map_err(|_| ResampleError::AllocationFailed)?;
            history.resize(HISTORY_FRAMES, 0.0);
            Some(StreamFilter {
                kernel,
                source_frames,
                read_through: 0,
                history,
            })
        };
        check_cancelled(cancelled)?;
        Ok(Self {
            output_frames,
            produced_frames: 0,
            filter,
            failed: false,
        })
    }

    pub(crate) fn output_frames(&self) -> u64 {
        self.output_frames
    }

    pub(crate) fn produced_frames(&self) -> u64 {
        self.produced_frames
    }

    /// Fills the requested output or the exact remaining output. A source
    /// read may be short, but zero before the declared end is an error. On
    /// error the output slice is unusable and the stream cannot be resumed.
    pub(crate) fn read_frames(
        &mut self,
        output: &mut [f64],
        mut read_source: impl FnMut(&mut [f64]) -> Result<usize, String>,
        cancelled: &impl Fn() -> bool,
    ) -> Result<usize, String> {
        let frames = (self.output_frames - self.produced_frames).min(output.len() as u64) as usize;
        let output = &mut output[..frames];
        if output.is_empty() {
            return Ok(0);
        }
        if self.failed {
            return Err("音频重采样流无法继续".into());
        }
        let result = match &mut self.filter {
            Some(filter) => filter.read(output, self.produced_frames, &mut read_source, cancelled),
            None => read_passthrough(output, &mut read_source, cancelled),
        };
        if let Err(error) = result {
            self.failed = true;
            return Err(error);
        }
        self.produced_frames += frames as u64;
        Ok(frames)
    }
}

impl StreamFilter {
    fn read(
        &mut self,
        output: &mut [f64],
        start: u64,
        read_source: &mut impl FnMut(&mut [f64]) -> Result<usize, String>,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(), String> {
        for (index, output) in output.iter_mut().enumerate() {
            if index % 32 == 0 {
                check_cancelled(cancelled).map_err(|error| error.to_string())?;
            }
            let support = self
                .kernel
                .support(start + index as u64, self.source_frames);
            // The retained source history contains the entire window: its
            // size exceeds the largest window plus one prefetched read.
            while self.read_through <= support.last {
                let offset = history_index(self.read_through);
                let available = (HISTORY_FRAMES - offset).min(READ_FRAMES);
                let frames =
                    (self.source_frames - self.read_through).min(available as u64) as usize;
                let read = read_checked(
                    &mut self.history[offset..offset + frames],
                    read_source,
                    cancelled,
                )?;
                self.read_through += read as u64;
            }
            *output = self
                .kernel
                .filter(
                    support,
                    |frame| self.history[history_index(frame)],
                    cancelled,
                )
                .map_err(|error| error.to_string())?;
        }
        check_cancelled(cancelled).map_err(|error| error.to_string())
    }
}

fn history_index(frame: u64) -> usize {
    (frame % HISTORY_FRAMES as u64) as usize
}

fn read_passthrough(
    mut output: &mut [f64],
    read_source: &mut impl FnMut(&mut [f64]) -> Result<usize, String>,
    cancelled: &impl Fn() -> bool,
) -> Result<(), String> {
    while !output.is_empty() {
        let limit = output.len().min(READ_FRAMES);
        let read = read_checked(&mut output[..limit], read_source, cancelled)?;
        output = &mut output[read..];
    }
    check_cancelled(cancelled).map_err(|error| error.to_string())
}

fn read_checked(
    buffer: &mut [f64],
    read_source: &mut impl FnMut(&mut [f64]) -> Result<usize, String>,
    cancelled: &impl Fn() -> bool,
) -> Result<usize, String> {
    check_cancelled(cancelled).map_err(|error| error.to_string())?;
    let frames = read_source(buffer)?;
    if frames == 0 {
        return Err("重采样音频源在所选片段结束前中断".into());
    }
    let samples = buffer
        .get(..frames)
        .ok_or("重采样音频源返回了超出请求的帧数")?;
    if samples.iter().any(|sample| !sample.is_finite()) {
        return Err("重采样音频源含有无效样本".into());
    }
    Ok(frames)
}

fn check_cancelled(cancelled: &impl Fn() -> bool) -> Result<(), ResampleError> {
    if cancelled() {
        Err(ResampleError::Cancelled)
    } else {
        Ok(())
    }
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

fn bessel_i0(x: f64) -> f64 {
    let quarter_square = x * x / 4.0;
    let mut term = 1.0;
    let mut sum = 1.0;
    for k in 1..=32 {
        term *= quarter_square / f64::from(k * k);
        sum += term;
        if term <= f64::EPSILON * sum {
            break;
        }
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn clip_edges_are_zero_extended_without_asking_for_neighbors() {
        let mut resampler = MonoResampler::new(8_000, 12_000, 1, &|| false).unwrap();
        let mut output = [9.0; 4];
        let mut read = 0;
        let count = resampler
            .read_frames(
                &mut output,
                |dst| {
                    assert_eq!(dst.len(), 1);
                    assert_eq!(read, 0);
                    dst[0] = 1.0;
                    read += 1;
                    Ok(1)
                },
                &|| false,
            )
            .unwrap();
        // scipy.signal.resample_poly([1.0], 3, 2) with zero at both ends.
        let expected = [1.0006061735537772, 0.40965664542719326];
        assert_eq!(count, expected.len());
        assert_eq!(resampler.output_frames(), 2);
        assert_eq!(resampler.produced_frames(), 2);
        for (actual, expected) in output.into_iter().zip(expected) {
            assert!((actual - expected).abs() < 2e-12, "{actual} != {expected}");
        }
        assert_eq!(output[2..], [9.0, 9.0]);
        assert_eq!(
            resampler
                .read_frames(&mut output, |_| panic!("read outside clip"), &|| false)
                .unwrap(),
            0
        );
    }

    #[test]
    fn wrapped_history_matches_centered_reference_for_arbitrary_short_reads() {
        let samples: Vec<_> = (0..4_157)
            .map(|frame| (f64::from(frame) * 0.013).sin() + f64::from(frame % 31) * 0.01)
            .collect();
        // Common conversion, widest downsampling window and interpolation
        // on the bounded phase grid for a coprime pair.
        for (source_rate, target_rate) in [(44_100, 48_000), (384_000, 8_000), (47_999, 48_000)] {
            let mut stream =
                MonoResampler::new(source_rate, target_rate, samples.len() as u64, &|| false)
                    .unwrap();
            let ratio = RateRatio::new(source_rate, target_rate).unwrap();
            let reference = PolyphaseKernel::new(ratio, &|| false).unwrap();
            let mut source_pos = 0;
            let mut batches = [1, 309, 17, 512].into_iter().cycle();
            let mut dst = [0.0; 602];
            let mut output_frame = 0;
            assert_eq!(
                stream
                    .read_frames(&mut [], |_| panic!("read for empty output"), &|| false)
                    .unwrap(),
                0
            );
            loop {
                let limit = batches.next().unwrap();
                let count = stream
                    .read_frames(
                        &mut dst[..limit],
                        |buffer| {
                            assert!(buffer.len() <= READ_FRAMES);
                            assert!(buffer.len() <= samples.len() - source_pos);
                            let n = buffer.len().min(source_pos % 137 + 1);
                            buffer[..n].copy_from_slice(&samples[source_pos..source_pos + n]);
                            source_pos += n;
                            Ok(n)
                        },
                        &|| false,
                    )
                    .unwrap();
                if count == 0 {
                    break;
                }
                for &sample in &dst[..count] {
                    let support = reference.support(output_frame, samples.len() as u64);
                    let expected = reference
                        .filter(support, |frame| samples[frame as usize], &|| false)
                        .unwrap();
                    assert_eq!(sample.to_bits(), expected.to_bits());
                    output_frame += 1;
                }
                assert_eq!(stream.produced_frames(), output_frame);
            }
            assert_eq!(source_pos, samples.len());
            assert_eq!(output_frame, stream.output_frames());
        }
    }

    #[test]
    fn equal_rates_preserve_pcm_bits_and_short_reads() {
        let samples = [-0.0_f64, f64::from_bits(1), 0.67];
        let mut stream = MonoResampler::new(48_000, 48_000, 3, &|| false).unwrap();
        assert!(stream.filter.is_none());
        let mut input = samples.into_iter();
        let mut output = [9.0_f64; 5];
        let count = stream
            .read_frames(
                &mut output,
                |dst| {
                    assert_eq!(dst.len(), input.len());
                    dst[0] = input.next().unwrap();
                    Ok(1)
                },
                &|| false,
            )
            .unwrap();
        assert_eq!(count, samples.len());
        assert_eq!(
            output[..count]
                .iter()
                .map(|s| s.to_bits())
                .collect::<Vec<_>>(),
            samples.map(f64::to_bits)
        );
        assert_eq!(output[count..], [9.0, 9.0]);
    }

    #[test]
    fn limits_rate_ratio_and_checks_large_frame_arithmetic() {
        for (source_rate, target_rate, count) in [(8_000, 384_000, 96), (384_000, 8_000, 1)] {
            assert_eq!(
                MonoResampler::new(source_rate, target_rate, 2, &|| false)
                    .unwrap()
                    .output_frames(),
                count
            );
        }
        assert!(matches!(
            MonoResampler::new(384_000, 7_999, 1, &|| false),
            Err(ResampleError::UnsupportedRatio)
        ));
        assert!(matches!(
            MonoResampler::new(7_999, 384_000, 1, &|| false),
            Err(ResampleError::UnsupportedRatio)
        ));
        assert!(matches!(
            MonoResampler::new(0, 48_000, 1, &|| false),
            Err(ResampleError::InvalidParameters)
        ));
        assert!(matches!(
            MonoResampler::new(48_000, 48_000, 0, &|| false),
            Err(ResampleError::InvalidParameters)
        ));
        assert!(matches!(
            MonoResampler::new(1, 2, u64::MAX, &|| false),
            Err(ResampleError::TooManyOutputFrames)
        ));
        let ratio = RateRatio::new(384_000, 8_000).unwrap();
        let frames = ratio.output_frames(u64::MAX).unwrap();
        let kernel = PolyphaseKernel::new(ratio, &|| false).unwrap();
        let support = kernel.support(frames - 1, u64::MAX);
        assert_eq!(support.last, u64::MAX - 1);
        assert!(support.last - support.first < MAX_FILTER_TAPS as u64);
        assert!(
            kernel
                .filter(support, |_| 0.5, &|| false)
                .unwrap()
                .is_finite()
        );
    }

    #[test]
    fn invalid_sources_fail_without_reporting_output_progress() {
        for target_rate in [44_100, 48_000] {
            let new = || MonoResampler::new(48_000, target_rate, 10, &|| false).unwrap();
            let mut output = [0.0; 10];
            let mut short = new();
            let mut reads = 0;
            assert!(
                short
                    .read_frames(
                        &mut output,
                        |dst| {
                            reads += 1;
                            dst[0] = 0.5;
                            Ok(usize::from(reads == 1))
                        },
                        &|| false
                    )
                    .is_err()
            );
            assert_eq!(reads, 2);
            assert_eq!(short.produced_frames(), 0);
            assert!(
                short
                    .read_frames(&mut output, |_| panic!("resume after failed read"), &|| {
                        false
                    })
                    .is_err()
            );

            let mut oversized = new();
            assert!(
                oversized
                    .read_frames(&mut output, |dst| Ok(dst.len() + 1), &|| false)
                    .is_err()
            );
            let mut nonfinite = new();
            assert!(
                nonfinite
                    .read_frames(
                        &mut output,
                        |dst| {
                            dst[0] = f64::NAN;
                            Ok(1)
                        },
                        &|| false
                    )
                    .is_err()
            );
            let mut failing = new();
            assert_eq!(
                failing.read_frames(&mut output, |_| Err("read failed".into()), &|| false),
                Err("read failed".into())
            );
        }
    }

    #[test]
    fn cancellation_stops_kernel_creation_and_repeated_short_reads() {
        let polls = Cell::new(0);
        let cancel_kernel = || {
            polls.set(polls.get() + 1);
            polls.get() >= 3
        };
        assert!(matches!(
            MonoResampler::new(47_999, 48_000, 8, &cancel_kernel),
            Err(ResampleError::Cancelled)
        ));

        for target_rate in [44_100, 48_000] {
            let mut stream = MonoResampler::new(48_000, target_rate, 2_048, &|| false).unwrap();
            let stop = Cell::new(false);
            let mut calls = 0;
            let result = stream.read_frames(
                &mut [0.0; 1024],
                |buffer| {
                    calls += 1;
                    buffer[0] = 1.0;
                    stop.set(true);
                    Ok(1)
                },
                &|| stop.get(),
            );
            assert_eq!(result, Err(ResampleError::Cancelled.to_string()));
            assert_eq!(calls, 1);
            assert_eq!(stream.produced_frames(), 0);
        }
    }

    #[test]
    fn exact_grid_polyphase_fast_path_matches_general_interpolation_formula() {
        for (source_rate, target_rate) in [(44_100, 48_000), (48_000, 44_100), (16_000, 48_000)] {
            let ratio = RateRatio::new(source_rate, target_rate).unwrap();
            let kernel = PolyphaseKernel::new(ratio, &|| false).unwrap();
            assert_eq!(kernel.resolution, kernel.scale);
            let source: Vec<f64> = (0..1024).map(|i| (i as f64 * 0.13).sin()).collect();
            for frame in [0u64, 1, 7, 160, 511] {
                let fast = kernel.filter(kernel.support(frame, source.len() as u64), |idx| source[idx as usize], &|| false).unwrap();
                let support = kernel.support(frame, source.len() as u64);
                let mut offset = support.first_offset;
                let mut slow = 0.0;
                for sample in support.first..=support.last {
                    let position = offset.unsigned_abs() * kernel.resolution;
                    let base = (position / kernel.scale) as usize;
                    let value = kernel.weights[base];
                    let remainder = position % kernel.scale;
                    let weight = if remainder == 0 {
                        value
                    } else {
                        value + (kernel.weights[base + 1] - value) * remainder as f64 / kernel.scale as f64
                    };
                    slow += source[sample as usize] * weight * kernel.gain;
                    offset += kernel.ratio.up as i64;
                }
                assert_eq!(fast.to_bits(), slow.to_bits(), "{source_rate}->{target_rate} frame {frame}");
            }
        }
    }
}
