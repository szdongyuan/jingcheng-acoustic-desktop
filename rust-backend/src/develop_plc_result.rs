//! Evidence-backed develop PLC result preparation. This module does no S7 I/O.
//!
//! Resolution is deliberately off the capture path: it reads and hashes a
//! complete registered native recording and its analysis attachment. The
//! returned object retains their original read-only pins. A caller must still
//! hold the station/result edit gates, revalidate immediately before sending,
//! check the live PLC handshake and use its durable effect journal. Neither a
//! host observation nor a content digest proves physical trigger alignment.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use jingchen_backend::{
    legacy_config::{parse_config_channel_roles, validate_frozen_channel_roles, ChannelRoles},
    record_analysis::SteadySegmentStatus,
};
use rusqlite::{params, OptionalExtension};
use serde::{
    de::{Error as _, MapAccess, SeqAccess, Visitor},
    Deserialize, Deserializer,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::{
    develop_ai_analysis::{verify_saved_ai, SavedAiReview, VerifiedAiVerdict},
    develop_analysis_store::{AnalysisStore, RegisteredAudio},
    develop_capture_recovery_rpc::{open_analysis_capture, AnalysisCaptureInput},
    develop_capture_rpc::{CaptureOrigin, PlcCaptureCheckpoint},
    develop_plc_output_plan::{OutputValues, S7Write, Verdict},
    develop_run_history::{open_read_only, schema_version},
    develop_run_judgment::{develop_run_id, develop_uuid, read_saved_result, VerifiedSavedResult},
    develop_station_plan::StationRunPlan,
    plc_profile::AcousticPeak,
};

type Result<T> = std::result::Result<T, (&'static str, String)>;
const MAX_ARTIFACT_BYTES: u64 = 12 * 1024 * 1024;
const MAX_REFERENCE_BYTES: i64 = 16 * 1024;
const MAX_CHANNELS: usize = 256;
const MAX_SUMMARY_ROWS: usize = 64;
// Eight independent segment limits, two spectral limits, and one detector check per lane.
const MAX_JUDGMENT_CHECKS: usize = MAX_CHANNELS * 11 + 1;
const DB_WINDOW: Duration = Duration::from_secs(2);

/// This owns the native recording and result attachment pins; it is evidence,
/// not permission to issue or retry a PLC write.
pub(crate) struct VerifiedPlcResult {
    db_path: PathBuf,
    registered: RegisteredAudio,
    terminal: TerminalSnapshot,
    verdict: Verdict,
    values: OutputValues,
    writes: Vec<S7Write>,
    intent_digest: [u8; 32],
    _pcm: AnalysisCaptureInput,
    _artifact: VerifiedSavedResult<NativeResult>,
}

impl VerifiedPlcResult {
    pub(crate) fn verdict(&self) -> Verdict {
        self.verdict
    }
    pub(crate) fn values(&self) -> &OutputValues {
        &self.values
    }
    pub(crate) fn writes(&self) -> &[S7Write] {
        &self.writes
    }
    pub(crate) fn intent_digest(&self) -> [u8; 32] {
        self.intent_digest
    }

    /// Recheck the same registered PCM and terminal/attempt while their file
    /// pins are retained. This cannot close the race after return: the caller
    /// must hold the relevant edit gate until its effect is staged/sent.
    pub(crate) fn revalidate(
        &self,
        cancelled: impl Fn() -> bool + Clone + Send + 'static,
    ) -> Result<()> {
        if read_terminal(
            &self.db_path,
            &self.registered.run_id,
            &self.registered.audio_id,
            &self.terminal.attempt_id,
            self.terminal.revision,
            cancelled.clone(),
        )? != self.terminal
            || AnalysisStore::new(&self.db_path)
                .registered_audio(&self.registered.run_id, &self.registered.audio_id)?
                != self.registered
            || read_terminal(
                &self.db_path,
                &self.registered.run_id,
                &self.registered.audio_id,
                &self.terminal.attempt_id,
                self.terminal.revision,
                cancelled.clone(),
            )? != self.terminal
        {
            return Err(stale());
        }
        check_cancelled(&cancelled)
    }
}

/// Resolve the exact successful INITIAL attempt associated with this original
/// station observation and its early, writer-issued capture checkpoint.
/// `causal_revision` is the terminal revision, never a UI-rounded number.
pub(crate) fn resolve(
    db_path: &Path,
    station: &StationRunPlan,
    checkpoint: &PlcCaptureCheckpoint,
    audio_id: &str,
    attempt_id: &str,
    causal_revision: i64,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<VerifiedPlcResult> {
    check_cancelled(&cancelled)?;
    let run_id = checkpoint.run_id();
    let output = station
        .output
        .as_ref()
        .ok_or_else(|| invalid("工位没有显式 PLC 输出契约"))?;
    if !develop_run_id(run_id)
        || !develop_uuid(audio_id)
        || !develop_uuid(attempt_id)
        || causal_revision <= 0
        || station.capture.config_id != station.plc.config_id
        || station.workorder.config_id != station.plc.config_id
        || station.workorder.plc_id != station.plc.plc_id
        || output.plan().station() != &station.plc
        || !checkpoint.matches(station.plc.plc_id, station.workorder.trigger)
        || checkpoint.frames() == 0
        || checkpoint.frames() > station.capture.spec.expected_frames
    {
        return Err(invalid("原工位、触发、录音检查点或分析身份不一致"));
    }
    validate_observed_workorder(station)?;
    let terminal = read_terminal(
        db_path,
        run_id,
        audio_id,
        attempt_id,
        causal_revision,
        cancelled.clone(),
    )?;
    let registered = AnalysisStore::new(db_path).registered_audio(run_id, audio_id)?;
    validate_registration(station, checkpoint, &registered)?;
    let mut pcm = open_analysis_capture(db_path, &registered, cancelled.clone())?;
    if pcm.run_state != "SUCCEEDED" || pcm.causal_revision != causal_revision {
        return Err(stale());
    }
    // This is the full PCM digest from the already verified original WAV/JCR,
    // not merely the earlier admission-prefix digest.
    let pcm_digest = pcm.verified_pcm_digest(&cancelled)?;
    if pcm_digest.frames != registered.frame_count {
        return Err(invalid("完整录音摘要帧数不一致"));
    }
    let reference: Value = serde_json::from_str(&terminal.result_reference)
        .map_err(|_| invalid("分析附件引用无效"))?;
    if reference["schema"].as_str() != Some("analysis-result-artifact/v1")
        || reference["codec"].as_str() != Some("zlib")
    {
        return Err(invalid("PLC 结果需要原生已固定的分析附件"));
    }
    let artifact_sha = reference["sha256"]
        .as_str()
        .ok_or_else(|| invalid("分析附件缺少摘要"))?;
    let safe_cancel = || cancellation_requested(&cancelled);
    let artifact = read_saved_result::<NativeResult>(
        db_path,
        &terminal.result_reference,
        attempt_id,
        &terminal.judgment,
        MAX_ARTIFACT_BYTES,
        &safe_cancel,
    )?;
    let verdict = match terminal.judgment.as_str() {
        "PASS" => Verdict::Pass,
        "FAIL" => Verdict::Fail,
        _ => return Err(invalid("分析没有可回传的自动结论")),
    };
    let values = project_metrics(
        &artifact.result,
        station,
        &registered,
        attempt_id,
        &pcm_digest.sha256,
        verdict,
    )?;
    let writes = output
        .plan()
        .completion(verdict, &values)
        .map_err(|detail| ("PLC_RESULT_METRIC_UNAVAILABLE", detail))?;
    let (config, hardware, calibration) = registered.frozen_inputs();
    let config_sha: [u8; 32] = Sha256::digest(config.as_bytes()).into();
    let hardware_sha: [u8; 32] = Sha256::digest(hardware.as_bytes()).into();
    let calibration_sha: [u8; 32] = Sha256::digest(calibration.as_bytes()).into();
    let intent = json!({
        "schema":"develop-plc-result-intent/v1", "run_id":run_id, "audio_id":audio_id,
        "save_job_id":registered.save_job_id, "source_identity":registered.source_identity,
        "sample_rate_hz":registered.sample_rate_hz, "channels":registered.channel_count,
        "frames":registered.frame_count.to_string(), "pcm_sha256":pcm_digest.sha256,
        "config_snapshot_sha256":config_sha, "hardware_snapshot_sha256":hardware_sha,
        "calibration_snapshot_sha256":calibration_sha,
        "checkpoint_sha256":checkpoint.source_evidence(), "attempt_id":attempt_id,
        "causal_revision":causal_revision.to_string(), "result_artifact_sha256":artifact_sha,
        "contract_revision":output.revision().to_string(), "layout_sha256":output.layout_fingerprint(),
        "writes":writes,
    });
    let mut digest = Sha256::new();
    digest.update(b"jingchen/develop-plc/result-intent/v1\0");
    digest.update(serde_json::to_vec(&intent).map_err(|_| invalid("无法生成结果摘要"))?);
    let verified = VerifiedPlcResult {
        db_path: db_path.to_owned(),
        registered,
        terminal,
        verdict,
        values,
        writes,
        intent_digest: digest.finalize().into(),
        _pcm: pcm,
        _artifact: artifact,
    };
    verified.revalidate(cancelled)?;
    Ok(verified)
}

fn validate_observed_workorder(station: &StationRunPlan) -> Result<()> {
    let order = &station.workorder;
    let (sn, model, speed) = station.plc.workorder_offsets();
    if order.sn.is_some() != sn.is_some()
        || order.model.is_some() != model.is_some()
        || order.rotation_speed.is_some() != speed.is_some()
    {
        return Err(invalid("PLC 工单的字段与冻结输入映射不一致"));
    }
    let mut expected = serde_json::Map::new();
    for (key, value, max) in [("sn", &order.sn, 15), ("model", &order.model, 36)] {
        if let Some(value) = value {
            if value.len() > max
                || !value.is_ascii()
                || value.contains('\0')
                || value.trim() != value
            {
                return Err(invalid("PLC 工单文本无效"));
            }
            if !value.is_empty() {
                expected.insert(key.into(), json!(value));
            }
        }
    }
    if let Some(speed) = order.rotation_speed {
        expected.insert("rotation_speed".into(), json!(f64::from(speed)));
    }
    if station.plc.torque_configured() {
        if order.torque.is_none() || order.torque_source.is_none() || order.torque_status.is_none() {
            return Err(invalid("PLC 扭矩字段与冻结扭矩配置不一致"));
        }
        if let Some(torque) = order.torque {
            if !torque.is_finite() {
                return Err(invalid("PLC 扭矩数值无效"));
            }
            expected.insert("torque".into(), json!(f64::from(torque)));
        }
        if let Some(source) = &order.torque_source {
            expected.insert("torque_source".into(), json!(source));
        }
        if let Some(status) = &order.torque_status {
            expected.insert("torque_status".into(), json!(status));
        }
    } else if order.torque.is_some() || order.torque_source.is_some() || order.torque_status.is_some() {
        return Err(invalid("未启用 PLC 扭矩配置却存在扭矩数据"));
    }
    if !same_json(
        &station.capture.config_snapshot["workorder"],
        &Value::Object(expected),
    ) {
        return Err(invalid("PLC 工单与原冻结配置不一致"));
    }
    Ok(())
}

fn validate_registration(
    station: &StationRunPlan,
    checkpoint: &PlcCaptureCheckpoint,
    audio: &RegisteredAudio,
) -> Result<()> {
    let plan = &station.capture;
    if audio.run_id != checkpoint.run_id()
        || audio.config_id != plan.config_id
        || audio.sample_rate_hz != plan.spec.sample_rate
        || audio.channel_count != plan.spec.channels
        || audio.frame_count != plan.spec.expected_frames
    {
        return Err(invalid("登记音频与冻结录音几何不一致"));
    }
    let (config, hardware, calibration) = audio.frozen_inputs();
    let config: Value = serde_json::from_str(config).map_err(|_| invalid("运行配置无效"))?;
    let hardware: Value = serde_json::from_str(hardware).map_err(|_| invalid("运行硬件无效"))?;
    let calibration: Value =
        serde_json::from_str(calibration).map_err(|_| invalid("运行校准无效"))?;
    let expected_origin = CaptureOrigin::plc_observed_cursor(
        station.plc.plc_id,
        station.workorder.trigger,
        checkpoint.source_start_frame(),
    )
    .map_err(invalid)?;
    let CaptureOrigin::PlcObservedCursor(cursor) = expected_origin else {
        return Err(invalid("缺少 PLC 观测"));
    };
    if !same_json(&config, &plan.config_snapshot)
        || !same_json(&calibration, &plan.calibration_snapshot)
        || !same_json(&hardware["plc_observation"], &cursor.wire())
        || !same_json(
            &hardware["native_binding"],
            &serde_json::to_value(&station.binding).map_err(|_| invalid("设备绑定无效"))?,
        )
        || !same_json(
            &hardware["managed_input"],
            &serde_json::to_value(&plan.hardware).map_err(|_| invalid("受管输入无效"))?,
        )
    {
        return Err(invalid("登记的 PCM、PLC 观测或冻结工单不属于原工位"));
    }
    Ok(())
}

fn same_json(left: &Value, right: &Value) -> bool {
    matches!((serde_json::to_vec(left), serde_json::to_vec(right)), (Ok(a), Ok(b)) if a == b)
}

// Deserializing a typed projection lets serde skip chart arrays without
// materializing them. Counts are additionally bounded while streaming.
struct Bounded<T, const LIMIT: usize>(Vec<T>);

impl<'de, T: Deserialize<'de>, const LIMIT: usize> Deserialize<'de> for Bounded<T, LIMIT> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Items<T, const LIMIT: usize>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>, const LIMIT: usize> Visitor<'de> for Items<T, LIMIT> {
            type Value = Bounded<T, LIMIT>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "an array of at most {LIMIT} items")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut items = Vec::new();
                while let Some(value) = seq.next_element()? {
                    if items.len() == LIMIT {
                        return Err(A::Error::custom("too many items"));
                    }
                    items.push(value);
                }
                Ok(Bounded(items))
            }
        }
        deserializer.deserialize_seq(Items::<T, LIMIT>(std::marker::PhantomData))
    }
}

