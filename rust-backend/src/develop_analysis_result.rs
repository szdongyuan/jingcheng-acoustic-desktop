//! Project the measured DSP and verified AI outcomes into develop history.

use std::collections::{BTreeMap, BTreeSet};

use jingchen_backend::develop_analysis_inputs::seconds_to_frame;
use jingchen_backend::legacy_channel::float_value;
use jingchen_backend::legacy_config::{parse_config_channel_roles, validate_frozen_channel_roles, MAX_SELECTED_CHANNELS};
use jingchen_backend::limit_judgment::parse_json_tables;
use jingchen_backend::record_analysis::{
    ChannelAnalysis, ChannelRole, CheckStatus, FrequencySeries, JudgmentCheck, JudgmentMetric,
    JudgmentStatus, RecordAnalysis, SteadySegmentStatus,
};
use jingchen_backend::record_analysis::imported::ChannelAssignment;
use jingchen_backend::steady_segment::{AggregationMode, CONFIG_KEY};
use serde_json::{json, Map, Value};

use crate::{
    develop_ai_analysis::{
        requires_ai, verify_saved_ai, DevelopAiResult, SavedAiReview, VerifiedAiVerdict,
    },
    develop_analysis_store::InitialAttempt,
};

pub(crate) struct ProjectedResult {
    pub(crate) judgment: &'static str,
    pub(crate) result: Value,
}

#[derive(Clone, Copy)]
struct Metric {
    kind: JudgmentMetric,
    key: &'static str,
    label: &'static str,
    spectrum_limits: Option<&'static str>,
}

const METRICS: [Metric; 6] = [
    Metric {
        kind: JudgmentMetric::Spl,
        key: "spl",
        label: "SPL",
        spectrum_limits: None,
    },
    Metric {
        kind: JudgmentMetric::SplAverage,
        key: "spl_average",
        label: "平均SPL",
        spectrum_limits: None,
    },
    Metric {
        kind: JudgmentMetric::Loudness,
        key: "loudness",
        label: "Loudness",
        spectrum_limits: None,
    },
    Metric {
        kind: JudgmentMetric::LoudnessAverage,
        key: "loudness_average",
        label: "平均Loudness",
        spectrum_limits: None,
    },
    Metric {
        kind: JudgmentMetric::Fft,
        key: "fft",
        label: "FFT",
        spectrum_limits: Some("fft_band_limits"),
    },
    Metric {
        kind: JudgmentMetric::Octave,
        key: "octave",
        label: "倍频程",
        spectrum_limits: Some("oct_band_limits"),
    },
];

const SEGMENT_METRICS: [[Metric; 4]; 2] = [
    [
        segment_metric(JudgmentMetric::SplSegment3, "spl_segment3", "第 3 段 SPL"),
        segment_metric(
            JudgmentMetric::SplAverageSegment3,
            "spl_average_segment3",
            "第 3 段平均 SPL",
        ),
        segment_metric(
            JudgmentMetric::LoudnessSegment3,
            "loudness_segment3",
            "第 3 段 Loudness",
        ),
        segment_metric(
            JudgmentMetric::LoudnessAverageSegment3,
            "loudness_average_segment3",
            "第 3 段平均 Loudness",
        ),
    ],
    [
        segment_metric(JudgmentMetric::SplSegment4, "spl_segment4", "第 4 段 SPL"),
        segment_metric(
            JudgmentMetric::SplAverageSegment4,
            "spl_average_segment4",
            "第 4 段平均 SPL",
        ),
        segment_metric(
            JudgmentMetric::LoudnessSegment4,
            "loudness_segment4",
            "第 4 段 Loudness",
        ),
        segment_metric(
            JudgmentMetric::LoudnessAverageSegment4,
            "loudness_average_segment4",
            "第 4 段平均 Loudness",
        ),
    ],
];
const STEADY_METRIC: Metric = segment_metric(
    JudgmentMetric::SteadySegment,
    "steady_segment",
    "4 段平稳段",
);

const fn segment_metric(kind: JudgmentMetric, key: &'static str, label: &'static str) -> Metric {
    Metric {
        kind,
        key,
        label,
        spectrum_limits: None,
    }
}

#[cfg(test)]
pub(crate) fn project(
    analysis: &RecordAnalysis,
    config_id: i64,
    frozen_envelope: &Value,
    captured_duration_sec: f64,
) -> Result<Option<ProjectedResult>, &'static str> {
    project_result(
        analysis,
        config_id,
        frozen_envelope,
        captured_duration_sec,
        None,
        None,
        None,
    )
}

fn verify_ai_for_attempt(
    ai: Option<&DevelopAiResult>,
    attempt: &InitialAttempt,
    frozen_envelope: &Value,
) -> Result<Option<(VerifiedAiVerdict, Value)>, &'static str> {
    let Some(ai) = ai else {
        return Ok(None);
    };
    if !requires_ai(frozen_envelope) || !ai.matches_attempt(attempt) {
        return Err("AI 结果与本次分析尝试不一致");
    }
    if ai.decision.is_none() {
        return Ok(None);
    }
    let payload = ai.result_payload();
    let saved: SavedAiReview =
        serde_json::from_value(payload.clone()).map_err(|_| "AI 结果证据无效")?;
    let verified = verify_saved_ai(
        Some(&saved),
        &attempt.audio,
        &attempt.attempt_id,
        frozen_envelope,
        None,
    )?
    .ok_or("AI 结果证据缺失")?;
    Ok(Some((verified, payload)))
}

#[cfg(test)]
pub(crate) fn project_with_ai(
    analysis: &RecordAnalysis,
    attempt: &InitialAttempt,
    frozen_envelope: &Value,
    captured_duration_sec: f64,
    ai: Option<&DevelopAiResult>,
) -> Result<Option<ProjectedResult>, &'static str> {
    project_with_ai_and_current(analysis, attempt, frozen_envelope, captured_duration_sec, ai, None)
}

pub(crate) fn project_with_ai_and_current(
    analysis: &RecordAnalysis,
    attempt: &InitialAttempt,
    frozen_envelope: &Value,
    captured_duration_sec: f64,
    ai: Option<&DevelopAiResult>,
    current_trace_json: Option<&str>,
) -> Result<Option<ProjectedResult>, &'static str> {
    let expected: Value = serde_json::from_str(attempt.audio.frozen_inputs().0)
        .map_err(|_| "已登记录音缺少冻结分析配置")?;
    if &expected != frozen_envelope {
        return Err("本次分析配置与原录音登记不一致");
    }
    let ai = verify_ai_for_attempt(ai, attempt, frozen_envelope)?;
    if ai.is_none() && crate::develop_ai_analysis::requires_ai(frozen_envelope) {
        return Ok(None);
    }
    project_result(
        analysis,
        attempt.audio.config_id,
        frozen_envelope,
        captured_duration_sec,
        ai,
        None,
        current_trace_json,
    )
}

/// Project an already measured, independently pinned imported WAV. The
/// registration, its original envelope and exact frame range remain the
/// authority; no shaped replacement is ever saved as the run's configuration.
pub(crate) fn project_imported_with_ai(
    measured: crate::develop_import_analysis::ImportedAcousticResult,
    attempt: &InitialAttempt,
    frozen_envelope: &Value,
    ai: Option<&DevelopAiResult>,
) -> Result<Option<ProjectedResult>, &'static str> {
    let invalid = "导入分析与原音频登记或冻结配置不一致";
    if !measured.matches_registered_audio(&attempt.audio) {
        return Err(invalid);
    }
    let expected: Value =
        serde_json::from_str(attempt.audio.frozen_inputs().0).map_err(|_| invalid)?;
    if &expected != frozen_envelope {
        return Err(invalid);
    }
    if !measured.unverified_golden_channels.is_empty()
        && !measured.analysis.judgment.has_steady_segment_failure()
    {
        return Ok(None);
    }
    if measured.requires_ai && ai.is_none() {
        return Ok(None);
    }
    let verified_ai = verify_ai_for_attempt(ai, attempt, frozen_envelope)?;
    if measured.requires_ai && verified_ai.is_none() {
        return Ok(None);
    }
    let imported = measured.analysis;
    if imported.ai_run || imported.sample_rate != attempt.audio.sample_rate_hz || imported.sample_rate == 0 {
        return Err(invalid);
    }
    let duration = attempt.audio.frame_count as f64 / f64::from(imported.sample_rate);
    let frame_range = imported_frame_range(attempt, frozen_envelope)?;
    let assignments = imported.assignments;
    let analysis = RecordAnalysis {
        audio_data_id:attempt.audio.audio_id.clone(), sample_rate:imported.sample_rate,
        start_frame:imported.start_frame, end_frame:imported.end_frame,
        channels:imported.channels, dashboard_layout:imported.dashboard_layout,
        dashboard_channels:imported.dashboard_channels, judgment:imported.judgment,
    };
    let projection = ImportProjection {
        assignments:&assignments, channel_count:attempt.audio.channel_count,
        start_frame:frame_range.0, end_frame:frame_range.1,
    };
    project_result(&analysis, attempt.audio.config_id, frozen_envelope, duration, verified_ai, Some(&projection), None)
}

struct ImportProjection<'a> {
    assignments: &'a [ChannelAssignment],
    channel_count: u16,
    start_frame: u64,
    end_frame: u64,
}

fn imported_frame_range(attempt: &InitialAttempt, envelope: &Value) -> Result<(u64,u64), &'static str> {
    let invalid = "导入分析的冻结帧范围无效";
    let rate = f64::from(attempt.audio.sample_rate_hz);
    let start = envelope["analysis"]["window_start_seconds"].as_f64().ok_or(invalid)?;
    let end = envelope["analysis"]["window_end_seconds"].as_f64().ok_or(invalid)?;
    if rate <= 0.0 || !start.is_finite() || !end.is_finite() || start < 0.0 || end <= start
        || end > attempt.audio.frame_count as f64 / rate
    { return Err(invalid); }
    let hardware: Value = serde_json::from_str(attempt.audio.frozen_inputs().1).map_err(|_| invalid)?;
    let range = if let Some(proof) = hardware.get("import_artifact") {
        let frame = |key:&str| proof["analysis_frame_range"][key].as_str()
            .and_then(|text| text.parse::<u64>().ok().filter(|number| number.to_string() == text))
            .ok_or(invalid);
        let a = frame("start_frame")?;
        let b = frame("end_frame")?;
        if proof["schema"] != "develop-import-ingress/v1"
            || proof["audio_id"].as_str() != Some(attempt.audio.audio_id.as_str())
            || proof["save_job_id"].as_str() != Some(attempt.audio.save_job_id.as_str())
            || start != a as f64 / rate || end != b as f64 / rate
        { return Err(invalid); }
        (a,b)
    } else {
        // Match the historical original-WAV analysis for SHA-only imports.
        (
            (start * rate) as u64,
            ((end * rate) as u64).min(attempt.audio.frame_count),
        )
    };
    if range.0 >= range.1 || range.1 > attempt.audio.frame_count { return Err(invalid); }
    Ok(range)
}

