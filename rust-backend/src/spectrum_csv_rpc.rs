//! Request shape shared by the current recording and scoped WAV editor.

use jingchen_backend::limit_judgment::Metric;
use jingchen_backend::record_analysis::{AnalysisError, ChannelAnalysis};
use serde_json::{json, Value};

type RpcError = (&'static str, String);

pub(crate) struct SpectrumCsvRequest {
    source_channel: u16,
    metric: Metric,
    visible_hz: Option<[f64; 2]>,
}

impl SpectrumCsvRequest {
    pub(crate) fn parse(params: &Value) -> Result<Self, RpcError> {
        let source_channel = params["source_channel"]
            .as_u64()
            .and_then(|index| u16::try_from(index).ok())
            .ok_or(("INVALID_ARGUMENT", "图表通道无效".into()))?;
        let metric = match params["metric"].as_str() {
            Some("fft") => Metric::Fft,
            Some("octave") => Metric::Octave,
            _ => return Err(("INVALID_ARGUMENT", "请选择频谱或倍频程".into())),
        };
        let visible_hz = params
            .get("visible_hz")
            .map(|bounds| {
                let values = bounds.as_array().filter(|bounds| bounds.len() == 2)?;
                let start = values[0].as_f64()?;
                let end = values[1].as_f64()?;
                (start.is_finite() && end.is_finite() && start < end).then_some([start, end])
            })
            .map(|parsed| parsed.ok_or(("INVALID_ARGUMENT", "图表可见频率范围无效".into())))
            .transpose()?;
        Ok(Self {
            source_channel,
            metric,
            visible_hz,
        })
    }

    pub(crate) fn render(
        &self,
        channels: &[ChannelAnalysis],
        cancelled: &impl Fn() -> bool,
    ) -> Result<Value, RpcError> {
        let lane = channels
            .iter()
            .find(|lane| lane.source_channel == self.source_channel)
            .ok_or(("ANALYSIS_NOT_FOUND", "当前分析没有所选图表通道".into()))?;
        let csv = lane
            .spectrum_csv(self.metric, self.visible_hz, cancelled)
            .map_err(|error| match error {
                AnalysisError::Cancelled => ("ANALYSIS_EXPORT_CANCELLED", "图表导出已取消".into()),
                other => ("ANALYSIS_EXPORT_ERROR", other.to_string()),
            })?;
        Ok(json!({ "csv": csv }))
    }
}
