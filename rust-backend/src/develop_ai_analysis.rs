//! Execute a frozen develop V1 AI toolchain on a verified recording.
//! The registry revision describes the recipe. The deployment digest covers
//! the executable and package bytes held for this invocation.

use crate::{
    ai_inference::{legacy_decision, parse_v1_response_fields},
    ai_package_files::ProgramSources,
    ai_runtime::{self, CommandSpec, ExecutionMode, RunError, RunOutcome, Supervisor},
    ai_settings::MultiAiStrategy,
    database,
    develop_analysis_store::{requires_initial_ai, InitialAttempt, RegisteredAudio},
    develop_capture_plan::{
        freeze_toolchain_for_config, freeze_toolchain_with_overrides, frozen_multi_ai,
        FrozenAiModel, FrozenAiStrategy, Recipe,
    },
    develop_capture_recovery_rpc::AnalysisCaptureInput,
    develop_import_analysis::VerifiedImportInput,
    develop_run_judgment::{develop_run_id, develop_uuid},
};
use jingchen_backend::{
    anchored_wav::AnchoredDirectory,
    develop_analysis_inputs::{seconds_to_frame, FrozenDevelopAnalysis},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    ops::Range,
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, TryLockError},
    time::{Duration, Instant},
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
};

type Error = (&'static str, String);
type Result<T> = std::result::Result<T, Error>;
const MAX_PROTOCOL_BYTES: usize = 256 * 1024;
const EVIDENCE_SCHEMA: &str = "develop-ai-execution/v1";
const INVALID_EVIDENCE: &str = "分析附件的 AI 试样、工具链或判定证据不一致";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(from = "bool", into = "bool")]
pub(crate) enum AiDecision {
    Pass,
    Fail,
}

impl From<bool> for AiDecision {
    fn from(passed: bool) -> Self {
        if passed {
            Self::Pass
        } else {
            Self::Fail
        }
    }
}

impl From<AiDecision> for bool {
    fn from(decision: AiDecision) -> Self {
        decision == AiDecision::Pass
    }
}

impl AiDecision {
    fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Fail => "FAIL",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ThresholdSource {
    RequestParams,
    ResponseExtra,
    Default,
}

// Only the five static protocol literals below can be deserialized, never borrowed input.
type ModelStatus = &'static str;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DevelopAiModelResult {
    pub order: usize,
    pub toolchain_id: String,
    pub display_name: String,
    pub is_deciding: bool,
    #[serde(deserialize_with = "model_status")]
    pub status: ModelStatus,
    #[serde(rename = "passed")]
    pub decision: Option<AiDecision>,
    pub score: Option<f64>,
    pub threshold: Option<f64>,
    #[serde(rename = "decision_threshold_source")]
    pub threshold_source: Option<ThresholdSource>,
    #[serde(rename = "ai_label")]
    pub label: Option<String>,
    pub channel_index: Option<u16>,
    pub summary: Option<String>,
    pub error_message: Option<String>,
    pub duration_ms: u64,
    pub execution_revision: String,
    pub execution_mode: ExecutionMode,
    pub deployment_sha256: String,
}

fn model_status<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> std::result::Result<&'static str, D::Error> {
    let status = String::deserialize(de)?;
    [
        "success",
        "missing_score",
        "timeout",
        "process_error",
        "protocol_error",
    ]
    .into_iter()
    .find(|s| *s == status)
    .ok_or_else(|| serde::de::Error::custom("无效的 AI 模型状态"))
}

#[derive(Debug)]
pub(crate) struct DevelopAiMultiMeta {
    pub strategy: MultiAiStrategy,
    pub min_pass_count: Option<u32>,
    pub headline_toolchain_id: Option<String>,
    pub models: Vec<DevelopAiModelResult>,
}

#[derive(Debug)]
pub(crate) struct DevelopAiResult {
    evidence: AiExecutionEvidence,
    execution_mode: ExecutionMode,
    pub(crate) decision: Option<AiDecision>,
    pub(crate) score: Option<f64>,
    pub(crate) label: Option<String>,
    pub(crate) threshold: Option<f64>,
    pub(crate) threshold_source: Option<ThresholdSource>,
    pub(crate) multi: Option<DevelopAiMultiMeta>,
    pub(crate) channel_index: Option<u16>,
    pub(crate) summary: Option<String>,
    pub(crate) status: &'static str,
    pub(crate) error_message: Option<&'static str>,
    pub(crate) toolchain_id: String,
    pub(crate) execution_revision: String,
    pub(crate) deployment_sha256: String,
}

impl DevelopAiResult {
    pub(crate) fn matches_attempt(&self, attempt: &InitialAttempt) -> bool {
        self.evidence
            .matches_scope(&attempt.audio, &attempt.attempt_id)
    }

    pub(crate) fn result_payload(&self) -> Value {
        let mut payload = json!({
            "status":self.status,"threshold":self.threshold,
            "decision_threshold_source":self.threshold_source,
            "score":self.score,"passed":self.decision.map(|result| result == AiDecision::Pass),
            "ai_label":self.label,"channel_index":self.channel_index,
            "error_message":self.error_message,"summary":self.summary,
            "toolchain_id":self.toolchain_id,"execution_revision":self.execution_revision,
            "execution_mode":self.execution_mode,
            "deployment_sha256":self.deployment_sha256,
            "evidence":self.evidence,
        });
        if let Some(meta) = &self.multi {
            payload["strategy"] =
                json!({"strategy":meta.strategy,"min_pass_count":meta.min_pass_count});
            payload["headline_toolchain_id"] = json!(meta.headline_toolchain_id);
            payload["models"] = json!(meta.models);
        }
        payload
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AiExecutionEvidence {
    schema: String,
    run_id: String,
    audio_id: String,
    attempt_id: String,
    save_job_id: String,
    source_identity: String,
    content_revision: i64,
    sample_rate_hz: u32,
    channel_order: Vec<u16>,
    window_start_frame: u64,
    window_end_frame_exclusive: u64,
    pcm16_sha256: String,
}

impl AiExecutionEvidence {
    fn new(attempt: &InitialAttempt, specimen: &Specimen, digest: &[u8; 32]) -> Self {
        let audio = &attempt.audio;
        Self {
            schema: EVIDENCE_SCHEMA.into(),
            run_id: audio.run_id.clone(),
            audio_id: audio.audio_id.clone(),
            attempt_id: attempt.attempt_id.clone(),
            save_job_id: audio.save_job_id.clone(),
            source_identity: audio.source_identity.clone(),
            content_revision: audio.content_revision,
            sample_rate_hz: audio.sample_rate_hz,
            channel_order: specimen.columns.clone(),
            window_start_frame: specimen.frames.start,
            window_end_frame_exclusive: specimen.frames.end,
            pcm16_sha256: hex_digest(digest),
        }
    }

    fn matches_scope(&self, audio: &RegisteredAudio, attempt_id: &str) -> bool {
        self.schema == EVIDENCE_SCHEMA
            && self.run_id == audio.run_id
            && self.audio_id == audio.audio_id
            && self.attempt_id == attempt_id
            && self.save_job_id == audio.save_job_id
            && self.source_identity == audio.source_identity
            && self.content_revision == audio.content_revision
            && self.sample_rate_hz == audio.sample_rate_hz
    }
}

pub(crate) fn requires_ai(envelope: &Value) -> bool {
    requires_initial_ai(envelope)
}

pub(crate) fn preflight(
    config_db: &Path,
    envelope: &Value,
    cancelled: &impl Fn() -> bool,
) -> Result<()> {
    if !requires_ai(envelope) {
        return Ok(());
    }
    let check = || check_cancelled(cancelled);
    check()?;
    if let Some((models, _)) = multi_snapshot(envelope)? {
        check_registered_models(config_db, &models)?;
        let mut pins = Vec::with_capacity(models.len());
        for model in &models {
            let package = ProgramSources::inspect(&model.recipe.package_dir, &|| check().is_err())
                .map_err(|cause| check().err().unwrap_or_else(|| io_error(cause)))?;
            let (command, deployment) = pin_deployment(&model.recipe, package, &check)?;
            preflight_pinned_command(&command)?;
            pins.push(deployment);
        }
        check_registered_models(config_db, &models)?;
        return check();
    }
    let config_id = envelope["config"]["config_id"].as_i64();
    let (toolchain, recipe) = frozen_recipe(envelope)?;
    check_registered_recipe(config_db, toolchain, &recipe, config_id)?;
    let package = ProgramSources::inspect(&recipe.package_dir, &|| check().is_err())
        .map_err(|cause| check().err().unwrap_or_else(|| io_error(cause)))?;
    let _pins = pin_deployment(&recipe, package, &check)?;
    check_registered_recipe(config_db, toolchain, &recipe, config_id)?;
    check()
}

fn multi_snapshot(envelope: &Value) -> Result<Option<(Vec<FrozenAiModel>, FrozenAiStrategy)>> {
    let analysis = &envelope["analysis"];
    if analysis.get("ai_models").is_none() && analysis.get("ai_strategy").is_none() {
        return Ok(None);
    }
    frozen_multi_ai(analysis)
        .map(Some)
        .map_err(|detail| error("ANALYSIS_AI_CONFIG", detail))
}

pub(crate) fn validate_frozen_ai(envelope: &Value) -> Result<()> {
    if multi_snapshot(envelope)?.is_none() {
        frozen_recipe(envelope)?;
    }
    Ok(())
}

fn check_registered_models(config_db: &Path, models: &[FrozenAiModel]) -> Result<()> {
    let mut db = database::open_configuration(config_db, true)
        .map_err(|cause| error("ANALYSIS_AI_CONFIG", cause))?;
    let tx = db.transaction().map_err(io_error)?;
    for model in models {
        let (recipe, _) = freeze_toolchain_with_overrides(
            &tx,
            &model.toolchain_id,
            model.timeout_ms,
            model.decision_threshold,
        )
        .map_err(|detail| error("ANALYSIS_AI_REVISION", detail))?;
        if recipe != json!(model.recipe) {
            return Err(error(
                "ANALYSIS_AI_REVISION",
                "本机 AI 工具链已偏离录音时的冻结版本",
            ));
        }
    }
    tx.commit().map_err(io_error)
}

fn frozen_recipe(envelope: &Value) -> Result<(&Value, Recipe)> {
    let toolchain = &envelope["analysis"]["toolchain"];
    if toolchain.is_null() {
        let detail = envelope["config"]["ai_binding"]["detail"]
            .as_str()
            .filter(|text| !text.is_empty() && text.len() <= 160 && !text.contains('\0'))
            .unwrap_or("本次录音要求 AI 分析，冻结工具链不可用");
        return Err(error("ANALYSIS_AI_UNAVAILABLE", detail));
    }
    let recipe: Recipe = serde_json::from_value(toolchain.clone()).map_err(|_| {
        error(
            "ANALYSIS_AI_CONFIG",
            "冻结的 AI 工具链快照不完整或执行模式不受支持",
        )
    })?;
    if !recipe.valid_revision() {
        return Err(error(
            "ANALYSIS_AI_REVISION",
            "冻结 AI 版本需要按其原始指纹规则核对",
        ));
    }
    if !crate::ai_settings::valid_id(&recipe.toolchain_id)
        || !recipe.package_dir.is_absolute()
        || !recipe.params.is_object()
    {
        return Err(error(
            "ANALYSIS_AI_CONFIG",
            "冻结 AI 工具链身份、程序目录或参数无效",
        ));
    }
    recipe.timeout()?;
    configured_threshold(&recipe.params)?;
    Ok((toolchain, recipe))
}

#[derive(Deserialize)]
pub(crate) struct SavedAiReview {
    evidence: Option<AiExecutionEvidence>,
    // Multi-AI requires the exact canonical shape, including nullable keys. Legacy
    // receipts predate some of those keys and retain their original typed decoder.
    #[serde(flatten)]
    fields: Value,
}

#[derive(Deserialize)]
struct LegacyAiFields {
    status: String,
    threshold: Option<f64>,
    decision_threshold_source: Option<ThresholdSource>,
    score: Option<f64>,
    passed: Option<bool>,
    ai_label: Option<String>,
    channel_index: Option<u16>,
    error_message: Option<String>,
    summary: Option<String>,
    toolchain_id: Option<String>,
    execution_revision: Option<String>,
    execution_mode: Option<ExecutionMode>,
    deployment_sha256: Option<String>,
}

impl SavedAiReview {
    fn legacy(&self) -> std::result::Result<LegacyAiFields, &'static str> {
        if ["models", "strategy", "headline_toolchain_id"]
            .iter()
            .any(|key| self.fields.get(*key).is_some())
        {
            return Err(INVALID_EVIDENCE);
        }
        LegacyAiFields::deserialize(&self.fields).map_err(|_| INVALID_EVIDENCE)
    }

    fn is_skipped(&self) -> bool {
        self.evidence.is_none() && self.legacy().is_ok_and(|fields| fields.is_skipped())
    }
}

impl LegacyAiFields {
    fn is_skipped(&self) -> bool {
        self.status == "skipped"
            && self.threshold.is_none()
            && self.decision_threshold_source.is_none()
            && self.score.is_none()
            && self.passed.is_none()
            && self.ai_label.is_none()
            && self.channel_index.is_none()
            && self.error_message.is_none()
            && self.summary.is_none()
            && self.toolchain_id.is_none()
            && self.execution_revision.is_none()
            && self.execution_mode.is_none()
            && self.deployment_sha256.is_none()
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct VerifiedAiVerdict {
    pub(crate) passed: bool,
    pub(crate) score: Option<f64>,
    pub(crate) channel_index: Option<u16>,
}

pub(crate) fn verify_saved_ai(
    saved: Option<&SavedAiReview>,
    audio: &RegisteredAudio,
    attempt_id: &str,
    envelope: &Value,
    expected_pcm: Option<&[u8; 32]>,
) -> std::result::Result<Option<VerifiedAiVerdict>, &'static str> {
    if !requires_ai(envelope) {
        return if saved.is_none_or(SavedAiReview::is_skipped) {
            Ok(None)
        } else {
            Err(INVALID_EVIDENCE)
        };
    }
    let saved = saved.ok_or(INVALID_EVIDENCE)?;
    let evidence = saved.evidence.as_ref().ok_or(INVALID_EVIDENCE)?;
    let multi = multi_snapshot(envelope).map_err(|_| INVALID_EVIDENCE)?;
    if !develop_uuid(attempt_id)
        || !evidence.matches_scope(audio, attempt_id)
        || !is_sha256(&evidence.pcm16_sha256)
        || expected_pcm.is_some_and(|digest| evidence.pcm16_sha256 != hex_digest(digest))
    {
        return Err(INVALID_EVIDENCE);
    }
    let evidence_frames = evidence.window_start_frame..evidence.window_end_frame_exclusive;
    let specimen = registered_window(audio, envelope)
        .filter(|frames| frames == &evidence_frames)
        .and_then(|frames| Specimen::new(audio, envelope, frames).ok())
        .or_else(|| {
            if multi.is_some() {
                return None;
            }
            Specimen::for_legacy_evidence(audio, envelope)
                .filter(|specimen| specimen.frames == evidence_frames)
        })
        .ok_or(INVALID_EVIDENCE)?;
    if evidence.channel_order != specimen.columns {
        return Err(INVALID_EVIDENCE);
    }
    if let Some((models, strategy)) = multi {
        return verify_multi(saved, evidence, &models, strategy).map(Some);
    }
    let (_, recipe) = frozen_recipe(envelope).map_err(|_| INVALID_EVIDENCE)?;
    let saved = saved.legacy()?;
    if saved.status != "success"
        || saved.error_message.is_some()
        || !saved.deployment_sha256.as_deref().is_some_and(is_sha256)
        || saved
            .channel_index
            .is_some_and(|index| !specimen.columns.contains(&index))
        || saved.toolchain_id.as_deref() != Some(recipe.toolchain_id.as_str())
        || saved.execution_revision.as_deref() != Some(recipe.execution_revision.as_str())
        || saved.execution_mode.unwrap_or(ExecutionMode::Resident) != recipe.execution_mode
    {
        return Err(INVALID_EVIDENCE);
    }
    let configured = configured_threshold(&recipe.params).map_err(|_| INVALID_EVIDENCE)?;
    let threshold = saved
        .threshold
        .filter(|value| (0.0..=1.0).contains(value))
        .ok_or(INVALID_EVIDENCE)?;
    let source = saved.decision_threshold_source.ok_or(INVALID_EVIDENCE)?;
    let score = saved.score;
    let threshold_matches = match (configured, source) {
        (Some(configured), ThresholdSource::RequestParams) => {
            configured.to_bits() == threshold.to_bits()
                && score.is_some_and(|score| (0.0..=1.0).contains(&score))
        }
        (None, ThresholdSource::ResponseExtra) => true,
        (None, ThresholdSource::Default) => threshold == 0.5,
        _ => false,
    };
    let label = saved.ai_label.as_deref();
    let decision = decide(
        recipe.execution_mode,
        configured.is_some(),
        threshold,
        score,
        label,
    )
    .ok_or(INVALID_EVIDENCE)?;
    let passed = decision == AiDecision::Pass;
    if !threshold_matches
        || score.is_some_and(|score| !score.is_finite())
        || saved.passed != Some(passed)
        || (configured.is_some() && label != Some(decision.label()))
    {
        return Err(INVALID_EVIDENCE);
    }
    Ok(Some(VerifiedAiVerdict {
        passed,
        score,
        channel_index: saved.channel_index,
    }))
}

fn aggregate_deployment_sha256(
    evidence: &AiExecutionEvidence,
    models: &[DevelopAiModelResult],
) -> String {
    let mut digest = Sha256::new();
    digest.update(b"develop-multi-ai-deployment/v1\0");
    // JSON tuples frame variable-length UTF-8 strings unambiguously, with no object key ordering.
    digest.update(
        serde_json::to_vec(&(
            &evidence.run_id,
            &evidence.audio_id,
            &evidence.attempt_id,
            &evidence.pcm16_sha256,
        ))
        .unwrap(),
    );
    for model in models {
        digest.update(
            serde_json::to_vec(&(
                model.order,
                &model.toolchain_id,
                &model.execution_revision,
                model.execution_mode,
                model.is_deciding,
                &model.deployment_sha256,
            ))
            .unwrap(),
        );
    }
    format!("{:x}", digest.finalize())
}

fn aggregate_multi(
    evidence: AiExecutionEvidence,
    strategy: FrozenAiStrategy,
    models: Vec<DevelopAiModelResult>,
) -> DevelopAiResult {
    let deciding = models.iter().filter(|model| model.is_deciding);
    let primary = deciding.clone().next();
    let passed = if primary.is_none() {
        true
    } else if deciding.clone().any(|model| model.status != "success") {
        false
    } else {
        let ok = deciding
            .clone()
            .filter(|m| m.decision == Some(AiDecision::Pass))
            .count();
        match strategy.strategy {
            MultiAiStrategy::AllPass => ok == deciding.clone().count(),
            MultiAiStrategy::AnyPass => ok > 0,
            MultiAiStrategy::AtLeastN => ok >= strategy.min_pass_count.unwrap() as usize,
        }
    };
    let headline = if primary.is_none() {
        Some(&models[0])
    } else {
        // min_by keeps the first equivalent element in configured order.
        deciding
            .filter_map(|m| m.score.map(|score| (score, m)))
            .min_by(|a, b| a.0.partial_cmp(&b.0).unwrap())
            .map(|(_, m)| m)
    };
    let identity = headline.or(primary).unwrap_or(&models[0]);
    let status = match models.iter().filter(|m| m.status == "success").count() {
        0 => "fault",
        n if n == models.len() => "success",
        _ => "partial_fault",
    };
    let decision = AiDecision::from(passed);
    DevelopAiResult {
        deployment_sha256: aggregate_deployment_sha256(&evidence, &models),
        evidence,
        status,
        decision: Some(decision),
        label: Some(decision.label().into()),
        toolchain_id: identity.toolchain_id.clone(),
        execution_revision: identity.execution_revision.clone(),
        execution_mode: identity.execution_mode,
        score: headline.and_then(|m| m.score),
        channel_index: headline.and_then(|m| m.channel_index),
        threshold: headline.and_then(|m| m.threshold),
        threshold_source: headline.and_then(|m| m.threshold_source),
        summary: None,
        error_message: None,
        multi: Some(DevelopAiMultiMeta {
            strategy: strategy.strategy,
            min_pass_count: strategy.min_pass_count,
            headline_toolchain_id: headline.map(|m| m.toolchain_id.clone()),
            models,
        }),
    }
}

fn verify_multi(
    saved: &SavedAiReview,
    evidence: &AiExecutionEvidence,
    frozen: &[FrozenAiModel],
    strategy: FrozenAiStrategy,
) -> std::result::Result<VerifiedAiVerdict, &'static str> {
    let rows = saved
        .fields
        .get("models")
        .and_then(Value::as_array)
        .filter(|rows| rows.len() == frozen.len())
        .ok_or(INVALID_EVIDENCE)?;
    let mut models = Vec::with_capacity(rows.len());
    for (row, model) in rows.iter().zip(frozen) {
        let result = DevelopAiModelResult::deserialize(row).map_err(|_| INVALID_EVIDENCE)?;
        if result.order != model.order
            || result.toolchain_id != model.toolchain_id
            || result.display_name != model.display_name
            || result.is_deciding != model.is_deciding
            || result.execution_mode != model.recipe.execution_mode
            || result.execution_revision != model.recipe.execution_revision
            || !is_sha256(&result.deployment_sha256)
            || result
                .channel_index
                .is_some_and(|v| !evidence.channel_order.contains(&v))
            || result
                .label
                .as_ref()
                .is_some_and(|s| s.len() > 512 || s.contains('\0'))
            || result
                .summary
                .as_ref()
                .is_some_and(|s| s.len() > 4096 || s.contains('\0'))
        {
            return Err(INVALID_EVIDENCE);
        }
        let success = result.status == "success";
        if success || result.status == "missing_score" {
            let threshold = result
                .threshold
                .filter(|v| (0.0..=1.0).contains(v))
                .ok_or(INVALID_EVIDENCE)?;
            let configured =
                configured_threshold(&model.recipe.params).map_err(|_| INVALID_EVIDENCE)?;
            let valid_threshold = match (configured, result.threshold_source) {
                (Some(v), Some(ThresholdSource::RequestParams)) => {
                    v.to_bits() == threshold.to_bits()
                }
                (None, Some(ThresholdSource::Default)) => threshold == 0.5,
                (None, Some(ThresholdSource::ResponseExtra)) => true,
                _ => false,
            };
            if !valid_threshold
                || result.decision != decide_multi_ai(threshold, result.score)
                || (result.execution_mode == ExecutionMode::Oneshot && result.label.is_none())
            {
                return Err(INVALID_EVIDENCE);
            }
        } else if result.threshold.is_some()
            || result.threshold_source.is_some()
            || result.label.is_some()
            || result.summary.is_some()
            || result.channel_index.is_some()
        {
            return Err(INVALID_EVIDENCE);
        }
        if result.score.is_some() != success
            || result.decision.is_some() != success
            || result.error_message.is_some() == success
            || result
                .error_message
                .as_ref()
                .is_some_and(|s| s.trim().is_empty() || s.len() > 4096 || s.contains('\0'))
        {
            return Err(INVALID_EVIDENCE);
        }
        models.push(result);
    }
    let expected = aggregate_multi(evidence.clone(), strategy, models);
    // Compare all serialized fields, including model nullability, attribution, strategy,
    // the deployment commitment and headline. The specimen was verified separately.
    let mut canonical = expected.result_payload();
    canonical.as_object_mut().unwrap().remove("evidence");
    let passed = expected.decision == Some(AiDecision::Pass);
    if saved.fields != canonical {
        return Err(INVALID_EVIDENCE);
    }
    Ok(VerifiedAiVerdict {
        passed,
        score: expected.score,
        channel_index: expected.channel_index,
    })
}

fn registered_window_seconds(audio: &RegisteredAudio, envelope: &Value) -> Option<(f64, f64)> {
    let rate = f64::from(audio.sample_rate_hz);
    let analysis = &envelope["analysis"];
    let start = analysis["window_start_seconds"].as_f64()?;
    let end = analysis["window_end_seconds"].as_f64()?;
    (rate > 0.0 && start >= 0.0 && end > start && end <= audio.frame_count as f64 / rate)
        .then_some((start, end))
}

fn registered_window(audio: &RegisteredAudio, envelope: &Value) -> Option<Range<u64>> {
    let (start, end) = registered_window_seconds(audio, envelope)?;
    let rate = f64::from(audio.sample_rate_hz);
    if envelope["channel_mapping"]["schema"].as_str() == Some("audio-import-map/v2") {
        let hardware: Value = serde_json::from_str(audio.frozen_inputs().1).ok()?;
        if let Some(proof) = hardware.get("import_artifact") {
            let a = proof["analysis_frame_range"]["start_frame"].as_str()?.parse::<u64>().ok()?;
            let b = proof["analysis_frame_range"]["end_frame"].as_str()?.parse::<u64>().ok()?;
            if a >= b || b > audio.frame_count || start != a as f64 / rate || end != b as f64 / rate {
                return None;
            }
            return Some(a..b);
        }
        // SHA-only imports use the original WAV reader's truncated endpoints.
        let a = (start * rate) as u64;
        let b = ((end * rate) as u64).min(audio.frame_count);
        return (a < b).then_some(a..b);
    }
    let start = seconds_to_frame(start, audio.sample_rate_hz);
    let end = seconds_to_frame(end, audio.sample_rate_hz).min(audio.frame_count);
    (start < end).then_some(start..end)
}

#[derive(Default)]
struct ToolchainSlot {
    supervisor: Supervisor,
    invocation: Option<InvocationPins>,
    deployment: Option<Arc<DeploymentPins>>,
}

impl ToolchainSlot {
    fn wait<'a>(
        handle: &'a Mutex<Self>,
        started: Instant,
        remaining: Duration,
        cancelled: &impl Fn() -> bool,
    ) -> Result<MutexGuard<'a, Self>> {
        loop {
            check_budget(started, remaining, cancelled)?;
            match handle.try_lock() {
                Ok(slot) => return Ok(slot),
                Err(TryLockError::Poisoned(poisoned)) => return Ok(poisoned.into_inner()),
                Err(TryLockError::WouldBlock) => std::thread::sleep(
                    Duration::from_millis(10).min(remaining.saturating_sub(started.elapsed())),
                ),
            }
        }
    }

    fn finish_bounded(
        &mut self,
        command: &CommandSpec,
        outcome: &RunOutcome,
        valid_response: bool,
    ) -> Result<()> {
        if !outcome.shutdown_confirmed {
            return Err(stop_pending());
        }
        if !valid_response
            || !self
                .supervisor
                .has_resident_bounded(command, MAX_PROTOCOL_BYTES)
        {
            return self.shutdown();
        }
        self.invocation = None;
        Ok(())
    }

    // Keep the anchor (and the other pins) until both teardown and cleanup succeed.
    // This also handles a previously pending invocation when its slot is reused.
    fn shutdown(&mut self) -> Result<()> {
        if !self.supervisor.shutdown() {
            return Err(stop_pending());
        }
        if let Some(pins) = self
            .invocation
            .as_ref()
            .filter(|p| p.cleanup_oversized_response)
        {
            let path = pins.work_anchor.resolved_guid_directory().join("response.json");
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_file() && meta.len() > MAX_PROTOCOL_BYTES as u64 => {
                    fs::remove_file(&path).map_err(io_error)?;
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_error(e)),
            }
        }
        self.invocation = None;
        self.deployment = None;
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct DevelopAiRunner {
    slots: Mutex<std::collections::BTreeMap<CommandSpec, Arc<Mutex<ToolchainSlot>>>>,
}

