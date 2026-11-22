use serde_json::Value;

use crate::audio::frames_for_duration;

use super::{analysis_window_frames, value_number, AnalysisError};

#[derive(Clone, Copy, Debug)]
pub struct GoldenFrameOptions {
    preferred: u64,
    analysis_window: u64,
}

impl GoldenFrameOptions {
    pub fn preferred(self) -> u64 {
        self.preferred
    }

    pub fn accepts(self, frames: u64) -> bool {
        frames != 0 && (frames == self.preferred || frames == self.analysis_window)
    }

    pub(super) fn for_window(
        config: &Value,
        sample_rate: u32,
        window_frames: u64,
    ) -> Result<Self, AnalysisError> {
        let duration = value_number(config.get("analysis_duration"))
            .ok_or(AnalysisError::Unavailable("配置缺少有效的分析时长"))?;
        // Legacy WAVs were cropped using Python round(duration * rate),
        // while measured data and early Rust clips used truncated endpoints.
        let preferred = (duration * f64::from(sample_rate)).round_ties_even();
        if !(1.0..(u64::MAX as f64)).contains(&preferred) || window_frames == 0 {
            return Err(AnalysisError::Unavailable(
                "黄金样本的分析窗口为空或超出范围",
            ));
        }
        Ok(Self {
            preferred: preferred as u64,
            analysis_window: window_frames,
        })
    }
}

/// The frame counts accepted for a reference attached to this configuration.
/// New references use the legacy cropped length so their packages remain portable.
pub fn golden_frame_options(
    config: &Value,
    sample_rate: u32,
) -> Result<GoldenFrameOptions, AnalysisError> {
    let duration = value_number(config.get("record_duration"))
        .filter(|duration| *duration > 0.0)
        .ok_or(AnalysisError::Unavailable("配置缺少有效的录音时长"))?;
    let recorded = frames_for_duration(sample_rate, duration)
        .map_err(|_| AnalysisError::Unavailable("配置的录音帧数无效"))?;
    let analysis = analysis_window_frames(config, sample_rate, recorded)?;
    GoldenFrameOptions::for_window(
        config,
        sample_rate,
        analysis.end.saturating_sub(analysis.start),
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn accepts_the_legacy_clip_and_existing_rust_clip_for_a_fractional_endpoint() {
        let config = json!({ "record_duration": 0.2, "analysis_duration": 0.106, "analysis_window_offset_ms": 1 });
        let window = analysis_window_frames(&config, 44_100, 8820).unwrap();
        assert_eq!(window, 44..4718);
        let options = golden_frame_options(&config, 44_100).unwrap();
        assert_eq!(options.preferred(), 4675);
        assert!(options.accepts(4675));
        assert!(options.accepts(4674));
        assert!(!options.accepts(4673));
    }
}
