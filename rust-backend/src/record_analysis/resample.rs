//! Centered polyphase low-pass conversion for offline golden references.

use super::{AnalysisError, MAX_ANALYSIS_SAMPLES, check_cancelled};
use crate::audio_resample::{PolyphaseKernel, RateRatio, ResampleError};

pub(crate) fn resample_reference(
    samples: &[f64],
    source_rate: u32,
    target_rate: u32,
    cancelled: &impl Fn() -> bool,
) -> Result<Vec<f64>, AnalysisError> {
    check_cancelled(cancelled)?;
    if samples.is_empty() || samples.len() > MAX_ANALYSIS_SAMPLES {
        return Err(AnalysisError::Unavailable("黄金样本重采样参数无效"));
    }
    let ratio = RateRatio::new(source_rate, target_rate).map_err(golden_error)?;
    let output_len = ratio
        .output_frames(samples.len() as u64)
        .map_err(golden_error)?;
    if output_len > MAX_ANALYSIS_SAMPLES as u64 {
        return Err(AnalysisError::Unavailable("黄金样本重采样帧数超出处理容量"));
    }
    let mut output = Vec::new();
    output
        .try_reserve_exact(output_len as usize)
        .map_err(|_| AnalysisError::Unavailable("无法分配黄金样本重采样缓冲区"))?;
    if ratio.unchanged() {
        output.extend_from_slice(samples);
        return Ok(output);
    }

    let kernel = PolyphaseKernel::new(ratio, cancelled).map_err(golden_error)?;
    for frame in 0..output_len {
        if frame % 256 == 0 {
            check_cancelled(cancelled)?;
        }
        let support = kernel.support(frame, samples.len() as u64);
        let level = kernel
            .filter(support, |index| samples[index as usize], cancelled)
            .map_err(golden_error)?;
        output.push(level);
    }
    check_cancelled(cancelled)?;
    Ok(output)
}

fn golden_error(error: ResampleError) -> AnalysisError {
    match error {
        ResampleError::Cancelled => AnalysisError::Cancelled,
        ResampleError::InvalidParameters | ResampleError::UnsupportedRatio => {
            AnalysisError::Unavailable("黄金样本重采样参数无效")
        }
        ResampleError::TooManyOutputFrames => {
            AnalysisError::Unavailable("黄金样本重采样帧数超出处理容量")
        }
        ResampleError::AllocationFailed => {
            AnalysisError::Unavailable("无法分配黄金样本重采样滤波器")
        }
        ResampleError::NonFiniteOutput => AnalysisError::Unavailable("黄金样本重采样计算结果无效"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agrees_with_legacy_polyphase_at_both_rate_directions_and_44100_to_48000() {
        let samples = [0.5, 1.0, -0.5, 0.25, -0.125];
        // scipy.signal.resample_poly with its default Kaiser window and zero padding.
        let fixtures: &[(u32, u32, &[f64])] = &[
            (
                8000,
                12000,
                &[
                    0.5003030867768886,
                    1.1638170391282419,
                    0.4713460288670789,
                    -0.5003030867768886,
                    -0.08509153411184721,
                    0.3269938414252037,
                    -0.1250757716942221,
                    -0.17157371773107294,
                ],
            ),
            (
                12000,
                8000,
                &[
                    0.6655678006423782,
                    0.2881047456423451,
                    -0.1364490508859525,
                    0.05272383878135707,
                ],
            ),
            (
                44100,
                48000,
                &[
                    0.5003375574819579,
                    1.0802663490070055,
                    -0.37548030189723597,
                    0.019872031967661387,
                    0.13071300292676957,
                    -0.20207543071037337,
                ],
            ),
        ];
        for &(source_rate, target_rate, expected) in fixtures {
            let actual = resample_reference(&samples, source_rate, target_rate, &|| false).unwrap();
            assert_eq!(actual.len(), expected.len());
            for (value, expected) in actual.iter().zip(expected) {
                assert!((value - expected).abs() < 2e-12, "{value} != {expected}");
            }
        }
    }

    #[test]
    fn bounds_output_and_checks_cancellation() {
        assert!(resample_reference(&[1.0], 1, u32::MAX, &|| false).is_err());
        assert!(matches!(
            resample_reference(&[1.0], 48000, 44100, &|| true),
            Err(AnalysisError::Cancelled)
        ));
    }
}