fn project_result(
    analysis: &RecordAnalysis,
    config_id: i64,
    frozen_envelope: &Value,
    captured_duration_sec: f64,
    ai: Option<(VerifiedAiVerdict, Value)>,
    imported: Option<&ImportProjection<'_>>,
    current_trace_json: Option<&str>,
) -> Result<Option<ProjectedResult>, &'static str> {
    let config = &frozen_envelope["config"];
    let execution = &frozen_envelope["analysis"];
    let workorder = &frozen_envelope["workorder"];
    if requires_ai(frozen_envelope) && ai.is_none() {
        return Ok(None);
    }
    if ai.is_none() && !execution.get("toolchain").is_some_and(Value::is_null) {
        return Ok(None);
    }
    let measured_status = match (analysis.judgment.status, ai.is_some()) {
        (JudgmentStatus::Ok, false) => Some(true),
        (JudgmentStatus::Ng, false) => Some(false),
        (JudgmentStatus::Unavailable, true) => None,
        (JudgmentStatus::NotConfigured | JudgmentStatus::Unavailable, false) => return Ok(None),
        _ => return Err("分析缺少待核对的 AI 检查项"),
    };
    if frozen_envelope["schema"].as_str() != Some("analysis-input/v1")
        || config_id <= 0
        || config["config_id"].as_i64() != Some(config_id)
        || (imported.is_none() && config["input_device_samplerate"].as_f64() != Some(f64::from(analysis.sample_rate)))
        || !workorder.is_object()
        || execution["algorithm_revision"].as_str() != Some("legacy-judgment/v1")
    {
        return Err("分析结果与冻结配置身份不一致");
    }
    let analysis_window = if let Some(imported) = imported {
        validate_import_window(analysis, execution, captured_duration_sec, imported)?
    } else {
        validate_window(analysis, execution, captured_duration_sec)?
    };
    let measured_window = [
        analysis.start_frame as f64 / f64::from(analysis.sample_rate),
        analysis.end_frame as f64 / f64::from(analysis.sample_rate),
    ];
    let lanes = if let Some(imported) = imported {
        validate_import_lanes(analysis, frozen_envelope, imported)?
    } else {
        validate_lanes(analysis, frozen_envelope)?
    };
    let mut checks = BTreeMap::new();
    let mut ai_position = None;
    let mut has_unavailable_non_ai = false;
    let steady_failure = analysis.judgment.has_steady_segment_failure();
    for (position, check) in analysis.judgment.checks.iter().enumerate() {
        if check.metric == JudgmentMetric::Ai {
            if ai.is_none()
                || check.status != CheckStatus::Unavailable
                || check.source_channel.is_some()
                || ai_position.replace(position).is_some()
            {
                return Err("分析包含无法核对的 AI 检查项");
            }
            continue;
        }
        if check.status == CheckStatus::Unavailable {
            if !steady_failure {
                return Ok(None);
            }
            has_unavailable_non_ai = true;
        }
        let source = check.source_channel.ok_or("分析结论缺少物理通道")?;
        if checks.insert((source, check.metric as u8), check).is_some() {
            return Err("分析结论含重复的通道检查");
        }
    }
    let mut required = 0;
    for lane in &lanes {
        if !lane.judged || lane.measured.role == ChannelRole::Vibration {
            continue;
        }
        for metric in required_metrics(lane, steady_failure.then_some(&checks))? {
            required += 1;
            if !checks.contains_key(&(lane.measured.source_channel, metric as u8)) {
                return Ok(None);
            }
        }
    }
    if required == 0 && ai.is_none() {
        return Ok(None);
    }
    let limit_pass =
        !has_unavailable_non_ai && checks.values().all(|check| check.status == CheckStatus::Ok);
    if checks.len() != required
        || measured_status.is_some_and(|passed| passed != limit_pass)
        || ai_position.is_some() != ai.is_some()
    {
        return Err("分析结论与冻结检查项或逐项结论不一致");
    }

    let ai_verdict = ai.as_ref().map(|(verdict, _)| *verdict);
    let ai_pass = ai_verdict.map(|verdict| verdict.passed);
    let ai_score = ai_verdict.and_then(|verdict| verdict.score);
    let passed = limit_pass && ai_pass.unwrap_or(true);
    let judgment = if passed { "PASS" } else { "FAIL" };
    let legacy_overall = if passed { "合格" } else { "不合格" };
    let mut charts = Map::new();
    let mut channel_results = Vec::new();
    let mut steady_segment_failures = Vec::new();
    for lane in &lanes {
        let chart = chart_payload(lane, measured_window);
        if !chart.is_empty() {
            charts.insert(
                lane.measured.source_channel.to_string(),
                Value::Object(chart),
            );
        }
        if lane.judged && lane.measured.role == ChannelRole::Sound {
            if let Some(steady) = lane.measured.steady_segment.as_ref()
                .filter(|steady| steady.status == SteadySegmentStatus::Failed)
            {
                steady_segment_failures.push(json!({
                    "channel_label": format!("CH{}", u32::from(lane.measured.source_channel) + 1),
                    "reason": steady.failure_reason,
                }));
            }
            let mut result = channel_result(lane.measured, &checks);
            if imported.is_some() {
                result["wav_channel_index"] = json!(lane.measured.source_channel);
                result["config_channel_index"] = json!(lane.config_channel);
            }
            channel_results.push(result);
        }
    }
    attach_run_current_trace(&mut charts, current_trace_json, measured_window);
    let mut rows = METRICS
        .into_iter()
        .chain(
            SEGMENT_METRICS
                .into_iter()
                .flatten()
                .chain([STEADY_METRIC])
                .filter(|metric| checks.keys().any(|&(_, kind)| kind == metric.kind as u8)),
        )
        .map(|metric| summary_row(metric, &lanes, &checks))
        .collect::<Vec<_>>();
    let mut published_checks = analysis.judgment.checks.clone();
    let ai_check = if let Some((position, verdict)) = ai_position.zip(ai_verdict) {
        let check = &mut published_checks[position];
        check.status = if verdict.passed {
            CheckStatus::Ok
        } else {
            CheckStatus::Ng
        };
        check.source_channel = verdict.channel_index;
        check.detail = None;
        Some(&*check)
    } else {
        None
    };
    rows.push(row(
        "ai",
        "AI分析",
        ai_verdict.and_then(|verdict| verdict.channel_index),
        ai_score.map(|score| (score, "")),
        ai_check,
    ));
    let ai_payload = ai.map_or_else(
        || json!({"status": "skipped", "score": null, "ai_label": null}),
        |(_, payload)| payload,
    );
    let judgment_payload = json!({
        "overall": legacy_overall, "limit_pass": limit_pass, "ai_pass": ai_pass,
        "ai_score": ai_score, "analysis_window": analysis_window,
        "channel_results": channel_results, "checks": published_checks,
    });
    let mut result = json!({
        "legacy_overall": legacy_overall, "limit_pass": limit_pass, "ai_pass": ai_pass, "ai_score": ai_score,
        "analysis_window": analysis_window,
        "channel_results": channel_results,
        "review": {
            "ai_result": ai_payload,
            "algorithm_revision": execution["algorithm_revision"],
            "workorder_snapshot_json": workorder.to_string(),
            "workorder": workorder,
        },
        "displayed_config_id": config_id, "config_payload": config,
        "captured_duration_sec": captured_duration_sec,
        "default_window": {"start_sec": analysis_window[0], "end_sec": analysis_window[1]},
        "fallback_window": {"start_sec": 0.0, "end_sec": captured_duration_sec},
        "judgment_payload": judgment_payload,
        "summary_payload": {
            "overall_status": if passed {"pass"} else {"fail"},
            "overall_label": judgment, "error_message": null, "rows": rows,
        },
        "chart_payload": charts,
    });
    if !analysis.dashboard_channels.is_empty() {
        result["dashboard_channels"] = json!(analysis.dashboard_channels);
    }
    if let Some((models, strategy)) = multi_ai_summary(&ai_payload) {
        result["summary_payload"]["ai_models"] = models;
        result["summary_payload"]["ai_strategy"] = strategy;
    }
    let steady_lane = lanes
        .iter()
        .find(|lane| {
            lane.judged
                && lane.measured.role == ChannelRole::Sound
                && lane
                    .measured
                    .steady_segment
                    .as_ref()
                    .is_some_and(|steady| steady.status == SteadySegmentStatus::Failed)
        })
        .or_else(|| {
            lanes.iter().find(|lane| {
                lane.judged
                    && lane.measured.role == ChannelRole::Sound
                    && lane.measured.steady_segment.is_some()
            })
        });
    if let Some(lane) = steady_lane {
        if let Some(steady) = &lane.measured.steady_segment {
            result["summary_payload"]["steady_segment"] = json!(steady);
            result["summary_payload"]["steady_segment_channel_label"] =
                json!(format!("CH{}", u32::from(lane.measured.source_channel) + 1));
        }
    }
    if !steady_segment_failures.is_empty() {
        result["summary_payload"]["steady_segment_failures"] = json!(steady_segment_failures);
    }
    if imported.is_some() {
        result["review"]["import"] = json!({
            "channel_mapping":frozen_envelope["channel_mapping"], "current_available":false,
        });
    }
    Ok(Some(ProjectedResult { judgment, result }))
}

/// Both callers have already verified the full review against the frozen attempt.
fn multi_ai_summary(payload: &Value) -> Option<(Value, Value)> {
    let models = payload["models"].as_array()?;
    let headline = &payload["headline_toolchain_id"];
    let deciding = models.iter().filter(|model| model["is_deciding"] == true);
    let deciding_count = deciding.clone().count();
    let strategy = json!({
        "strategy": payload["strategy"]["strategy"],
        "min_pass_count": payload["strategy"]["min_pass_count"],
        "deciding_count": deciding_count,
        "deciding_passed_count": deciding.filter(|model| model["passed"] == true).count(),
        "advisory_count": models.len() - deciding_count,
        "headline_toolchain_id": headline,
    });
    let rows = models
        .iter()
        .map(|model| {
            json!({
                "order": model["order"], "toolchain_id": model["toolchain_id"],
                "display_name": model["display_name"], "is_deciding": model["is_deciding"],
                "status": model["status"], "score": model["score"], "threshold": model["threshold"],
                "passed": model["passed"], "ai_label": model["ai_label"],
                "error_message": model["error_message"], "duration_ms": model["duration_ms"],
                "is_headline": &model["toolchain_id"] == headline,
            })
        })
        .collect();
    Some((Value::Array(rows), strategy))
}

pub(crate) fn verify_published_ai(
    result: &Value,
    attempt: &InitialAttempt,
    judgment: &str,
) -> Result<(), &'static str> {
    let invalid = "发布结果的 AI 判定与原分析尝试不一致";
    let envelope: Value =
        serde_json::from_str(attempt.audio.frozen_inputs().0).map_err(|_| invalid)?;
    let saved = result["review"]["ai_result"]
        .as_object()
        .map(|_| serde_json::from_value::<SavedAiReview>(result["review"]["ai_result"].clone()))
        .transpose()
        .map_err(|_| invalid)?;
    if saved.is_none() && !result["review"]["ai_result"].is_null() {
        return Err(invalid);
    }
    let ai = verify_saved_ai(
        saved.as_ref(),
        &attempt.audio,
        &attempt.attempt_id,
        &envelope,
        None,
    )?;
    let nested = &result["judgment_payload"];
    let summary = &result["summary_payload"];
    let expected = multi_ai_summary(&result["review"]["ai_result"]);
    if summary.get("ai_models") != expected.as_ref().map(|(models, _)| models)
        || summary.get("ai_strategy") != expected.as_ref().map(|(_, strategy)| strategy)
    {
        return Err(invalid);
    }
    let rows = summary["rows"].as_array();
    let Some(ai) = ai else {
        if [result, nested]
            .into_iter()
            .any(|part| !part["ai_pass"].is_null() || !part["ai_score"].is_null())
            || rows.is_some_and(|rows| {
                rows.iter()
                    .any(|row| row["item_key"] == "ai" && !row["actual_value"].is_null())
            })
        {
            return Err(invalid);
        }
        return Ok(());
    };
    let limit_pass = nested["limit_pass"].as_bool().ok_or(invalid)?;
    let passed = limit_pass && ai.passed;
    let expected = if passed { "PASS" } else { "FAIL" };
    let legacy = if passed { "合格" } else { "不合格" };
    let row = unique_item(rows, "item_key", "ai").ok_or(invalid)?;
    let check = unique_item(nested["checks"].as_array(), "metric", "ai").ok_or(invalid)?;
    if judgment != expected
        || result["legacy_overall"] != legacy
        || nested["overall"] != legacy
        || result["limit_pass"].as_bool() != Some(limit_pass)
        || [result, nested].into_iter().any(|part| {
            part["ai_pass"].as_bool() != Some(ai.passed) || part["ai_score"] != json!(ai.score)
        })
        || summary["overall_label"] != expected
        || summary["overall_status"] != if passed { "pass" } else { "fail" }
        || row["status"] != if ai.passed { "OK" } else { "NG" }
        || row["constrained"].as_bool() != Some(true)
        || row["channel_index"] != json!(ai.channel_index)
        || row["actual_value"] != json!(ai.score)
        || check["status"] != if ai.passed { "ok" } else { "ng" }
        || check["source_channel"] != json!(ai.channel_index)
    {
        return Err(invalid);
    }
    Ok(())
}