#[derive(Deserialize)]
struct NativeResult {
    legacy_overall: Option<String>,
    limit_pass: Option<bool>,
    ai_pass: Option<bool>,
    ai_score: Option<f64>,
    displayed_config_id: i64,
    config_payload: Value,
    captured_duration_sec: f64,
    analysis_window: [f64; 2],
    review: NativeReview,
    summary_payload: NativeSummary,
    judgment_payload: NativeJudgment,
    chart_payload: NativeCharts,
}

#[derive(Deserialize)]
struct NativeReview {
    algorithm_revision: String,
    workorder: Value,
    ai_result: Option<SavedAiReview>,
}

#[derive(Deserialize)]
struct NativeSummary {
    overall_status: String,
    overall_label: String,
    rows: Bounded<SummaryRow, MAX_SUMMARY_ROWS>,
}

#[derive(Deserialize)]
struct SummaryRow {
    item_key: String,
    actual_value: Option<f64>,
    channel_index: Option<u16>,
    constrained: Option<bool>,
    status: Option<String>,
}

#[derive(Deserialize)]
struct NativeJudgment {
    limit_pass: bool,
    overall: Option<String>,
    ai_pass: Option<bool>,
    ai_score: Option<f64>,
    checks: Option<Bounded<NativeCheck, MAX_JUDGMENT_CHECKS>>,
    channel_results: Bounded<ChannelResult, MAX_CHANNELS>,
}