impl DevelopAiRunner {
    fn slot_for(&self, command: &CommandSpec) -> Arc<Mutex<ToolchainSlot>> {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(slots.entry(command.clone()).or_default())
    }

    /// If termination is unconfirmed, that toolchain slot retains its path
    /// and file pins. The attempt owner must keep the runner alive and retry
    /// shutdown.
    pub(crate) fn shutdown(&self) -> bool {
        let slots: Vec<_> = {
            let guard = self
                .slots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.values().cloned().collect()
        };
        let mut all_closed = true;
        for slot in slots {
            let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Err((code, detail)) = guard.shutdown() {
                if code == "ANALYSIS_AI_IO" {
                    eprintln!("AI response cleanup pending: {detail}");
                }
                all_closed = false;
            }
        }
        all_closed
    }

    pub(crate) fn execute(
        &self,
        config_db: &Path,
        runs_root: &Path,
        source: &mut AnalysisCaptureInput,
        attempt: &InitialAttempt,
        remaining: Duration,
        cancelled: impl Fn() -> bool + Send + Sync,
    ) -> Result<DevelopAiResult> {
        let started = Instant::now();
        let frozen = FrozenDevelopAnalysis::decode(
            source.pcm_facts(),
            source.config_json(),
            source.calibration_json(),
        )
        .map_err(|cause| error("ANALYSIS_AI_SOURCE", cause.to_string()))?;
        let envelope = self.prepare_invocation(
            started,
            remaining,
            attempt,
            source.registered_audio(),
            source.config_json(),
            &cancelled,
        )?;
        let audio_digest = source
            .verified_pcm_digest(&|| check_budget(started, remaining, &cancelled).is_err())
            .map_err(|cause| {
                check_budget(started, remaining, &cancelled)
                    .err()
                    .unwrap_or(cause)
            })?;
        let (audio_anchor, audio_pin) = pin_specimen(source)?;
        let specimen = Specimen::new(&attempt.audio, &envelope, frozen.frame_range())?;
        self.run_prepared(
            started,
            remaining,
            config_db,
            runs_root,
            attempt,
            &envelope,
            specimen,
            &audio_digest.sha256,
            audio_anchor,
            audio_pin,
            cancelled,
        )
    }

    pub(crate) fn execute_imported(
        &self,
        config_db: &Path,
        runs_root: &Path,
        source: &mut VerifiedImportInput,
        attempt: &InitialAttempt,
        remaining: Duration,
        cancelled: impl Fn() -> bool + Send + Sync,
    ) -> Result<DevelopAiResult> {
        let started = Instant::now();
        let envelope = self.prepare_invocation(
            started,
            remaining,
            attempt,
            &attempt.audio,
            source.registration.frozen_inputs().0,
            &cancelled,
        )?;
        if attempt.audio.source_identity.strip_prefix("sha256:")
            != Some(source.registration.full_wav_sha256.as_str())
        {
            return Err(error(
                "ANALYSIS_AI_SOURCE",
                "离线导入 WAV 摘要与冻结尝试不一致",
            ));
        }
        let digest = decode_sha256_hex(&source.registration.full_wav_sha256)?;
        let verified_path = source
            .verified_wav_path()
            .map_err(|(_, detail)| error("ANALYSIS_AI_SOURCE", detail))?;
        let (audio_anchor, audio_pin) =
            pin_verified_file(&attempt.audio.final_path, &verified_path)?;
        let specimen = Specimen::new(
            &attempt.audio,
            &envelope,
            source.frame_range.start_frame..source.frame_range.end_frame,
        )?;
        self.run_prepared(
            started,
            remaining,
            config_db,
            runs_root,
            attempt,
            &envelope,
            specimen,
            &digest,
            audio_anchor,
            audio_pin,
            cancelled,
        )
    }

    fn prepare_invocation(
        &self,
        started: Instant,
        remaining: Duration,
        attempt: &InitialAttempt,
        registered: &RegisteredAudio,
        config_json: &str,
        cancelled: &(impl Fn() -> bool + Send + Sync),
    ) -> Result<Value> {
        check_budget(started, remaining, cancelled)?;
        if &attempt.audio != registered
            || !develop_uuid(&attempt.attempt_id)
            || !develop_run_id(&attempt.audio.run_id)
            || !develop_uuid(&attempt.audio.audio_id)
        {
            return Err(error(
                "ANALYSIS_AI_SOURCE",
                "AI 执行与原运行、录音或尝试不一致",
            ));
        }
        serde_json::from_str(config_json)
            .map_err(|_| error("ANALYSIS_AI_CONFIG", "冻结的 AI 配置 JSON 无效"))
    }

    #[allow(clippy::too_many_arguments)]
    fn run_prepared(
        &self,
        started: Instant,
        remaining: Duration,
        config_db: &Path,
        runs_root: &Path,
        attempt: &InitialAttempt,
        envelope: &Value,
        specimen: Specimen,
        audio_digest: &[u8; 32],
        audio_anchor: AnchoredDirectory,
        audio_pin: File,
        cancelled: impl Fn() -> bool + Send + Sync,
    ) -> Result<DevelopAiResult> {
        if let Some((models, strategy)) = multi_snapshot(envelope)? {
            let check = || check_cancelled(&cancelled);
            check()?;
            check_registered_models(config_db, &models)?;
            let (dir, _attempt_anchor) = create_work_dir(runs_root, &attempt.attempt_id)?;
            // No model gets a request until every package and revision has been pinned.
            let mut prepared = Vec::with_capacity(models.len());
            for model in &models {
                check()?;
                let deployment = PreparedModelDeployment::collect(
                    &model.recipe,
                    &dir,
                    &format!("m{}", model.order),
                    &check,
                )?;
                preflight_pinned_command(&deployment.command)?;
                prepared.push(deployment);
            }
            check_registered_models(config_db, &models)?;
            let evidence = AiExecutionEvidence::new(attempt, &specimen, audio_digest);
            // The outer audio pin stays live throughout. Give each slot independent
            // pins so an unconfirmed child cannot outlive the files it was given.
            let verified = audio_anchor
                .resolved_guid_directory()
                .join(attempt.audio.final_path.file_name().unwrap());
            let mut results = Vec::with_capacity(models.len());
            for (model, deployment) in models.iter().zip(&prepared) {
                check()?;
                let request = specimen.request(attempt, envelope, &model.recipe, audio_digest)?;
                let command = &deployment.command;
                let handle = self.slot_for(command);
                let ready = check_size(&request, "AI 请求超出 256 KiB")
                    .and_then(|_| ToolchainSlot::wait(&handle, started, remaining, &cancelled));
                let (mut outcome, active) = match ready {
                    Err((code, detail)) => {
                        let cause = match code {
                            "ANALYSIS_AI_PROTOCOL" => RunError::Protocol(detail),
                            "ANALYSIS_AI_TIMEOUT" => RunError::Timeout,
                            _ => return Err((code, detail)),
                        };
                        (
                            RunOutcome {
                                response: Err(cause),
                                shutdown_confirmed: true,
                                duration_ms: 0,
                                exit_code: None,
                                stdout_excerpt: String::new(),
                                stderr_excerpt: String::new(),
                            },
                            None,
                        )
                    }
                    Ok(mut slot) => {
                        if slot.invocation.is_some()
                            || (slot.deployment.is_some()
                                && !slot
                                    .supervisor
                                    .has_resident_bounded(command, MAX_PROTOCOL_BYTES))
                        {
                            slot.shutdown()?;
                        }
                        check()?;
                        let (anchor, pin) =
                            pin_verified_file(&attempt.audio.final_path, &verified)?;
                        slot.invocation = Some(InvocationPins {
                            _audio_anchor: anchor,
                            _audio: pin,
                            work_anchor: Arc::clone(&deployment.work_anchor),
                            cleanup_oversized_response: command.mode == ExecutionMode::Oneshot,
                        });
                        slot.deployment = Some(Arc::clone(&deployment.pins));
                        let timeout = model
                            .recipe
                            .timeout()?
                            .min(remaining.saturating_sub(started.elapsed()));
                        let outcome = slot.supervisor.run_bounded(
                            command,
                            &deployment.work_dir,
                            &request,
                            timeout,
                            MAX_PROTOCOL_BYTES,
                            &cancelled,
                        );
                        (outcome, Some(slot))
                    }
                };
                let work = deployment.work_anchor.resolved_guid_directory();
                // Keep the slot locked until the response is safe to archive and belongs
                // to this model. A successful transport alone does not permit reuse.
                let fields = outcome.response.as_mut().ok().map(|response| {
                    if command.mode == ExecutionMode::Resident {
                        write_diagnostic(&work.join("response.json"), response)?;
                    }
                    // V1 one-shot rejects explicit null but accepts an omitted score.
                    // Both represent a missing score for a multi-model vote.
                    if let Some(result) = response["ai_result"].as_object_mut() {
                        if result.get("score").is_some_and(Value::is_null) {
                            result.remove("score");
                        }
                    }
                    response_fields(
                        response,
                        attempt,
                        &model.recipe,
                        &specimen,
                        &evidence,
                        configured_threshold(&model.recipe.params)?,
                        &deployment.work_dir,
                    )
                });
                if let Some(mut slot) = active {
                    slot.finish_bounded(command, &outcome, matches!(fields, Some(Ok(_))))?;
                }
                check()?;
                if matches!(outcome.response, Err(RunError::Cancelled)) {
                    return Err(process_error(RunError::Cancelled));
                }
                write_transport(work, &model.recipe, &deployment.digest, &outcome)?;
                let result = match fields {
                    Some(Ok(fields)) => Ok(fields),
                    Some(Err(("ANALYSIS_AI_PROTOCOL", detail))) => Err(RunError::Protocol(detail)),
                    Some(Err(cause)) => return Err(cause),
                    None => Err(outcome.response.unwrap_err()),
                };
                results.push(model.result(result, outcome.duration_ms, &deployment.digest));
                check()?;
            }
            check()?;
            return Ok(aggregate_multi(evidence, strategy, results));
        }
        let check = || check_budget(started, remaining, &cancelled);
        check()?;
        let config_id = envelope["config"]["config_id"].as_i64();
        let (toolchain, recipe) = frozen_recipe(envelope)?;
        check_registered_recipe(config_db, toolchain, &recipe, config_id)?;
        let threshold = configured_threshold(&recipe.params)?;
        let request = specimen.request(attempt, envelope, &recipe, audio_digest)?;
        check_size(&request, "AI 请求超出 256 KiB")?;
        check()?;
        let PreparedModelDeployment {
            command,
            pins: deployment,
            digest: deployment_sha256,
            work_dir,
            work_anchor,
        } = PreparedModelDeployment::collect(&recipe, runs_root, &attempt.attempt_id, &check)?;
        check_registered_recipe(config_db, toolchain, &recipe, config_id)?;
        check()?;
        let slot_handle = self.slot_for(&command);
        let (outcome, _pins) = {
            let mut slot = slot_handle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if slot.invocation.is_some()
                || (slot.deployment.is_some() && !slot.supervisor.has_resident(&command))
            {
                slot.shutdown()?;
            }
            slot.invocation = Some(InvocationPins {
                _audio_anchor: audio_anchor,
                _audio: audio_pin,
                work_anchor,
                cleanup_oversized_response: false,
            });
            slot.deployment = Some(deployment);
            let timeout = recipe
                .timeout()?
                .min(remaining.saturating_sub(started.elapsed()));
            let outcome = slot
                .supervisor
                .run(&command, &work_dir, &request, timeout, &cancelled);
            let keep_resident = recipe.execution_mode == ExecutionMode::Resident
                && outcome.response.is_ok()
                && slot.supervisor.has_resident(&command);
            if !keep_resident {
                if !slot.supervisor.shutdown() {
                    return Err(stop_pending());
                }
                slot.deployment = None;
            }
            (outcome, slot.invocation.take())
        };
        write_transport(&work_dir, &recipe, &deployment_sha256, &outcome)?;
        let response = outcome.response.map_err(process_error)?;
        // The supervisor verified the one-shot response file after its
        // process tree exited. Only JSONL needs a separate saved response.
        if recipe.execution_mode == ExecutionMode::Resident {
            write_diagnostic(&work_dir.join("response.json"), &response)?;
        }
        check()?;
        parse_response(
            &response,
            attempt,
            &recipe,
            &specimen,
            AiExecutionEvidence::new(attempt, &specimen, audio_digest),
            threshold,
            deployment_sha256,
            &work_dir,
        )
    }
}