fn unique_item<'a>(items: Option<&'a Vec<Value>>, key: &str, value: &str) -> Option<&'a Value> {
    let mut matches = items?.iter().filter(|item| item[key] == value);
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn validate_window(
    analysis: &RecordAnalysis,
    execution: &Value,
    captured_duration_sec: f64,
) -> Result<[f64; 2], &'static str> {
    let invalid = "分析结果与已保存录音的冻结区间不一致";
    let start = execution["window_start_seconds"].as_f64().ok_or(invalid)?;
    let end = execution["window_end_seconds"].as_f64().ok_or(invalid)?;
    let rate = f64::from(analysis.sample_rate);
    let capture_frames = captured_duration_sec * rate;
    if analysis.sample_rate == 0
        || !captured_duration_sec.is_finite()
        || captured_duration_sec <= 0.0
        || capture_frames >= u64::MAX as f64
        || !start.is_finite()
        || !end.is_finite()
        || start < 0.0
        || end <= start
        || end > captured_duration_sec
        || analysis.end_frame <= analysis.start_frame
        || analysis.start_frame != seconds_to_frame(start, analysis.sample_rate)
        || analysis.end_frame
            != seconds_to_frame(end, analysis.sample_rate).min(capture_frames.round() as u64)
    {
        return Err(invalid);
    }
    Ok([start, end])
}

fn validate_import_window(
    analysis:&RecordAnalysis, execution:&Value, duration:f64, imported:&ImportProjection<'_>,
) -> Result<[f64;2], &'static str> {
    let invalid = "导入分析的原 WAV 帧范围与冻结范围不一致";
    let start = execution["window_start_seconds"].as_f64().ok_or(invalid)?;
    let end = execution["window_end_seconds"].as_f64().ok_or(invalid)?;
    if !duration.is_finite() || duration <= 0.0 || !start.is_finite() || !end.is_finite()
        || start < 0.0 || end <= start || end > duration || analysis.sample_rate == 0
        || analysis.start_frame != imported.start_frame || analysis.end_frame != imported.end_frame
    { return Err(invalid); }
    Ok([start,end])
}

struct Lane<'a> {
    measured: &'a ChannelAnalysis,
    settings: &'a Value,
    judged: bool,
    config_channel: Option<u16>,
}

fn validate_import_lanes<'a>(
    analysis: &'a RecordAnalysis,
    envelope: &'a Value,
    imported: &ImportProjection<'_>,
) -> Result<Vec<Lane<'a>>, &'static str> {
    let invalid = "导入 WAV 列与冻结配置通道映射不一致";
    let config = &envelope["config"];
    let mapping = &envelope["channel_mapping"];
    let rows = mapping["assignments"].as_array().ok_or(invalid)?;
    let selected = config["selected_channels"].as_array().ok_or(invalid)?;
    let configured = config["channels"].as_array().ok_or(invalid)?;
    if mapping["schema"] != "audio-import-map/v2"
        || mapping.as_object().is_none_or(|object| object.len() != 3)
        || mapping["source_channel_count"].as_u64() != Some(u64::from(imported.channel_count))
        || rows.len() > usize::from(imported.channel_count)
    { return Err(invalid); }
    let mut selected_ids = Vec::new();
    if selected.len() > MAX_SELECTED_CHANNELS { return Err(invalid); }
    for value in selected {
        selected_ids.push(value.as_u64().and_then(|id| u16::try_from(id).ok()).ok_or(invalid)?);
    }
    let roles = parse_config_channel_roles(config)?;
    validate_frozen_channel_roles(&selected_ids, &roles)?;
    let mut seen_columns = BTreeSet::new();
    let mut seen_targets = BTreeSet::new();
    let mut expected = Vec::new();
    for row in rows {
        if row.as_object().is_none_or(|object| object.len() != 3)
            || row.get("channel_index").is_none() { return Err(invalid); }
        let wav = row["wav_channel_index"].as_u64().and_then(|id| u16::try_from(id).ok()).ok_or(invalid)?;
        if wav >= imported.channel_count || !seen_columns.insert(wav) { return Err(invalid); }
        match row["mode"].as_str() {
            Some("config") => {
                let target = row["channel_index"].as_u64().and_then(|id| u16::try_from(id).ok()).ok_or(invalid)?;
                if !selected_ids.contains(&target) || !seen_targets.insert(target) { return Err(invalid); }
                expected.push(ChannelAssignment::Config { wav_channel:wav, config_channel:target });
            }
            Some("chart") if row["channel_index"].is_null() => expected.push(ChannelAssignment::Chart { wav_channel:wav }),
            Some("ignore") if row["channel_index"].is_null() => {},
            _ => return Err(invalid),
        }
    }
    expected.sort_unstable_by_key(|assignment| assignment.wav_channel());
    if expected.is_empty() || expected.as_slice() != imported.assignments || expected.len() != analysis.channels.len() {
        return Err(invalid);
    }
    let mut judged = BTreeMap::new();
    let mut chart_only = Vec::new();
    for (assignment, channel) in expected.iter().zip(&analysis.channels) {
        if assignment.wav_channel() != channel.source_channel { return Err(invalid); }
        match assignment {
            ChannelAssignment::Config { config_channel, .. } => {
                let mut settings = configured.iter().filter(|settings| settings["channel_index"].as_u64() == Some(u64::from(*config_channel)));
                let setting = settings.next().ok_or(invalid)?;
                if settings.next().is_some()
                    || (channel.role == ChannelRole::Vibration) != roles.vibration_channels.contains(config_channel)
                {
                    return Err(invalid);
                }
                judged.insert(*config_channel, Lane { measured:channel, settings:setting, judged:true, config_channel:Some(*config_channel) });
            }
            ChannelAssignment::Chart { .. } if channel.role == ChannelRole::Sound => {
                chart_only.push(Lane { measured:channel, settings:&Value::Null, judged:false, config_channel:None });
            }
            _ => return Err(invalid),
        }
    }
    let mut lanes = Vec::new();
    for id in selected_ids { if let Some(lane) = judged.remove(&id) { lanes.push(lane); } }
    if !judged.is_empty() { return Err(invalid); }
    lanes.extend(chart_only);
    Ok(lanes)
}

fn validate_lanes<'a>(
    analysis: &'a RecordAnalysis,
    envelope: &'a Value,
) -> Result<Vec<Lane<'a>>, &'static str> {
    let invalid = "分析通道与冻结录音通道不一致";
    let config = &envelope["config"];
    let mapping = &envelope["channel_mapping"];
    let order = mapping["channel_order"].as_array().ok_or(invalid)?;
    let selected = config["selected_channels"].as_array().ok_or(invalid)?;
    let configured = config["channels"].as_array().ok_or(invalid)?;
    if mapping["schema"].as_str() != Some("audio-channel-map/v1")
        || !(1..=MAX_SELECTED_CHANNELS).contains(&order.len())
        || order.len() != analysis.channels.len()
        || selected.len() != order.len()
    {
        return Err(invalid);
    }
    let roles = parse_config_channel_roles(config)?;
    let physical: Vec<u16> = analysis.channels.iter().map(|channel| channel.source_channel).collect();
    validate_frozen_channel_roles(&physical, &roles)?;
    let mut lanes = BTreeMap::new();
    for (channel, expected) in analysis.channels.iter().zip(order) {
        let index = u64::from(channel.source_channel);
        if expected.as_u64() != Some(index)
            || (channel.role == ChannelRole::Vibration) != roles.vibration_channels.contains(&channel.source_channel)
        {
            return Err(invalid);
        }
        let mut settings = configured
            .iter()
            .filter(|settings| settings["channel_index"].as_u64() == Some(index));
        let setting = settings.next().ok_or(invalid)?;
        if settings.next().is_some() {
            return Err(invalid);
        }
        lanes.insert(
            index,
            Lane {
                measured: channel,
                settings: setting,
                judged: true,
                config_channel: Some(channel.source_channel),
            },
        );
    }
    // The configured order determines the primary acoustic lane in a
    // summary. The captured order above determines which WAV column it used.
    selected
        .iter()
        .map(|index| {
            index
                .as_u64()
                .and_then(|index| lanes.remove(&index))
                .ok_or(invalid)
        })
        .collect()
}

fn required_metrics(
    lane: &Lane<'_>,
    steady_ng_checks: Option<&Checks<'_>>,
) -> Result<Vec<JudgmentMetric>, &'static str> {
    let mut required = Vec::new();
    let steady = lane.measured.steady_segment.as_ref();
    let separate = steady.is_some_and(|steady| {
        steady.enabled && steady.aggregation_mode == AggregationMode::SeparateSegments
    });
    if steady.is_some_and(|steady| steady.enabled) {
        required.push(JudgmentMetric::SteadySegment);
    }
    for (index, metric) in METRICS.into_iter().enumerate() {
        if separate && index < 4 {
            for (segments, key) in SEGMENT_METRICS
                .iter()
                .zip(["segment3_limits", "segment4_limits"])
            {
                if metric_required(metric, &lane.settings[CONFIG_KEY][key])? {
                    required.push(segments[index].kind);
                }
            }
        } else {
            let enabled = match metric_required(metric, lane.settings) {
                Err(_)
                    if metric.spectrum_limits.is_some()
                        && steady_ng_checks
                            .and_then(|checks| {
                                checks.get(&(lane.measured.source_channel, metric.kind as u8))
                            })
                            .is_some_and(|check| check.status == CheckStatus::Unavailable) =>
                {
                    true
                }
                result => result?,
            };
            if enabled {
                required.push(metric.kind);
            }
        }
    }
    Ok(required)
}

fn metric_required(metric: Metric, channel: &Value) -> Result<bool, &'static str> {
    if let Some(limits) = metric.spectrum_limits {
        return parse_json_tables(channel.get(limits))
            .map(|tables| !tables.is_empty())
            .map_err(|_| "冻结频带限值无效");
    }
    let mut required = false;
    for direction in ["lower", "upper"] {
        match &channel[format!("{}_{direction}_enabled", metric.key)] {
            Value::Bool(true) => required = true,
            Value::Bool(false) | Value::Null => {}
            _ => return Err("冻结分析限值开关无效"),
        }
    }
    Ok(required)
}

type Checks<'a> = BTreeMap<(u16, u8), &'a JudgmentCheck>;