#[derive(Deserialize)]
struct NativeCheck {
    metric: String,
    source_channel: Option<u16>,
    status: String,
}

#[derive(Deserialize)]
struct ChannelResult {
    channel_index: u16,
    #[serde(default)]
    spl_max_db: Option<f64>,
    #[serde(default)]
    loudness_max_sone: Option<f64>,
    #[serde(default)]
    calibrated: Option<bool>,
    #[serde(default)]
    steady_segment: Option<ChannelSteady>,
}

#[derive(Deserialize)]
struct ChannelSteady {
    status: SteadySegmentStatus,
}

#[derive(Default, Deserialize)]
struct ChartLane {
    #[serde(default)]
    stft_score: Option<ChartScore>,
    #[serde(default)]
    vibration: Option<ChartVibration>,
}

#[derive(Deserialize)]
struct ChartScore {
    #[serde(default)]
    summary_score: Option<f64>,
}
#[derive(Deserialize)]
struct ChartVibration {
    #[serde(default)]
    overall_rms: Option<f64>,
}

struct NativeCharts(Vec<(u16, ChartLane)>);

impl<'de> Deserialize<'de> for NativeCharts {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Charts;
        impl<'de> Visitor<'de> for Charts {
            type Value = NativeCharts;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a bounded channel chart object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut lanes = Vec::new();
                let mut seen = BTreeSet::new();
                while let Some(key) = map.next_key::<String>()? {
                    if lanes.len() == MAX_CHANNELS {
                        return Err(A::Error::custom("too many chart channels"));
                    }
                    let index = key
                        .parse::<u16>()
                        .ok()
                        .filter(|index| index.to_string() == key)
                        .filter(|index| seen.insert(*index))
                        .ok_or_else(|| A::Error::custom("invalid chart channel"))?;
                    lanes.push((index, map.next_value()?));
                }
                Ok(NativeCharts(lanes))
            }
        }
        deserializer.deserialize_map(Charts)
    }
}

const DISABLED_METRIC: f64 = -1.0;

fn apply_disabled_metric_sentinels(
    values: &mut OutputValues,
    primary_vibration: Option<u16>,
    ai_disabled: bool,
) {
    if primary_vibration.is_none() {
        values.vibration.get_or_insert(DISABLED_METRIC);
    }
    if ai_disabled {
        values.ai_score.get_or_insert(DISABLED_METRIC);
    }
    values.score.get_or_insert(DISABLED_METRIC);
}

fn project_metrics(
    result: &NativeResult,
    station: &StationRunPlan,
    audio: &RegisteredAudio,
    attempt_id: &str,
    pcm_digest: &[u8; 32],
    verdict: Verdict,
) -> Result<OutputValues> {
    let expected_pass = match verdict {
        Verdict::Pass => true,
        Verdict::Fail => false,
        Verdict::Error(_) => return Err(invalid("原分析没有异常输出结论")),
    };
    let frozen = &station.capture.config_snapshot;
    let roles = parse_config_channel_roles(&frozen["config"]).map_err(invalid)?;
    validate_frozen_channel_roles(&station.capture.physical_columns, &roles).map_err(invalid)?;
    let analysis = &frozen["analysis"];
    let duration = audio.frame_count as f64 / f64::from(audio.sample_rate_hz);
    let start = analysis["window_start_seconds"]
        .as_f64()
        .ok_or_else(|| invalid("冻结分析起点缺失"))?;
    let end = analysis["window_end_seconds"]
        .as_f64()
        .ok_or_else(|| invalid("冻结分析终点缺失"))?;
    if result.displayed_config_id != station.capture.config_id
        || !same_json(&result.config_payload, &frozen["config"])
        || !same_json(&result.review.workorder, &frozen["workorder"])
        || result.review.algorithm_revision != "legacy-judgment/v1"
        || analysis["algorithm_revision"].as_str() != Some("legacy-judgment/v1")
        || analysis.get("toolchain").is_none()
        || !duration.is_finite()
        || result.captured_duration_sec.to_bits() != duration.to_bits()
        || !start.is_finite()
        || !end.is_finite()
        || start < 0.0
        || end <= start
        || end > duration
        || result.analysis_window[0].to_bits() != start.to_bits()
        || result.analysis_window[1].to_bits() != end.to_bits()
        || result.summary_payload.overall_status != if expected_pass { "pass" } else { "fail" }
        || result.summary_payload.overall_label != if expected_pass { "PASS" } else { "FAIL" }
    {
        return Err(invalid("保存的分析与原录音、工单或自动结论不一致"));
    }
    let ai = verify_saved_ai(
        result.review.ai_result.as_ref(),
        audio,
        attempt_id,
        frozen,
        Some(pcm_digest),
    )
    .map_err(invalid)?;
    validate_result_ai(result, ai, expected_pass)?;
    let ai_disabled = ai.is_none();
    let mut values = extract_metrics(
        result,
        &station.capture.physical_columns,
        &roles,
        station.workorder.sn.clone(),
        ai,
    )?;
    apply_disabled_metric_sentinels(&mut values, roles.primary_vibration, ai_disabled);
    Ok(values)
}

fn validate_result_ai(
    result: &NativeResult,
    ai: Option<VerifiedAiVerdict>,
    expected_pass: bool,
) -> Result<()> {
    let mismatch = "保存的 AI 结果与业务判定不一致";
    let nested = &result.judgment_payload;
    let Some(ai) = ai else {
        if nested.limit_pass != expected_pass
            || nested.ai_pass.is_some()
            || nested.ai_score.is_some()
            || result.ai_pass.is_some()
            || result.ai_score.is_some()
        {
            return Err(invalid(mismatch));
        }
        return Ok(());
    };
    let legacy = if expected_pass { "合格" } else { "不合格" };
    let mut checks = nested
        .checks
        .as_ref()
        .ok_or_else(|| invalid(mismatch))?
        .0
        .iter()
        .filter(|check| check.metric == "ai");
    let check = checks.next().ok_or_else(|| invalid(mismatch))?;
    if checks.next().is_some()
        || check.status != if ai.passed { "ok" } else { "ng" }
        || check.source_channel != ai.channel_index
        || (nested.limit_pass && ai.passed) != expected_pass
        || result.legacy_overall.as_deref() != Some(legacy)
        || nested.overall.as_deref() != Some(legacy)
        || result.limit_pass != Some(nested.limit_pass)
        || nested.ai_pass != Some(ai.passed)
        || result.ai_pass != Some(ai.passed)
        || nested.ai_score != ai.score
        || result.ai_score != ai.score
    {
        return Err(invalid(mismatch));
    }
    Ok(())
}