fn check_registered_recipe(
    config_db: &Path,
    frozen: &Value,
    recipe: &Recipe,
    config_id: Option<i64>,
) -> Result<()> {
    let timeout_ms = recipe.timeout()?.as_millis() as i64;
    let mut db = database::open_configuration(config_db, true)
        .map_err(|cause| error("ANALYSIS_AI_CONFIG", cause))?;
    let tx = db.transaction().map_err(io_error)?;
    // `freeze_toolchain_for_config` verifies the current registered recipe while
    // taking the effective timeout from the accepted run, not a mutable binding.
    let current =
        freeze_toolchain_for_config(&tx, &recipe.toolchain_id, Some(timeout_ms), config_id)
            .map_err(|cause| error("ANALYSIS_AI_REVISION", cause))?;
    if &current != frozen {
        return Err(error(
            "ANALYSIS_AI_REVISION",
            "本机 AI 工具链已偏离录音时的冻结版本",
        ));
    }
    tx.commit().map_err(io_error)?;
    Ok(())
}

struct Specimen {
    columns: Vec<u16>,
    wav_channels: Vec<u16>,
    frames: Range<u64>,
    offset_ms: u64,
    duration_ms: u64,
}

impl Specimen {
    fn mapped_channels(audio: &RegisteredAudio, mapping: &Value) -> Result<(Vec<u16>, Vec<u16>)> {
        if mapping["schema"].as_str() == Some("audio-import-map/v2") {
            let assignments = mapping["assignments"]
                .as_array()
                .ok_or_else(|| error("ANALYSIS_AI_SOURCE", "无法核对离线导入 AI 通道映射"))?;
            let mut pairs = Vec::new();
            let mut seen_wav = HashSet::new();
            let mut seen_cfg = HashSet::new();
            for row in assignments {
                let wav_ch = row["wav_channel_index"]
                    .as_u64()
                    .and_then(|v| u16::try_from(v).ok())
                    .filter(|&v| v < audio.channel_count && seen_wav.insert(v))
                    .ok_or_else(|| error("ANALYSIS_AI_SOURCE", "离线导入 AI 试样 WAV 通道无效"))?;
                if row["mode"].as_str() == Some("config") {
                    let cfg_ch = row["channel_index"]
                        .as_u64()
                        .and_then(|v| u16::try_from(v).ok())
                        .filter(|&v| seen_cfg.insert(v))
                        .ok_or_else(|| error("ANALYSIS_AI_SOURCE", "离线导入 AI 目标通道无效"))?;
                    pairs.push((wav_ch, cfg_ch));
                }
            }
            if pairs.is_empty() {
                return Err(error("ANALYSIS_AI_SOURCE", "离线导入没有可送入 AI 的映射通道"));
            }
            pairs.sort_unstable_by_key(|&(wav_ch, _)| wav_ch);
            let wav_channels = pairs.iter().map(|&(w, _)| w).collect();
            let columns = pairs.into_iter().map(|(_, c)| c).collect();
            Ok((columns, wav_channels))
        } else {
            let columns: Vec<u16> = serde_json::from_value(mapping["channel_order"].clone())
                .map_err(|_| error("ANALYSIS_AI_SOURCE", "无法核对 AI 试样声道映射"))?;
            if columns.len() != usize::from(audio.channel_count) {
                return Err(error("ANALYSIS_AI_SOURCE", "AI 试样声道与原录音不一致"));
            }
            let wav_channels: Vec<u16> = (0..columns.len() as u16).collect();
            Ok((columns, wav_channels))
        }
    }

    fn new(audio: &RegisteredAudio, envelope: &Value, frames: Range<u64>) -> Result<Self> {
        let mapping = &envelope["channel_mapping"];
        let (columns, wav_channels) = Self::mapped_channels(audio, mapping)?;
        let start = envelope["analysis"]["window_start_seconds"]
            .as_f64()
            .ok_or_else(window_error)?;
        let end = envelope["analysis"]["window_end_seconds"]
            .as_f64()
            .ok_or_else(window_error)?;
        let offset_ms = rounded_ms(start)?;
        let duration_ms = rounded_ms(end - start)?;
        if mapping["schema"].as_str() == Some("audio-import-map/v2") {
            if frames.start >= frames.end || frames.end > audio.frame_count || audio.sample_rate_hz == 0 {
                return Err(window_error());
            }
            let duration_ms = duration_ms.max(1);
            return Ok(Self {
                columns,
                wav_channels,
                frames,
                offset_ms,
                duration_ms,
            });
        }
        let rate = u128::from(audio.sample_rate_hz);
        let start_frame = u128::from(offset_ms)
            .checked_mul(rate)
            .and_then(|scaled| u64::try_from(scaled / 1000).ok())
            .ok_or_else(window_error)?;
        let dur_frames = u128::from(duration_ms)
            .checked_mul(rate)
            .and_then(|scaled| u64::try_from(scaled / 1000).ok())
            .ok_or_else(window_error)?;
        let end_frame = u128::from(offset_ms)
            .checked_add(u128::from(duration_ms))
            .and_then(|ms| ms.checked_mul(rate))
            .and_then(|scaled| u64::try_from(scaled / 1000).ok())
            .ok_or_else(window_error)?;
        // A V1 consumer may only honor milliseconds. Never silently shift
        // a sample when adding the duration before or after frame conversion.
        if duration_ms == 0
            || (start_frame..end_frame) != frames
            || start_frame.checked_add(dur_frames) != Some(frames.end)
        {
            return Err(window_error());
        }
        Ok(Self {
            columns,
            wav_channels,
            frames,
            offset_ms,
            duration_ms,
        })
    }

    /// Reproduce the historical V1 wire check for saved capture evidence only.
    fn for_legacy_evidence(audio: &RegisteredAudio, envelope: &Value) -> Option<Self> {
        let mapping = &envelope["channel_mapping"];
        if mapping["schema"].as_str() == Some("audio-import-map/v2") {
            return None;
        }
        let (start, end) = registered_window_seconds(audio, envelope)?;
        let rate = f64::from(audio.sample_rate_hz);
        let frames = (start * rate) as u64..((end * rate) as u64).min(audio.frame_count);
        let offset_ms = rounded_ms(start).ok()?;
        let duration_ms = rounded_ms(end - start).ok()?;
        let wire_start = offset_ms as f64 / 1000.0;
        let wire_duration = duration_ms as f64 / 1000.0;
        let wire_end = wire_start + wire_duration;
        let old_start = (wire_start * rate) as u64;
        if frames.start >= frames.end
            || (old_start..(wire_end * rate) as u64) != frames
            || old_start.checked_add((wire_duration * rate) as u64) != Some(frames.end)
        {
            return None;
        }
        let (columns, wav_channels) = Self::mapped_channels(audio, mapping).ok()?;
        Some(Self {
            columns,
            wav_channels,
            frames,
            offset_ms,
            duration_ms,
        })
    }

    fn request(
        &self,
        attempt: &InitialAttempt,
        envelope: &Value,
        recipe: &Recipe,
        digest: &[u8; 32],
    ) -> Result<Value> {
        let audio = &attempt.audio;
        let logical_path = audio
            .final_path
            .to_str()
            .ok_or_else(|| error("ANALYSIS_AI_SOURCE", "原录音路径不是有效的 Unicode"))?;
        let channel_map: Vec<_> = self
            .wav_channels
            .iter()
            .zip(&self.columns)
            .map(|(column, physical)| json!({"logical_channel":column,"source_channel":physical}))
            .collect();
        let mut window_info = json!({
            "final_window_offset_ms":self.offset_ms,
            "final_window_duration_ms":self.duration_ms,
        });
        if recipe.execution_mode == ExecutionMode::Oneshot {
            window_info["window_overridden"] = json!(false);
            window_info["default_window_offset_ms"] = json!(self.offset_ms);
            window_info["default_window_duration_ms"] = json!(self.duration_ms);
        }
        Ok(json!({
            "protocol_version":1,"request_id":attempt.attempt_id,"test_run_id":audio.run_id,
            "toolchain_id":recipe.toolchain_id,"segments":[{
                "segment_id":audio.audio_id,"role":"device_1","audio_path":logical_path,
                "channels":self.wav_channels,"source_channels":self.columns,"channel_map":channel_map,
                "duration_ms":self.duration_ms,"sample_rate":audio.sample_rate_hz,
                "metadata":{"window_start_frame":self.frames.start,
                    "window_end_frame_exclusive":self.frames.end,"pcm16_sha256":hex_digest(digest)},
            }],"context":{"config_id":audio.config_id,"workorder":envelope["workorder"]},
            "params":recipe.params,"window_info":window_info,
        }))
    }
}

fn rounded_ms(seconds: f64) -> Result<u64> {
    let value = (seconds * 1000.0).round_ties_even();
    if !(0.0..u64::MAX as f64).contains(&value) {
        return Err(window_error());
    }
    Ok(value as u64)
}

fn window_error() -> Error {
    error(
        "ANALYSIS_AI_WINDOW",
        "AI 毫秒协议无法精确表示本次分析的起止帧",
    )
}

struct InvocationPins {
    _audio_anchor: AnchoredDirectory,
    _audio: File,
    work_anchor: Arc<AnchoredDirectory>,
    cleanup_oversized_response: bool,
}

struct PreparedModelDeployment {
    command: CommandSpec,
    pins: Arc<DeploymentPins>,
    digest: String,
    work_dir: PathBuf,
    work_anchor: Arc<AnchoredDirectory>,
}

impl PreparedModelDeployment {
    fn collect(
        recipe: &Recipe,
        root: &Path,
        leaf: &str,
        check: &impl Fn() -> Result<()>,
    ) -> Result<Self> {
        let (work_dir, work_anchor) = create_work_dir(root, leaf)?;
        let package =
            ProgramSources::collect(&recipe.package_dir, &work_dir.join("request.json"), &|| {
                check().is_err()
            })
            .map_err(|cause| check().err().unwrap_or_else(|| io_error(cause)))?;
        let (command, mut pins) = pin_deployment(recipe, package, check)?;
        let digest = pins.digest(check)?;
        Ok(Self {
            command,
            pins: Arc::new(pins),
            digest,
            work_dir,
            work_anchor: Arc::new(work_anchor),
        })
    }
}

fn pin_specimen(source: &AnalysisCaptureInput) -> Result<(AnchoredDirectory, File)> {
    pin_verified_file(&source.registered_audio().final_path, source.verified_wav_path())
}

fn pin_verified_file(logical: &Path, verified: &Path) -> Result<(AnchoredDirectory, File)> {
    let parent = logical
        .parent()
        .ok_or_else(|| error("ANALYSIS_AI_SOURCE", "原录音没有所在目录"))?;
    let leaf = logical
        .file_name()
        .ok_or_else(|| error("ANALYSIS_AI_SOURCE", "原录音缺少文件名"))?;
    let anchor = AnchoredDirectory::open(parent).map_err(io_error)?;
    if anchor.resolved_guid_directory().join(leaf) != verified {
        return Err(error(
            "ANALYSIS_AI_SOURCE",
            "AI 使用的原录音路径已偏离持锁文件",
        ));
    }
    // Keep an independent read-only handle through child teardown. The
    // original recovery handle is still pinned while this handle is opened.
    let pin = pin_file(verified)?;
    Ok((anchor, pin))
}

fn decode_sha256_hex(hex_str: &str) -> Result<[u8; 32]> {
    if !is_sha256(hex_str) {
        return Err(error("ANALYSIS_AI_SOURCE", "离线导入 WAV 摘要格式无效"));
    }
    let mut out = [0u8; 32];
    for (idx, chunk) in hex_str.as_bytes().chunks_exact(2).enumerate() {
        let pair = std::str::from_utf8(chunk).map_err(|_| error("ANALYSIS_AI_SOURCE", "摘要无效"))?;
        out[idx] = u8::from_str_radix(pair, 16)
            .map_err(|_| error("ANALYSIS_AI_SOURCE", "离线导入 WAV 摘要无效"))?;
    }
    Ok(out)
}

fn create_work_dir(root: &Path, attempt_id: &str) -> Result<(PathBuf, AnchoredDirectory)> {
    let parent = root
        .parent()
        .ok_or_else(|| error("ANALYSIS_AI_IO", "AI 结果目录缺少上级目录"))?;
    let leaf = root
        .file_name()
        .ok_or_else(|| error("ANALYSIS_AI_IO", "AI 结果目录无效"))?;
    let ancestor = AnchoredDirectory::open(parent).map_err(io_error)?;
    match fs::create_dir(ancestor.resolved_guid_directory().join(leaf)) {
        Ok(()) => {}
        Err(cause) if cause.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(cause) => return Err(io_error(cause)),
    }
    let inspected = AnchoredDirectory::open(root).map_err(io_error)?;
    fs::create_dir(inspected.resolved_guid_directory().join(attempt_id)).map_err(io_error)?;
    let path = root.join(attempt_id);
    let anchor = AnchoredDirectory::open(&path).map_err(io_error)?;
    Ok((path, anchor))
}

struct DeploymentPins {
    package: ProgramSources,
    _directories: Vec<AnchoredDirectory>,
    program: File,
    files: Vec<File>,
}

impl DeploymentPins {
    fn digest(&mut self, check: &impl Fn() -> Result<()>) -> Result<String> {
        let mut digest = Sha256::new();
        digest.update(b"develop-ai-deployment-v1\0");
        let program_bytes = self.program.metadata().map_err(io_error)?.len();
        hash_file(
            &mut digest,
            "executable",
            &mut self.program,
            program_bytes,
            check,
        )?;
        for ((relative, bytes), file) in self.package.files().iter().zip(&mut self.files) {
            hash_file(&mut digest, relative, file, *bytes, check)?;
        }
        Ok(format!("{:x}", digest.finalize()))
    }
}

fn pin_deployment(
    recipe: &Recipe,
    package: ProgramSources,
    check: &impl Fn() -> Result<()>,
) -> Result<(CommandSpec, DeploymentPins)> {
    check()?;
    let mut argv = ai_runtime::split_entrypoint(&recipe.entrypoint).map_err(io_error)?;
    let executable = ai_runtime::executable_path(&argv[0]).map_err(io_error)?;
    let executable = if executable.is_absolute() {
        executable
    } else {
        // Bare names resolve only inside the declared package. An external
        // interpreter must be an explicit absolute local path in the recipe.
        let mut candidate = package.path().to_owned();
        for part in executable.components() {
            match part {
                Component::CurDir => {}
                Component::Normal(name) => candidate.push(name),
                _ => return Err(error("ANALYSIS_AI_CONFIG", "AI 入口需指向本机明确路径")),
            }
        }
        candidate
    };
    require_direct_program(&executable)?;
    let executable_parent = executable
        .parent()
        .ok_or_else(|| error("ANALYSIS_AI_CONFIG", "AI 入口没有所在目录"))?;
    let executable_anchor = AnchoredDirectory::open(executable_parent).map_err(io_error)?;
    let program = pin_file(&executable)?;
    let mut directories = vec![executable_anchor];
    let mut parents = HashSet::new();
    let mut files = Vec::with_capacity(package.files().len());
    for (relative, _) in package.files() {
        check()?;
        if let Some((parent, _)) = relative.rsplit_once('/') {
            if parents.insert(parent) {
                directories
                    .push(AnchoredDirectory::open(&package.path().join(parent)).map_err(io_error)?);
            }
        }
        files.push(package.open(relative).map_err(io_error)?);
    }
    argv[0] = executable.into_os_string();
    let wide = ai_runtime::command_line(&argv).map_err(io_error)?;
    let entrypoint = String::from_utf16(&wide[..wide.len() - 1]).map_err(io_error)?;
    let command = CommandSpec {
        entrypoint,
        package_dir: package.path().to_owned(),
        mode: recipe.execution_mode,
        identity: recipe.execution_revision.clone(),
    };
    Ok((
        command,
        DeploymentPins {
            package,
            _directories: directories,
            program,
            files,
        },
    ))
}