fn channel_result(channel: &ChannelAnalysis, checks: &Checks<'_>) -> Value {
    let passed = |metric| {
        checks
            .get(&(channel.source_channel, metric as u8))
            .map(|check| check.status == CheckStatus::Ok)
    };
    let loudness = channel.loudness.as_ref();
    let mut result = json!({
        "channel_index": channel.source_channel,
        "calibrated": channel.calibrated,
        "spl_min_db": channel.spl_min_db,
        "spl_max_db": channel.spl_max_db,
        "spl_average_db": channel.spl_leq_db,
        "spl_pass": passed(JudgmentMetric::Spl),
        "spl_average_pass": passed(JudgmentMetric::SplAverage),
        "spl_trace_available": channel.spl_trace.is_some(),
        "spl_average_available": channel.spl_leq_db.is_some() || passed(JudgmentMetric::SplAverage).is_some(),
        "loudness_max_sone": loudness.map(|trace| trace.max_sone),
        "loudness_average_sone": loudness.map(|trace| trace.average_sone),
        "loudness_pass": passed(JudgmentMetric::Loudness),
        "loudness_average_pass": passed(JudgmentMetric::LoudnessAverage),
        "loudness_available": loudness.is_some(),
        "fft_available": channel.fft.is_some(),
        "octave_available": channel.octave.is_some(),
    });
    if let Some(steady) = &channel.steady_segment {
        result["steady_segment"] = json!(steady);
    }
    result
}

// Report measured scalars, not plot peaks or reduced bins.
fn scalar_for(kind: JudgmentMetric, channel: &ChannelAnalysis) -> Option<(f64, &str)> {
    use JudgmentMetric::*;
    match kind {
        Spl => channel.spl_max_db.map(|value| (value, "dB SPL")),
        SplAverage => channel.spl_leq_db.map(|value| (value, "dB SPL")),
        Loudness => channel
            .loudness
            .as_ref()
            .and_then(|trace| Some((trace.max?, trace.unit))),
        LoudnessAverage => channel
            .loudness
            .as_ref()
            .and_then(|trace| Some((trace.average?, trace.unit))),
        Fft | Octave | Ai | SteadySegment => None,
        _ => {
            let steady = channel.steady_segment.as_ref()?;
            let (segment, index) =
                SEGMENT_METRICS
                    .iter()
                    .enumerate()
                    .find_map(|(i, metrics)| {
                        metrics
                            .iter()
                            .position(|metric| metric.kind == kind)
                            .map(|j| (i, j))
                    })?;
            let segment = [steady.segment3.as_ref(), steady.segment4.as_ref()][segment]?;
            match index {
                0 => Some((segment.spl_max_db?, "dB SPL")),
                1 => Some((segment.spl_leq_db?, "dB SPL")),
                2 => Some((segment.loudness_max?, segment.loudness_unit.as_str())),
                _ => Some((segment.loudness_average?, segment.loudness_unit.as_str())),
            }
        }
    }
}

fn summary_row(metric: Metric, lanes: &[Lane<'_>], checks: &Checks<'_>) -> Value {
    let scalar = matches!(
        metric.kind,
        JudgmentMetric::Spl
            | JudgmentMetric::SplAverage
            | JudgmentMetric::Loudness
            | JudgmentMetric::LoudnessAverage
    );
    let segment_scalar = matches!(
        metric.kind,
        JudgmentMetric::SplSegment3
            | JudgmentMetric::SplSegment4
            | JudgmentMetric::SplAverageSegment3
            | JudgmentMetric::SplAverageSegment4
            | JudgmentMetric::LoudnessSegment3
            | JudgmentMetric::LoudnessSegment4
            | JudgmentMetric::LoudnessAverageSegment3
            | JudgmentMetric::LoudnessAverageSegment4
    );
    let matching = |lane: &Lane<'_>| {
        checks
            .get(&(lane.measured.source_channel, metric.kind as u8))
            .copied()
    };
    let is_ng = |lane: &Lane<'_>| matching(lane).is_some_and(|check| check.status == CheckStatus::Ng);
    let has_finite = |lane: &Lane<'_>| {
        scalar_for(metric.kind, lane.measured).is_some_and(|(value, _)| value.is_finite())
    };
    let measured_lane = || {
        lanes.iter().find(|lane| lane.judged && lane.measured.role == ChannelRole::Sound && has_finite(lane))
    };
    let checked_lane = || {
        lanes.iter().find(|lane| is_ng(lane))
            .or_else(|| lanes.iter().find(|lane| matching(lane).is_some()))
    };
    let preferred = if scalar || segment_scalar {
        // Report a real limit breach first, but don't let an NG without a measurement hide another lane's reading.
        lanes.iter().find(|lane| is_ng(lane) && has_finite(lane))
            .or_else(|| lanes.iter().find(|lane| matching(lane).is_some() && has_finite(lane)))
            .or_else(measured_lane)
            .or_else(checked_lane)
    } else {
        checked_lane().or_else(measured_lane)
    };
    let measured = preferred.map(|lane| lane.measured);
    let actual = measured
        .and_then(|channel| scalar_for(metric.kind, channel))
        .filter(|(value, _)| value.is_finite());
    // Preserve the check outcome when no scalar is available, without assigning a measurement channel.
    let channel_index = measured
        .filter(|_| !scalar || actual.is_some())
        .map(|channel| channel.source_channel);
    row(
        metric.key,
        metric.label,
        channel_index,
        actual,
        preferred.and_then(matching),
    )
}

fn row(
    item_key: &str,
    label: &str,
    channel_index: Option<u16>,
    actual: Option<(f64, &str)>,
    check: Option<&JudgmentCheck>,
) -> Value {
    let actual = actual.filter(|(value, _)| value.is_finite());
    let actual_display = actual.map_or_else(
        || "--".into(),
        |(value, unit)| {
            if unit.is_empty() {
                format!("{value:.2}")
            } else {
                format!("{value:.2} {unit}")
            }
        },
    );
    json!({
        "item_key": item_key, "label": label, "channel_index": channel_index,
        "channel_label": channel_index.map_or_else(|| "--".into(), |index| format!("CH{}", u32::from(index) + 1)),
        "status": match check.map(|check| check.status) {
            Some(CheckStatus::Ng) => "NG", Some(CheckStatus::Unavailable) => "UNAVAILABLE", _ => "OK",
        },
        "constrained": check.is_some(),
        "actual_value": actual.map(|(value, _)| value), "actual_display": actual_display,
        "actual_frequency_hz": null, "deviation_value": null, "deviation_display": "--",
        "detail": check.and_then(|check| check.detail.as_deref()),
    })
}