fn extract_metrics(
    result: &NativeResult,
    selected: &[u16],
    roles: &ChannelRoles,
    sn: Option<String>,
    ai: Option<VerifiedAiVerdict>,
) -> Result<OutputValues> {
    let mut summary_keys = BTreeSet::new();
    for row in &result.summary_payload.rows.0 {
        if row.item_key.is_empty()
            || row.item_key.len() > 128
            || !summary_keys.insert(&row.item_key)
            || row.actual_value.is_some_and(|value| !value.is_finite())
        {
            return Err(invalid("分析摘要字段重复或数值无效"));
        }
    }
    let summary_value = |key: &str| {
        result
            .summary_payload
            .rows
            .0
            .iter()
            .find(|row| row.item_key == key)
            .and_then(|row| row.actual_value)
    };
    if let Some(ai) = ai {
        let row = result
            .summary_payload
            .rows
            .0
            .iter()
            .find(|row| row.item_key == "ai")
            .ok_or_else(|| invalid("分析摘要缺少 AI 判定项"))?;
        if row.status.as_deref() != Some(if ai.passed { "OK" } else { "NG" })
            || row.constrained != Some(true)
            || row.channel_index != ai.channel_index
            || row.actual_value != ai.score
        {
            return Err(invalid("分析摘要与已校验的 AI 判定不一致"));
        }
    } else if summary_value("ai").is_some() {
        return Err(invalid("分析摘要的 AI 分数缺少已校验的执行证据"));
    }

    let mut expected_sound = selected
        .iter()
        .copied()
        .filter(|index| !roles.vibration_channels.contains(index))
        .collect::<BTreeSet<_>>();
    let channels = &result.judgment_payload.channel_results.0;
    for channel in channels {
        if !expected_sound.remove(&channel.channel_index) {
            return Err(invalid("分析通道与原录音不一致"));
        }
        if [channel.spl_max_db, channel.loudness_max_sone]
            .into_iter()
            .flatten()
            .any(|value| !value.is_finite())
        {
            return Err(invalid("分析指标不是有限数"));
        }
    }
    if !expected_sound.is_empty() {
        return Err(invalid("分析缺少原声学通道"));
    }
    // Older artifacts did not serialize the calibration flag. Preserve their
    // scalar behavior and treat absent legacy measurements as unavailable.
    let acoustic = channels
        .iter()
        .filter(|channel| channel.calibrated != Some(false));
    let failed = |channel: &ChannelResult| {
        channel
            .steady_segment
            .as_ref()
            .is_some_and(|steady| steady.status == SteadySegmentStatus::Failed)
    };
    let spl = AcousticPeak::reduce(
        acoustic
            .clone()
            .map(|channel| (channel.spl_max_db, failed(channel))),
    );
    let loudness =
        AcousticPeak::reduce(acoustic.map(|channel| (channel.loudness_max_sone, failed(channel))));
    let mut previous_position = None;
    let mut vibration_rms: Option<f64> = None;
    for (index, lane) in &result.chart_payload.0 {
        let position = selected
            .iter()
            .position(|value| value == index)
            .ok_or_else(|| invalid("图表通道与原录音不一致"))?;
        if previous_position.is_some_and(|previous| position <= previous) {
            return Err(invalid("图表通道顺序无效"));
        }
        previous_position = Some(position);
        if let Some(value) = lane
            .stft_score
            .as_ref()
            .and_then(|score| score.summary_score)
        {
            if !value.is_finite() {
                return Err(invalid("频谱评分无效"));
            }
        }
        if Some(*index) == roles.primary_vibration {
            vibration_rms = lane.vibration.as_ref()
                .and_then(|vibration| vibration.overall_rms)
                .filter(|value| value.is_finite());
        }
    }
    Ok(OutputValues {
        sn,
        score: Some(DISABLED_METRIC),
        spl,
        loudness,
        vibration: vibration_rms,
        ai_score: ai.and_then(|result| result.score),
    })
}

#[derive(Debug, PartialEq, Eq)]
struct TerminalSnapshot {
    attempt_id: String,
    revision: i64,
    judgment: String,
    result_reference: String,
    terminal_at: String,
}