// Multi-AI admission and final collection both probe the pinned executable without
// running its entrypoint. The legacy path still reports loader errors at launch.
fn preflight_pinned_command(command: &CommandSpec) -> Result<()> {
    Supervisor::preflight_command(command).map_err(|cause| match cause {
        ai_runtime::ArchiveRuntimeError::LaunchFailed(detail) => io_error(detail),
        ai_runtime::ArchiveRuntimeError::Runtime(cause) => process_error(cause),
    })
}

fn require_direct_program(path: &Path) -> Result<()> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| error("ANALYSIS_AI_CONFIG", "AI 入口程序名无效"))?;
    let prefix = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let reserved_number = prefix
        .strip_prefix("COM")
        .or_else(|| prefix.strip_prefix("LPT"))
        .is_some_and(|number| {
            matches!(
                number,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        });
    if reserved_number
        || matches!(
            prefix.as_str(),
            "CMD"
                | "COMMAND"
                | "POWERSHELL"
                | "PWSH"
                | "CON"
                | "PRN"
                | "AUX"
                | "NUL"
                | "CONIN$"
                | "CONOUT$"
        )
        || name.ends_with([' ', '.'])
        || name.chars().any(|value| {
            value.is_control() || matches!(value, ':' | '"' | '|' | '?' | '*' | '<' | '>')
        })
    {
        return Err(error(
            "ANALYSIS_AI_CONFIG",
            "AI 入口须直接运行已配置的本机工具链程序",
        ));
    }
    Ok(())
}

fn pin_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(io_error)?;
    let metadata = file.metadata().map_err(io_error)?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(error("ANALYSIS_AI_IO", "AI 输入需要本机普通文件"));
    }
    Ok(file)
}

fn hash_file(
    digest: &mut Sha256,
    name: &str,
    file: &mut File,
    expected: u64,
    check: &impl Fn() -> Result<()>,
) -> Result<()> {
    digest.update((name.len() as u64).to_le_bytes());
    digest.update(name.as_bytes());
    digest.update(expected.to_le_bytes());
    let mut bytes = 0u64;
    let mut buffer = [0; 64 * 1024];
    loop {
        check()?;
        let count = file.read(&mut buffer).map_err(io_error)?;
        if count == 0 {
            break;
        }
        bytes += count as u64;
        if bytes > expected {
            break;
        }
        digest.update(&buffer[..count]);
    }
    if bytes != expected {
        return Err(error(
            "ANALYSIS_AI_REVISION",
            "AI 程序文件长度在部署核验期间发生变化",
        ));
    }
    Ok(())
}

struct ResponseFields {
    label: Option<String>,
    summary: Option<String>,
    score: Option<f64>,
    channel_index: Option<u16>,
    threshold: f64,
    threshold_source: ThresholdSource,
}

impl FrozenAiModel {
    fn result(
        &self,
        response: std::result::Result<ResponseFields, RunError>,
        duration_ms: u64,
        digest: &str,
    ) -> DevelopAiModelResult {
        let mut result = DevelopAiModelResult {
            order: self.order,
            toolchain_id: self.toolchain_id.clone(),
            display_name: self.display_name.clone(),
            is_deciding: self.is_deciding,
            status: "success",
            decision: None,
            score: None,
            threshold: None,
            threshold_source: None,
            label: None,
            channel_index: None,
            summary: None,
            error_message: None,
            duration_ms,
            execution_revision: self.recipe.execution_revision.clone(),
            execution_mode: self.recipe.execution_mode,
            deployment_sha256: digest.to_owned(),
        };
        match response {
            Ok(fields) => {
                result.threshold = Some(fields.threshold);
                result.threshold_source = Some(fields.threshold_source);
                result.label = fields.label;
                result.channel_index = fields.channel_index;
                result.summary = fields.summary;
                result.decision = decide_multi_ai(fields.threshold, fields.score);
                if result.decision.is_some() {
                    result.score = fields.score;
                } else {
                    result.status = "missing_score";
                    result.error_message = Some("AI 返回缺少有效分数".into());
                }
            }
            Err(cause) => {
                result.status = match cause {
                    RunError::Timeout => "timeout",
                    RunError::Process(_) => "process_error",
                    RunError::InvalidOutput(_) | RunError::Protocol(_) => "protocol_error",
                    RunError::Cancelled => unreachable!("cancellation aborts the attempt"),
                };
                let mut detail = cause.to_string().trim().replace('\0', "�");
                detail.truncate(detail.floor_char_boundary(1024));
                result.error_message = Some(detail);
            }
        }
        result
    }
}

fn response_fields(
    response: &Value,
    attempt: &InitialAttempt,
    recipe: &Recipe,
    specimen: &Specimen,
    evidence: &AiExecutionEvidence,
    configured: Option<f64>,
    work_dir: &Path,
) -> Result<ResponseFields> {
    if response["protocol_version"].as_u64() != Some(1)
        || response["request_id"].as_str() != Some(attempt.attempt_id.as_str())
        || [
            ("test_run_id", &attempt.audio.run_id),
            ("audio_id", &attempt.audio.audio_id),
            ("toolchain_id", &recipe.toolchain_id),
        ]
        .iter()
        .any(|(key, expected)| {
            response
                .get(key)
                .is_some_and(|value| value.as_str() != Some(expected.as_str()))
        })
    {
        return Err(error(
            "ANALYSIS_AI_PROTOCOL",
            "AI 返回的协议或运行身份不一致",
        ));
    }
    let result = response["ai_result"]
        .as_object()
        .ok_or_else(|| error("ANALYSIS_AI_PROTOCOL", "AI 回执缺少结果对象"))?;
    let (label, summary, score) = match recipe.execution_mode {
        ExecutionMode::Oneshot => {
            let fields = parse_v1_response_fields(response, &attempt.attempt_id, work_dir)
                .map_err(|(_, detail)| error("ANALYSIS_AI_PROTOCOL", detail))?;
            (Some(fields.label), fields.summary, fields.score)
        }
        ExecutionMode::Resident => {
            let score = result
                .get("score")
                .filter(|score| !score.is_null())
                .map(|score| {
                    score
                        .as_f64()
                        .filter(|score| score.is_finite())
                        .ok_or_else(|| error("ANALYSIS_AI_PROTOCOL", "AI 分数需要有限数值"))
                })
                .transpose()?;
            (
                optional_text(result.get("ai_label"), 512)?,
                optional_text(result.get("summary"), 4096)?,
                score,
            )
        }
    };
    let extra = result.get("extra").filter(|value| value.is_object());
    let channel_index = extra
        .and_then(|extra| extra.get("channel_index"))
        .filter(|value| !value.is_null())
        .map(|channel| {
            channel
                .as_u64()
                .and_then(|reported| u16::try_from(reported).ok())
                .and_then(|reported| {
                    specimen
                        .wav_channels
                        .iter()
                        .position(|&wav_ch| wav_ch == reported)
                })
                .and_then(|pos| evidence.channel_order.get(pos).copied())
                .ok_or_else(|| error("ANALYSIS_AI_PROTOCOL", "AI 报告了未参与本次试样的声道"))
        })
        .transpose()?;
    let (threshold, threshold_source) = if let Some(value) = configured {
        (value, ThresholdSource::RequestParams)
    } else if let Some(value) = extra.and_then(|extra| probability(&extra["decision_threshold"])) {
        (value, ThresholdSource::ResponseExtra)
    } else {
        (0.5, ThresholdSource::Default)
    };
    Ok(ResponseFields {
        label,
        summary,
        score,
        channel_index,
        threshold,
        threshold_source,
    })
}

fn parse_response(
    response: &Value,
    attempt: &InitialAttempt,
    recipe: &Recipe,
    specimen: &Specimen,
    evidence: AiExecutionEvidence,
    configured: Option<f64>,
    deployment_sha256: String,
    work_dir: &Path,
) -> Result<DevelopAiResult> {
    let ResponseFields {
        label,
        summary,
        score,
        channel_index,
        threshold,
        threshold_source,
    } = response_fields(
        response, attempt, recipe, specimen, &evidence, configured, work_dir,
    )?;
    let score = if configured.is_some() {
        score.filter(|value| (0.0..=1.0).contains(value))
    } else {
        score
    };
    let decision = decide(
        recipe.execution_mode,
        configured.is_some(),
        threshold,
        score,
        label.as_deref(),
    );
    let label = if configured.is_some() {
        decision.map(|value| value.label().to_owned())
    } else {
        label
    };
    Ok(DevelopAiResult {
        evidence,
        execution_mode: recipe.execution_mode,
        decision,
        score,
        label,
        threshold: Some(threshold),
        threshold_source: Some(threshold_source),
        multi: None,
        channel_index,
        summary,
        status: if decision.is_some() {
            "success"
        } else {
            "missing_score"
        },
        error_message: decision
            .is_none()
            .then_some("AI 返回缺少可用于本次判定的标签或分数"),
        toolchain_id: recipe.toolchain_id.clone(),
        execution_revision: recipe.execution_revision.clone(),
        deployment_sha256,
    })
}

fn decide_multi_ai(threshold: f64, score: Option<f64>) -> Option<AiDecision> {
    score
        .filter(|v| (0.0..=1.0).contains(v))
        .map(|v| AiDecision::from(v >= threshold))
}

fn decide(
    mode: ExecutionMode,
    override_label: bool,
    threshold: f64,
    score: Option<f64>,
    label: Option<&str>,
) -> Option<AiDecision> {
    if !override_label {
        if mode == ExecutionMode::Oneshot {
            return label
                .and_then(|label| legacy_decision(label, score, threshold))
                .map(|passed| {
                    if passed {
                        AiDecision::Pass
                    } else {
                        AiDecision::Fail
                    }
                });
        }
        match label
            .unwrap_or_default()
            .trim()
            .to_ascii_uppercase()
            .as_str()
        {
            "PASS" | "OK" => return Some(AiDecision::Pass),
            "FAIL" | "NG" => return Some(AiDecision::Fail),
            _ => {}
        }
    }
    score.map(|score| {
        if score >= threshold {
            AiDecision::Pass
        } else {
            AiDecision::Fail
        }
    })
}

fn configured_threshold(params: &Value) -> Result<Option<f64>> {
    match params.get("decision_threshold") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => probability(value).map(Some).ok_or_else(|| {
            error(
                "ANALYSIS_AI_CONFIG",
                "AI 判定阈值须为 0 到 1 之间的有限数值",
            )
        }),
    }
}

fn probability(value: &Value) -> Option<f64> {
    value.as_f64().filter(|value| (0.0..=1.0).contains(value))
}

fn optional_text(value: Option<&Value>, limit: usize) -> Result<Option<String>> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_str()
            .filter(|text| text.len() <= limit && !text.contains('\0'))
            .map(|text| Some(text.to_owned()))
            .ok_or_else(|| error("ANALYSIS_AI_PROTOCOL", "AI 标签或摘要超限或类型无效")),
    }
}

fn check_budget(
    started: Instant,
    remaining: Duration,
    cancelled: &impl Fn() -> bool,
) -> Result<()> {
    check_cancelled(cancelled)?;
    if started.elapsed() >= remaining {
        Err(error("ANALYSIS_AI_TIMEOUT", "AI 分析超出剩余执行时间"))
    } else {
        Ok(())
    }
}

fn check_cancelled(cancelled: &impl Fn() -> bool) -> Result<()> {
    if cancelled() {
        Err(error("ANALYSIS_AI_CANCELED", "AI 分析已取消"))
    } else {
        Ok(())
    }
}

fn check_size(value: &Value, message: &'static str) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(value).map_err(io_error)?;
    if bytes.len() > MAX_PROTOCOL_BYTES {
        return Err(error("ANALYSIS_AI_PROTOCOL", message));
    }
    Ok(bytes)
}

fn write_transport(
    work: &Path,
    recipe: &Recipe,
    deployment_sha256: &str,
    outcome: &RunOutcome,
) -> Result<()> {
    write_diagnostic(
        &work.join("transport.json"),
        &json!({
            "toolchain_id":recipe.toolchain_id,"execution_revision":recipe.execution_revision,
            "execution_mode":recipe.execution_mode,
            "deployment_sha256":deployment_sha256,"duration_ms":outcome.duration_ms,
            "exit_code":outcome.exit_code,"stdout_excerpt":outcome.stdout_excerpt,
            "stderr_excerpt":outcome.stderr_excerpt,
        }),
    )
}

fn write_diagnostic(path: &Path, value: &Value) -> Result<()> {
    let bytes = check_size(value, "AI 回执或诊断超出 256 KiB")?;
    let mut target = OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(io_error)?;
    target
        .write_all(&bytes)
        .and_then(|()| target.sync_data())
        .map_err(io_error)
}

