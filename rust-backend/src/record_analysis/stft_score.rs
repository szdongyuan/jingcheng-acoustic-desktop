//! Legacy STFT spectrum-score wire representation retained for compatibility.
//! Active DSP analysis no longer computes or emits STFT spectrum scores.

use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct ScoreTrace {
    pub times_sec: Vec<f64>,
    pub scores: Vec<f64>,
    pub summary_score: f64,
    pub summary_mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub percentile: Option<f64>,
}