fn read_terminal(
    db_path: &Path,
    run_id: &str,
    audio_id: &str,
    attempt_id: &str,
    revision: i64,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<TerminalSnapshot> {
    check_cancelled(&cancelled)?;
    let mut db = open_read_only(db_path)?.ok_or_else(|| invalid("运行数据库不存在"))?;
    let deadline = Instant::now() + DB_WINDOW;
    let interrupt = cancelled.clone();
    db.progress_handler(
        500,
        Some(move || cancellation_requested(&interrupt) || Instant::now() >= deadline),
    );
    let outcome = (|| {
        let tx = db.transaction().map_err(db_error)?;
        schema_version(&tx)?;
        let result = tx.query_row(
            "SELECT r.judgment, r.terminal_at, a.result_payload_json \
             FROM main.run r JOIN main.analysis_attempt a ON a.run_id=r.run_id COLLATE BINARY \
             WHERE r.run_id=?1 COLLATE BINARY AND a.attempt_id=?2 COLLATE BINARY \
               AND a.audio_id=?3 COLLATE BINARY AND r.ingress_kind='CAPTURED' AND r.trigger_source='PLC' \
               AND r.state='SUCCEEDED' AND r.judgment_source='AUTOMATIC' AND r.causal_revision=?4 \
               AND r.manual_judgment_revision IS NULL AND r.fault_type IS NULL \
               AND r.terminal_code='ANALYSIS_SUCCEEDED' AND r.judgment IN ('PASS','FAIL') \
               AND typeof(r.terminal_at)='text' AND length(CAST(r.terminal_at AS BLOB)) BETWEEN 1 AND 64 \
               AND r.judged_at=r.terminal_at COLLATE BINARY \
               AND a.attempt_kind='INITIAL' AND a.state='SUCCEEDED' AND a.judgment=r.judgment COLLATE BINARY \
               AND a.error_code IS NULL AND a.terminal_at=r.terminal_at COLLATE BINARY \
               AND typeof(a.result_payload_json)='text' AND length(CAST(a.result_payload_json AS BLOB)) BETWEEN 1 AND ?5 \
               AND (SELECT count(*) FROM main.run x WHERE x.run_id=?1 COLLATE BINARY)=1 \
               AND (SELECT count(*) FROM main.analysis_attempt b WHERE b.attempt_id=?2 COLLATE BINARY)=1 \
               AND (SELECT count(*) FROM main.analysis_attempt b WHERE b.run_id=r.run_id COLLATE BINARY AND b.attempt_kind='INITIAL')=1",
            params![run_id, attempt_id, audio_id, revision, MAX_REFERENCE_BYTES],
            |row| Ok(TerminalSnapshot { attempt_id:attempt_id.to_owned(), revision,
                judgment:row.get(0)?, terminal_at:row.get(1)?, result_reference:row.get(2)? })
        ).optional().map_err(db_error)?;
        tx.commit().map_err(db_error)?;
        result.ok_or_else(stale)
    })();
    check_cancelled(&cancelled)?;
    if Instant::now() >= deadline {
        return Err(("PLC_RESULT_TIMEOUT", "PLC 结果只读核验超时".into()));
    }
    outcome
}

fn db_error(error: impl std::fmt::Display) -> (&'static str, String) {
    ("PLC_RESULT_DATABASE", error.to_string())
}
fn stale() -> (&'static str, String) {
    (
        "PLC_RESULT_STALE",
        "运行、原分析或音频登记已变化，必须重新核对".into(),
    )
}
fn invalid(message: impl Into<String>) -> (&'static str, String) {
    ("PLC_RESULT_INVALID", message.into())
}
fn cancelled_error() -> (&'static str, String) {
    ("CANCELLED", "PLC 结果核验已取消".into())
}
fn cancellation_requested(cancelled: &impl Fn() -> bool) -> bool {
    !matches!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(cancelled)),
        Ok(false)
    )
}
fn check_cancelled(cancelled: &impl Fn() -> bool) -> Result<()> {
    if cancellation_requested(cancelled) {
        Err(cancelled_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::develop_analysis_rpc::publication_tests::{AiCase, PublishedCapture};
    use crate::develop_plc_output_plan::Field;

    fn resolve_capture(capture: &PublishedCapture) -> Result<VerifiedPlcResult> {
        resolve(
            &capture.runs,
            &capture.station,
            &capture.checkpoint,
            &capture.attempt.audio.audio_id,
            &capture.attempt.attempt_id,
            capture.revision,
            || false,
        )
    }

    #[test]
    fn six_channel_multi_ai_layout_survives_limits_analysis_plc_and_replay() {
        use crate::develop_archive_ai::{
            load_archive_run_snapshots, resolve_archive_channel_plan, ChannelMode,
        };
        use crate::develop_native_binding::{BindNativeInput, NativeBindingStore};
        use jingchen_backend::cpal_input::{HostKind, InputDevice, InputFormat};

        let order = [7, 3, 6, 2, 1, 0];
        let layout = json!({"version":2, "columns":3, "rows":2,
            "panels":(0..6).map(|i| json!({
                "id":format!("lane{i}"), "type":if i < 2 { "vibration_stft" } else { "stft" },
                "row":i / 3, "column":i % 3, "row_span":1, "column_span":1,
                "channel":format!("selected_{}", i + 1)
            })).collect::<Vec<_>>()});
        let capture = PublishedCapture::with_config(AiCase::AnyPass, true, |db, root| {
            db.execute_batch("ALTER TABLE test_config_table ADD result_dashboard_layout TEXT;
                ALTER TABLE test_config_table ADD vibration_channel_indices TEXT;
                ALTER TABLE test_config_table ADD vibration_view_channel_index INTEGER;
                ALTER TABLE channel_config_table ADD spl_upper_enabled INTEGER DEFAULT 1;
                ALTER TABLE channel_config_table ADD spl_upper_limit REAL DEFAULT 120;
                INSERT INTO channel_config_table(channel_config_id,config_id,channel_index)
                    VALUES (3,1,7),(4,1,3),(5,1,6),(6,1,2);
                UPDATE channel_config_table SET spl_upper_limit=110 WHERE channel_index=6;
                UPDATE test_config_ai_binding_table SET params_json=json_set(params_json,'$.decision_threshold',0.55);
                UPDATE plc_field_offset_table SET res_vibrate_data_offset='136.0';").unwrap();
            db.execute("UPDATE test_config_table SET selected_channels=?1, result_dashboard_layout=?2,
                vibration_channel_indices='[7,3]', vibration_view_channel_index=3",
                params![json!(order).to_string(), layout.to_string()]).unwrap();
            let calibration = json!({"version":2, "channels":(0..8).map(|i| json!({
                "channel_index":i, "trusted":true, "channel_calibration_revision":1, "correction_db":94.0
            })).collect::<Vec<_>>()});
            db.execute("UPDATE managed_audio_input_table SET descriptor_input_channels=8, calibration_json=?1",
                [calibration.to_string()]).unwrap();
            let device = InputDevice {
                host: HostKind::Wasapi,
                id: "dev-a".into(),
                name: "合成输入".into(),
                formats: vec![InputFormat {
                    channels: 8,
                    min_sample_rate: 44_100,
                    max_sample_rate: 48_000,
                    sample_format: "F32".into(),
                }],
            };
            let binding = BindNativeInput {
                hardware_id: 31,
                expected_hardware_revision: 2,
                expected_binding_revision: Some(1),
                host: device.host,
                device_id: device.id.clone(),
            };
            NativeBindingStore::new(&root.join("develop_cpal_bindings.db"))
                .bind(db, &binding, &[device])
                .unwrap();

            let limits = crate::plc_limit_values::load(db, 1).unwrap().unwrap();
            assert_eq!(limits.reals[0].1, 110.0);
            assert_eq!(limits.reals[6].1, 0.55);
        });

        let result = &capture.result;
        assert_eq!(result["config_payload"]["result_dashboard_layout"], layout);
        assert_eq!(result["review"]["ai_result"]["evidence"]["channel_order"], json!(order));
        assert_eq!(result["dashboard_channels"], json!(order.map(|id| json!({
            "source_channel":id, "kind":if id == 7 || id == 3 { "vibration" } else { "acoustic" },
            "primary_vibration":id == 3
        }))));
        assert_eq!(result["channel_results"].as_array().unwrap().len(), 4);

        let primary = result["chart_payload"]["3"]["vibration"]["overall_rms"].as_f64().unwrap();
        let verified = resolve_capture(&capture).unwrap();
        assert_eq!(verified.values().vibration, Some(primary));
        assert_eq!(verified.values().ai_score, Some(0.48));
        assert_eq!(verified.verdict(), Verdict::Pass);
        assert!(verified.writes().contains(&S7Write::Real32 {
            field: Field::Vibration,
            db: 7,
            byte: 136,
            big_endian: (primary as f32).to_be_bytes(),
        }));

        let history = crate::develop_run_history::list(
            &capture.runs,
            &json!({"config_ids":["1"], "include_summaries":true}),
        ).unwrap();
        let entry = &history["entries"][0];
        assert_eq!(entry["selected_channels"], json!(order));
        assert_eq!(entry["default_playback_channel"], 6);
        assert_eq!(entry["summary_payload"]["ai_strategy"]["strategy"], "any_pass");
        assert_eq!(entry["summary_payload"]["ai_models"].as_array().unwrap().len(), 3);

        let ids = std::slice::from_ref(&capture.attempt.audio.run_id);
        let rows = load_archive_run_snapshots(&capture.runs, ids, &|| false).unwrap();
        assert_eq!(rows[0].original_ai_score, Some(0.48));
        let plan = |mode| resolve_archive_channel_plan(&rows[0], mode).unwrap().used_channel_display;
        assert_eq!(plan(ChannelMode::PrimaryAcoustic), "CH7 (主声学)");
        assert_eq!(plan(ChannelMode::OriginalConfig), "CH8 / CH4 / CH7 / CH3 / CH2 / CH1");
    }

    #[test]
    fn multi_ai_resolution_writes_one_headline_and_the_strategy_verdict() {
        for (case, verdict) in [
            (AiCase::AllPass, Verdict::Fail),
            (AiCase::AnyPass, Verdict::Pass),
        ] {
            let capture = PublishedCapture::new(case, true);
            let verified = resolve_capture(&capture).unwrap();
            assert_eq!(verified.verdict(), verdict);
            assert_eq!(verified.values().ai_score, Some(0.48));
            let bit = |field, bit, value| S7Write::Bit {
                field,
                db: 7,
                byte: 0,
                bit,
                value,
            };
            assert_eq!(
                verified.writes(),
                &[
                    S7Write::Int16 {
                        field: Field::Error,
                        db: 7,
                        byte: 104,
                        big_endian: [0, 0]
                    },
                    bit(Field::Result, 5, verdict == Verdict::Pass),
                    S7Write::Real32 {
                        field: Field::AiScore,
                        db: 7,
                        byte: 140,
                        big_endian: 0.48_f32.to_be_bytes()
                    },
                    bit(Field::Finish, 4, true),
                    bit(Field::Testing, 3, false),
                ]
            );
        }
    }

    #[test]
    fn multi_ai_resolution_rejects_repacked_non_headline_evidence() {
        let capture = PublishedCapture::new(AiCase::AnyPass, true);
        resolve_capture(&capture).unwrap();
        let db = rusqlite::Connection::open(&capture.runs).unwrap();
        for (field, value) in [
            ("deployment_sha256", json!("ab".repeat(32))),
            ("passed", json!(true)),
        ] {
            let mut altered = capture.result.clone();
            let advisory = &mut altered["review"]["ai_result"]["models"][2];
            assert_ne!(advisory[field], value);
            advisory[field] = value;
            // Recompute the outer file digest so only the AI evidence check can detect the edit.
            let artifact = crate::develop_analysis_artifacts::publish(
                &capture.runs,
                &capture.attempt.attempt_id,
                &capture.judgment,
                &altered,
                &|| false,
            )
            .unwrap();
            db.execute(
                "UPDATE analysis_attempt SET result_payload_json=?1 WHERE attempt_id=?2",
                params![artifact.reference_json(), capture.attempt.attempt_id],
            )
            .unwrap();
            let error = resolve_capture(&capture)
                .err()
                .expect("altered AI evidence accepted");
            assert_eq!(error.0, "PLC_RESULT_INVALID");
            assert!(error.1.contains("AI"), "{error:?}");
        }
    }

    #[test]
    fn multi_ai_missing_headline_only_blocks_a_mapped_score_register() {
        for (case, verdict) in [
            (AiCase::AllTimeout, Verdict::Fail),
            (AiCase::AdvisoryFirstTimeout, Verdict::Pass),
        ] {
            let unmapped = PublishedCapture::new(case, false);
            let verified = resolve_capture(&unmapped).unwrap();
            assert_eq!(verified.verdict(), verdict);
            assert_eq!(verified.values().ai_score, None);
            assert_eq!(verified.writes().len(), 4);
            assert!(!verified
                .writes()
                .iter()
                .any(|write| matches!(write, S7Write::Real32 { .. })));
            let mapped = PublishedCapture::new(case, true);
            let error = resolve_capture(&mapped)
                .err()
                .expect("enabled AI cannot write a sentinel");
            assert_eq!(error.0, "PLC_RESULT_METRIC_UNAVAILABLE");
            assert!(error.1.contains("AiScore"), "{error:?}");
        }
    }

    fn legacy_vibration() -> ChannelRoles {
        parse_config_channel_roles(&json!({"vibration_view_channel_index":2})).unwrap()
    }

    fn result_json() -> Value {
        json!({
            "displayed_config_id": 1, "config_payload": {}, "captured_duration_sec": 1.0,
            "analysis_window": [0.0, 1.0], "review": {"algorithm_revision":"legacy-judgment/v1","workorder":{}},
            "summary_payload": {"overall_status":"pass", "overall_label":"PASS", "rows":[
                {"item_key":"stft_score","actual_value":88.5}, {"item_key":"ai","actual_value":null}
            ]},
            "judgment_payload": {"limit_pass":true,"ai_pass":null,"ai_score":null,"channel_results":[
                {"channel_index":0,"spl_max_db":61.0,"loudness_max_sone":2.5},
                {"channel_index":1,"spl_max_db":75.0,"loudness_max_sone":1.0}
            ]},
            "chart_payload": {"0":{"stft_score":{"summary_score":70.0,"scores":[1,2,3]}},
                "1":{}, "2":{"vibration":{"overall_rms":0.25}}}
        })
    }

    #[test]
    fn metrics_reduce_acoustic_peaks_and_ignore_historical_spectrum_scores() {
        let result: NativeResult = serde_json::from_value(result_json()).unwrap();
        let values =
            extract_metrics(&result, &[0, 1, 2], &legacy_vibration(), Some("SN-1".into()), None).unwrap();
        assert_eq!(values.sn.as_deref(), Some("SN-1"));
        assert_eq!(values.score, Some(-1.0));
        assert_eq!(values.spl, AcousticPeak::Measured(75.0));
        assert_eq!(values.loudness, AcousticPeak::Measured(2.5));
        assert_eq!(values.vibration, Some(0.25));
        assert_eq!(values.ai_score, None);

        let mut missing = result_json();
        missing["summary_payload"]["rows"].as_array_mut().unwrap().remove(0);
        missing["chart_payload"]["0"].as_object_mut().unwrap().remove("stft_score");
        for channel in missing["judgment_payload"]["channel_results"]
            .as_array_mut()
            .unwrap()
        {
            channel.as_object_mut().unwrap().remove("spl_max_db");
            channel.as_object_mut().unwrap().remove("loudness_max_sone");
        }
        missing["chart_payload"]["2"]["vibration"]["overall_rms"] = Value::Null;
        let missing: NativeResult = serde_json::from_value(missing).unwrap();
        let values = extract_metrics(&missing, &[0, 1, 2], &legacy_vibration(), None, None).unwrap();
        assert_eq!(values.score, Some(-1.0));
        assert_eq!(values.spl, AcousticPeak::Unavailable);
        assert_eq!(values.loudness, AcousticPeak::Unavailable);
        assert!(values.vibration.is_none() && values.ai_score.is_none() && values.sn.is_none());
    }

    #[test]
    fn steady_segment_plc_provenance_is_reduced_per_register() {
        let mut artifact = result_json();
        let channels = &mut artifact["judgment_payload"]["channel_results"];
        channels[0] =
            json!({"channel_index":0,"calibrated":true,"steady_segment":{"status":"failed"}});
        let failed = channels.clone();
        let mut only_failed = artifact.clone();
        only_failed["judgment_payload"]["channel_results"] = json!([failed[0]]);
        only_failed["chart_payload"]
            .as_object_mut()
            .unwrap()
            .remove("1");
        let single: NativeResult = serde_json::from_value(only_failed).unwrap();
        let values = extract_metrics(&single, &[0, 2], &legacy_vibration(), None, None).unwrap();
        assert_eq!(
            (values.spl, values.loudness),
            (
                AcousticPeak::SegmentationFailed,
                AcousticPeak::SegmentationFailed
            )
        );

        artifact["chart_payload"]["1"]["spl"] = json!({"values_db":[170.0]});
        artifact["chart_payload"]["1"]["loudness"] = json!({"values":[90.0]});
        let mixed = |artifact: &Value| {
            let result: NativeResult = serde_json::from_value(artifact.clone()).unwrap();
            extract_metrics(&result, &[0, 1, 2], &legacy_vibration(), None, None).unwrap()
        };
        let measured = mixed(&artifact);
        assert_eq!(
            (measured.spl, measured.loudness),
            (AcousticPeak::Measured(75.0), AcousticPeak::Measured(1.0))
        );
        artifact["judgment_payload"]["channel_results"][1]["loudness_max_sone"] = Value::Null;
        let split = mixed(&artifact);
        assert_eq!(
            (split.spl, split.loudness),
            (AcousticPeak::Measured(75.0), AcousticPeak::Unavailable)
        );
        artifact["judgment_payload"]["channel_results"][1]["spl_max_db"] = Value::Null;
        let missing = mixed(&artifact);
        assert_eq!(
            (missing.spl, missing.loudness),
            (AcousticPeak::Unavailable, AcousticPeak::Unavailable)
        );
    }

    #[test]
    fn ambiguous_channels_and_unbounded_rows_fail_closed() {
        let mut wrong = result_json();
        wrong["judgment_payload"]["channel_results"][1]["channel_index"] = json!(0);
        let wrong: NativeResult = serde_json::from_value(wrong).unwrap();
        assert!(extract_metrics(&wrong, &[0, 1, 2], &legacy_vibration(), None, None).is_err());
        let mut oversized = result_json();
        oversized["summary_payload"]["rows"] = json!((0..=MAX_SUMMARY_ROWS)
            .map(|id| json!({"item_key":format!("metric-{id}"),"actual_value":null}))
            .collect::<Vec<_>>());
        assert!(serde_json::from_value::<NativeResult>(oversized).is_err());
    }

    #[test]
    fn ai_score_requires_a_verified_matching_business_result() {
        let mut combined = result_json();
        combined["legacy_overall"] = json!("不合格");
        combined["limit_pass"] = json!(true);
        combined["ai_pass"] = json!(false);
        combined["ai_score"] = json!(0.25);
        combined["judgment_payload"]["overall"] = json!("不合格");
        combined["judgment_payload"]["ai_pass"] = json!(false);
        combined["judgment_payload"]["ai_score"] = json!(0.25);
        combined["judgment_payload"]["checks"] =
            json!([{"metric":"ai","source_channel":1,"status":"ng"}]);
        combined["summary_payload"]["rows"][1] = json!({
            "item_key":"ai","actual_value":0.25,"constrained":true,"status":"NG","channel_index":1
        });
        let ai = Some(VerifiedAiVerdict {
            passed: false,
            score: Some(0.25),
            channel_index: Some(1),
        });
        let result: NativeResult = serde_json::from_value(combined.clone()).unwrap();
        validate_result_ai(&result, ai, false).unwrap();
        assert!(validate_result_ai(&result, ai, true).is_err());
        assert!(validate_result_ai(&result, None, true).is_err());
        let metrics = extract_metrics(&result, &[0, 1, 2], &legacy_vibration(), None, ai).unwrap();
        assert_eq!(metrics.ai_score, Some(0.25));
        assert!(extract_metrics(&result, &[0, 1, 2], &legacy_vibration(), None, None).is_err());
        combined["summary_payload"]["rows"][1]["channel_index"] = json!(0);
        let altered: NativeResult = serde_json::from_value(combined).unwrap();
        assert!(extract_metrics(&altered, &[0, 1, 2], &legacy_vibration(), None, ai).is_err());
    }

    #[test]
    fn terminal_snapshot_rejects_changed_audio_manual_revision_and_duplicate_initial() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("isolated.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("PRAGMA application_id=1245924688; PRAGMA user_version=3;
            CREATE TABLE run(run_id TEXT PRIMARY KEY,ingress_kind TEXT,trigger_source TEXT,state TEXT,
                judgment_source TEXT,causal_revision INTEGER,manual_judgment_revision INTEGER,
                fault_type TEXT,terminal_code TEXT,judgment TEXT,terminal_at TEXT,judged_at TEXT);
            CREATE TABLE audio(audio_id TEXT);
            CREATE TABLE analysis_attempt(attempt_id TEXT PRIMARY KEY,run_id TEXT,audio_id TEXT,
                attempt_kind TEXT,state TEXT,judgment TEXT,error_code TEXT,terminal_at TEXT,result_payload_json TEXT);
            INSERT INTO run VALUES('r','CAPTURED','PLC','SUCCEEDED','AUTOMATIC',3,NULL,NULL,
                'ANALYSIS_SUCCEEDED','PASS','2026-11-22T01:00:00Z','2026-11-22T01:00:00Z');
            INSERT INTO analysis_attempt VALUES('a','r','pcm','INITIAL','SUCCEEDED','PASS',NULL,
                '2026-11-22T01:00:00Z','{}');").unwrap();
        assert_eq!(
            read_terminal(&path, "r", "pcm", "a", 3, || false)
                .unwrap()
                .judgment,
            "PASS"
        );
        assert!(read_terminal(&path, "r", "other", "a", 3, || false).is_err());
        assert!(read_terminal(&path, "r", "pcm", "a", 4, || false).is_err());
        db.execute(
            "UPDATE run SET manual_judgment_revision=4 WHERE run_id='r'",
            [],
        )
        .unwrap();
        assert!(read_terminal(&path, "r", "pcm", "a", 3, || false).is_err());
        db.execute(
            "UPDATE run SET manual_judgment_revision=NULL WHERE run_id='r'",
            [],
        )
        .unwrap();
        db.execute("INSERT INTO analysis_attempt SELECT 'other',run_id,audio_id,attempt_kind,state,judgment,error_code,terminal_at,result_payload_json FROM analysis_attempt WHERE attempt_id='a'", []).unwrap();
        assert!(read_terminal(&path, "r", "pcm", "a", 3, || false).is_err());
        assert_eq!(
            read_terminal(&path, "r", "pcm", "a", 3, || true)
                .unwrap_err()
                .0,
            "CANCELLED"
        );
    }

    #[test]
    fn task4_plc_projects_only_designated_vibration_and_rejects_missing_primary_at_completion() {
        use std::num::NonZeroU64;
        use jingchen_backend::{plc_trigger::{DetectedTrigger, TriggerId}, qpc_alignment::TriggerQpc};
        use crate::{
            develop_plc_contracts::tests::protocol_fixture,
            develop_plc_output_plan::{DeclaredOutputContract, ErrorEncoding, Field},
            develop_plc_trigger_input::ObservedWorkorder,
            develop_run_audio_export::tests::registered_audio_fixture,
            develop_station_plan::{StationPlanSet, StationSelection, VersionedOutputContract},
        };
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let db = protocol_fixture(root, &[(32,11,7)]);
        db.execute("UPDATE plc_field_offset_table SET res_vibrate_data_offset='136.0'", []).unwrap();
        let selected = StationSelection { config_id:32, expected_generation:None,
            output_contract: Some(VersionedOutputContract { revision: NonZeroU64::new(1).unwrap(),
                declared:DeclaredOutputContract { error_encoding:ErrorEncoding::Int16,
                    input_sn_capacity:Some(15),input_model_capacity:Some(36),output_sn_capacity:Some(15),output_model_capacity:None } }) };
        let stations = StationPlanSet::load(&db, &root.join("develop_cpal_bindings.db"), &[selected]).unwrap();
        let plan = &stations.stations()[0];
        let mut station = StationRunPlan { plc: plan.plc().clone(), capture: plan.capture().clone(),
            binding:plan.binding().clone(), output:plan.output().cloned(), observed_at: Instant::now(),
            workorder:ObservedWorkorder { trigger:DetectedTrigger { id:TriggerId { generation:1,sequence:1 },
                observed:TriggerQpc::new(1,10_000_000).unwrap(),audio_generation:None }, config_id:32,plc_id:11,
                sn:Some("SN-1".into()),model:None,rotation_speed:None,torque:None,torque_source:None,torque_status:None } };
        let selection = registered_audio_fixture(root);
        let audio = AnalysisStore::new(&root.join("run_v2.db")).registered_audio(&selection.run_id, &selection.audio_id).unwrap();
        let duration = audio.frame_count as f64 / f64::from(audio.sample_rate_hz);
        station.capture.config_snapshot = json!({"config":{"config_id":32},"workorder":{"sn":"SN-1"},
            "analysis":{"window_start_seconds":0.0,"window_end_seconds":duration,
                "algorithm_revision":"legacy-judgment/v1","toolchain":null}});
        let order = [7,3,6,2,1,0];
        let set_roles = |station: &mut StationRunPlan, selected: &[u16], list: Option<Value>, primary: Option<u16>| {
            station.capture.physical_columns = selected.to_vec();
            let config = &mut station.capture.config_snapshot["config"];
            config["selected_channels"] = json!(selected);
            config["vibration_view_channel_index"] = json!(primary);
            if let Some(list) = list { config["vibration_channel_indices"] = list; }
            else { config.as_object_mut().unwrap().remove("vibration_channel_indices"); }
        };
        let native = |station: &StationRunPlan, sound: &[u16], charts: Value| -> NativeResult {
            let mut artifact = result_json();
            artifact["displayed_config_id"] = json!(32);
            artifact["config_payload"] = station.capture.config_snapshot["config"].clone();
            artifact["review"]["workorder"] = station.capture.config_snapshot["workorder"].clone();
            artifact["captured_duration_sec"] = json!(duration);
            artifact["analysis_window"] = json!([0.0,duration]);
            artifact["judgment_payload"]["channel_results"] = json!(sound.iter()
                .map(|id| json!({"channel_index":id,"spl_max_db":61.0,"loudness_max_sone":2.5})).collect::<Vec<_>>());
            artifact["chart_payload"] = charts;
            serde_json::from_value(artifact).unwrap()
        };
        let project = |station: &StationRunPlan, native: &NativeResult| project_metrics(native, station, &audio, "attempt", &[0;32], Verdict::Pass);
        let output = station.output.clone().unwrap();
        let assert_write = |values: &OutputValues, rms: f32| {
            let writes = output.plan().completion(Verdict::Pass, values).unwrap();
            assert!(writes.contains(&S7Write::Real32 { field:Field::Vibration, db:7, byte:136, big_endian:rms.to_be_bytes() }));
        };
        set_roles(&mut station, &order, Some(json!([2,3])), Some(2));
        let charts = json!({"3":{"vibration":{"overall_rms":0.90}},"2":{"vibration":{"overall_rms":0.25}}});
        let sound = [7,6,1,0];
        let values = project(&station, &native(&station, &sound, charts.clone())).unwrap();
        assert_eq!(values.spl, AcousticPeak::Measured(61.0));
        assert_eq!(values.vibration, Some(0.25));
        assert_write(&values, 0.25);
        for missing in [json!(null), json!({}), json!({"overall_rms":null})] {
            let mut incomplete = charts.clone();
            incomplete["2"]["vibration"] = missing;
            let values = project(&station, &native(&station, &sound, incomplete)).unwrap();
            assert_eq!(values.vibration, None);
            assert_eq!(output.plan().completion(Verdict::Pass, &values).unwrap_err(), "PLC Vibration 已配置但本次指标不可用");
        }
        let mut nonfinite = native(&station, &sound, charts.clone());
        nonfinite.chart_payload.0[1].1.vibration.as_mut().unwrap().overall_rms = Some(f64::NAN);
        let values = project(&station, &nonfinite).unwrap();
        assert_eq!(values.vibration, None);
        assert_eq!(output.plan().completion(Verdict::Pass, &values).unwrap_err(), "PLC Vibration 已配置但本次指标不可用");
        set_roles(&mut station, &order, Some(json!([])), None);
        assert_write(&project(&station, &native(&station, &order, json!({}))).unwrap(), -1.0);
        set_roles(&mut station, &[0,2], None, Some(2));
        assert_write(&project(&station, &native(&station, &[0], json!({"2":charts["2"]}))).unwrap(), 0.25);
        set_roles(&mut station, &[0], None, Some(0));
        assert_write(&project(&station, &native(&station, &[], json!({"0":charts["2"]}))).unwrap(), 0.25);
        for (list, primary, sound) in [(json!("bad"),0,&[1][..]), (json!([]),0,&[1]), (json!([7]),7,&[0,1]), (json!([0,1]),0,&[1])] {
            set_roles(&mut station, &[0,1], Some(list), Some(primary));
            assert!(project(&station, &native(&station, sound, json!({}))).is_err());
        }
    }

    #[test]
    fn disabled_config_metrics_use_legacy_sentinel_while_enabled_missing_metrics_fail() {
        let mut values = OutputValues {
            sn: Some("SN-1".into()),
            score: None,
            spl: AcousticPeak::Measured(68.0),
            loudness: AcousticPeak::Measured(2.1),
            vibration: None,
            ai_score: None,
        };
        apply_disabled_metric_sentinels(&mut values, None, true);
        assert_eq!(values.score, Some(-1.0));
        assert_eq!(values.vibration, Some(-1.0));
        assert_eq!(values.ai_score, Some(-1.0));
        assert_eq!(values.spl, AcousticPeak::Measured(68.0));
        assert_eq!(values.loudness, AcousticPeak::Measured(2.1));

        let mut enabled_missing = OutputValues {
            sn: Some("SN-2".into()),
            score: None,
            spl: AcousticPeak::Measured(68.0),
            loudness: AcousticPeak::Measured(2.1),
            vibration: None,
            ai_score: None,
        };
        apply_disabled_metric_sentinels(&mut enabled_missing, Some(2), false);
        assert_eq!(enabled_missing.score, Some(-1.0));
        assert_eq!(enabled_missing.vibration, None);
        assert_eq!(enabled_missing.ai_score, None);
    }
}