fn parse_run_current_trace(raw: Option<&str>, measured_window: [f64; 2], measured_lanes: usize) -> Option<Value> {
    if measured_lanes == 0 {
        return None;
    }
    let raw = raw?;
    // A derived struct deserializer also accepts a positional JSON array.
    // The persisted format requires an object with these three named keys.
    if !raw.trim_start().starts_with('{') {
        return None;
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RunCurrentTrace {
        schema: String,
        unit: Value,
        samples: Vec<[f64; 2]>,
    }
    let RunCurrentTrace { schema, unit, mut samples } = serde_json::from_str(raw).ok()?;
    if schema != "run-current-trace/v1"
        || !(unit.is_null() || matches!(unit.as_str(), Some("A" | "mA")))
    {
        return None;
    }
    let mut previous = f64::NEG_INFINITY;
    for &[time, value] in &samples {
        if !time.is_finite() || time < 0.0 || time <= previous || !value.is_finite() {
            return None;
        }
        previous = time;
    }
    samples.retain(|[time, _]| (measured_window[0]..=measured_window[1]).contains(time));
    let latest = samples.last()?[1];
    let (scale, max) = samples.iter().fold((1.0_f64, f64::NEG_INFINITY), |(scale, max), &[_, value]| {
        (scale.max(value.abs()), max.max(value))
    });
    let scaled_sum: f64 = samples.iter().map(|[_, value]| value / scale).sum();
    let average = (scaled_sum / samples.len() as f64) * scale;

    // Reserve both endpoints and up to two extrema per chronological bucket.
    // At most 256 measured lanes can be emitted, so each lane has room for both.
    let budget = (2048 / measured_lanes).min(256);
    let selected = if samples.len() <= budget {
        samples
    } else {
        let mut selected = Vec::with_capacity(budget);
        selected.push(samples[0]);
        let middle = &samples[1..samples.len() - 1];
        let buckets = (budget - 2) / 2;
        for bucket in middle.chunks(middle.len().div_ceil(buckets)) {
            let mut low = 0;
            let mut high = 0;
            for (index, point) in bucket.iter().enumerate().skip(1) {
                if point[1] < bucket[low][1] {
                    low = index;
                }
                if point[1] > bucket[high][1] {
                    high = index;
                }
            }
            selected.push(bucket[low.min(high)]);
            if low != high {
                selected.push(bucket[low.max(high)]);
            }
        }
        selected.push(*samples.last().expect("nonempty trace"));
        selected
    };
    let (times_sec, values_a): (Vec<_>, Vec<_>) = selected.into_iter().map(|[t, v]| (t, v)).unzip();
    Some(json!({"times_sec":times_sec,"values_a":values_a,"average_a":average,
        "max_a":max,"latest_a":latest,"unit":unit}))
}

fn attach_run_current_trace(charts: &mut Map<String, Value>, raw: Option<&str>, measured_window: [f64; 2]) {
    if let Some(trace) = parse_run_current_trace(raw, measured_window, charts.len()) {
        for chart in charts.values_mut() {
            chart["current_trace"] = trace.clone();
        }
    }
}

fn chart_payload(lane: &Lane<'_>, measured_window: [f64; 2]) -> Map<String, Value> {
    let channel = lane.measured;
    let mut result = Map::new();
    if let Some(spl) = &channel.spl_trace {
        result.insert("spl".into(), json!({
            "times_sec": spl.times_sec, "values_db": spl.levels_db, "x_axis_range_sec": measured_window,
            "leq_db": channel.spl_leq_db, "peak_db": channel.spl_max_db,
            "lower_limit_db": chart_bound(lane.settings, "spl_lower"),
            "upper_limit_db": chart_bound(lane.settings, "spl_upper"),
        }));
    }
    if let Some(loudness) = &channel.loudness {
        result.insert(
            "loudness".into(),
            json!({
                "times_sec": loudness.times_sec, "values": loudness.values, "unit": loudness.unit,
                "average": loudness.average, "peak": loudness.max,
                "x_axis_range_sec": measured_window,
                "lower_limit": chart_bound(lane.settings, "loudness_lower"),
                "upper_limit": chart_bound(lane.settings, "loudness_upper"),
            }),
        );
    }
    let steady = channel.steady_segment.as_ref();
    for key in ["spl", "loudness"] {
        if let Some(chart) = result.get_mut(key) {
            chart["steady_status"] = json!(steady.map_or(SteadySegmentStatus::Disabled, |s| s.status));
            chart["aggregation_mode"] = json!(steady.map(|s| s.aggregation_mode));
            chart["failure_reason"] = json!(steady.and_then(|s| s.failure_reason.as_deref()));
            for (index, segment) in [(3, steady.and_then(|s| s.segment3.as_ref())),
                                     (4, steady.and_then(|s| s.segment4.as_ref()))] {
                if key == "spl" {
                    chart[format!("segment{index}_leq_db")] = json!(segment.and_then(|s| s.spl_leq_db));
                } else {
                    chart[format!("segment{index}_average")] = json!(segment.and_then(|s| s.loudness_average));
                }
            }
        }
    }
    if let Some(steady) = steady {
        let separate =
            steady.enabled && steady.aggregation_mode == AggregationMode::SeparateSegments;
        for key in ["spl", "loudness"] {
            if let Some(chart) = result.get_mut(key) {
                let mut segments = Vec::new();
                for (segment, index, limits_key) in [
                    (&steady.segment3, 3, "segment3_limits"),
                    (&steady.segment4, 4, "segment4_limits"),
                ] {
                    if let Some(segment) = segment {
                        let passes = if key == "spl" {
                            [segment.spl_pass, segment.spl_average_pass]
                        } else {
                            [segment.loudness_pass, segment.loudness_average_pass]
                        };
                        let mut band = json!({"segment_index":index, "start_sec":segment.start_sec, "end_sec":segment.end_sec,
                            "status": if passes.contains(&Some(false)) { "ng" } else { "ok" }});
                        if separate {
                            let limits = &lane.settings[CONFIG_KEY][limits_key];
                            for (direction, field) in
                                [("lower", "lower_limit"), ("upper", "upper_limit")]
                            {
                                if let Some(bound) =
                                    chart_bound(limits, &format!("{key}_{direction}"))
                                {
                                    band[field] = json!(bound);
                                }
                            }
                        }
                        segments.push(band);
                    }
                }
                if separate {
                    for field in [
                        "lower_limit",
                        "upper_limit",
                        "lower_limit_db",
                        "upper_limit_db",
                    ] {
                        chart
                            .as_object_mut()
                            .expect("acoustic chart object")
                            .remove(field);
                    }
                }
                chart["steady_segment"] = json!({"status":steady.status, "failure_reason":steady.failure_reason,
                    "aggregation_mode":steady.aggregation_mode, "segments":segments});
            }
        }
    }
    if let Some(stft) = &channel.stft {
        result.insert("stft".into(), json!({
            "times_sec": stft.times_sec, "frequencies_hz": stft.frequencies_hz,
            "magnitude_db": stft.levels_db, "stft_color_scale_enabled": stft.color_scale_db.is_some(),
            "stft_color_scale_min_db": stft.color_scale_db.map(|limits| limits[0]),
            "stft_color_scale_max_db": stft.color_scale_db.map(|limits| limits[1]),
        }));
    }
    if let Some(fft) = &channel.fft {
        result.insert("fft".into(), spectrum_chart(fft, "frequencies_hz"));
    }
    if let Some(octave) = &channel.octave {
        result.insert("octave".into(), spectrum_chart(octave, "center_freqs_hz"));
    }
    if let Some(vibration) = &channel.vibration {
        result.insert("vibration".into(), json!(vibration));
    }
    result
}

fn spectrum_chart(series: &FrequencySeries, frequency_field: &str) -> Value {
    let mut result = json!({
        (frequency_field): series.frequencies_hz, "levels_db": series.levels_db,
        "weighting": series.weighting, "golden_mode": series.golden_mode.unwrap_or("off"),
    });
    if let Some(axis) = series.axis_scale {
        result["x_axis_scale"] = json!(axis);
    }
    if let Some(overlay) = &series.golden_levels_db {
        result["golden_overlay_levels_db"] = json!(overlay);
    }
    if let Some(lower) = &series.lower_limits_db {
        result["lower_limits_db"] = json!(lower);
    }
    if let Some(upper) = &series.upper_limits_db {
        result["upper_limits_db"] = json!(upper);
    }
    if series.golden_mode == Some("delta") {
        result["show_zero_reference"] = json!(true);
    }
    result
}

fn chart_bound(settings: &Value, stem: &str) -> Option<f64> {
    if settings[format!("{stem}_enabled")].as_bool() == Some(true) {
        let limit = settings.get(format!("{stem}_limit"))?;
        return float_value(limit)
            .ok()
            .flatten()
            .filter(|value| value.is_finite());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::develop_analysis_rpc::publication_tests::{AiCase, PublishedCapture};
    use jingchen_backend::develop_analysis_inputs::{FrozenDevelopAnalysis, RegisteredPcmFacts};
    use std::f64::consts::TAU;
    use std::io::Cursor;

    const CONFIG_ID: i64 = 12;
    const RATE: u32 = 8000;
    const FRAMES: u64 = 2000;
    const DURATION: f64 = 0.25;

    fn envelope() -> Value {
        json!({
            "schema": "analysis-input/v1",
            "config": {
                "config_id": CONFIG_ID, "input_hardware_device_id": 7,
                "input_device_samplerate": RATE,
                "selected_channels": [3, 1], "vibration_view_channel_index": 1,
                "channels": [
                    {
                        "channel_index": 3, "spl_weighting": "Z",
                        "fft_nfft": 64, "fft_x_axis_scale": "log", "stft_nfft": 128,
                        "stft_color_scale_enabled": true,
                        "stft_color_scale_min_db": -110.0, "stft_color_scale_max_db": -15.0,
                        "spl_average_lower_enabled": true, "spl_average_lower_limit": 60.0
                    },
                    {"channel_index": 1, "fft_nfft": 64, "stft_nfft": 128}
                ]
            },
            "workorder": {"sn": "capture-17", "model": "fixture"},
            "channel_mapping": {"schema": "audio-channel-map/v1", "channel_order": [1, 3]},
            "analysis": {
                "window_start_seconds": 0.02005, "window_end_seconds": 0.22995,
                "algorithm_revision": "legacy-judgment/v1", "execution_timeout_seconds": 30.0,
                "queue_timeout_seconds": null, "toolchain": null
            }
        })
    }

    const CALIBRATION: &str = r#"{"hardware_id":7,"calibration_revision":1,"channels":[[1,true,1,94.0],[3,true,1,94.0]]}"#;

    fn measure(envelope: &Value) -> RecordAnalysis {
        measure_with_calibration(envelope, CALIBRATION)
    }

    fn measure_with_calibration(envelope: &Value, calibration: &str) -> RecordAnalysis {
        measure_pcm(envelope, calibration, FRAMES, (0..FRAMES).map(|index| {
            let phase = TAU * (index % 64) as f64 / 64.0;
            let vibration = (phase.sin() * 3000.0).round() as i16;
            let sound = ((3.0 * phase).sin() * 8000.0).round() as i16;
            [vibration, sound]
        }))
    }

    fn measure_pcm<const N: usize>(
        envelope: &Value,
        calibration: &str,
        frame_count: u64,
        frames: impl Iterator<Item = [i16; N]>,
    ) -> RecordAnalysis {
        let facts = RegisteredPcmFacts {
            audio_id: "c00d1400-7c99-42d6-8cf3-7ee579d9377e",
            config_id: CONFIG_ID,
            hardware_id: 7,
            sample_rate: RATE,
            channel_count: N as u16,
            frame_count,
        };
        let frozen =
            FrozenDevelopAnalysis::decode(facts, &envelope.to_string(), calibration).unwrap();
        let stride = (N * 2) as u16;
        let bytes = frame_count as u32 * u32::from(stride);
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + bytes).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16_u32.to_le_bytes());
        wav.extend(1_u16.to_le_bytes());
        wav.extend((N as u16).to_le_bytes());
        wav.extend(RATE.to_le_bytes());
        wav.extend((u32::from(stride) * RATE).to_le_bytes());
        wav.extend(stride.to_le_bytes());
        wav.extend(16_u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend(bytes.to_le_bytes());
        for frame in frames {
            for sample in frame { wav.extend(sample.to_le_bytes()); }
        }
        frozen
            .analyze_verified_pcm(Cursor::new(wav), || false)
            .unwrap()
    }

    #[test]
    fn task4_six_lane_analysis_and_projection_keep_all_roles_and_frozen_slots() {
        let order = [7, 3, 6, 2, 1, 0];
        for (vibration, primary) in [(&[2, 3][..], 3), (&[3, 6, 2, 1, 0][..], 2)] {
            let mut snapshot = envelope();
            snapshot["config"]["selected_channels"] = json!(order);
            snapshot["channel_mapping"]["channel_order"] = json!(order);
            snapshot["config"]["channels"] = json!(order.map(|id| json!({
                "channel_index":id, "fft_nfft":64, "stft_nfft":128, "spl_weighting":"Z",
                "spl_average_lower_enabled":true, "spl_average_lower_limit":0.0
            })));
            snapshot["config"]["vibration_channel_indices"] = json!(vibration);
            snapshot["config"]["vibration_view_channel_index"] = json!(primary);
            let calibration = json!({"hardware_id":7,"calibration_revision":1,
                "channels":order.map(|id| (id,true,1,94.0))});
            let measured = measure_pcm(&snapshot, &calibration.to_string(), FRAMES, (0..FRAMES).map(|i| {
                order.map(|id| ((TAU * (i % 64) as f64 / 64.0).sin() * (1000.0 + f64::from(id) * 500.0)) as i16)
            }));
            let acoustic: Vec<_> = order.into_iter().filter(|id| !vibration.contains(id)).collect();
            assert_eq!(measured.judgment.checks.iter().filter_map(|check| check.source_channel).collect::<Vec<_>>(), acoustic);
            let projected = project_result(&measured, CONFIG_ID, &snapshot, DURATION, None, None, None).unwrap().unwrap();
            assert_eq!(projected.result["channel_results"].as_array().unwrap().iter()
                .map(|row| row["channel_index"].as_u64().unwrap() as u16).collect::<Vec<_>>(), acoustic);
            let expected_meta = order.map(|id| json!({"source_channel":id,
                "kind":if vibration.contains(&id) {"vibration"} else {"acoustic"}, "primary_vibration": id == primary}));
            assert_eq!(serde_json::to_value(&measured).unwrap()["dashboard_channels"], json!(expected_meta));
            assert_eq!(projected.result["dashboard_channels"], json!(expected_meta));
            for (lane, id) in measured.channels.iter().zip(order) {
                assert_eq!(lane.source_channel, id);
                assert_eq!(lane.spl_leq_db.is_some(), acoustic.contains(&id));
                if vibration.contains(&id) {
                    assert!(lane.vibration.as_ref().unwrap().overall_rms > 0.0);
                    assert!(lane.stft.is_some());
                    assert!(projected.result["chart_payload"][id.to_string()]["vibration"]["overall_rms"].as_f64().unwrap() > 0.0);
                }
            }
        }
    }

    #[test]
    fn multi_ai_projection_is_ordered_compact_and_bound_to_verified_review() {
        let capture = PublishedCapture::new(AiCase::AnyPass, true);
        let result = &capture.result;
        let summary = &result["summary_payload"];
        let models = &result["review"]["ai_result"]["models"];
        assert_eq!(
            summary["ai_strategy"],
            json!({
                "strategy":"any_pass", "min_pass_count":null, "deciding_count":2,
                "deciding_passed_count":1, "advisory_count":1, "headline_toolchain_id":"second"
            })
        );
        let expected: Vec<_> = [
            ("steady-fixture", "Fixture", 0.862), ("second", "Second", 0.48), ("advisory", "Advisory", 0.31),
        ].into_iter().enumerate().map(|(order, (id, name, score))| json!({
            "order":order, "toolchain_id":id, "display_name":name, "is_deciding":order < 2,
            "status":"success", "score":score, "threshold":0.55, "passed":order == 0, "ai_label":"PASS",
            "error_message":null, "duration_ms":models[order]["duration_ms"], "is_headline":order == 1
        })).collect();
        assert_eq!(summary["ai_models"], json!(expected));
        verify_published_ai(result, &capture.attempt, "PASS").unwrap();
        for (field, value) in [
            ("ai_models", Value::Null),
            ("ai_strategy", Value::Null),
            ("ai_models", {
                let mut rows = expected.clone();
                rows[2]["is_headline"] = json!(true);
                json!(rows)
            }),
            ("ai_strategy", {
                let mut strategy = summary["ai_strategy"].clone();
                strategy["deciding_passed_count"] = json!(2);
                strategy
            }),
        ] {
            let mut altered = result.clone();
            altered["summary_payload"][field] = value;
            assert!(
                verify_published_ai(&altered, &capture.attempt, "PASS").is_err(),
                "{field}"
            );
            altered["summary_payload"]
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert!(
                verify_published_ai(&altered, &capture.attempt, "PASS").is_err(),
                "missing {field}"
            );
        }
    }

    #[test]
    fn multi_ai_missing_score_keeps_one_decision_and_only_an_advisory_headline() {
        for (case, passed, judgment) in [
            (AiCase::AllTimeout, false, "FAIL"),
            (AiCase::AdvisoryFirstTimeout, true, "PASS"),
        ] {
            let capture = PublishedCapture::new(case, false);
            assert_eq!(capture.judgment, judgment);
            let result = &capture.result;
            let nested = &result["judgment_payload"];
            for part in [result, nested] {
                assert_eq!(part["ai_pass"], passed);
                assert_eq!(part.get("ai_score"), Some(&Value::Null));
            }
            let check = unique_item(nested["checks"].as_array(), "metric", "ai").unwrap();
            assert_eq!(check["status"], if passed { "ok" } else { "ng" });
            let summary = &result["summary_payload"];
            let row = unique_item(summary["rows"].as_array(), "item_key", "ai").unwrap();
            assert_eq!(row["status"], if passed { "OK" } else { "NG" });
            assert_eq!(row["constrained"], true);
            assert_eq!(row.get("actual_value"), Some(&Value::Null));
            let first = &summary["ai_models"][0];
            assert_eq!(first["status"], "timeout");
            assert_eq!(first["is_headline"], passed);
            assert_eq!(first.get("score"), Some(&Value::Null));
            assert_eq!(
                summary["ai_strategy"]["headline_toolchain_id"],
                json!(passed.then_some("steady-fixture"))
            );
            verify_published_ai(result, &capture.attempt, judgment).unwrap();
        }
    }

    #[test]
    fn legacy_and_skipped_publications_reject_even_null_multi_ai_metadata() {
        for case in [AiCase::Legacy, AiCase::Skipped] {
            let mut capture = PublishedCapture::new(case, false);
            let result = &mut capture.result;
            verify_published_ai(result, &capture.attempt, &capture.judgment).unwrap();
            for field in ["ai_models", "ai_strategy"] {
                assert!(result["summary_payload"].get(field).is_none());
                result["summary_payload"][field] = Value::Null;
                assert!(verify_published_ai(result, &capture.attempt, &capture.judgment).is_err());
                result["summary_payload"]
                    .as_object_mut()
                    .unwrap()
                    .remove(field);
            }
        }
    }

    #[test]
    fn task4_legacy_mono_vibration_still_analyzes() {
        let mut snapshot = envelope();
        snapshot["config"]["selected_channels"] = json!([0]);
        snapshot["config"]["channels"] = json!([{"channel_index":0,"fft_nfft":64,"stft_nfft":128}]);
        snapshot["config"]["vibration_view_channel_index"] = json!(0);
        snapshot["channel_mapping"]["channel_order"] = json!([0]);
        let measured = measure_pcm(&snapshot, CALIBRATION, FRAMES, (0..FRAMES).map(|i| [(i % 64) as i16 * 40]));
        assert_eq!(measured.channels[0].role, ChannelRole::Vibration);
        assert!(measured.channels[0].vibration.as_ref().unwrap().overall_rms > 0.0);
        assert!(measured.judgment.checks.is_empty());
    }

    #[test]
    fn validate_window_corrects_drift_but_preserves_fractional_truncation() {
        let mut analysis = measure(&envelope());
        for (start, end, rate, captured_duration, start_frame, end_frame) in [
            (0.1, 0.1 + 8.85, 48_000, 9.0, 4800, 429_600),
            (0.02005, 0.22995, 1000, 1.0, 20, 229),
        ] {
            let execution = json!({"window_start_seconds":start,"window_end_seconds":end});
            analysis.sample_rate = rate;
            analysis.start_frame = start_frame;
            analysis.end_frame = end_frame;
            assert_eq!(
                validate_window(&analysis, &execution, captured_duration),
                Ok([start, end])
            );
            analysis.end_frame = end_frame + 1;
            assert!(validate_window(&analysis, &execution, captured_duration).is_err());
        }
    }

    #[test]
    fn current_projection_validates_the_entire_trace_and_uses_inclusive_window() {
        let raw = json!({"schema":"run-current-trace/v1","unit":"A",
            "samples":[[0,7],[1,1e308],[2,-1e308],[3,9]]});
        let project = |raw: &Value, lanes| parse_run_current_trace(Some(&raw.to_string()), [1.0, 2.0], lanes);
        let trace = project(&raw, 1).unwrap();
        assert_eq!(trace, json!({"times_sec":[1.0,2.0],"values_a":[1e308,-1e308],
            "average_a":0.0,"max_a":1e308,"latest_a":-1e308,"unit":"A"}));
        assert!(project(&raw, 0).is_none());
        assert!(project(&json!(["run-current-trace/v1", "A", [[1, 2]]]), 1).is_none());
        assert!(project(&json!({"schema":"run-current-trace/v1","samples":[[1,2]]}), 1).is_none());
        let mut same_sign = raw.clone();
        same_sign["samples"][2][1] = json!(1e308);
        assert_eq!(project(&same_sign, 1).unwrap()["average_a"], 1e308);
        for (key, value) in [("extra", json!(0)), ("unit", json!("V")),
            ("samples", json!([[1,1],[2,2],[3,null]])), ("samples", json!([[1,1],[1,2]])),
            ("samples", json!([[-1,1],[2,2]])), ("samples", json!([[4,4]])),
            ("samples", json!([]))] {
            let mut invalid = raw.clone();
            invalid[key] = value;
            assert!(project(&invalid, 1).is_none(), "{invalid}");
        }
    }

    #[test]
    fn current_projection_respects_aggregate_budget_and_keeps_extrema_and_endpoints() {
        let samples: Vec<_> = (0..600).map(|t| [f64::from(t), match t {
            14 => -100.0, 580 => 200.0, _ => f64::from(t % 3),
        }]).collect();
        let raw = json!({"schema":"run-current-trace/v1","unit":null,"samples":samples}).to_string();
        for lanes in [129, 256] {
            let trace = parse_run_current_trace(Some(&raw), [0.0, 599.0], lanes).unwrap();
            let times = trace["times_sec"].as_array().unwrap();
            assert!(times.len() * lanes <= 2048);
            assert_eq!(times[0], 0.0);
            assert_eq!(times.last().unwrap(), 599.0);
            assert!(times.contains(&json!(14.0)) && times.contains(&json!(580.0)));
            let expected_mean = samples.iter().map(|pair| pair[1]).sum::<f64>() / 600.0;
            assert!((trace["average_a"].as_f64().unwrap() - expected_mean).abs() < 1e-12);
        }
    }

    #[test]
    fn current_is_attached_without_display_stft_and_combined_artifact_can_be_published() {
        let envelope = envelope();
        let mut analysis = measure(&envelope);
        let mut projected = project(&analysis, CONFIG_ID, &envelope, DURATION).unwrap().unwrap();
        let charts = projected.result["chart_payload"].as_object_mut().unwrap();
        let sound = charts["3"].clone();
        let acoustic = charts.clone();
        attach_run_current_trace(charts, Some("{}"), [0.02, 0.23]);
        assert_eq!(*charts, acoustic);
        let mut non_stft = sound.clone();
        non_stft.as_object_mut().unwrap().remove("stft");
        let samples: Vec<_> = (0..4096).map(|t| [0.02 + f64::from(t) / 20000.0, f64::from(t % 17)]).collect();
        let raw = json!({"schema":"run-current-trace/v1","unit":"mA","samples":samples}).to_string();
        let stft_only = json!({"stft": sound["stft"]});
        *charts = (0..256).map(|lane| (lane.to_string(), stft_only.clone())).collect();
        charts.insert("3".into(), non_stft);
        attach_run_current_trace(charts, Some(&raw), [0.02, 0.23]);
        assert!(charts["3"].get("stft").is_none());
        let mut total = 0;
        for lane in 0..256 {
            let trace = &charts[&lane.to_string()]["current_trace"];
            assert_eq!(trace["unit"], "mA");
            total += trace["times_sec"].as_array().unwrap().len();
        }
        assert!(total <= 2048);
        for channel in &mut analysis.channels {
            channel.stft = None;
        }
        let baseline = project(&analysis, CONFIG_ID, &envelope, DURATION).unwrap().unwrap();
        let no_stft = project_result(&analysis, CONFIG_ID, &envelope, DURATION, None, None, Some(&raw))
            .unwrap().unwrap();
        for channel in ["1", "3"] {
            let chart = &no_stft.result["chart_payload"][channel];
            assert!(chart.get("stft").is_none());
            assert_eq!(chart["current_trace"]["unit"], "mA");
        }
        let mut without_trace = no_stft.result.clone();
        for chart in without_trace["chart_payload"].as_object_mut().unwrap().values_mut() {
            chart.as_object_mut().unwrap().remove("current_trace");
        }
        assert_eq!(without_trace, baseline.result);
        assert_eq!(no_stft.judgment, baseline.judgment);
        assert_eq!(projected.judgment, "PASS");
        let directory = tempfile::tempdir().unwrap();
        crate::develop_analysis_artifacts::publish(&directory.path().join("run_v2.db"),
            "c00d1400-7c99-42d6-8cf3-7ee579d9377e", projected.judgment, &projected.result, &|| false).unwrap();
    }

    #[test]
    fn measured_pcm_projects_to_the_saved_develop_chart_and_summary_shape() {
        let envelope = envelope();
        let analysis = measure(&envelope);
        let projected = project(&analysis, CONFIG_ID, &envelope, DURATION)
            .unwrap()
            .unwrap();
        assert_eq!(projected.judgment, "PASS");
        let result = projected.result;
        assert_eq!(result["displayed_config_id"], CONFIG_ID);
        assert_eq!(result["analysis_window"], json!([0.02005, 0.22995]));
        assert_eq!(result["summary_payload"]["overall_status"], "pass");
        assert!(result["summary_payload"].get("steady_segment_channel_label").is_none());
        assert!(result["summary_payload"].get("steady_segment_failures").is_none());
        let leq = &result["summary_payload"]["rows"][1];
        assert_eq!(leq["item_key"], "spl_average");
        assert_eq!(leq["channel_label"], "CH4");
        assert_eq!(leq["status"], "OK");
        assert_eq!(
            leq["actual_value"],
            result["channel_results"][0]["spl_average_db"]
        );
        assert!(leq["actual_value"].as_f64().unwrap() > 60.0);
        let sound = analysis
            .channels
            .iter()
            .find(|channel| channel.source_channel == 3)
            .unwrap();
        assert_eq!(
            result["channel_results"][0]["spl_max_db"],
            json!(sound.spl_max_db)
        );
        assert!(sound.spl_max_db.unwrap() >= sound.spl_min_db.unwrap());
        assert_eq!(result["review"]["workorder"]["sn"], "capture-17");

        let acoustic = &result["chart_payload"]["3"];
        let loudness = sound.loudness.as_ref().unwrap();
        assert_eq!(acoustic["spl"]["leq_db"], json!(sound.spl_leq_db));
        assert_eq!(acoustic["spl"]["peak_db"], json!(sound.spl_max_db));
        assert_eq!(acoustic["loudness"]["average"], json!(loudness.average_sone));
        assert_eq!(acoustic["loudness"]["peak"], json!(loudness.max_sone));
        assert_eq!(acoustic["spl"]["steady_status"], "disabled");
        assert_eq!(acoustic["loudness"]["steady_status"], "disabled");
        assert_eq!(acoustic["fft"]["x_axis_scale"], "log");
        assert!(acoustic["fft"]["frequencies_hz"]
            .as_array()
            .is_some_and(|bins| !bins.is_empty()));
        assert!(acoustic["octave"]["center_freqs_hz"]
            .as_array()
            .is_some_and(|bins| !bins.is_empty()));
        let stft = &acoustic["stft"];
        assert_eq!(stft["stft_color_scale_min_db"], -110.0);
        assert_eq!(stft["stft_color_scale_max_db"], -15.0);
        let frequencies = stft["frequencies_hz"].as_array().unwrap();
        let times = stft["times_sec"].as_array().unwrap();
        let levels = stft["magnitude_db"].as_array().unwrap();
        assert!(times[0].as_f64().unwrap() > (analysis.start_frame as f64 / f64::from(RATE)));
        assert_eq!(frequencies.len(), levels.len());
        assert!(levels
            .iter()
            .all(|row| row.as_array().unwrap().len() == times.len()));
        assert!(acoustic["spl"]["values_db"]
            .as_array()
            .is_some_and(|values| !values.is_empty()));

        let vibration = &result["chart_payload"]["1"];
        assert_eq!(vibration["vibration"]["channel_index"], 1);
        assert!(vibration["vibration"]["rms_values"]
            .as_array()
            .is_some_and(|values| !values.is_empty()));
        assert!(vibration.get("spl").is_none());
    }

    #[test]
    fn checked_silence_preserves_the_ng_judgment_without_a_scalar_channel_label() {
        let envelope = envelope();
        let analysis = measure_pcm(
            &envelope,
            CALIBRATION,
            FRAMES,
            std::iter::repeat_n([0; 2], FRAMES as usize),
        );
        let sound = &analysis.channels[1];
        assert!(sound.calibrated);
        assert!(sound.spl_leq_db.is_none_or(|level| level == f64::NEG_INFINITY));

        let projected = project(&analysis, CONFIG_ID, &envelope, DURATION).unwrap().unwrap();
        assert_eq!(projected.judgment, "FAIL");
        let row = &projected.result["summary_payload"]["rows"][1];
        assert_eq!(row["item_key"], "spl_average");
        assert_eq!(row["status"], "NG");
        assert_eq!(row["constrained"], true);
        assert_eq!(row["actual_value"], Value::Null);
        assert_eq!(row["actual_display"], "--");
        assert_eq!(row["channel_index"], Value::Null);
        assert_eq!(row["channel_label"], "--");
    }

    #[test]
    fn unconstrained_scalar_rows_use_the_measured_sound_lane() {
        let mut envelope = envelope();
        envelope["config"]["channels"][0]["loudness_unit"] = json!("phon");
        let analysis = measure(&envelope);
        let sound = &analysis.channels[1];
        let trace = sound.loudness.as_ref().unwrap();
        let projected = project(&analysis, CONFIG_ID, &envelope, DURATION).unwrap().unwrap();
        let rows = &projected.result["summary_payload"]["rows"];
        for (index, key, value, unit) in [
            (0, "spl", sound.spl_max_db.unwrap(), "dB SPL"),
            (2, "loudness", trace.max.unwrap(), "phon"),
            (3, "loudness_average", trace.average.unwrap(), "phon"),
        ] {
            assert!(value.is_finite());
            assert_eq!(rows[index]["item_key"], key);
            assert_eq!(rows[index]["actual_value"], value);
            assert_eq!(rows[index]["actual_display"], format!("{value:.2} {unit}"));
            assert_eq!(rows[index]["channel_index"], 3);
            assert_eq!(rows[index]["status"], "OK");
            assert_eq!(rows[index]["constrained"], false);
        }
    }

    #[test]
    fn scalar_fallback_skips_nonfinite_unjudged_and_vibration_lanes() {
        let mut envelope = envelope();
        envelope["config"]["vibration_view_channel_index"] = Value::Null;
        let mut analysis = measure(&envelope);
        let [second, first] = analysis.channels.as_mut_slice() else { panic!("expected two lanes") };
        first.spl_leq_db = Some(f64::NAN);
        second.spl_leq_db = Some(55.0);
        fn lane(measured: &ChannelAnalysis, judged: bool) -> Lane<'_> {
            Lane { measured, judged, settings: &Value::Null, config_channel: None }
        }
        let metric = METRICS[1];
        let checks = Checks::new();
        let row = summary_row(metric, &[lane(first, true), lane(second, true)], &checks);
        assert_eq!(row["channel_index"], 1);
        assert_eq!(row["actual_value"], 55.0);
        assert_eq!(row["constrained"], false);
        assert_empty_summary_row(&summary_row(metric, &[lane(first, true), lane(second, false)], &checks));
        second.role = ChannelRole::Vibration;
        assert_empty_summary_row(&summary_row(metric, &[lane(first, true), lane(second, true)], &checks));
    }

    fn assert_empty_summary_row(row: &Value) {
        assert!(row["channel_index"].is_null());
        assert_eq!(row["channel_label"], "--");
        assert!(row["actual_value"].is_null());
        assert_eq!(row["actual_display"], "--");
        assert_eq!(row["constrained"], false);
    }

    #[test]
    fn checks_keep_priority_over_unchecked_lanes_and_spectra_stay_check_only() {
        let mut envelope = envelope();
        envelope["config"]["vibration_view_channel_index"] = Value::Null;
        let analysis = measure(&envelope);
        let lanes = validate_lanes(&analysis, &envelope).unwrap();
        assert_eq!(lanes[0].measured.source_channel, 3);
        assert!(lanes[0].measured.spl_max_db.unwrap().is_finite());
        let mut checks = Checks::new();
        let check = |source, metric, status| JudgmentCheck { source_channel: Some(source), metric, status, detail: None };
        let ng = check(1, JudgmentMetric::Spl, CheckStatus::Ng);
        checks.insert((1, ng.metric as u8), &ng);
        let ng_row = summary_row(METRICS[0], &lanes, &checks);
        assert_eq!(ng_row["channel_index"], 1);
        assert_eq!(ng_row["actual_value"], json!(lanes[1].measured.spl_max_db));
        assert_eq!(ng_row["status"], "NG");
        assert_eq!(ng_row["constrained"], true);
        let ok = check(1, JudgmentMetric::Spl, CheckStatus::Ok);
        checks.insert((1, ok.metric as u8), &ok);
        let ok_row = summary_row(METRICS[0], &lanes, &checks);
        assert_eq!(ok_row["channel_index"], 1);
        assert_eq!(ok_row["status"], "OK");
        assert_eq!(ok_row["constrained"], true);

        let primary_ok = check(3, JudgmentMetric::Spl, CheckStatus::Ok);
        checks.insert((3, primary_ok.metric as u8), &primary_ok);
        checks.insert((1, ng.metric as u8), &ng);
        assert_eq!(summary_row(METRICS[0], &lanes, &checks), ng_row);

        let fft = check(1, JudgmentMetric::Fft, CheckStatus::Ok);
        let octave = check(1, JudgmentMetric::Octave, CheckStatus::Ok);
        for (metric, check) in [(METRICS[4], &fft), (METRICS[5], &octave)] {
            assert_empty_summary_row(&summary_row(metric, &lanes, &checks));
            checks.insert((1, metric.kind as u8), check);
            let row = summary_row(metric, &lanes, &checks);
            assert_eq!(row["channel_index"], 1);
            assert_eq!(row["constrained"], true);
            assert_eq!(row["actual_display"], "--");
        }
    }

    #[test]
    fn uncalibrated_sound_lanes_have_no_scalar_summary() {
        let envelope = envelope();
        let calibration = r#"{"hardware_id":7,"calibration_revision":1,"channels":[[1,true,1,94.0],[3,false,0,null]]}"#;
        let analysis = measure_with_calibration(&envelope, calibration);
        let lanes = validate_lanes(&analysis, &envelope).unwrap();
        assert!(!lanes[0].measured.calibrated);
        for metric in &METRICS[..4] {
            assert_empty_summary_row(&summary_row(*metric, &lanes, &Checks::new()));
        }
    }

    fn project_steady_pair(
        failed_channels: [bool; 2],
        check_failed_channels: bool,
        aggregation_mode: AggregationMode,
        ai_enabled: bool,
    ) -> (RecordAnalysis, ProjectedResult) {
        let duration = 8;
        let frame_count = u64::from(RATE) * duration;
        let calibration = r#"{"hardware_id":7,"calibration_revision":1,"channels":[[0,true,1,94.0],[1,true,1,94.0]]}"#;
        let mut envelope = envelope();
        envelope["config"]["selected_channels"] = json!([0, 1]);
        envelope["config"].as_object_mut().unwrap().remove("vibration_view_channel_index");
        envelope["channel_mapping"]["channel_order"] = json!([0, 1]);
        envelope["analysis"]["window_start_seconds"] = json!(0);
        envelope["analysis"]["window_end_seconds"] = json!(duration);
        if ai_enabled {
            envelope["analysis"]["toolchain"] = json!({});
        }
        envelope["config"]["channels"] = json!(failed_channels.iter().enumerate().map(|(index, _)| {
            let mut settings = json!({"channel_index":index,"fft_nfft":128,"stft_nfft":128,
                "stft_score_enabled":true,"steady_segment_config":{"enabled":true,"aggregation_mode":aggregation_mode}});
            let mut limits = Map::new();
            for (metric, upper) in [("spl", 140.0), ("spl_average", 140.0), ("loudness", 1e6), ("loudness_average", 1e6)] {
                if check_failed_channels {
                    limits.insert(format!("{metric}_upper_enabled"), json!(true));
                    limits.insert(format!("{metric}_upper_limit"), json!(upper));
                }
            }
            if aggregation_mode == AggregationMode::SeparateSegments {
                settings[CONFIG_KEY]["segment3_limits"] = json!(limits);
                settings[CONFIG_KEY]["segment4_limits"] = Value::Object(limits);
            } else {
                settings.as_object_mut().unwrap().extend(limits);
            }
            settings
        }).collect::<Vec<_>>());
        let frames = (0..frame_count).map(|frame| {
            let t = frame as f64 / f64::from(RATE);
            let tone = (8000.0 * (TAU * 1600.0 * t).sin()).round() as i16;
            let burst = t % 2.0 < 1.8;
            failed_channels.map(|failed| if failed || burst { tone } else { 0 })
        });
        let analysis = measure_pcm(&envelope, calibration, frame_count, frames);
        let ai = ai_enabled.then(|| (
            VerifiedAiVerdict { passed: true, score: Some(0.81), channel_index: Some(0) },
            json!({"status":"success","passed":true,"score":0.81}),
        ));
        let projected = project_result(&analysis, CONFIG_ID, &envelope, duration as f64, ai, None, None)
            .unwrap().expect("steady-only analysis should publish a terminal verdict");
        (analysis, projected)
    }

    #[test]
    fn steady_only_success_counts_and_keeps_primary_acoustic_lane() {
        let (analysis, projected) = project_steady_pair([false, false], false, AggregationMode::MaxOfSegments, false);
        assert_eq!(projected.judgment, "PASS");
        assert_eq!(analysis.judgment.checks.len(), 2);
        assert!(analysis.judgment.checks.iter().all(|check| check.metric == JudgmentMetric::SteadySegment
            && check.status == CheckStatus::Ok && check.detail.is_none()));
        let summary = &projected.result["summary_payload"];
        assert_eq!(summary["steady_segment_channel_label"], "CH1");
        assert_eq!(summary["steady_segment"]["status"], "ok");
        let row = unique_item(summary["rows"].as_array(), "item_key", "steady_segment").unwrap();
        assert_eq!((row["status"].as_str(), row["constrained"].as_bool()), (Some("OK"), Some(true)));
    }

    #[test]
    fn steady_segment_summary_attributes_primary_secondary_and_multiple_failures() {
        for failed_channels in [[true, false], [false, true], [true, true]] {
            let (analysis, projected) =
                project_steady_pair(failed_channels, true, AggregationMode::MaxOfSegments, true);
            let summary = &projected.result["summary_payload"];
            assert_eq!(projected.judgment, "FAIL");
            let first_failed = failed_channels.iter().position(|failed| *failed).unwrap();
            let failed_label = format!("CH{}", first_failed + 1);
            assert_eq!(summary["steady_segment_channel_label"], failed_label);
            assert_eq!(summary["steady_segment"]["status"], "failed");
            let row = |key| unique_item(summary["rows"].as_array(), "item_key", key).unwrap();
            assert_eq!(row("steady_segment")["status"], "NG");
            assert_eq!(row("steady_segment")["channel_label"], failed_label);
            assert_eq!(row("ai")["actual_value"], 0.81);
            assert_eq!(row("ai")["status"], "OK");
            let expected = analysis.channels.iter().zip(failed_channels).filter_map(|(lane, failed)| {
                let steady = lane.steady_segment.as_ref().unwrap();
                assert_eq!(steady.status, if failed { SteadySegmentStatus::Failed } else { SteadySegmentStatus::Ok });
                failed.then(|| json!({"channel_label":format!("CH{}", lane.source_channel + 1),
                    "reason":steady.failure_reason.as_deref().unwrap()}))
            }).collect::<Vec<_>>();
            assert_eq!(summary["steady_segment_failures"], json!(expected));
            if let Some(passing) = failed_channels.iter().position(|failed| !failed) {
                let spl = &summary["rows"][0];
                assert_eq!(spl["channel_label"], format!("CH{}", passing + 1));
                assert_eq!(spl["status"], "OK");
                assert_eq!(spl["constrained"], true);
                assert!(spl["actual_value"].as_f64().is_some_and(f64::is_finite));
            }
        }
    }

    #[test]
    fn steady_segment_summary_prefers_measured_checks_over_segmentation_ng_in_both_orders() {
        let segment_metrics = SEGMENT_METRICS.concat();
        for (mode, metrics) in [
            (AggregationMode::MaxOfSegments, &METRICS[..4]),
            (AggregationMode::SeparateSegments, segment_metrics.as_slice()),
        ] {
            for (failed, healthy) in [(0_usize, 1_usize), (1, 0)] {
                let (analysis, projected) = project_steady_pair([failed == 0, failed == 1], true, mode, false);
                let summary = &projected.result["summary_payload"];
                let checks = &projected.result["judgment_payload"]["checks"];
                for channel in &analysis.channels {
                    let chart = &projected.result["chart_payload"][channel.source_channel.to_string()];
                    let steady = channel.steady_segment.as_ref().unwrap();
                    let spl = &chart["spl"];
                    let loudness = &chart["loudness"];
                    for metric in [spl, loudness] {
                        assert_eq!(metric["steady_status"], json!(steady.status));
                        assert_eq!(metric["aggregation_mode"], json!(mode));
                        assert_eq!(metric["failure_reason"], json!(steady.failure_reason));
                    }
                    assert_eq!(spl["leq_db"], json!(channel.spl_leq_db));
                    assert_eq!(spl["segment3_leq_db"], json!(steady.segment3.as_ref().and_then(|s| s.spl_leq_db)));
                    assert_eq!(spl["segment4_leq_db"], json!(steady.segment4.as_ref().and_then(|s| s.spl_leq_db)));
                    assert_eq!(loudness["segment3_average"], json!(steady.segment3.as_ref().and_then(|s| s.loudness_average)));
                    assert_eq!(loudness["segment4_average"], json!(steady.segment4.as_ref().and_then(|s| s.loudness_average)));
                }
                assert_eq!(projected.judgment, "FAIL");
                assert_eq!(summary["steady_segment_failures"], json!([{
                    "channel_label": format!("CH{}", failed + 1),
                    "reason": analysis.channels[failed].steady_segment.as_ref().unwrap().failure_reason,
                }]));
                assert_eq!(*checks, json!(analysis.judgment.checks));
                let checks = checks.as_array().unwrap();
                assert!(checks.iter().any(|check| check["source_channel"] == failed
                    && check["metric"] == "steady_segment" && check["status"] == "ng"));
                for metric in metrics {
                    for (channel, status) in [(failed, "ng"), (healthy, "ok")] {
                        assert!(checks.iter().any(|check| check["source_channel"] == channel
                            && check["metric"] == metric.key && check["status"] == status),
                            "{mode:?} CH{} {} must be {status}", channel + 1, metric.key);
                    }
                    let row = summary["rows"].as_array().unwrap().iter()
                        .find(|row| row["item_key"] == metric.key).unwrap();
                    assert_eq!(row["channel_label"], format!("CH{}", healthy + 1), "{}", metric.key);
                    assert_eq!(row["status"], "OK");
                    assert_eq!(row["constrained"], true);
                    let (value, _) = scalar_for(metric.kind, &analysis.channels[healthy]).unwrap();
                    assert!(value.is_finite());
                    assert_eq!(row["actual_value"], value);
                }
            }
        }
    }

    #[test]
    fn steady_segment_projects_failure_with_unavailable_golden_but_not_other_failures() {
        let mut envelope = envelope();
        let sound = envelope["config"]["channels"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|channel| channel["channel_index"] == 3)
            .unwrap();
        sound["fft_golden_mode"] = json!("delta");
        sound["fft_band_limits"] = json!([{"kind":"upper","points":[{"freq":100.0,"limit":6.0},{"freq":3000.0,"limit":6.0}]}]);
        sound["steady_segment_config"] = json!({"enabled":false});
        assert!(project(&measure(&envelope), CONFIG_ID, &envelope, DURATION)
            .unwrap()
            .is_none());
        envelope["config"]["channels"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|channel| channel["channel_index"] == 3)
            .unwrap()["steady_segment_config"]["enabled"] = json!(true);
        let projected = project(&measure(&envelope), CONFIG_ID, &envelope, DURATION)
            .unwrap()
            .unwrap();
        assert_eq!(projected.judgment, "FAIL");
        assert_eq!(
            projected.result["summary_payload"]["steady_segment"]["status"],
            "failed"
        );
        assert_eq!(
            projected.result["summary_payload"]["steady_segment_channel_label"],
            "CH4"
        );
        assert_eq!(
            projected.result["chart_payload"]["3"]["spl"]["steady_segment"]["status"],
            "failed"
        );
        assert!(projected.result["judgment_payload"]["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|check| check["metric"] == "fft" && check["status"] == "unavailable"));

        envelope["analysis"]["toolchain"] = json!({});
        let pending = measure(&envelope);
        assert_eq!(pending.judgment.status, JudgmentStatus::Unavailable);
        assert!(pending.judgment.has_steady_segment_failure());
        assert!(project(&pending, CONFIG_ID, &envelope, DURATION)
            .unwrap()
            .is_none());
        // The merge takes a verified verdict; the public projection verifies
        // saved AI scope and evidence before passing it here.
        let verified = VerifiedAiVerdict {
            passed: true,
            score: Some(0.95),
            channel_index: Some(3),
        };
        let resolved = project_result(
            &pending,
            CONFIG_ID,
            &envelope,
            DURATION,
            Some((verified, json!({"status":"success"}))),
            None,
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(resolved.judgment, "FAIL");
        assert_eq!(resolved.result["judgment_payload"]["ai_pass"], true);
    }

    #[test]
    fn review_round1_verified_steady_ng_can_publish_with_an_invalid_fft_table() {
        let mut envelope = envelope();
        let sound = &mut envelope["config"]["channels"][0];
        assert_eq!(sound["channel_index"], 3);
        sound["steady_segment_config"] = json!({"enabled":true});
        sound["fft_golden_mode"] = json!("delta");
        sound["fft_band_limits"] = serde_json::from_str("[{}]").unwrap();
        for uses_ai in [false, true] {
            envelope["analysis"]["toolchain"] = if uses_ai { json!({}) } else { Value::Null };
            let mut analysis = measure(&envelope);
            assert!(analysis.judgment.has_steady_segment_failure());
            assert!(analysis
                .judgment
                .checks
                .iter()
                .any(|check| check.source_channel == Some(3)
                    && check.metric == JudgmentMetric::Fft
                    && check.status == CheckStatus::Unavailable));
            let ai = uses_ai.then(|| {
                (
                    VerifiedAiVerdict {
                        passed: true,
                        score: Some(0.95),
                        channel_index: Some(3),
                    },
                    json!({"status":"success"}),
                )
            });
            let project = |analysis: &RecordAnalysis| {
                project_result(
                    analysis,
                    CONFIG_ID,
                    &envelope,
                    DURATION,
                    ai.clone(),
                    None,
                    None,
                )
            };
            let published = project(&analysis).unwrap().unwrap();
            assert_eq!(published.judgment, "FAIL");
            assert_eq!(published.result["judgment_payload"]["limit_pass"], false);
            analysis
                .judgment
                .checks
                .retain(|check| check.metric != JudgmentMetric::Fft);
            assert!(matches!(project(&analysis), Err("冻结频带限值无效")));
        }
    }

    #[test]
    fn pass_and_fail_require_every_configured_check_on_the_same_snapshot() {
        let mut envelope = envelope();
        envelope["config"]["channels"][0]["spl_average_lower_limit"] = json!(160.0);
        let mut analysis = measure(&envelope);
        let complete = project(&analysis, CONFIG_ID, &envelope, DURATION)
            .unwrap()
            .unwrap();
        assert_eq!(complete.judgment, "FAIL");
        assert_eq!(complete.result["summary_payload"]["overall_status"], "fail");
        assert_eq!(
            complete.result["summary_payload"]["rows"][1]["status"],
            "NG"
        );

        envelope["config"]["channels"][0]["fft_band_limits"] = json!([
            {"kind": "upper", "points": [{"freq": 100.0, "limit": 60.0}, {"freq": 1000.0, "limit": 60.0}]}
        ]);
        assert!(project(&analysis, CONFIG_ID, &envelope, DURATION)
            .unwrap()
            .is_none());
        analysis.judgment.status = JudgmentStatus::NotConfigured;
        assert!(project(&analysis, CONFIG_ID, &envelope, DURATION)
            .unwrap()
            .is_none());
        analysis.judgment.status = JudgmentStatus::Unavailable;
        assert!(project(&analysis, CONFIG_ID, &envelope, DURATION)
            .unwrap()
            .is_none());
    }

    #[test]
    fn spectrum_and_octave_charts_serialize_effective_lower_and_upper_limits() {
        let mut envelope = envelope();
        envelope["config"]["channels"][0]["fft_band_limits"] = json!([
            {"kind": "upper", "points": [{"freq": 100.0, "limit": 160.0}, {"freq": 1000.0, "limit": 160.0}]}
        ]);
        envelope["config"]["channels"][0]["oct_band_limits"] = json!([
            {"kind": "lower", "points": [{"freq": 25.0, "limit": -20.0}, {"freq": 2000.0, "limit": -20.0}]},
            {"kind": "upper", "points": [{"freq": 25.0, "limit": 160.0}, {"freq": 2000.0, "limit": 160.0}]}
        ]);
        let analysis = measure(&envelope);
        let published = project(&analysis, CONFIG_ID, &envelope, DURATION)
            .unwrap()
            .unwrap();
        let ch3 = &published.result["chart_payload"]["3"];
        assert!(ch3["fft"]["upper_limits_db"].is_array());
        assert!(ch3["fft"].get("lower_limits_db").is_none());
        assert!(ch3["octave"]["lower_limits_db"].is_array());
        assert!(ch3["octave"]["upper_limits_db"].is_array());
        assert_eq!(
            ch3["octave"]["upper_limits_db"].as_array().unwrap().len(),
            ch3["octave"]["center_freqs_hz"].as_array().unwrap().len()
        );
    }
}