fn hex_digest(digest: &[u8; 32]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn is_sha256(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn stop_pending() -> Error {
    error("ANALYSIS_AI_STOP_PENDING", "AI 进程关闭尚未确认")
}

fn process_error(cause: RunError) -> Error {
    let code = match cause {
        RunError::Cancelled => "ANALYSIS_AI_CANCELED",
        RunError::Timeout => "ANALYSIS_AI_TIMEOUT",
        RunError::Protocol(_) | RunError::InvalidOutput(_) => "ANALYSIS_AI_PROTOCOL",
        RunError::Process(_) => "ANALYSIS_AI_PROCESS",
    };
    error(code, cause.to_string())
}

fn io_error(cause: impl std::fmt::Display) -> Error {
    error("ANALYSIS_AI_IO", cause.to_string())
}

fn error(code: &'static str, detail: impl Into<String>) -> Error {
    (code, detail.into())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        develop_analysis_store::AnalysisStore, develop_capture_recovery_rpc::open_analysis_capture,
    };
    use jingchen_backend::{
        develop_capture_audio::{DevelopAudioSpec, DevelopAudioWriter, ProjectedChunk},
        wav_store::WavSpec,
    };
    use rusqlite::{params, Connection};
    use std::{sync::Arc, time::SystemTime};

    const RUN: &str = "32b1c3d4-4a1e-4050-a7b0-123456789abc";
    const AUDIO: &str = "32b1c3d4-4a1e-4050-a7b0-123456789abd";
    const SAVE: &str = "32b1c3d4-4a1e-4050-a7b0-123456789abe";
    const ATTEMPT: &str = "32b1c3d4-4a1e-4050-a7b0-123456789abf";

    fn register_mock(
        root: &Path,
        package: &Path,
        mode: ExecutionMode,
        tool_params: &str,
        timeout_ms: i64,
    ) -> (PathBuf, Value) {
        let python = std::env::var_os("JINGCHEN_AI_TEST_PYTHON").map(PathBuf::from).unwrap_or_else(|| {
            let output = std::process::Command::new("python").args(["-I", "-c", "import sys; print(sys.executable)"]).output().expect("Python is required by the AI fixture");
            assert!(output.status.success());
            PathBuf::from(std::str::from_utf8(&output.stdout).unwrap().trim())
        });
        assert!(python.is_absolute());
        let entrypoint =
            ai_runtime::command_line(&[python.into_os_string(), "-I".into(), "mock.py".into()])
                .unwrap();
        let entrypoint = String::from_utf16(&entrypoint[..entrypoint.len() - 1]).unwrap();
        let config_db = root.join("config.db");
        let mut config = Connection::open(&config_db).unwrap();
        config.execute_batch("CREATE TABLE managed_audio_input_table(hardware_id INTEGER);
            CREATE TABLE test_config_table(config_id INTEGER,config_name TEXT);
            CREATE TABLE channel_config_table(channel_config_id INTEGER,config_id INTEGER,channel_index INTEGER);
            CREATE TABLE test_config_ai_binding_table(config_id INTEGER);
            CREATE TABLE users_table(user_name TEXT,access_level TEXT,password TEXT);
            CREATE TABLE ai_toolchain_table(toolchain_id TEXT, enabled INTEGER, entrypoint TEXT, package_dir TEXT,
                execution_mode TEXT, protocol_version INTEGER, default_timeout_ms INTEGER,
                params_json TEXT, version TEXT, updated_time TEXT);").unwrap();
        let mode = serde_json::to_value(mode).unwrap();
        config.execute("INSERT INTO ai_toolchain_table VALUES('local-mock',1,?1,?2,?3,1,?4,?5,'1','fixture')",
            params![entrypoint,package.to_str().unwrap(),mode.as_str().unwrap(),timeout_ms,tool_params])
            .unwrap();
        let tx = config.transaction().unwrap();
        let recipe =
            crate::develop_capture_plan::freeze_toolchain(&tx, "local-mock", Some(timeout_ms))
                .unwrap();
        tx.commit().unwrap();
        (config_db, recipe)
    }

    fn native_fixture(root: &Path, toolchain: Value) -> (AnalysisCaptureInput, InitialAttempt) {
        native_fixture_with_limit(root, toolchain, None)
    }

    fn native_fixture_with_limit(
        root: &Path,
        toolchain: Value,
        average_lower: Option<f64>,
    ) -> (AnalysisCaptureInput, InitialAttempt) {
        native_fixture_with_config(root, toolchain, average_lower, 32)
    }

    fn native_fixture_with_config(
        root: &Path,
        toolchain: Value,
        average_lower: Option<f64>,
        config_id: i64,
    ) -> (AnalysisCaptureInput, InitialAttempt) {
        native_fixture_with_format(root, toolchain, average_lower, config_id, false, "synthetic")
    }

    fn native_fixture_with_format(
        root: &Path,
        toolchain: Value,
        average_lower: Option<f64>,
        config_id: i64,
        float: bool,
        sn: &str,
    ) -> (AnalysisCaptureInput, InitialAttempt) {
        native_fixture_with_analysis(
            root,
            json!({"toolchain":toolchain}),
            average_lower,
            config_id,
            float,
            sn,
        )
    }

    pub(crate) fn native_fixture_with_analysis(
        root: &Path,
        analysis: Value,
        average_lower: Option<f64>,
        config_id: i64,
        float: bool,
        sn: &str,
    ) -> (AnalysisCaptureInput, InitialAttempt) {
        native_fixture_with_channels(root, analysis, average_lower, config_id, float, sn, &[7, 2])
    }

    fn native_fixture_with_channels(
        root: &Path,
        analysis: Value,
        average_lower: Option<f64>,
        config_id: i64,
        float: bool,
        sn: &str,
        order: &[u16],
    ) -> (AnalysisCaptureInput, InitialAttempt) {
        let run_db = root.join("run_v2.db");
        let db = Connection::open(&run_db).unwrap();
        db.execute_batch("PRAGMA application_id=1245924688; PRAGMA user_version=3;
            CREATE TABLE run (run_id TEXT PRIMARY KEY, ingress_kind TEXT, trigger_source TEXT, state TEXT,
                causal_revision INTEGER, config_id INTEGER, hardware_id INTEGER, config_snapshot_json TEXT,
                hardware_snapshot_json TEXT, calibration_snapshot_json TEXT);
            CREATE TABLE audio (audio_id TEXT UNIQUE, save_job_id TEXT UNIQUE, run_id TEXT UNIQUE,
                source_kind TEXT, source_identity TEXT, content_revision INTEGER, final_path TEXT UNIQUE,
                container_format TEXT, sample_rate_hz INTEGER, channel_count INTEGER, frame_count INTEGER,
                duration_ms INTEGER, byte_size INTEGER, closed_verified_at TEXT, created_at TEXT);
            CREATE TABLE analysis_attempt (attempt_id TEXT PRIMARY KEY);").unwrap();
        let mut config = json!({"schema":"analysis-input/v1","workorder":{"sn":sn},
            "config":{"config_id":config_id,"config_name":"fixture","input_hardware_device_id":42,
                "input_device_samplerate":48000,"selected_channels":order,
                "channels":order.iter().map(|id| json!({"channel_index":id})).collect::<Vec<_>>()},
            "channel_mapping":{"schema":"audio-channel-map/v1","channel_order":order},
            "analysis":{"window_start_seconds":0.005,"window_end_seconds":0.015,
                "algorithm_revision":"legacy-judgment/v1","execution_timeout_seconds":30.0,
                "queue_timeout_seconds":null,"toolchain":null}});
        config["analysis"]
            .as_object_mut()
            .unwrap()
            .extend(analysis.as_object().unwrap().clone());
        if let Some(limit) = average_lower {
            config["config"]["channels"][0] = json!({"channel_index":7,"spl_weighting":"Z",
                "spl_average_lower_enabled":true,"spl_average_lower_limit":limit});
        }
        let hardware = json!({"hardware_id":"42","alias":"fixture"});
        let binding = json!({"hardware_id":"42","binding_revision":"7","sample_rate_hz":48000,"channel_count":8});
        let calibration =
            json!({"hardware_id":42,"calibration_revision":2,"channels":[[7,true,1,94.0]]});
        let spec = DevelopAudioSpec {
            run_id: RUN.into(),
            audio_id: AUDIO.into(),
            save_job_id: SAVE.into(),
            source_identity: format!("cpal:42:7:{RUN}"),
            source_generation: 42,
            wav: WavSpec {
                sample_rate: 48_000,
                channels: order.len() as u16,
                expected_frames: 960,
            },
            source_channels: order.to_vec(),
            calibration_trailer: Vec::new(),
            context: json!({"config":config,"hardware":hardware,"binding":binding,
                "calibration":calibration,"frame_origin":"resident_cursor"}),
        };
        let trigger = json!({"mode":"resident_cursor","trigger_clock_verified":false});
        let samples = (0..order.len()).map(|column| if column == 0 { 0.125_f32 } else { -0.25 })
            .collect::<Vec<_>>().repeat(960);
        let identity = if float {
            let mut writer = DevelopAudioWriter::create(root, "TEST0001.WAV", spec, 32 * 1024).unwrap();
            let identity = writer.identity().clone();
            writer.activate(&identity).unwrap();
            writer.bind_window(100, trigger).unwrap();
            writer.append_projected(ProjectedChunk { source_generation: 42, first_source_frame: 100,
                samples: Arc::from(samples) }, &|| false).unwrap();
            writer.seal_complete().unwrap();
            identity
        } else {
            crate::develop_capture_recovery_rpc::tests::legacy_pcm_capture(root, "TEST0001.WAV", spec, 100, trigger, &samples)
        };
        db.execute(
            "INSERT INTO run VALUES(?1,'CAPTURED','MANUAL','ACTIVE',0,?5,42,?2,?3,?4)",
            params![
                RUN,
                config.to_string(),
                json!({"managed_input":hardware,"native_binding":binding,
                "capture_artifacts":identity})
                .to_string(),
                calibration.to_string(),
                config_id
            ],
        )
        .unwrap();
        db.execute(
            "INSERT INTO audio VALUES(?1,?2,?3,'CAPTURED_AUDIO',?4,1,?5,?6,
                48000,?8,960,20,?7,'2026-01-01','2026-01-01')",
            params![
                AUDIO,
                SAVE,
                RUN,
                identity.source_identity,
                identity.logical_wav_path.to_str().unwrap(),
                if float { "WAV_IEEE_FLOAT" } else { "WAV_PCM" },
                fs::metadata(&identity.logical_wav_path).unwrap().len(),
                order.len(),
            ],
        )
        .unwrap();
        let audio = AnalysisStore::new(&run_db)
            .registered_audio(RUN, AUDIO)
            .unwrap();
        let verified = open_analysis_capture(&run_db, &audio, || false).unwrap();
        (
            verified,
            InitialAttempt {
                attempt_id: ATTEMPT.into(),
                audio,
                queued_at: SystemTime::now(),
            },
        )
    }

    const MULTI_SCRIPT: &str = r#"
import json, sys, time
from pathlib import Path
root = Path(__file__).parent.parent
def respond(req):
    params = req['params']
    with (root / 'invocations').open('a', newline='\n') as log:
        print(req['toolchain_id'], file=log)
    assert Path(req['segments'][0]['audio_path']).is_file()
    if 'pinned' in params:
        for path in (root / params['pinned'] / 'mock.py', Path(req['segments'][0]['audio_path'])):
            try:
                with path.open('r+b'): raise AssertionError('unpinned input')
            except PermissionError: pass
    if params.get('sleep'): time.sleep(8)
    if params.get('crash'): sys.exit(17)
    result = dict(ai_label=params.get('label', 'OK'), summary='test', extra={'channel_index':1})
    if 'score' in params: result['score'] = params['score']
    if 'threshold' in params: result['extra']['decision_threshold'] = params['threshold']
    return dict(protocol_version=1, request_id=req['request_id'], ai_result=result,
        toolchain_id='wrong' if params.get('bad_id') else req['toolchain_id'],
        padding='x' * params.get('output_size', 0))
if '--request' in sys.argv:
    req = json.loads(Path(sys.argv[2]).read_bytes())
    Path(sys.argv[4]).write_text(json.dumps(respond(req)), encoding='utf-8')
else:
    with (root / 'resident_starts').open('a') as log:
        print('started', file=log)
    for line in sys.stdin.buffer:
        req = json.loads(line)['request']
        if 'error' in req['params']:
            print(json.dumps(dict(message_type='error', request_id=req['request_id'], error=req['params']['error'])), flush=True)
            continue
        wire = json.dumps(dict(message_type='result', request_id=req['request_id'], response=respond(req)))
        if req['params'].get('expand'):
            # Small on the wire, but re-encoding the parsed floats exceeds the diagnostic cap.
            wire = wire.replace('"padding": ""', '"padding": [' + '1e10,' * 22000 + '1]')
            assert len(wire) < 256 * 1024
        print(wire, flush=True)
"#;

    struct MultiRun {
        source: AnalysisCaptureInput,
        attempt: InitialAttempt,
        config_db: PathBuf,
        runs: PathBuf,
        envelope: Value,
        digest: [u8; 32],
        runner: DevelopAiRunner,
        root: tempfile::TempDir,
    }

    impl MultiRun {
        // Alternate real resident and one-shot packages in configured order.
        fn new(strategy: &str, deciding: &[bool], params: &[Value]) -> Self {
            assert_eq!(deciding.len(), params.len());
            let root = tempfile::tempdir().unwrap();
            let runs = root.path().join("runs");
            let (config_db, _) = register_mock(
                root.path(),
                &root.path().join("p0"),
                ExecutionMode::Resident,
                "{}",
                5000,
            );
            let db = Connection::open(&config_db).unwrap();
            let mut models = Vec::new();
            for (i, options) in params.iter().enumerate() {
                let package = root.path().join(format!("p{i}"));
                fs::create_dir(&package).unwrap();
                fs::write(package.join("mock.py"), MULTI_SCRIPT).unwrap();
                let id = format!("tool-{i}");
                let mode = if i % 2 == 0 {
                    "resident_process"
                } else {
                    "oneshot_process"
                };
                db.execute("INSERT INTO ai_toolchain_table SELECT ?1,1,entrypoint,?2,?3,1,5000,?4,'1','fixture'
                    FROM ai_toolchain_table WHERE toolchain_id='local-mock'",
                    params![id,package.to_str().unwrap(),mode,options.to_string()]).unwrap();
                if options["invalid_exe"] == true {
                    fs::write(package.join("broken.exe"), b"not a Windows executable").unwrap();
                    db.execute(
                        "UPDATE ai_toolchain_table SET entrypoint='broken.exe' WHERE toolchain_id=?1",
                        [&id],
                    ).unwrap();
                }
                models.push(
                    json!({"toolchain_id":id,"enabled":true,"is_deciding":deciding[i],
                    "decision_threshold":options["override"],"timeout_ms":options["timeout"]}),
                );
            }
            let cfg = serde_json::from_value(json!({"models":models,"strategy":strategy,
                "min_pass_count":(strategy=="at_least_n").then_some(2)}))
            .unwrap();
            let tx = db.unchecked_transaction().unwrap();
            let mut snapshot = json!({"config":{},"analysis":{"execution_timeout_seconds":30.0}});
            crate::develop_capture_plan::freeze_multi_ai(&tx, &cfg, Some(1))
                .unwrap()
                .apply(&mut snapshot);
            let (mut source, attempt) = native_fixture_with_analysis(
                root.path(),
                snapshot["analysis"].take(),
                None,
                32,
                false,
                "multi",
            );
            let digest = source.verified_pcm_digest(&|| false).unwrap().sha256;
            let envelope = serde_json::from_str(source.config_json()).unwrap();
            Self {
                source,
                attempt,
                config_db,
                runs,
                envelope,
                digest,
                runner: DevelopAiRunner::default(),
                root,
            }
        }

        fn verify(&self, payload: &Value) -> std::result::Result<VerifiedAiVerdict, &'static str> {
            let saved: SavedAiReview = serde_json::from_value(payload.clone()).unwrap();
            verify_saved_ai(
                Some(&saved),
                &self.attempt.audio,
                ATTEMPT,
                &self.envelope,
                Some(&self.digest),
            )?
            .ok_or(INVALID_EVIDENCE)
        }

        fn run(&mut self, budget: Duration) -> Result<DevelopAiResult> {
            self.runner.execute(
                &self.config_db,
                &self.runs,
                &mut self.source,
                &self.attempt,
                budget,
                || false,
            )
        }

        fn checked(&mut self, passed: bool, score: Option<f64>, headline: Option<&str>) -> Value {
            preflight(&self.config_db, &self.envelope, &|| false).unwrap();
            let result = self.run(Duration::from_secs(20)).unwrap();
            let payload = result.result_payload();
            assert_eq!(payload["headline_toolchain_id"], json!(headline));
            assert_eq!(payload["score"], json!(score));
            assert_eq!(payload["passed"], passed);
            assert_eq!(payload["ai_label"], if passed { "PASS" } else { "FAIL" });
            assert_eq!(
                payload["strategy"],
                self.envelope["analysis"]["ai_strategy"]
            );
            assert_eq!(
                result.decision,
                Some(if passed {
                    AiDecision::Pass
                } else {
                    AiDecision::Fail
                })
            );
            let verified = self.verify(&payload).unwrap();
            assert_eq!((verified.passed, verified.score), (passed, score));
            assert!(self.runner.shutdown());
            payload
        }
    }

    #[test]
    fn multi_ai_requires_a_finite_probability_even_at_inclusive_bounds() {
        for score in [
            None,
            Some(f64::INFINITY),
            Some(f64::NAN),
            Some(1.01),
            Some(-0.01),
        ] {
            assert_eq!(decide_multi_ai(0.0, score), None);
        }
        assert_eq!(decide_multi_ai(0.0, Some(0.0)), Some(AiDecision::Pass));
        assert_eq!(decide_multi_ai(1.0, Some(1.0)), Some(AiDecision::Pass));
        assert_eq!(decide_multi_ai(0.7, Some(0.25)), Some(AiDecision::Fail));
    }

    #[test]
    fn multi_ai_verifier_forbids_downgrading_or_grafting_legacy_evidence() {
        let mut run = MultiRun::new("all_pass", &[true, true], &[json!({}), json!({})]);
        let specimen = Specimen::new(&run.attempt.audio, &run.envelope, 240..720).unwrap();
        let recipe = &run.envelope["analysis"]["toolchain"];
        let mut saved = json!({"status":"success","threshold":0.5,"decision_threshold_source":"default",
            "score":0.8,"passed":true,"ai_label":"OK","toolchain_id":recipe["toolchain_id"],
            "execution_revision":recipe["execution_revision"],"execution_mode":recipe["execution_mode"],
            "deployment_sha256":"a".repeat(64),"evidence":AiExecutionEvidence::new(&run.attempt,&specimen,&run.digest)});
        assert_eq!(run.verify(&saved).unwrap_err(), INVALID_EVIDENCE);
        for key in ["ai_models", "ai_strategy"] {
            run.envelope["analysis"]
                .as_object_mut()
                .unwrap()
                .remove(key);
        }
        assert!(run.verify(&saved).unwrap().passed);
        for key in ["models", "strategy", "headline_toolchain_id"] {
            saved[key] = Value::Null;
            assert_eq!(run.verify(&saved).unwrap_err(), INVALID_EVIDENCE);
            saved.as_object_mut().unwrap().remove(key);
        }
    }

    #[test]
    fn multi_ai_score_first_strategies_headline_and_saved_commitment() {
        let params = [
            json!({"score":0.7,"override":0.7,"label":"NG"}),
            json!({"score":0.25,"override":0.7}),
            json!({"score":0.1}),
        ];
        let mut run = MultiRun::new("all_pass", &[true, true, false], &params);
        let payload = run.checked(false, Some(0.25), Some("tool-1"));
        assert_eq!(payload["status"], "success");
        assert_eq!(payload["channel_index"], 2);
        assert_eq!(payload["threshold"], 0.7);
        assert_eq!(payload["decision_threshold_source"], "request_params");
        assert_eq!(payload["models"][0]["ai_label"], "NG");
        assert_eq!(payload["models"][0]["passed"], true);
        assert_eq!(payload["models"][1]["ai_label"], "OK");
        assert_eq!(payload["models"][1]["passed"], false);
        assert_eq!(
            fs::read_to_string(run.root.path().join("invocations")).unwrap(),
            "tool-0\ntool-1\ntool-2\n"
        );
        for i in 0..3 {
            let dir = run.runs.join(ATTEMPT).join(format!("m{i}"));
            for file in ["request.json", "response.json", "transport.json"] {
                assert!(fs::metadata(dir.join(file)).unwrap().len() <= MAX_PROTOCOL_BYTES as u64);
            }
        }
        for (path, value) in [
            ("/models/2/deployment_sha256", json!("a".repeat(64))),
            ("/deployment_sha256", json!("0".repeat(64))),
            ("/models/0/threshold", json!(0.2)),
            ("/models/1/passed", json!(true)),
            ("/models/0/decision_threshold_source", json!("default")),
            ("/models/2/channel_index", json!(5)),
            ("/models/2/is_deciding", json!(true)),
            ("/models/0/score", json!(1.1)),
            ("/score", json!(0.1)),
            ("/passed", json!(true)),
            ("/strategy/strategy", json!("any_pass")),
            ("/headline_toolchain_id", json!("tool-0")),
            ("/toolchain_id", json!("tool-2")),
            ("/execution_mode", json!("resident_process")),
            ("/threshold", Value::Null),
            ("/evidence/pcm16_sha256", json!("c".repeat(64))),
            ("/evidence/attempt_id", json!(RUN)),
            ("/status", json!("partial_fault")),
            ("/ai_label", json!("PASS")),
            ("/channel_index", json!(7)),
        ] {
            let mut bad = payload.clone();
            *bad.pointer_mut(path).unwrap() = value;
            assert_eq!(run.verify(&bad).unwrap_err(), INVALID_EVIDENCE, "{path}");
        }
        let mut missing = payload.clone();
        missing.as_object_mut().unwrap().remove("error_message");
        assert_eq!(run.verify(&missing).unwrap_err(), INVALID_EVIDENCE);
        let mut swapped = payload.clone();
        swapped["models"].as_array_mut().unwrap().swap(0, 1);
        assert_eq!(run.verify(&swapped).unwrap_err(), INVALID_EVIDENCE);
        MultiRun::new("any_pass", &[true, true, false], &params).checked(
            true,
            Some(0.25),
            Some("tool-1"),
        );
        for (second, passed) in [(0.72, true), (0.41, false)] {
            MultiRun::new(
                "at_least_n",
                &[true, true, true],
                &[
                    json!({"score":0.862}),
                    json!({"score":second}),
                    json!({"score":0.41}),
                ],
            )
            .checked(
                passed,
                Some(0.41),
                Some(if passed { "tool-2" } else { "tool-1" }),
            );
        }
        MultiRun::new(
            "all_pass",
            &[false, false],
            &[json!({"score":0.31}), json!({"score":0.2})],
        )
        .checked(true, Some(0.31), Some("tool-0"));
    }

    #[test]
    fn multi_ai_missing_and_invalid_scores_in_both_modes_never_use_labels() {
        let mut options = vec![];
        for value in [
            json!({}),
            json!({"score":null}),
            json!({"score":1.1}),
            json!({"score":-0.1}),
        ] {
            for threshold in [Value::Null, json!(0.6)] {
                let mut option = value.clone();
                option["override"] = threshold;
                options.extend([option.clone(), option]);
            }
        }
        let mut run = MultiRun::new("any_pass", &[true; 16], &options);
        let mut payload = run.checked(false, None, None);
        assert_eq!(payload["status"], "fault");
        assert!(payload["threshold"].is_null());
        for model in payload["models"].as_array().unwrap() {
            assert_eq!(model["status"], "missing_score");
            assert_eq!(model["ai_label"], "OK");
            assert!(model["error_message"].is_string());
            assert!(model["score"].is_null() && model["passed"].is_null());
        }
        payload["models"][2]["error_message"] = Value::Null;
        assert_eq!(run.verify(&payload).unwrap_err(), INVALID_EVIDENCE);
    }

    #[test]
    fn multi_ai_faults_continue_and_use_deciding_fallback_or_first_advisory() {
        let timeout = json!({"sleep":true,"timeout":250});
        let crash = json!({"crash":true});
        let pass = json!({"score":0.91,"threshold":0.9});
        let mut run = MultiRun::new(
            "any_pass",
            &[true, true, true],
            &[timeout.clone(), crash.clone(), pass.clone()],
        );
        let mut payload = run.checked(false, Some(0.91), Some("tool-2"));
        assert_eq!(payload["status"], "partial_fault");
        assert_eq!(payload["models"][0]["status"], "timeout");
        assert_eq!(payload["models"][1]["status"], "process_error");
        assert_eq!(payload["models"][2]["status"], "success");
        assert_eq!(payload["decision_threshold_source"], "response_extra");
        payload["models"][0]["passed"] = json!(false);
        assert_eq!(run.verify(&payload).unwrap_err(), INVALID_EVIDENCE);
        let mut fallback =
            MultiRun::new("all_pass", &[false, true], &[pass.clone(), timeout.clone()]);
        let mut payload = fallback.checked(false, None, None);
        for key in ["toolchain_id", "execution_revision", "execution_mode"] {
            assert_eq!(payload[key], payload["models"][1][key]);
        }
        payload["execution_revision"] = payload["models"][0]["execution_revision"].clone();
        assert_eq!(fallback.verify(&payload).unwrap_err(), INVALID_EVIDENCE);
        MultiRun::new("all_pass", &[false, true], &[timeout.clone(), pass]).checked(
            true,
            Some(0.91),
            Some("tool-1"),
        );
        let payload = MultiRun::new("any_pass", &[false, false], &[timeout, crash]).checked(
            true,
            None,
            Some("tool-0"),
        );
        assert_eq!(payload["status"], "fault");
        assert!(payload["threshold"].is_null());
    }

    #[test]
    fn multi_ai_keeps_earlier_oneshot_and_later_packages_pinned_across_invocations() {
        let mut run = MultiRun::new(
            "all_pass",
            &[true; 3],
            &[
                json!({"pinned":"p2","score":0.9}),
                json!({"pinned":"p2","score":0.8}),
                json!({"pinned":"p1","score":0.7}),
            ],
        );
        let payload = run.checked(true, Some(0.7), Some("tool-2"));
        assert_eq!(payload["status"], "success");
    }

    #[test]
    fn multi_ai_later_missing_package_or_registry_drift_prevents_launch() {
        for drift in [false, true] {
            let mut run = MultiRun::new(
                "any_pass",
                &[true, false],
                &[json!({"score":0.9}), json!({})],
            );
            if drift {
                Connection::open(&run.config_db).unwrap().execute("UPDATE ai_toolchain_table SET version='changed' WHERE toolchain_id='tool-1'", []).unwrap();
            } else {
                fs::remove_dir_all(run.root.path().join("p1")).unwrap();
            }
            let expected = if drift {
                "ANALYSIS_AI_REVISION"
            } else {
                "ANALYSIS_AI_IO"
            };
            assert_eq!(
                preflight(&run.config_db, &run.envelope, &|| false)
                    .unwrap_err()
                    .0,
                expected
            );
            assert_eq!(run.run(Duration::from_secs(10)).unwrap_err().0, expected);
            assert!(!run.root.path().join("invocations").exists());
        }
    }

    #[test]
    fn multi_ai_unloadable_later_executable_prevents_any_invocation() {
        let mut run = MultiRun::new(
            "all_pass",
            &[true, false],
            &[json!({"score":0.9}), json!({"invalid_exe":true})],
        );
        let probe = preflight(&run.config_db, &run.envelope, &|| false);
        let execution = run.run(Duration::from_secs(10));
        assert!(!run.root.path().join("invocations").exists());
        assert!(!run.root.path().join("resident_starts").exists());
        assert_eq!(probe.unwrap_err().0, "ANALYSIS_AI_IO");
        assert_eq!(execution.unwrap_err().0, "ANALYSIS_AI_IO");
    }

    #[test]
    fn legacy_unloadable_executable_still_reports_a_launch_error_at_execution() {
        let run = MultiRun::new("all_pass", &[true], &[json!({"invalid_exe":true})]);
        let legacy = tempfile::tempdir().unwrap();
        let (mut source, attempt) = native_fixture(
            legacy.path(),
            run.envelope["analysis"]["toolchain"].clone(),
        );
        let snapshot = serde_json::from_str(source.config_json()).unwrap();
        preflight(&run.config_db, &snapshot, &|| false).unwrap();
        let err = run
            .runner
            .execute(
                &run.config_db,
                &run.runs,
                &mut source,
                &attempt,
                Duration::from_secs(10),
                || false,
            )
            .unwrap_err();
        assert_eq!(err.0, "ANALYSIS_AI_PROCESS");
    }

    #[test]
    fn multi_ai_slot_wait_observes_cancellation_and_remaining_budget() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let mut run = MultiRun::new("all_pass", &[true], &[json!({"sleep":true})]);
        let other = tempfile::tempdir().unwrap();
        let (mut source, mut attempt) = native_fixture_with_analysis(
            other.path(),
            run.envelope["analysis"].clone(),
            None,
            32,
            false,
            "waiting",
        );
        let marker = run.root.path().join("invocations");
        let stop_first = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                run.runner.execute(
                    &run.config_db,
                    &run.runs,
                    &mut run.source,
                    &run.attempt,
                    Duration::from_secs(10),
                    || stop_first.load(Ordering::Acquire),
                )
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while !marker.metadata().is_ok_and(|meta| meta.len() > 0) {
                assert!(!first.is_finished() && Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
            }
            let start = Instant::now();
            let err = run
                .runner
                .execute(
                    &run.config_db,
                    &other.path().join("cancel"),
                    &mut source,
                    &attempt,
                    Duration::from_secs(10),
                    || start.elapsed() >= Duration::from_millis(300),
                )
                .unwrap_err();
            assert_eq!(err.0, "ANALYSIS_AI_CANCELED");
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "blocked on the active model"
            );
            assert!(!first.is_finished());
            attempt.attempt_id = "32b1c3d4-4a1e-4050-a7b0-123456789aa2".into();
            let start = Instant::now();
            let timed = run
                .runner
                .execute(
                    &run.config_db,
                    &other.path().join("timeout"),
                    &mut source,
                    &attempt,
                    Duration::from_millis(500),
                    || false,
                )
                .unwrap();
            assert_eq!(timed.result_payload()["models"][0]["status"], "timeout");
            assert!(start.elapsed() < Duration::from_secs(2));
            assert!(!first.is_finished());
            stop_first.store(true, Ordering::Release);
            assert_eq!(first.join().unwrap().unwrap_err().0, "ANALYSIS_AI_CANCELED");
        });
        assert_eq!(fs::read_to_string(marker).unwrap(), "tool-0\n");
        assert!(run.runner.shutdown());
    }

    #[test]
    fn multi_ai_never_reuses_residents_after_semantic_or_diagnostic_failure() {
        for (options, status, starts) in [
            (json!({"bad_id":true}), "protocol_error", 2),
            (json!({"expand":true,"score":0.9}), "protocol_error", 2),
            (json!({"score":0.9}), "success", 1),
        ] {
            let mut run = MultiRun::new("all_pass", &[true], &[options.clone()]);
            for id in [ATTEMPT, "32b1c3d4-4a1e-4050-a7b0-123456789aa2"] {
                run.attempt.attempt_id = id.into();
                let payload = run.run(Duration::from_secs(10)).unwrap().result_payload();
                assert_eq!(payload["models"][0]["status"], status, "{options}");
                if options["expand"] == true {
                    assert_eq!(
                        payload["models"][0]["error_message"],
                        "AI 回执或诊断超出 256 KiB"
                    );
                    assert!(!run.runs.join(id).join("m0/response.json").exists());
                }
            }
            let launches = fs::read_to_string(run.root.path().join("resident_starts")).unwrap();
            assert_eq!(launches.lines().count(), starts, "{options}");
            let slots = run.runner.slots.lock().unwrap();
            let (command, handle) = slots.first_key_value().unwrap();
            let slot = handle.lock().unwrap();
            assert_eq!(
                slot.supervisor
                    .has_resident_bounded(command, MAX_PROTOCOL_BYTES),
                status == "success"
            );
            assert_eq!(slot.deployment.is_some(), status == "success");
            drop(slot);
            drop(slots);
            assert!(run.runner.shutdown());
        }
    }

    #[test]
    fn multi_ai_trimmed_error_is_utf8_byte_bounded_and_verifiable() {
        for spaces in [1100, 2100] {
            let message = format!("{}{}  ", " ".repeat(spaces), "错".repeat(400));
            let mut run = MultiRun::new("all_pass", &[true], &[json!({"error":message})]);
            let payload = run.checked(false, None, None);
            assert_eq!(payload["models"][0]["status"], "process_error");
            assert_eq!(payload["models"][0]["error_message"], "错".repeat(341));
        }
    }

    #[test]
    fn multi_ai_oversized_frames_are_isolated_and_oneshot_file_is_removed() {
        let huge = json!({"score":0.9,"output_size":MAX_PROTOCOL_BYTES});
        let mut run = MultiRun::new(
            "any_pass",
            &[true; 6],
            &[
                json!({}),
                json!({}),
                huge.clone(),
                huge,
                json!({"bad_id":true}),
                json!({"score":0.8}),
            ],
        );
        // Captured journals are capped below 256 KiB. Exercise the prepared runner with
        // large registered parameters as can occur on the import path.
        let specimen = Specimen::new(&run.attempt.audio, &run.envelope, 240..720).unwrap();
        let db = Connection::open(&run.config_db).unwrap();
        let tx = db.unchecked_transaction().unwrap();
        for (i, length) in [(0, MAX_PROTOCOL_BYTES), (1, MAX_PROTOCOL_BYTES + 1)] {
            let model = &run.envelope["analysis"]["ai_models"][i];
            let mut recipe: Recipe = serde_json::from_value(model["recipe"].clone()).unwrap();
            recipe.params = json!({"fill":""});
            let size = specimen
                .request(&run.attempt, &run.envelope, &recipe, &run.digest)
                .unwrap()
                .to_string()
                .len();
            recipe.params["fill"] = json!("z".repeat(length - size));
            tx.execute(
                "UPDATE ai_toolchain_table SET params_json=? WHERE toolchain_id=?",
                params![recipe.params.to_string(), recipe.toolchain_id],
            )
            .unwrap();
            let updated =
                crate::develop_capture_plan::freeze_toolchain(&tx, &recipe.toolchain_id, None)
                    .unwrap();
            run.envelope["analysis"]["ai_models"][i]["recipe"] = updated;
        }
        tx.commit().unwrap();
        run.envelope["analysis"]["toolchain"] =
            run.envelope["analysis"]["ai_models"][0]["recipe"].clone();
        let (anchor, pin) = pin_specimen(&run.source).unwrap();
        let result = run
            .runner
            .run_prepared(
                Instant::now(),
                Duration::from_secs(20),
                &run.config_db,
                &run.runs,
                &run.attempt,
                &run.envelope,
                specimen,
                &run.digest,
                anchor,
                pin,
                || false,
            )
            .unwrap();
        let payload = result.result_payload();
        for i in 0..5 {
            assert_eq!(
                payload["models"][i]["status"], "protocol_error",
                "model {i}"
            );
            assert!(payload["models"][i]["error_message"].is_string());
        }
        assert_eq!(payload["models"][1]["error_message"], "AI 请求超出 256 KiB");
        assert_eq!(payload["models"][5]["status"], "success");
        assert!(!run.runs.join(ATTEMPT).join("m3/response.json").exists());
        assert_eq!(
            fs::read_to_string(run.root.path().join("invocations")).unwrap(),
            "tool-2\ntool-3\ntool-4\ntool-5\n"
        );
        assert!(!run.verify(&payload).unwrap().passed);
        assert!(run.runner.shutdown());
    }

    #[test]
    fn multi_ai_budget_cancellation_and_unconfirmed_teardown_are_distinct() {
        let mut run = MultiRun::new(
            "all_pass",
            &[true, true],
            &[json!({"sleep":true}), json!({"score":1})],
        );
        let start = Instant::now();
        let payload = run
            .run(Duration::from_millis(700))
            .unwrap()
            .result_payload();
        assert!(start.elapsed() < Duration::from_secs(4));
        for i in 0..2 {
            assert_eq!(payload["models"][i]["status"], "timeout");
        }
        let mut run = MultiRun::new(
            "all_pass",
            &[true, true],
            &[json!({"sleep":true}), json!({"score":1})],
        );
        let marker = run.root.path().join("invocations");
        let err = run
            .runner
            .execute(
                &run.config_db,
                &run.runs,
                &mut run.source,
                &run.attempt,
                Duration::from_secs(10),
                || marker.metadata().is_ok_and(|meta| meta.len() > 0),
            )
            .unwrap_err();
        assert_eq!(err.0, "ANALYSIS_AI_CANCELED");
        assert_eq!(fs::read_to_string(marker).unwrap(), "tool-0\n");
        assert!(run.runner.shutdown());
    }

    #[test]
    fn multi_ai_deferred_oneshot_cleanup_runs_on_shutdown_and_slot_reuse() {
        for reuse in [false, true] {
            let mut run = MultiRun::new(
                "all_pass",
                &[true; 2],
                &[json!({"score":1}), json!({"score":1})],
            );
            let (models, _) = multi_snapshot(&run.envelope).unwrap().unwrap();
            let deployment =
                PreparedModelDeployment::collect(&models[1].recipe, &run.runs, "deferred", &|| {
                    Ok(())
                })
                .unwrap();
            let response = deployment.work_dir.join("response.json");
            fs::write(&response, vec![b'x'; MAX_PROTOCOL_BYTES + 1]).unwrap();
            let handle = run.runner.slot_for(&deployment.command);
            let (anchor, audio) = pin_specimen(&run.source).unwrap();
            {
                let mut slot = handle.lock().unwrap();
                slot.deployment = Some(deployment.pins);
                slot.invocation = Some(InvocationPins {
                    _audio_anchor: anchor,
                    _audio: audio,
                    work_anchor: deployment.work_anchor,
                    cleanup_oversized_response: true,
                });
                let pending = RunOutcome {
                    response: Err(RunError::Timeout),
                    shutdown_confirmed: false,
                    exit_code: None,
                    duration_ms: 10,
                    stdout_excerpt: String::new(),
                    stderr_excerpt: String::new(),
                };
                assert_eq!(
                    slot.finish_bounded(&deployment.command, &pending, false)
                        .unwrap_err()
                        .0,
                    "ANALYSIS_AI_STOP_PENDING"
                );
            }
            assert!(response.is_file());
            if reuse {
                let payload = run.run(Duration::from_secs(10)).unwrap().result_payload();
                assert_eq!(payload["models"][1]["status"], "success");
                assert!(run.runs.join(ATTEMPT).join("m1/response.json").is_file());
            } else {
                let locked = pin_file(&response).unwrap();
                assert!(
                    !run.runner.shutdown(),
                    "cannot delete the locked response yet"
                );
                assert!(handle.lock().unwrap().invocation.is_some());
                drop(locked);
                assert!(run.runner.shutdown());
            }
            assert!(!response.exists());
            let slot = handle.lock().unwrap();
            assert!(slot.invocation.is_none() && slot.deployment.is_none());
            drop(slot);
            assert!(run.runner.shutdown());
        }
    }

    #[test]
    fn multi_ai_unconfirmed_teardown_keeps_pins_and_aborts_instead_of_voting() {
        let run = MultiRun::new("all_pass", &[true], &[json!({})]);
        let (_, recipe) = frozen_recipe(&run.envelope).unwrap();
        let package = ProgramSources::inspect(&recipe.package_dir, &|| false).unwrap();
        let (command, pins) = pin_deployment(&recipe, package, &|| Ok(())).unwrap();
        let mut slot = ToolchainSlot {
            deployment: Some(pins.into()),
            ..Default::default()
        };
        let pending = ai_runtime::RunOutcome {
            response: Err(RunError::Timeout),
            shutdown_confirmed: false,
            exit_code: None,
            duration_ms: 10,
            stdout_excerpt: String::new(),
            stderr_excerpt: String::new(),
        };
        assert_eq!(
            slot.finish_bounded(&command, &pending, false)
                .unwrap_err()
                .0,
            "ANALYSIS_AI_STOP_PENDING"
        );
        assert!(slot.deployment.is_some());
    }

    #[test]
    fn task4_ai_specimen_preserves_six_physical_ids_and_wav_columns() {
        let root = tempfile::tempdir().unwrap();
        let order = [7,3,6,2,1,0];
        let (source, mut attempt) =
            native_fixture_with_channels(root.path(), json!({}), None, 32, false, "six", &order);
        let mut envelope: Value = serde_json::from_str(source.config_json()).unwrap();
        assert_eq!(attempt.audio.channel_count, 6);
        let captured = Specimen::new(&attempt.audio, &envelope, 240..720).unwrap();
        assert_eq!(captured.columns, order);
        assert_eq!(captured.wav_channels, [0,1,2,3,4,5]);
        attempt.audio.channel_count = 8;
        let wav_order = [7,0,6,1,5,3];
        envelope["channel_mapping"] = json!({"schema":"audio-import-map/v2","source_channel_count":8,
            "assignments":order.into_iter().zip(wav_order).map(|(id,wav)|
                json!({"mode":"config","channel_index":id,"wav_channel_index":wav})).collect::<Vec<_>>()});
        let imported = Specimen::new(&attempt.audio, &envelope, 240..720).unwrap();
        assert_eq!(imported.columns, [3,2,0,1,6,7]);
        assert_eq!(imported.wav_channels, [0,1,3,5,6,7]);
        assert_eq!(imported.frames, 240..720);
        let recipe = Recipe { toolchain_id:"local-mock".into(), execution_revision:"fixture".into(),
            execution_mode:ExecutionMode::Oneshot, entrypoint:String::new(), package_dir:root.path().to_owned(),
            params:json!({}), timeout_seconds:1.0 };
        let request = imported.request(&attempt, &envelope, &recipe, &[0;32]).unwrap();
        let segment = &request["segments"][0];
        assert_eq!(segment["channels"], json!([0,1,3,5,6,7]));
        assert_eq!(segment["source_channels"], json!([3,2,0,1,6,7]));
        assert_eq!(segment["channel_map"][0], json!({"logical_channel":0,"source_channel":3}));
        assert_eq!(segment["channel_map"][5], json!({"logical_channel":7,"source_channel":7}));
    }

    #[test]
    fn v1_window_keeps_the_frozen_half_open_frame_range() {
        let root = tempfile::tempdir().unwrap();
        let (source, attempt) = native_fixture(root.path(), Value::Null);
        let mut envelope: Value = serde_json::from_str(source.config_json()).unwrap();
        let exact = Specimen::new(&attempt.audio, &envelope, 240..720).unwrap();
        assert_eq!(exact.columns, [7, 2]);
        assert_eq!((exact.offset_ms, exact.duration_ms), (5, 10));
        envelope["analysis"]["window_start_seconds"] = json!(0.00425);
        assert_eq!(
            Specimen::new(&attempt.audio, &envelope, 204..720)
                .err()
                .unwrap()
                .0,
            "ANALYSIS_AI_WINDOW"
        );
    }

    #[test]
    fn v1_window_handles_exact_millisecond_windows_without_f64_truncation_drift() {
        let root = tempfile::tempdir().unwrap();
        let (source, mut attempt) = native_fixture(root.path(), Value::Null);
        let mut envelope: Value = serde_json::from_str(source.config_json()).unwrap();
        for (offset_ms, duration, duration_ms, rate, frame_count, frames) in [
            (100, 8.85, 8850, 48_000, 432_000, 4800..429_600),
            (50, 2.0, 2000, 48_000, 144_000, 2400..98_400),
            (100, 8.85, 8850, 44_100, 396_900, 4410..394_695),
        ] {
            let start = offset_ms as f64 / 1000.0;
            attempt.audio.sample_rate_hz = rate;
            attempt.audio.frame_count = frame_count;
            envelope["config"]["input_device_samplerate"] = json!(rate);
            envelope["analysis"]["window_start_seconds"] = json!(start);
            envelope["analysis"]["window_end_seconds"] = json!(start + duration);
            assert_eq!(
                registered_window(&attempt.audio, &envelope),
                Some(frames.clone())
            );
            let specimen = Specimen::new(&attempt.audio, &envelope, frames.clone()).unwrap();
            assert_eq!(
                (specimen.offset_ms, specimen.duration_ms, specimen.frames),
                (offset_ms, duration_ms, frames)
            );
        }
    }

    #[test]
    fn verify_saved_ai_accepts_legacy_f64_truncated_evidence_for_same_ms_window() {
        let root = tempfile::tempdir().unwrap();
        let toolchain = json!({"toolchain_id":"local","execution_revision":format!("rust-sha256:{}", "a".repeat(64)),
            "execution_mode":"resident_process","entrypoint":"tool.exe",
            "package_dir":root.path(),"params":{},"timeout_seconds":1.0});
        let (source, mut attempt) = native_fixture(root.path(), toolchain.clone());
        let audio = &mut attempt.audio;
        audio.frame_count = 424_800;
        let mut envelope: Value = serde_json::from_str(source.config_json()).unwrap();
        envelope["analysis"]["window_start_seconds"] = json!(0.1);
        envelope["analysis"]["window_end_seconds"] = json!(0.1 + 8.7);
        let digest = [1; 32];
        let mut review = json!({
            "status":"success","threshold":0.5,"decision_threshold_source":"default",
            "passed":true,"ai_label":"OK","channel_index":2,
            "toolchain_id":"local","execution_revision":toolchain["execution_revision"],
            "deployment_sha256":"b".repeat(64),
            "evidence":{"schema":"develop-ai-execution/v1","run_id":RUN,"audio_id":AUDIO,
                "attempt_id":ATTEMPT,"save_job_id":SAVE,"source_identity":audio.source_identity,
                "content_revision":audio.content_revision,"sample_rate_hz":48_000,
                "channel_order":[7,2],"pcm16_sha256":hex_digest(&digest)}
        });
        let mut verify = |audio: &RegisteredAudio, envelope: &Value, start, end| {
            review["evidence"]["window_start_frame"] = json!(start);
            review["evidence"]["window_end_frame_exclusive"] = json!(end);
            let saved: SavedAiReview = serde_json::from_value(review.clone()).unwrap();
            verify_saved_ai(Some(&saved), audio, ATTEMPT, envelope, Some(&digest))
        };
        for (start, end) in [(4800, 422_399), (4800, 422_400)] {
            let verdict = verify(audio, &envelope, start, end)
                .unwrap_or_else(|err| panic!("rejected saved frame range {start}..{end}: {err}"))
                .unwrap();
            assert!(verdict.passed);
            assert_eq!(verdict.channel_index, Some(2));
        }
        for (start, end) in [(4800, 422_398), (4799, 422_400)] {
            assert!(verify(audio, &envelope, start, end).is_err());
        }

        // This truncation never satisfied the old duration-to-frames check.
        audio.frame_count = 432_000;
        envelope["analysis"]["window_end_seconds"] = json!(0.1 + 8.85);
        assert!(verify(audio, &envelope, 4800, 429_599).is_err());
    }

    #[test]
    fn verify_saved_ai_falls_back_when_the_corrected_native_window_fails_v1() {
        let root = tempfile::tempdir().unwrap();
        let toolchain = json!({"toolchain_id":"local","execution_revision":format!("rust-sha256:{}", "a".repeat(64)),
            "execution_mode":"resident_process","entrypoint":"tool.exe",
            "package_dir":root.path(),"params":{},"timeout_seconds":1.0});
        let (source, mut attempt) = native_fixture(root.path(), toolchain.clone());
        let audio = &mut attempt.audio;
        audio.sample_rate_hz = 44_100;
        audio.frame_count = 383_670;
        let mut envelope: Value = serde_json::from_str(source.config_json()).unwrap();
        envelope["config"]["input_device_samplerate"] = json!(44_100);
        envelope["analysis"]["window_start_seconds"] = json!(0.001);
        envelope["analysis"]["window_end_seconds"] = json!(0.001 + 8.699);
        let frames = registered_window(audio, &envelope).unwrap();
        assert_eq!(frames, 44..383_670);
        assert_eq!(
            Specimen::new(audio, &envelope, frames).err().unwrap().0,
            "ANALYSIS_AI_WINDOW"
        );

        let digest = [1; 32];
        let mut review: SavedAiReview = serde_json::from_value(json!({
            "status":"success","threshold":0.5,"decision_threshold_source":"default",
            "passed":true,"ai_label":"OK","channel_index":2,
            "toolchain_id":"local","execution_revision":toolchain["execution_revision"],
            "deployment_sha256":"b".repeat(64),
            "evidence":{"schema":"develop-ai-execution/v1","run_id":RUN,"audio_id":AUDIO,
                "attempt_id":ATTEMPT,"save_job_id":SAVE,"source_identity":audio.source_identity,
                "content_revision":audio.content_revision,"sample_rate_hz":44_100,
                "channel_order":[7,2],"pcm16_sha256":hex_digest(&digest),
                "window_start_frame":44,"window_end_frame_exclusive":383_669}
        }))
        .unwrap();
        let verify = |review: &SavedAiReview| {
            verify_saved_ai(Some(review), audio, ATTEMPT, &envelope, Some(&digest))
        };
        let verdict = verify(&review).unwrap().unwrap();
        assert!(verdict.passed);
        assert_eq!(verdict.channel_index, Some(2));
        for (start, end) in [(44, 383_670), (44, 383_668), (43, 383_669)] {
            let evidence = review.evidence.as_mut().unwrap();
            evidence.window_start_frame = start;
            evidence.window_end_frame_exclusive = end;
            assert!(verify(&review).is_err());
        }
    }

    #[test]
    fn verdict_precedence_and_scope_follow_develop_without_fabricating_a_result() {
        let root = tempfile::tempdir().unwrap();
        let (source, attempt) = native_fixture(root.path(), Value::Null);
        let envelope: Value = serde_json::from_str(source.config_json()).unwrap();
        let specimen = Specimen::new(&attempt.audio, &envelope, 240..720).unwrap();
        let recipe = Recipe {
            toolchain_id: "local".into(),
            execution_revision: "fixture".into(),
            execution_mode: ExecutionMode::Resident,
            entrypoint: String::new(),
            package_dir: PathBuf::new(),
            params: json!({}),
            timeout_seconds: 1.0,
        };
        let mut response = json!({"protocol_version":1,"request_id":ATTEMPT,"ai_result":{
            "ai_label":"OK","score":0.25,"summary":"reading","extra":{"decision_threshold":0.7,"channel_index":1}
        }});
        let parse = |response: &Value, threshold| {
            parse_response(
                response,
                &attempt,
                &recipe,
                &specimen,
                AiExecutionEvidence::new(&attempt, &specimen, &[1; 32]),
                threshold,
                "digest".into(),
                root.path(),
            )
        };
        let old = parse(&response, None).unwrap();
        assert_eq!(old.decision, Some(AiDecision::Pass));
        assert_eq!(old.channel_index, Some(2));
        assert_eq!(old.threshold_source, Some(ThresholdSource::ResponseExtra));
        assert!(old.matches_attempt(&attempt));
        let adjusted = parse(&response, Some(0.5)).unwrap();
        assert_eq!(adjusted.decision, Some(AiDecision::Fail));
        assert_eq!(adjusted.label.as_deref(), Some("FAIL"));
        response["ai_result"]["score"] = Value::Null;
        assert!(parse(&response, Some(0.5)).unwrap().decision.is_none());
        response["ai_result"]["extra"]["channel_index"] = json!(3);
        assert_eq!(
            parse(&response, None).unwrap_err().0,
            "ANALYSIS_AI_PROTOCOL"
        );
        response["ai_result"]["extra"]["channel_index"] = json!(1);
        response["test_run_id"] = json!("different run");
        assert_eq!(
            parse(&response, None).unwrap_err().0,
            "ANALYSIS_AI_PROTOCOL"
        );
    }

    #[test]
    fn projection_requires_original_attempt_and_all_configured_outcomes() {
        use crate::develop_analysis_result::{project, project_with_ai, verify_published_ai};
        use jingchen_backend::record_analysis::{CheckStatus, JudgmentMetric};

        for (limit, label, expected_limit, expected) in [
            (None, "OK", true, "PASS"),
            (Some(20.0), "NG", true, "FAIL"),
            (Some(180.0), "OK", false, "FAIL"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let toolchain = json!({"toolchain_id":"local","execution_revision":format!("rust-sha256:{}", "a".repeat(64)),
                "execution_mode":"resident_process","entrypoint":"tool.exe",
                "package_dir":root.path(),"params":{},"timeout_seconds":1.0});
            let (mut source, attempt) = native_fixture_with_limit(root.path(), toolchain, limit);
            let envelope: Value = serde_json::from_str(source.config_json()).unwrap();
            let (_, recipe) = frozen_recipe(&envelope).unwrap();
            let frozen = FrozenDevelopAnalysis::decode(
                source.pcm_facts(),
                source.config_json(),
                source.calibration_json(),
            )
            .unwrap();
            let specimen = Specimen::new(&attempt.audio, &envelope, frozen.frame_range()).unwrap();
            let digest = source.verified_pcm_digest(&|| false).unwrap().sha256;
            let mut analysis = source
                .with_verified_pcm(&|| false, |reader| {
                    frozen.analyze_verified_pcm(reader, || false)
                })
                .unwrap()
                .unwrap();
            let response = |label: Option<&str>| {
                parse_response(
                    &json!({"protocol_version":1,"request_id":ATTEMPT,"ai_result":{
                        "ai_label":label,"extra":{"channel_index":1}
                    }}),
                    &attempt,
                    &recipe,
                    &specimen,
                    AiExecutionEvidence::new(&attempt, &specimen, &digest),
                    None,
                    "b".repeat(64),
                    root.path(),
                )
                .unwrap()
            };
            assert!(project(&analysis, 32, &envelope, 0.02).unwrap().is_none());
            assert!(project_with_ai(&analysis, &attempt, &envelope, 0.02, None)
                .unwrap()
                .is_none());
            assert!(
                project_with_ai(&analysis, &attempt, &envelope, 0.02, Some(&response(None)))
                    .unwrap()
                    .is_none()
            );
            let ai = response(Some(label));
            let mut wrong_attempt = attempt.clone();
            wrong_attempt.attempt_id = RUN.into();
            assert!(
                project_with_ai(&analysis, &wrong_attempt, &envelope, 0.02, Some(&ai)).is_err()
            );
            if limit.is_some() {
                let acoustic = analysis
                    .judgment
                    .checks
                    .iter()
                    .position(|check| check.metric != JudgmentMetric::Ai)
                    .unwrap();
                let previous = std::mem::replace(
                    &mut analysis.judgment.checks[acoustic].status,
                    CheckStatus::Unavailable,
                );
                assert!(
                    project_with_ai(&analysis, &attempt, &envelope, 0.02, Some(&ai))
                        .unwrap()
                        .is_none()
                );
                analysis.judgment.checks[acoustic].status = previous;
            }
            let projected = project_with_ai(&analysis, &attempt, &envelope, 0.02, Some(&ai))
                .unwrap()
                .unwrap();
            assert_eq!(projected.judgment, expected);
            assert_eq!(projected.result["limit_pass"], expected_limit);
            assert_eq!(projected.result["ai_pass"], label == "OK");
            assert!(projected.result["ai_score"].is_null());
            verify_published_ai(&projected.result, &attempt, projected.judgment).unwrap();
            let mut old_resident = projected.result.clone();
            old_resident["review"]["ai_result"]
                .as_object_mut()
                .unwrap()
                .remove("execution_mode");
            verify_published_ai(&old_resident, &attempt, projected.judgment).unwrap();
            assert!(
                verify_published_ai(&projected.result, &wrong_attempt, projected.judgment).is_err()
            );
            let mut altered = projected.result.clone();
            altered["review"]["ai_result"]["evidence"]["window_start_frame"] = json!(239);
            assert!(verify_published_ai(&altered, &attempt, projected.judgment).is_err());
            let mut altered = projected.result.clone();
            altered["review"]["ai_result"]["execution_revision"] = json!("wrong-revision");
            assert!(verify_published_ai(&altered, &attempt, projected.judgment).is_err());
            let mut altered = projected.result.clone();
            altered["judgment_payload"]["ai_pass"] = json!(label != "OK");
            assert!(verify_published_ai(&altered, &attempt, projected.judgment).is_err());
            let saved: SavedAiReview =
                serde_json::from_value(projected.result["review"]["ai_result"].clone()).unwrap();
            assert!(verify_saved_ai(
                Some(&saved),
                &attempt.audio,
                ATTEMPT,
                &envelope,
                Some(&digest)
            )
            .is_ok());
            assert!(verify_saved_ai(
                Some(&saved),
                &attempt.audio,
                ATTEMPT,
                &envelope,
                Some(&[0; 32])
            )
            .is_err());
        }
    }

    #[test]
    fn resident_stress_fixture_checks_sealed_payloads_for_both_capture_encodings() {
        for float in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let package = root.path().join("program");
            fs::create_dir(&package).unwrap();
            fs::write(package.join("mock.py"), include_bytes!("../../desktop/tests/fixtures/develop-s7-stress-ai.py")).unwrap();
            let (config_db, recipe) = register_mock(root.path(), &package, ExecutionMode::Resident, "{}", 4000);
            let (mut source, attempt) = native_fixture_with_format(root.path(), recipe, None, 32, float, "PLC-A-01");
            let digest = source.verified_pcm_digest(&|| false).unwrap().sha256;
            let ai_runs = root.path().join("ai_runs");
            let worker = DevelopAiRunner::default();
            let result = worker.execute(&config_db, &ai_runs, &mut source, &attempt, Duration::from_secs(10), || false).unwrap();
            assert!(worker.shutdown());
            assert!(result.matches_attempt(&attempt));
            let choice: Value = serde_json::from_slice(&fs::read(ai_runs.join(ATTEMPT).join("artifacts").join("choice.json")).unwrap()).unwrap();
            assert_eq!(choice["pcm16_sha256"], hex_digest(&digest));
            assert_eq!(choice["frames"], 960);
            assert_eq!(choice["window_start_frame"], 240);
            assert_eq!(choice["window_end_frame_exclusive"], 720);
        }
    }

    #[test]
    #[ignore = "requires explicit local interpreter path in JINGCHEN_AI_TEST_PYTHON"]
    fn resident_mock_reads_only_the_disposable_verified_pcm_fixture() {
        let root = tempfile::tempdir().unwrap();
        let package = root.path().join("program");
        fs::create_dir(&package).unwrap();
        fs::write(package.join("mock.py"), r#"
import hashlib, json, pathlib, sys, time, wave
for line in sys.stdin:
    message = json.loads(line)
    assert message['message_type'] == 'analyze'
    request = message['request']
    assert message['request_id'] == request['request_id']
    assert request['context']['workorder'] == {'sn': 'synthetic'}
    assert request['window_info'] == {'final_window_offset_ms': 5, 'final_window_duration_ms': 10}
    segment = request['segments'][0]
    assert segment['channels'] == [0, 1]
    assert segment['source_channels'] == [7, 2]
    assert segment['channel_map'] == [{'logical_channel': 0, 'source_channel': 7}, {'logical_channel': 1, 'source_channel': 2}]
    with wave.open(segment['audio_path'], 'rb') as recording:
        assert (recording.getframerate(), recording.getnchannels(), recording.getnframes()) == (48000, 2, 960)
        pcm = recording.readframes(960)
    assert hashlib.sha256(pcm).hexdigest() == segment['metadata']['pcm16_sha256']
    assert segment['metadata']['window_start_frame'] == 240
    assert segment['metadata']['window_end_frame_exclusive'] == 720
    for pinned in (segment['audio_path'], __file__):
        try:
            with open(pinned, 'r+b'):
                pass
        except PermissionError:
            pass
        else:
            raise AssertionError('expected an active read-only pin')
    if request['request_id'].endswith(('abc0', 'abc1')):
        pathlib.Path(message['artifacts_dir'], 'waiting').touch()
        time.sleep(10)
    result = {'protocol_version': 1, 'request_id': request['request_id'],
              'test_run_id': request['test_run_id'], 'audio_id': segment['segment_id'],
              'ai_result': {'ai_label':'NG','score':0.9,'extra':{'channel_index':1}}}
    print(json.dumps({'message_type':'result','request_id':request['request_id'],'response':result}), flush=True)
"#).unwrap();
        let (config_db, recipe) = register_mock(
            root.path(),
            &package,
            ExecutionMode::Resident,
            r#"{"decision_threshold":0.8}"#,
            4000,
        );
        let (mut source, attempt) = native_fixture(root.path(), recipe);
        let envelope: Value = serde_json::from_str(source.config_json()).unwrap();
        preflight(&config_db, &envelope, &|| false).unwrap();
        assert!(!root.path().join("ai_runs").exists());
        let mut old_recipe = envelope.clone();
        old_recipe["analysis"]["toolchain"]["execution_revision"] =
            json!(format!("sha256:{}", "a".repeat(64)));
        assert_eq!(
            preflight(&config_db, &old_recipe, &|| false).unwrap_err().0,
            "ANALYSIS_AI_REVISION"
        );
        let worker = DevelopAiRunner::default();
        let result = worker
            .execute(
                &config_db,
                &root.path().join("ai_runs"),
                &mut source,
                &attempt,
                Duration::from_secs(10),
                || false,
            )
            .unwrap();
        assert!(worker.shutdown());
        assert!(result.matches_attempt(&attempt));
        assert_eq!(result.decision, Some(AiDecision::Pass));
        assert_eq!(result.channel_index, Some(2));
        assert_eq!(result.deployment_sha256.len(), 64);
        assert_eq!(result.result_payload()["ai_label"], "PASS");
        let saved: SavedAiReview = serde_json::from_value(result.result_payload()).unwrap();
        let digest = source.verified_pcm_digest(&|| false).unwrap().sha256;
        let verified = verify_saved_ai(
            Some(&saved),
            &attempt.audio,
            ATTEMPT,
            &envelope,
            Some(&digest),
        )
        .unwrap()
        .unwrap();
        assert_eq!(verified.score, Some(0.9));
        let evidence = root
            .path()
            .join("ai_runs")
            .join(ATTEMPT)
            .join("response.json");
        let persisted: Value =
            serde_json::from_str(&fs::read_to_string(evidence).unwrap()).unwrap();
        assert_eq!(persisted["ai_result"]["ai_label"], "NG");

        for (id, cancel, expected) in [
            (
                "32b1c3d4-4a1e-4050-a7b0-12345678abc0",
                true,
                "ANALYSIS_AI_CANCELED",
            ),
            (
                "32b1c3d4-4a1e-4050-a7b0-12345678abc1",
                false,
                "ANALYSIS_AI_TIMEOUT",
            ),
        ] {
            let pending = InitialAttempt {
                attempt_id: id.into(),
                ..attempt.clone()
            };
            let runs_root = root.path().join("ai_runs");
            let marker = runs_root.join(id).join("artifacts").join("waiting");
            let error = worker
                .execute(
                    &config_db,
                    &runs_root,
                    &mut source,
                    &pending,
                    Duration::from_secs(7),
                    || cancel && marker.is_file(),
                )
                .unwrap_err();
            assert!(marker.is_file(), "{error:?}");
            assert_eq!(error.0, expected);
            assert!(worker.shutdown());
        }
    }

    #[test]
    fn oneshot_keeps_legacy_decision_precedence_and_validates_v1_fields() {
        let root = tempfile::tempdir().unwrap();
        let (source, attempt) = native_fixture(root.path(), Value::Null);
        let envelope: Value = serde_json::from_str(source.config_json()).unwrap();
        let specimen = Specimen::new(&attempt.audio, &envelope, 240..720).unwrap();
        let recipe = Recipe {
            toolchain_id: "local".into(),
            execution_revision: "fixture".into(),
            execution_mode: ExecutionMode::Oneshot,
            entrypoint: String::new(),
            package_dir: PathBuf::new(),
            params: json!({}),
            timeout_seconds: 1.0,
        };
        let parse = |result, threshold| {
            parse_response(
                &json!({"protocol_version":1,"request_id":ATTEMPT,"ai_result":result}),
                &attempt,
                &recipe,
                &specimen,
                AiExecutionEvidence::new(&attempt, &specimen, &[1; 32]),
                threshold,
                "digest".into(),
                root.path(),
            )
        };
        for (result, configured, expected) in [
            (
                json!({"ai_label":"PASS","score":0.2}),
                None,
                Some(AiDecision::Fail),
            ),
            (
                json!({"ai_label":"合格","score":0.2}),
                None,
                Some(AiDecision::Pass),
            ),
            (
                json!({"ai_label":"合格","score":0.2}),
                Some(0.5),
                Some(AiDecision::Fail),
            ),
            (json!({"ai_label":"PASS"}), None, Some(AiDecision::Pass)),
            (json!({"ai_label":"PASS"}), Some(0.5), None),
            (json!({"ai_label":"OK"}), None, None),
        ] {
            assert_eq!(parse(result, configured).unwrap().decision, expected);
        }
        for malformed in [
            json!({"score":0.9}),
            json!({"ai_label":"PASS","score":null}),
            json!({"ai_label":"PASS","artifacts":[{"relative_path":"../escape"}]}),
        ] {
            assert_eq!(
                parse(malformed, None).unwrap_err().0,
                "ANALYSIS_AI_PROTOCOL"
            );
        }
    }

    #[test]
    #[ignore = "requires explicit local interpreter path in JINGCHEN_AI_TEST_PYTHON"]
    fn oneshot_mock_uses_v1_files_and_seals_the_mode_in_business_evidence() {
        use crate::develop_analysis_result::{project_with_ai, verify_published_ai};

        let root = tempfile::tempdir().unwrap();
        let package = root.path().join("program");
        fs::create_dir(&package).unwrap();
        fs::write(package.join("mock.py"), r#"
import argparse, hashlib, json, pathlib, sys, time, wave
parser = argparse.ArgumentParser()
for name in ('--request', '--response', '--artifacts-dir'):
    parser.add_argument(name, type=pathlib.Path, required=True)
paths = parser.parse_args()
assert all(leaf.is_absolute() for leaf in (paths.request, paths.response, paths.artifacts_dir))
assert not paths.response.exists()
request = json.loads(paths.request.read_text(encoding='utf-8'))
assert request['protocol_version'] == 1 and request['toolchain_id'] == 'local-mock'
assert request['context']['config_id'] == 32 and request['context']['workorder']['sn'] == 'synthetic'
assert request['window_info'] == {
    'window_overridden': False, 'default_window_offset_ms': 5, 'default_window_duration_ms': 10,
    'final_window_offset_ms': 5, 'final_window_duration_ms': 10}
segment = request['segments'][0]
assert segment['channels'] == [0, 1] and segment['source_channels'] == [7, 2]
assert segment['channel_map'] == [{'logical_channel': 0, 'source_channel': 7}, {'logical_channel': 1, 'source_channel': 2}]
with wave.open(segment['audio_path'], 'rb') as wav:
    assert (wav.getframerate(), wav.getnchannels(), wav.getnframes()) == (48000, 2, 960)
    pcm = wav.readframes(960)
assert segment['metadata'] == {
    'window_start_frame': 240, 'window_end_frame_exclusive': 720,
    'pcm16_sha256': hashlib.sha256(pcm).hexdigest()}
for pinned in (segment['audio_path'], __file__):
    try:
        with open(pinned, 'r+b'):
            pass
    except PermissionError:
        pass
    else:
        raise AssertionError('expected an active read-only pin')
(paths.artifacts_dir / 'checked.txt').write_text('isolated', encoding='utf-8')
suffix = request['request_id'][-4:]
if suffix in ('abc0', 'abc1'):
    (paths.artifacts_dir / 'waiting').touch()
    time.sleep(10)
result = {'protocol_version': 1, 'request_id': request['request_id'],
          'test_run_id': request['test_run_id'], 'audio_id': segment['segment_id'],
          'ai_result': {'ai_label':'PASS','score':0.25,'extra':{'channel_index':1},
                        'artifacts':[{'relative_path':'checked.txt'}]}}
if suffix == 'abc3':
    result['request_id'] = 'inconsistent'
paths.response.write_text(json.dumps(result), encoding='utf-8')
sys.exit(5 if suffix == 'abc2' else 0)
"#).unwrap();
        let (config_db, recipe) =
            register_mock(root.path(), &package, ExecutionMode::Oneshot, "{}", 2500);
        let (mut source, attempt) = native_fixture(root.path(), recipe);
        let envelope: Value = serde_json::from_str(source.config_json()).unwrap();
        let runs_root = root.path().join("ai_runs");
        preflight(&config_db, &envelope, &|| false).unwrap();
        assert!(!runs_root.exists());
        let worker = DevelopAiRunner::default();
        let result = worker
            .execute(
                &config_db,
                &runs_root,
                &mut source,
                &attempt,
                Duration::from_secs(8),
                || false,
            )
            .unwrap();
        assert!(worker.shutdown());
        assert_eq!(result.decision, Some(AiDecision::Fail));
        assert_eq!(result.channel_index, Some(2));
        let work = runs_root.join(&attempt.attempt_id);
        let transport: Value =
            serde_json::from_slice(&fs::read(work.join("transport.json")).unwrap()).unwrap();
        assert_eq!(transport["exit_code"], 0);
        assert_eq!(transport["execution_mode"], "oneshot_process");
        let raw: Value =
            serde_json::from_slice(&fs::read(work.join("response.json")).unwrap()).unwrap();
        assert_eq!(raw["ai_result"]["ai_label"], "PASS");

        let frozen = FrozenDevelopAnalysis::decode(
            source.pcm_facts(),
            source.config_json(),
            source.calibration_json(),
        )
        .unwrap();
        let decoded = source
            .with_verified_pcm(&|| false, |reader| {
                frozen.analyze_verified_pcm(reader, || false)
            })
            .unwrap()
            .unwrap();
        let projected = project_with_ai(&decoded, &attempt, &envelope, 0.02, Some(&result))
            .unwrap()
            .unwrap();
        assert_eq!(projected.judgment, "FAIL");
        assert_eq!(projected.result["ai_score"], 0.25);
        assert_eq!(
            projected.result["review"]["ai_result"]["execution_mode"],
            "oneshot_process"
        );
        verify_published_ai(&projected.result, &attempt, projected.judgment).unwrap();
        for mode in [None, Some("resident_process")] {
            let mut changed = projected.result.clone();
            let report = changed["review"]["ai_result"].as_object_mut().unwrap();
            if let Some(mode) = mode {
                report.insert("execution_mode".into(), json!(mode));
            } else {
                report.remove("execution_mode");
            }
            assert!(verify_published_ai(&changed, &attempt, projected.judgment).is_err());
        }

        for (suffix, expected) in [
            ("abc0", "ANALYSIS_AI_CANCELED"),
            ("abc1", "ANALYSIS_AI_TIMEOUT"),
            ("abc2", "ANALYSIS_AI_PROCESS"),
            ("abc3", "ANALYSIS_AI_PROTOCOL"),
        ] {
            let pending = InitialAttempt {
                attempt_id: format!("32b1c3d4-4a1e-4050-a7b0-12345678{suffix}"),
                ..attempt.clone()
            };
            let marker = runs_root
                .join(&pending.attempt_id)
                .join("artifacts")
                .join("waiting");
            let error = worker
                .execute(
                    &config_db,
                    &runs_root,
                    &mut source,
                    &pending,
                    Duration::from_secs(8),
                    || suffix == "abc0" && marker.is_file(),
                )
                .unwrap_err();
            assert_eq!(error.0, expected, "{error:?}");
            if matches!(suffix, "abc0" | "abc1") {
                assert!(marker.is_file());
            }
            assert!(worker.shutdown());
        }
    }

    fn resolve_test_python() -> PathBuf {
        if let Some(explicit) = std::env::var_os("JINGCHEN_AI_TEST_PYTHON") {
            let path = PathBuf::from(explicit);
            if path.is_file() {
                return path;
            }
        }
        let dirs = std::env::var_os("PATH").unwrap_or_default();
        for dir in std::env::split_paths(&dirs) {
            for name in ["python.exe", "python3", "python"] {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
        panic!("Python interpreter required for develop_ai_analysis resident test");
    }

    #[test]
    fn concurrent_warm_dual_toolchains_reuse_distinct_pids_and_respect_binding_threshold() {
        let root = tempfile::tempdir().unwrap();
        let pkg_a = root.path().join("prog_a");
        let pkg_b = root.path().join("prog_b");
        fs::create_dir(&pkg_a).unwrap();
        fs::create_dir(&pkg_b).unwrap();
        let script = r#"
import json, os, sys, time
for line in sys.stdin:
    msg = json.loads(line)
    req = msg['request']
    time.sleep(0.05)
    seg = req['segments'][0]
    resp = {
        'protocol_version': 1,
        'request_id': req['request_id'],
        'test_run_id': req['test_run_id'],
        'audio_id': seg['segment_id'],
        'ai_result': {
            'ai_label': 'NG',
            'score': 0.65,
            'extra': {'channel_index': 0, 'pid': os.getpid()},
        },
    }
    sys.stdout.write(json.dumps({
        'message_type': 'result',
        'request_id': req['request_id'],
        'response': resp,
    }) + '\n')
    sys.stdout.flush()
"#;
        fs::write(pkg_a.join("mock_a.py"), script).unwrap();
        fs::write(pkg_b.join("mock_b.py"), script).unwrap();
        let python = resolve_test_python();
        let cmd_a =
            ai_runtime::command_line(&[python.clone().into_os_string(), "-I".into(), "mock_a.py".into()])
                .unwrap();
        let cmd_b =
            ai_runtime::command_line(&[python.into_os_string(), "-I".into(), "mock_b.py".into()])
                .unwrap();
        let entry_a = String::from_utf16(&cmd_a[..cmd_a.len() - 1]).unwrap();
        let entry_b = String::from_utf16(&cmd_b[..cmd_b.len() - 1]).unwrap();

        let config_db = root.path().join("config.db");
        let mut cfg = Connection::open(&config_db).unwrap();
        cfg.execute_batch(
            "CREATE TABLE managed_audio_input_table(hardware_id INTEGER);
            CREATE TABLE test_config_table(config_id INTEGER,config_name TEXT);
            CREATE TABLE channel_config_table(channel_config_id INTEGER,config_id INTEGER,channel_index INTEGER);
            CREATE TABLE test_config_ai_binding_table(binding_id INTEGER,config_id INTEGER,enabled INTEGER,toolchain_id TEXT,timeout_ms INTEGER,params_json TEXT);
            CREATE TABLE users_table(user_name TEXT,access_level TEXT,password TEXT);
            CREATE TABLE ai_toolchain_table(toolchain_id TEXT, enabled INTEGER, entrypoint TEXT, package_dir TEXT,
                execution_mode TEXT, protocol_version INTEGER, default_timeout_ms INTEGER,
                params_json TEXT, version TEXT, updated_time TEXT);
            INSERT INTO test_config_ai_binding_table VALUES(1,1,1,'tool-a',5000,'{\"decision_threshold\":0.75}');
            INSERT INTO test_config_ai_binding_table VALUES(2,2,1,'tool-b',5000,'{\"decision_threshold\":0.60}');",
        )
        .unwrap();
        cfg.execute(
            "INSERT INTO ai_toolchain_table VALUES('tool-a',1,?1,?2,'resident_process',1,5000,'{\"decision_threshold\":0.40}','1','fixture')",
            params![entry_a, pkg_a.to_str().unwrap()],
        )
        .unwrap();
        cfg.execute(
            "INSERT INTO ai_toolchain_table VALUES('tool-b',1,?1,?2,'resident_process',1,5000,'{\"decision_threshold\":0.90}','1','fixture')",
            params![entry_b, pkg_b.to_str().unwrap()],
        )
        .unwrap();
        let tx = cfg.transaction().unwrap();
        let recipe_a =
            freeze_toolchain_for_config(&tx, "tool-a", Some(5000), Some(1)).unwrap();
        let recipe_b =
            freeze_toolchain_for_config(&tx, "tool-b", Some(5000), Some(2)).unwrap();
        tx.commit().unwrap();
        assert_eq!(recipe_a["params"]["decision_threshold"], json!(0.75));
        assert_eq!(recipe_b["params"]["decision_threshold"], json!(0.6));

        let build_fixture = |dir: &Path, cfg_id: i64, recipe: Value| {
            fs::create_dir_all(dir).unwrap();
            native_fixture_with_config(dir, recipe, None, cfg_id)
        };

        let dir_a = root.path().join("run_a");
        let dir_b = root.path().join("run_b");
        let (mut src_a, att_a1) = build_fixture(&dir_a, 1, recipe_a);
        let (mut src_b, att_b1) = build_fixture(&dir_b, 2, recipe_b);
        let runs_a = root.path().join("ai_runs_a");
        let runs_b = root.path().join("ai_runs_b");
        fs::create_dir_all(&runs_a).unwrap();
        fs::create_dir_all(&runs_b).unwrap();

        let runner = DevelopAiRunner::default();
        let mut run_both = |attempt_a: InitialAttempt, attempt_b: InitialAttempt| {
            let (ra, rb) = std::thread::scope(|scope| {
                let h1 = scope.spawn(|| {
                    runner.execute(&config_db, &runs_a, &mut src_a, &attempt_a, Duration::from_secs(10), || false)
                });
                let h2 = scope.spawn(|| {
                    runner.execute(&config_db, &runs_b, &mut src_b, &attempt_b, Duration::from_secs(10), || false)
                });
                (h1.join().unwrap().unwrap(), h2.join().unwrap().unwrap())
            });
            let resp_a: Value = serde_json::from_slice(&fs::read(runs_a.join(&attempt_a.attempt_id).join("response.json")).unwrap()).unwrap();
            let resp_b: Value = serde_json::from_slice(&fs::read(runs_b.join(&attempt_b.attempt_id).join("response.json")).unwrap()).unwrap();
            let pid_a = resp_a["ai_result"]["extra"]["pid"].as_u64().unwrap();
            let pid_b = resp_b["ai_result"]["extra"]["pid"].as_u64().unwrap();
            (ra, rb, pid_a, pid_b)
        };

        let (res_a1, res_b1, pid_a1, pid_b1) = run_both(att_a1.clone(), att_b1.clone());
        assert_eq!(res_a1.decision, Some(AiDecision::Fail));
        assert_eq!(res_b1.decision, Some(AiDecision::Pass));
        assert_ne!(pid_a1, pid_b1);

        let att_a2 = InitialAttempt {
            attempt_id: "32b1c3d4-4a1e-4050-a7b0-123456789aa2".into(),
            ..att_a1
        };
        let att_b2 = InitialAttempt {
            attempt_id: "32b1c3d4-4a1e-4050-a7b0-123456789bb2".into(),
            ..att_b1
        };
        let (res_a2, res_b2, pid_a2, pid_b2) = run_both(att_a2, att_b2);
        assert_eq!(res_a2.decision, Some(AiDecision::Fail));
        assert_eq!(res_b2.decision, Some(AiDecision::Pass));
        assert_eq!(pid_a2, pid_a1, "tool-a resident process should remain warm");
        assert_eq!(pid_b2, pid_b1, "tool-b resident process should remain warm");
        assert!(runner.shutdown());
    }
}
