//! Configuration and frame geometry frozen under a single develop DB snapshot.

use crate::ai_settings::{self, MultiAiConfig, MultiAiStrategy, MAX_MULTI_AI_MODELS};
use crate::current_meter_io::MeterPlan;
use crate::develop_managed_inputs::{self, ManagedInputAsset};
use jingchen_backend::audio::CaptureFilterPolicy;
use jingchen_backend::audio_output::FrozenOutput;
use jingchen_backend::develop_analysis_inputs::{FrozenDevelopAnalysis, RegisteredPcmFacts};
use jingchen_backend::develop_goldens::DevelopGoldens;
use jingchen_backend::wav_calibration_metadata::build_capture_metadata;
use jingchen_backend::wav_store::{checked_riff_size, WavContainer, WavSpec};
use jingchen_backend::{config_read, legacy_config};
use rusqlite::{params, OptionalExtension, Transaction};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::path::Path;

type Result<T> = std::result::Result<T, (&'static str, String)>;
pub(crate) const AI_UNAVAILABLE_REVISION: &str = "ai-unavailable";
pub(crate) const GOLDEN_REFERENCES: &str = "golden_references";
const MAX_TOOLCHAIN_TEXT_BYTES: usize = 4096;

pub(crate) fn capture_source_identity(
    hardware_id: u64,
    binding_revision: u64,
    run_id: &str,
) -> String {
    format!("cpal:{hardware_id}:{binding_revision}:{run_id}")
}

#[derive(Clone)]
pub(crate) struct CapturePlan {
    pub(crate) config_id: i64,
    pub(crate) filter_policy: CaptureFilterPolicy,
    pub(crate) hardware: ManagedInputAsset,
    pub(crate) physical_columns: Vec<u16>,
    pub(crate) spec: WavSpec,
    pub(crate) config_snapshot: Value,
    pub(crate) calibration_snapshot: Value,
    pub(crate) frozen_output: Option<FrozenOutput>,
    pub(crate) current_meter: std::result::Result<Option<MeterPlan>, String>,
}

impl CapturePlan {
    pub(crate) fn calibration_trailer(&self) -> Result<Vec<u8>> {
        build_capture_metadata(&self.physical_columns, &self.calibration_snapshot)
            .map_err(|error| ("CAPTURE_STORE_WAV", error))?
            .encode_info_list_chunk()
            .map_err(|error| ("CAPTURE_STORE_WAV", error.to_string()))
    }

    pub(crate) fn requests_goldens(&self) -> Result<bool> {
        jingchen_backend::develop_goldens::has_requested_goldens(
            &self.config_snapshot["config"],
            &self.physical_columns,
        )
        .map_err(golden_error)
    }

    pub(crate) fn requires_goldens(&self) -> Result<bool> {
        jingchen_backend::develop_goldens::has_required_goldens(
            &self.config_snapshot["config"],
            &self.physical_columns,
        )
        .map_err(golden_error)
    }

    pub(crate) fn freeze_goldens(
        &self,
        data: &Path,
        audio_scope: &str,
        canceled: &impl Fn() -> bool,
    ) -> Result<DevelopGoldens> {
        let facts = RegisteredPcmFacts {
            audio_id: audio_scope,
            config_id: self.config_id,
            hardware_id: self.hardware.hardware_id,
            sample_rate: self.spec.sample_rate,
            channel_count: self.spec.channels,
            frame_count: self.spec.expected_frames,
        };
        FrozenDevelopAnalysis::decode(
            facts,
            &self.config_snapshot.to_string(),
            &self.calibration_snapshot.to_string(),
        )
        .and_then(|analysis| analysis.freeze_goldens(&data.join("golden_samples"), canceled))
        .map_err(golden_error)
    }

    pub(crate) fn read(tx: &Transaction<'_>, config_id: i64, workorder: &Value) -> Result<Self> {
        let (raw, optional_meter) = config_read::get_develop_capture_config_in_transaction(tx, config_id)
            .map_err(|message| ("CONFIG_ERROR", message))?;
        let hardware_id = tx
            .query_row(
                "SELECT input_hardware_device_id FROM main.test_config_table WHERE config_id=?1",
                params![config_id],
                |row| row.get::<_, Option<i64>>(0),
            )
            .map_err(|error| ("CONFIG_ERROR", error.to_string()))?
            .filter(|id| *id > 0)
            .ok_or_else(missing_hardware)?;
        let hardware = develop_managed_inputs::read_by_hardware_id(tx, hardware_id)?
            .ok_or_else(missing_hardware)?;
        let frozen_output = crate::config_output::frozen_in_transaction(tx, config_id);
        let mut plan = Self::freeze_with(
            raw,
            config_id,
            hardware,
            workorder,
            read_capture_ai(tx, config_id),
            frozen_output,
        )?;
        plan.current_meter = optional_meter.and_then(|mut meter| {
            let loaded = MeterPlan::load(tx, &meter)?;
            if let Some(settings) = meter.get_mut("current_meter") {
                plan.config_snapshot["config"]["current_meter"] = settings.take();
            }
            Ok(loaded)
        });
        Ok(plan)
    }

    #[cfg(test)]
    fn freeze(
        raw: Value,
        config_id: i64,
        hardware: ManagedInputAsset,
        workorder: &Value,
        ai: Option<CaptureAi>,
    ) -> Result<Self> {
        Self::freeze_with(raw, config_id, hardware, workorder, ai, None)
    }

    fn freeze_with(
        raw: Value,
        config_id: i64,
        hardware: ManagedInputAsset,
        workorder: &Value,
        ai: Option<CaptureAi>,
        frozen_output: Option<FrozenOutput>,
    ) -> Result<Self> {
        if hardware.calibration.version != crate::develop_managed_inputs::CALIBRATION_VERSION {
            return Err(("MANAGED_INPUT_MIGRATION_REQUIRED", "受管输入校准版本尚未升级，请重新加载设备配置".into()));
        }
        let row = &raw["config"];
        let endpoint = &hardware.descriptor;
        let columns = capture_columns(row, endpoint.input_channels).map_err(invalid)?;
        let mut calibration_order = columns.clone();
        calibration_order.sort_unstable();
        hardware.freeze_referenced_channels(
            hardware.hardware_revision,
            hardware.calibration_revision,
            &calibration_order,
        )?;
        let rate = endpoint.sample_rate_hz;
        if rate < 1.0
            || rate > f64::from(u32::MAX)
            || rate.fract() != 0.0
            || row["input_device_samplerate"].as_f64() != Some(rate)
        {
            return Err(invalid("配置采样率必须与受管输入的整数采样率一致"));
        }
        let mut config =
            legacy_config::normalize_config(&raw, Some(usize::from(endpoint.input_channels)))
                .map_err(invalid)?;
        if config["config_id"].as_i64() != Some(config_id)
            || config["input_hardware_device_id"].as_u64() != Some(hardware.hardware_id)
        {
            return Err(invalid("配置与受管输入身份不一致"));
        }
        jingchen_backend::config_read::materialize_steady_segments(&mut config).map_err(invalid)?;
        freeze_channel_order(&mut config, &columns)?;
        let start = config["analysis_window_offset_ms"]
            .as_u64()
            .ok_or_else(|| invalid("分析窗口偏移无效"))? as f64
            / 1000.0;
        let duration = positive_number(&config["analysis_duration"], "分析时间无效")?;
        let end = start + duration;
        let record_duration = positive_number(&config["record_duration"], "录音时间无效")?;
        let frames = (record_duration.max(end) * rate).ceil();
        if end <= start || !(1.0..(u64::MAX as f64)).contains(&frames) {
            return Err(invalid("录音目标帧数超出范围"));
        }
        let spec = WavSpec {
            sample_rate: rate as u32,
            channels: columns.len() as u16,
            expected_frames: frames as u64,
        };
        let capacity = || invalid("录音目标超出了当前 develop 分析可读取的 RIFF 文件容量");
        if spec.container().map_err(invalid)? != WavContainer::Riff {
            return Err(capacity());
        }
        let filter_policy = CaptureFilterPolicy::try_from_config(&config).map_err(invalid)?;
        let mut config_snapshot = json!({
            "schema": "analysis-input/v1",
            "config": config,
            "workorder": freeze_workorder(workorder)?,
            "channel_mapping": {"schema": "audio-channel-map/v1", "channel_order": columns},
            "analysis": {
                "window_start_seconds": start,
                "window_end_seconds": end,
                "algorithm_revision": "legacy-judgment/v1",
                "execution_timeout_seconds": (duration * 2.0).max(30.0),
                "queue_timeout_seconds": null,
                "toolchain": null,
            },
        });
        if let Some(ai) = ai {
            ai.apply(&mut config_snapshot);
        }
        // Use the develop calibration tuple format. It identifies the physical
        // input rather than numbering the selected WAV output columns.
        let channels = hardware
            .calibration
            .channels
            .iter()
            .map(|channel| {
                (
                    channel.channel_index,
                    channel.trusted,
                    channel.channel_calibration_revision,
                    channel.correction_db,
                )
            })
            .collect::<Vec<_>>();
        let mut calibration_snapshot = json!({
            "hardware_id": hardware.hardware_id,
            "calibration_revision": hardware.calibration_revision,
            "calibration_version": hardware.calibration.version,
            "channels": channels,
        });
        let channel_standard_spls: Vec<_> = hardware
            .calibration
            .channels
            .iter()
            .filter(|channel| channel.trusted)
            .filter_map(|channel| channel.standard_spl.map(|spl| (channel.channel_index, spl)))
            .collect();
        if !channel_standard_spls.is_empty() {
            calibration_snapshot["channel_standard_spls"] = json!(channel_standard_spls);
        }
        let plan = Self {
            config_id,
            hardware,
            physical_columns: columns,
            spec,
            config_snapshot,
            filter_policy,
            calibration_snapshot,
            frozen_output,
            current_meter: Ok(None),
        };
        let payload_bytes = spec.expected_frames * u64::from(spec.channels) * 4;
        checked_riff_size(spec.header_len().map_err(invalid)?, payload_bytes, plan.calibration_trailer()?.len() as u64)
            .map_err(|_| capacity())?;
        Ok(plan)
    }
}

/// Validate the persisted row before legacy normalization can infer a selection.
pub(crate) fn capture_columns(
    config: &Value,
    input_channels: u16,
) -> std::result::Result<Vec<u16>, &'static str> {
    let selected = legacy_config::parse_raw_selected_channels(config.get("selected_channels"))?
        .filter(|selected| !selected.is_empty())
        .ok_or("请选择 1 至 6 个不重复的输入通道")?;
    let roles = legacy_config::parse_config_channel_roles(config)?;
    legacy_config::validate_channel_roles(
        &selected,
        &roles.vibration_channels,
        roles.primary_vibration,
        Some(input_channels),
    )?;
    Ok(selected)
}

fn golden_error(error: impl std::fmt::Display) -> (&'static str, String) {
    ("ANALYSIS_GOLDEN_UNAVAILABLE", error.to_string())
}

pub(crate) enum GoldenReferenceTiming {
    BeforeArming,
    AfterAdmission,
}

pub(crate) fn frozen_golden_references(
    goldens: &DevelopGoldens,
    timing: GoldenReferenceTiming,
) -> Value {
    let observed = match timing {
        GoldenReferenceTiming::BeforeArming => "before_arming",
        GoldenReferenceTiming::AfterAdmission => "after_admission",
    };
    json!({"state":"frozen", "observed":observed, "evidence":goldens.evidence()})
}

pub(crate) fn unavailable_golden_references(detail: &str) -> Value {
    json!({"state":"unavailable", "detail":detail.chars().take(256).collect::<String>()})
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Recipe {
    pub toolchain_id: String,
    pub execution_revision: String,
    pub execution_mode: crate::ai_runtime::ExecutionMode,
    pub entrypoint: String,
    pub package_dir: std::path::PathBuf,
    pub params: Value,
    pub timeout_seconds: f64,
}

impl Recipe {
    pub(crate) fn timeout(&self) -> Result<std::time::Duration> {
        let millis = (self.timeout_seconds * 1000.0).round() as u64;
        if !(1..=i32::MAX as u64).contains(&millis)
            || millis as f64 / 1000.0 != self.timeout_seconds
        {
            return Err(("ANALYSIS_AI_CONFIG", "冻结 AI 超时无效".into()));
        }
        Ok(std::time::Duration::from_millis(millis))
    }

    pub(crate) fn valid_revision(&self) -> bool {
        self.execution_revision
            .strip_prefix("rust-sha256:")
            .is_some_and(|hash| {
                hash.len() == 64
                    && hash
                        .bytes()
                        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            })
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FrozenAiModel {
    pub order: usize,
    pub toolchain_id: String,
    pub display_name: String,
    pub is_deciding: bool,
    pub decision_threshold: Option<f64>,
    pub timeout_ms: Option<i64>,
    pub recipe: Recipe,
}

#[derive(serde::Deserialize, serde::Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct FrozenAiStrategy {
    pub strategy: MultiAiStrategy,
    pub min_pass_count: Option<u32>,
}

/// Shared by capture admission (also built without audio) and the execution/verification boundary.
pub(crate) fn frozen_multi_ai(
    analysis: &Value,
) -> std::result::Result<(Vec<FrozenAiModel>, FrozenAiStrategy), &'static str> {
    use serde::Deserialize;
    const INVALID: &str = "冻结的 AI 模型或策略无效";
    let raw = analysis["ai_models"]
        .as_array()
        .filter(|rows| (1..=MAX_MULTI_AI_MODELS).contains(&rows.len()))
        .ok_or(INVALID)?;
    // Serde also accepts externally tagged unit variants; the snapshot wire format does not.
    if !analysis["ai_strategy"]["strategy"].is_string() {
        return Err(INVALID);
    }
    let strategy = FrozenAiStrategy::deserialize(&analysis["ai_strategy"]).map_err(|_| INVALID)?;
    let mut models = Vec::with_capacity(raw.len());
    let mut ids = std::collections::HashSet::new();
    for (order, row) in raw.iter().enumerate() {
        if !row["recipe"]["execution_mode"].is_string()
            || !row["recipe"]["timeout_seconds"].is_f64()
        {
            return Err(INVALID);
        }
        let model = FrozenAiModel::deserialize(row).map_err(|_| INVALID)?;
        let recipe = &model.recipe;
        let ms = recipe.timeout().map_err(|_| INVALID)?.as_millis() as i64;
        let threshold = &recipe.params["decision_threshold"];
        if row.get("decision_threshold").is_none()
            || row.get("timeout_ms").is_none()
            || model.order != order
            || !ai_settings::valid_id(&model.toolchain_id)
            || !ids.insert(model.toolchain_id.clone())
            || model.toolchain_id != recipe.toolchain_id
            || !ai_settings::valid_id(&model.display_name)
            || !ai_settings::valid_id(&recipe.entrypoint)
            || !recipe.package_dir.is_absolute()
            || !recipe
                .package_dir
                .to_str()
                .is_some_and(ai_settings::valid_id)
            || !recipe.valid_revision()
            || !recipe.params.is_object()
            || (!threshold.is_null()
                && !threshold.as_f64().is_some_and(|v| (0.0..=1.0).contains(&v)))
            || model
                .decision_threshold
                .is_some_and(|v| threshold.as_f64() != Some(v))
            || model.timeout_ms.is_some_and(|v| v != ms)
        {
            return Err(INVALID);
        }
        models.push(model);
    }
    let primary = models.iter().position(|m| m.is_deciding).unwrap_or(0);
    if analysis["algorithm_revision"] != "legacy-judgment/v1"
        || analysis["toolchain"] != raw[primary]["recipe"]
        || analysis["ai_strategy"].get("min_pass_count").is_none()
    {
        return Err(INVALID);
    }
    match (strategy.strategy, strategy.min_pass_count) {
        (MultiAiStrategy::AllPass | MultiAiStrategy::AnyPass, None) => {}
        (MultiAiStrategy::AtLeastN, Some(n))
            if n > 0 && n as usize <= models.iter().filter(|m| m.is_deciding).count() => {}
        _ => return Err(INVALID),
    }
    Ok((models, strategy))
}

pub(crate) struct CaptureAi {
    binding: Value,
    toolchain: Option<Value>,
    multi: Option<(Value, Value)>,
    timeout_seconds: f64,
}

impl CaptureAi {
    pub(crate) fn apply(self, envelope: &mut Value) {
        envelope["config"]["ai_binding"] = self.binding;
        let analysis = &mut envelope["analysis"];
        if let Some(toolchain) = self.toolchain {
            let base = analysis["execution_timeout_seconds"].as_f64().unwrap();
            analysis["execution_timeout_seconds"] = json!(base + self.timeout_seconds);
            analysis["toolchain"] = toolchain;
        } else {
            analysis["algorithm_revision"] = json!(AI_UNAVAILABLE_REVISION);
        }
        if let Some((models, strategy)) = self.multi {
            analysis["ai_models"] = models;
            analysis["ai_strategy"] = strategy;
        }
    }

    fn unavailable(mut binding: Value, detail: &str, multi: bool) -> Self {
        binding["state"] = json!("unavailable");
        binding["detail"] = json!(detail);
        Self {
            binding,
            toolchain: None,
            timeout_seconds: 0.0,
            multi: multi.then_some((Value::Null, Value::Null)),
        }
    }
}

pub(crate) fn freeze_multi_ai(
    tx: &Transaction<'_>,
    cfg: &MultiAiConfig,
    binding_id: Option<i64>,
) -> std::result::Result<CaptureAi, &'static str> {
    if !cfg.runnable() {
        return Err("AI 绑定没有启用模型或决定项不足");
    }
    let primary = ai_settings::primary_mirror(&cfg.models).unwrap();
    let mut models = Vec::new();
    let mut timeout_seconds = 0.0;
    let mut toolchain = None;
    for model in cfg.models.iter().filter(|model| model.enabled) {
        let (recipe, name) = freeze_toolchain_with_overrides(
            tx,
            &model.toolchain_id,
            model.timeout_ms,
            model.decision_threshold,
        )?;
        let threshold = &recipe["params"]["decision_threshold"];
        if !threshold.is_null() && !threshold.as_f64().is_some_and(|v| (0.0..=1.0).contains(&v)) {
            return Err("AI 工具链的判定阈值无效");
        }
        if model.toolchain_id == primary.toolchain_id {
            toolchain = Some(recipe.clone());
        }
        timeout_seconds += recipe["timeout_seconds"].as_f64().unwrap();
        models.push(json!({
            "order":models.len(), "toolchain_id":model.toolchain_id, "display_name":name,
            "is_deciding":model.is_deciding, "decision_threshold":model.decision_threshold,
            "timeout_ms":model.timeout_ms, "recipe":recipe,
        }));
    }
    let strategy = json!({"strategy":cfg.strategy,"min_pass_count":cfg.min_pass_count});
    let binding = json!({
        "enabled":true,"binding_id":binding_id,"toolchain_id":primary.toolchain_id,
        "timeout_ms":primary.timeout_ms,"state":"metadata_frozen",
        "multi_ai":{"strategy":cfg.strategy,"min_pass_count":cfg.min_pass_count,"model_count":models.len()},
    });
    Ok(CaptureAi {
        binding,
        toolchain,
        multi: Some((Value::Array(models), strategy)),
        timeout_seconds,
    })
}

/// Keep the AI decision in the same SQLite snapshot as the recording geometry.
/// Missing or malformed AI evidence leaves a required analysis with no
/// executable recipe. It has no bearing on whether PCM can be acquired.
fn read_capture_ai(tx: &Transaction<'_>, config_id: i64) -> Option<CaptureAi> {
    let params = match binding_has_params(tx) {
        Ok(true) => "params_json",
        Ok(false) => "NULL AS params_json",
        Err(detail) => {
            return Some(CaptureAi::unavailable(
                json!({"enabled":null}),
                detail,
                false,
            ))
        }
    };
    let row = tx
        .query_row(
            &format!(
                "SELECT binding_id, enabled, toolchain_id, timeout_ms, count(*) OVER (), {params}
           FROM main.test_config_ai_binding_table WHERE config_id = ?1"
            ),
            [config_id],
            |row| {
                if row.get::<_, i64>(4)? != 1 {
                    return Err(rusqlite::Error::InvalidQuery);
                }
                let enabled = row.get::<_, i64>(1).ok().and_then(|value| match value {
                    0 => Some(false),
                    1 => Some(true),
                    _ => None,
                });
                let binding_id = row.get::<_, i64>(0).ok().filter(|id| *id > 0);
                let toolchain_id =
                    crate::ai_settings::read_text(row, "toolchain_id", MAX_TOOLCHAIN_TEXT_BYTES)
                        .ok()
                        .flatten()
                        .filter(|id| crate::ai_settings::valid_id(id));
                let timeout = row.get::<_, Option<i64>>(3);
                let raw = ai_settings::read_text(row, "params_json", ai_settings::MAX_PARAMS_BYTES);
                Ok((enabled, binding_id, toolchain_id, timeout, raw))
            },
        )
        .optional();
    let (enabled, binding_id, toolchain_id, timeout, raw) = match row {
        Ok(None) => return None,
        Ok(Some(binding)) => binding,
        Err(_) => {
            return Some(CaptureAi::unavailable(
                json!({"enabled":null}),
                "无法读取冻结的 AI 绑定",
                false,
            ))
        }
    };
    let mut binding = json!({
        "enabled":enabled,"binding_id":binding_id,"toolchain_id":toolchain_id,
        "timeout_ms":timeout.as_ref().ok().copied().flatten(),
    });
    match raw
        .map_err(|_| "AI 绑定参数无效")
        .and_then(|text| ai_settings::parse_multi_ai_from_params(text.as_deref(), false))
    {
        Err(detail) => return Some(CaptureAi::unavailable(binding, detail, true)),
        Ok(_) if enabled == Some(false) => return None,
        Ok(Some(cfg)) => {
            let frozen = if enabled == Some(true) {
                freeze_multi_ai(tx, &cfg, binding_id)
            } else {
                Err("AI 绑定的启用设置无效")
            };
            return Some(
                frozen.unwrap_or_else(|detail| CaptureAi::unavailable(binding, detail, true)),
            );
        }
        Ok(None) => {}
    }
    let recipe = match (enabled, toolchain_id.as_deref(), &timeout) {
        (Some(true), Some(id), Ok(override_ms)) => {
            freeze_toolchain_for_config(tx, id, *override_ms, Some(config_id))
        }
        (None, _, _) => Err("AI 绑定的启用设置无效"),
        (_, None, _) => Err("已启用的 AI 绑定缺少有效工具链编号"),
        _ => Err("AI 绑定的超时设置无效"),
    };
    Some(match recipe {
        Ok(toolchain) => {
            binding["state"] = json!("metadata_frozen");
            CaptureAi {
                binding,
                timeout_seconds: toolchain["timeout_seconds"].as_f64().unwrap(),
                toolchain: Some(toolchain),
                multi: None,
            }
        }
        Err(detail) => CaptureAi::unavailable(binding, detail, false),
    })
}

fn binding_has_params(tx: &Transaction<'_>) -> std::result::Result<bool, &'static str> {
    let mut stmt = tx
        .prepare("PRAGMA main.table_info(test_config_ai_binding_table)")
        .map_err(|_| "无法读取 AI 绑定表结构")?;
    let mut rows = stmt.query([]).map_err(|_| "无法查询 AI 绑定表结构")?;
    while let Some(row) = rows.next().map_err(|_| "无法读取 AI 绑定列信息")? {
        if row
            .get::<_, String>(1)
            .map_err(|_| "无法读取 AI 绑定列名")?
            .eq_ignore_ascii_case("params_json")
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn read_binding_decision_threshold(
    tx: &Transaction<'_>,
    config_id: i64,
    toolchain_id: &str,
) -> std::result::Result<Option<f64>, &'static str> {
    if !binding_has_params(tx)? {
        return Ok(None);
    }
    let mut stmt = tx
        .prepare(
            "SELECT params_json FROM main.test_config_ai_binding_table
             WHERE config_id = ?1 AND toolchain_id = ?2 AND enabled = 1 LIMIT 2",
        )
        .map_err(|_| "无法读取 AI 绑定参数")?;
    let mut rows = stmt
        .query((config_id, toolchain_id))
        .map_err(|_| "无法查询 AI 绑定参数")?;
    let Some(row) = rows.next().map_err(|_| "无法读取 AI 绑定参数行")? else {
        return Ok(None);
    };
    let raw = match row.get::<_, Option<String>>(0) {
        Ok(Some(text)) => text,
        Ok(None) => return Ok(None),
        Err(_) => return Err("AI 绑定参数格式无效"),
    };
    if rows
        .next()
        .map_err(|_| "无法校验 AI 绑定唯一性")?
        .is_some()
    {
        return Err("配置存在多条启用的 AI 绑定");
    }
    if raw.trim().is_empty() {
        return Ok(None);
    }
    if raw.len() > crate::ai_settings::MAX_PARAMS_BYTES {
        return Err("AI 绑定参数超出长度限制");
    }
    let parsed: Value = serde_json::from_str(&raw).map_err(|_| "AI 绑定参数 JSON 无效")?;
    let Some(obj) = parsed.as_object() else {
        return Err("AI 绑定参数必须是 JSON 对象");
    };
    let Some(threshold) = obj.get("decision_threshold").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Some(number) = threshold
        .as_f64()
        .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
    else {
        return Err("AI 绑定 decision_threshold 必须是 0 到 1 之间的有限数字");
    };
    Ok(Some(number))
}

pub(crate) fn freeze_toolchain(
    tx: &Transaction<'_>,
    id: &str,
    override_ms: Option<i64>,
) -> std::result::Result<Value, &'static str> {
    freeze_toolchain_for_config(tx, id, override_ms, None)
}

pub(crate) fn freeze_toolchain_for_config(
    tx: &Transaction<'_>,
    id: &str,
    override_ms: Option<i64>,
    config_id: Option<i64>,
) -> std::result::Result<Value, &'static str> {
    let threshold = config_id
        .map(|cfg| read_binding_decision_threshold(tx, cfg, id))
        .transpose()?
        .flatten();
    freeze_toolchain_with_overrides(tx, id, override_ms, threshold).map(|(recipe, _)| recipe)
}

pub(crate) fn freeze_toolchain_with_overrides(
    tx: &Transaction<'_>,
    id: &str,
    override_ms: Option<i64>,
    decision_threshold: Option<f64>,
) -> std::result::Result<(Value, String), &'static str> {
    let (_, tool) = config_read::get_import_dependencies_in_transaction(tx, None, Some(id))
        .map_err(|_| "无法读取 AI 工具链登记")?;
    let tool = tool.ok_or("AI 工具链登记缺失")?;
    if tool["toolchain_id"].as_str() != Some(id) || tool["enabled"].as_i64() != Some(1) {
        return Err("AI 工具链登记的身份或启用状态无效");
    }
    let text = |key: &str| {
        tool[key].as_str().map(str::trim).filter(|text| {
            !text.is_empty() && text.len() <= MAX_TOOLCHAIN_TEXT_BYTES && !text.contains('\0')
        })
    };
    let entrypoint = text("entrypoint").ok_or("AI 工具链启动命令无效")?;
    let package_dir = text("package_dir").ok_or("AI 工具链目录无效")?;
    let mode = text("execution_mode").ok_or("AI 工具链执行模式无效")?;
    let timeout_ms = override_ms
        .or_else(|| tool["default_timeout_ms"].as_i64())
        .ok_or("AI 工具链有效超时无效")?;
    let params_text = match &tool["params_json"] {
        Value::Null => None,
        Value::String(text) if text.len() <= crate::ai_settings::MAX_PARAMS_BYTES => {
            Some(text.as_str())
        }
        _ => return Err("AI 工具链参数超限或不是文本"),
    };
    let (directory, mut params) = crate::ai_settings::runtime_recipe(
        entrypoint,
        package_dir,
        tool["protocol_version"].as_i64().unwrap_or(0),
        mode,
        timeout_ms,
        params_text,
    )
    .map_err(|_| "AI 工具链的配置无效")?;
    if let Some(threshold) = decision_threshold {
        if !(0.0..=1.0).contains(&threshold) {
            return Err("AI 判定阈值须为 0 到 1 之间的有限数值");
        }
        params["decision_threshold"] = json!(threshold);
    }
    let version = |key: &str| match &tool[key] {
        Value::Null => Ok(""),
        Value::String(value)
            if value.len() <= MAX_TOOLCHAIN_TEXT_BYTES && !value.contains('\0') =>
        {
            Ok(value.as_str())
        }
        _ => Err("AI 工具链版本字段无效"),
    };
    let mut revision = json!({
        "toolchain_id":id,"updated_time":version("updated_time")?,"version":version("version")?,
        "execution_mode":mode,"entrypoint":entrypoint,"package_dir":directory,
        "params":params,"timeout_ms":timeout_ms,
    });
    revision.sort_all_objects();
    let bytes = serde_json::to_vec(&revision).map_err(|_| "无法冻结 AI 工具链版本")?;
    // Use a distinct fingerprint scheme because Python and serde_json can
    // serialize the same floating-point parameter with different spellings.
    let execution_revision = format!("rust-sha256:{:x}", Sha256::digest(bytes));
    let recipe = json!({
        "toolchain_id":id,"execution_revision":execution_revision,"execution_mode":mode,
        "entrypoint":entrypoint,"package_dir":directory,"params":params,
        "timeout_seconds":timeout_ms as f64 / 1_000.0,
    });
    Ok((recipe, text("display_name").unwrap_or(id).to_owned()))
}

/// Give PCM its original journal budget even when a valid optional recipe is
/// large. Apply once to the combined context, before deriving its database
/// snapshot or creating an artifact. The compact revision still requires AI.
pub(crate) fn fit_capture_ai_context(context: &mut Value, max_bytes: usize) {
    let fits =
        |value: &Value| serde_json::to_vec(value).is_ok_and(|bytes| bytes.len() <= max_bytes);
    if !context["config"]["config"]["ai_binding"].is_object() || fits(context) {
        return;
    }
    let envelope = &mut context["config"];
    envelope["analysis"]["toolchain"] = Value::Null;
    for key in ["ai_models", "ai_strategy"] {
        if let Some(field) = envelope["analysis"].get_mut(key) {
            *field = Value::Null;
        }
    }
    envelope["analysis"]["algorithm_revision"] = json!(AI_UNAVAILABLE_REVISION);
    if let Some(duration) = envelope["config"]["analysis_duration"].as_f64() {
        envelope["analysis"]["execution_timeout_seconds"] = json!((duration * 2.0).max(30.0));
    }
    envelope["config"]["ai_binding"]["state"] = json!("unavailable");
    envelope["config"]["ai_binding"]["detail"] = json!("AI 元数据超出本次录音日志容量");
    if !fits(context) {
        if let Some(analysis) = context["config"]["analysis"].as_object_mut() {
            analysis.remove("ai_models");
            analysis.remove("ai_strategy");
        }
        if fits(context) {
            return;
        }
        let binding = &mut context["config"]["config"]["ai_binding"];
        *binding = json!({"enabled":binding["enabled"],"toolchain_id":binding["toolchain_id"]});
        if !fits(context) {
            if let Some(config) = context["config"]["config"].as_object_mut() {
                config.remove("ai_binding");
            }
        }
    }
}

fn fold_channel_rows(selected_channels: &[u16], channels: Vec<Value>) -> Result<Vec<Value>> {
    let mut selected_rows = std::collections::BTreeMap::new();
    for row in channels {
        let Some(index) = row["channel_index"]
            .as_u64()
            .and_then(|index| u16::try_from(index).ok())
        else {
            return Err(invalid("通道配置编号无效"));
        };
        if selected_channels.contains(&index) && selected_rows.insert(index, row).is_some() {
            return Err(invalid("同一录音通道存在重复配置"));
        }
    }
    selected_channels
        .iter()
        .map(|index| {
            selected_rows
                .remove(index)
                .ok_or_else(|| invalid(format!("输入通道 In{} 缺少配置", index + 1)))
        })
        .collect()
}

fn freeze_channel_order(config: &mut Value, columns: &[u16]) -> Result<()> {
    let Value::Array(channels) = std::mem::take(&mut config["channels"]) else {
        return Err(invalid("配置的通道行无效"));
    };
    config["channels"] = Value::Array(fold_channel_rows(columns, channels)?);
    Ok(())
}

fn freeze_workorder(value: &Value) -> Result<Map<String, Value>> {
    if value.is_null() {
        return Ok(Map::new());
    }
    let input = value.as_object().ok_or_else(|| invalid("工单信息无效"))?;
    let mut output = Map::new();
    for (key, original_key) in [("barcode", "sn"), ("product_model", "model")] {
        if let Some(value) = input.get(key) {
            let text = value
                .as_str()
                .filter(|value| value.len() <= 1024 && !value.contains('\0'))
                .ok_or_else(|| invalid("工单文字无效"))?;
            output.insert(original_key.into(), json!(text.trim()));
        }
    }
    Ok(output)
}

fn positive_number(value: &Value, message: &'static str) -> Result<f64> {
    value
        .as_f64()
        .filter(|number| number.is_finite() && *number > 0.0)
        .ok_or_else(|| invalid(message))
}

fn missing_hardware() -> (&'static str, String) {
    (
        "HARDWARE_REBIND_REQUIRED",
        "配置缺少可用的受管输入设备".into(),
    )
}

fn invalid(message: impl Into<String>) -> (&'static str, String) {
    ("CONFIG_ERROR", message.into())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::develop_managed_inputs::{parse_calibration_json, StoredEndpointDescriptor};

    fn inputs() -> (Value, ManagedInputAsset) {
        let raw = json!({
            "config": {
                "config_id": 1, "config_name": "录音配置", "input_hardware_device_id": 3,
                "input_device_samplerate": 48000, "selected_channels": "[2,0]",
                "record_duration": 0.01, "analysis_duration": 0.015, "analysis_window_offset_ms": 7,
                "fault_types_json": "[\"敲击\"]", "manual_judgment_buttons_visible": 1,
            },
            "channels": [{"channel_index": 0}, {"channel_index": 1}, {"channel_index": 2}],
            "ai_binding": null,
        });
        let calibration = parse_calibration_json(
            r#"{"version":2,"channels":[{"channel_index":0,"trusted":true,"channel_calibration_revision":2,"correction_db":0.0},{"channel_index":1,"trusted":false,"channel_calibration_revision":0,"correction_db":null},{"channel_index":2,"trusted":true,"channel_calibration_revision":3,"correction_db":1.5}]}"#,
            3,
        ).unwrap();
        let hardware = ManagedInputAsset {
            hardware_id: 3,
            alias: "测试声卡".into(),
            hardware_revision: 2,
            stable_backend_uid: None,
            descriptor: StoredEndpointDescriptor {
                device_name: "USB".into(),
                hostapi_name: "Windows WASAPI".into(),
                sample_rate_hz: 48000.0,
                input_channels: 3,
            },
            calibration_revision: 5,
            calibration,
            calibration_sha256: String::new(),
        };
        (raw, hardware)
    }

    #[test]
    fn station_capture_read_admits_six_ordered_channels_and_rejects_invalid_raw_roles() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE test_config_table(config_id INTEGER,config_name TEXT,
                 input_hardware_device_id INTEGER,input_device_samplerate REAL,selected_channels TEXT,
                 vibration_channel_indices TEXT,vibration_view_channel_index INTEGER,
                 record_duration REAL,analysis_duration REAL,analysis_window_offset_ms INTEGER);
             CREATE TABLE channel_config_table(channel_config_id INTEGER,config_id INTEGER,channel_index INTEGER);
             CREATE TABLE managed_audio_input_table(hardware_id INTEGER,alias TEXT,hardware_revision INTEGER,
                 stable_backend_uid TEXT,descriptor_device_name TEXT,descriptor_hostapi_name TEXT,
                 descriptor_sample_rate_hz REAL,descriptor_input_channels INTEGER,calibration_revision INTEGER,
                 calibration_json TEXT,created_time TEXT,updated_time TEXT);
             INSERT INTO test_config_table VALUES(1,'Fixture',3,48000,'[7,3,6,2,1,0]',NULL,NULL,1,1,0);
             INSERT INTO channel_config_table VALUES(1,1,0),(2,1,3),(3,1,2),(4,1,1),(5,1,6),(6,1,7);",
        ).unwrap();
        let calibration = json!({"version":2,"channels":(0..8).map(|index| json!({
            "channel_index":index,"trusted":true,"channel_calibration_revision":1,"correction_db":0.0
        })).collect::<Vec<_>>()});
        conn.execute(
            "INSERT INTO managed_audio_input_table VALUES(3,'Fixture',1,NULL,'USB','Windows WASAPI',48000,8,1,?1,'2026','2026')",
            [calibration.to_string()],
        ).unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        let set_roles = |selected: &str, roles: Option<&str>, primary: Option<u16>| {
            tx.execute("UPDATE test_config_table SET selected_channels=?1, vibration_channel_indices=?2,
                vibration_view_channel_index=?3", params![selected, roles, primary]).unwrap();
        };
        let ordered = [7, 3, 6, 2, 1, 0];
        let six = "[7,3,6,2,1,0]";
        for (roles, vibration) in [
            ("[3,2]", &[3, 2][..]),
            ("[3,6,2,1,0]", &[3, 6, 2, 1, 0][..]),
        ] {
            set_roles(six, Some(roles), Some(2));
            if vibration.len() == 5 {
                tx.execute("UPDATE test_config_table SET selected_channels=?1", [six.as_bytes()]).unwrap();
            }
            let plan = CapturePlan::read(&tx, 1, &Value::Null).unwrap();
            assert_eq!(plan.physical_columns, ordered);
            assert_eq!(plan.spec.channels, 6);
            assert_eq!(plan.config_snapshot["channel_mapping"]["channel_order"], json!(ordered));
            assert_eq!(plan.config_snapshot["config"]["vibration_view_channel_index"], 2);
            for channel in ordered {
                assert_eq!(plan.filter_policy.filters_channel(channel), !vibration.contains(&channel));
            }
        }
        for (selected, roles, primary, message) in [
            ("[7,3,6,2,1,0,4]", None, None, "1 至 6"),
            ("[3,2]", Some("[3,2]"), Some(2), "声学通道"),
            ("[0]", None, Some(0), "声学通道"),
            (six, Some("oops"), Some(2), "振动"),
            (six, Some("[]"), Some(2), "主振动"),
            (six, Some("[3,2]"), Some(7), "主振动"),
            (six, Some("[4]"), Some(4), "已选"),
            ("[8,0]", None, None, "硬件通道范围"),
            ("[0,0]", None, None, "不重复"),
            ("[]", None, None, "1 至 6"),
        ] {
            set_roles(selected, roles, primary);
            let (code, detail) = CapturePlan::read(&tx, 1, &Value::Null).err().unwrap();
            assert_eq!(code, "CONFIG_ERROR", "{selected}: {detail}");
            assert!(detail.contains(message), "{selected}: {detail}");
        }
    }

    #[test]
    fn capture_capacity_counts_float_samples_and_calibration_trailer() {
        let (mut config, hardware) = inputs();
        let riff_frames = (u64::from(u32::MAX) - 50) / (4 * 2);
        for frames in [riff_frames, riff_frames + 2] {
            config["config"]["record_duration"] = json!(frames as f64 / hardware.descriptor.sample_rate_hz);
            let error = CapturePlan::freeze(config.clone(), 1, hardware.clone(), &json!({}), None).err().unwrap();
            assert_eq!(error.1, "录音目标超出了当前 develop 分析可读取的 RIFF 文件容量");
        }
    }

    #[test]
    fn capture_requires_v2_and_freezes_the_calibration_version() {
        let (raw, mut hardware) = inputs();
        hardware.calibration.version = 1;
        let error = CapturePlan::freeze(raw.clone(), 1, hardware.clone(), &Value::Null, None).err().unwrap();
        assert_eq!(error.0, "MANAGED_INPUT_MIGRATION_REQUIRED");
        hardware.calibration.version = 2;
        let plan = CapturePlan::freeze(raw, 1, hardware, &Value::Null, None).unwrap();
        assert_eq!(plan.calibration_snapshot["calibration_version"], 2);
        jingchen_backend::wav_calibration_metadata::build_capture_metadata(
            &plan.physical_columns, &plan.calibration_snapshot,
        ).unwrap();
    }

    #[test]
    fn capture_plan_freezes_filter_and_physical_vibration_from_config() {
        let (mut raw, hardware) = inputs();
        raw["config"]["vibration_view_channel_index"] = json!(2);
        let on = CapturePlan::freeze(raw.clone(), 1, hardware.clone(), &Value::Null, None).unwrap();
        assert!(on.filter_policy.filters_channel(0));
        assert!(!on.filter_policy.filters_channel(2));
        assert_eq!(on.filter_policy.cutoff_hz(), 20.0);
        raw["config"]["capture_highpass_cutoff_hz"] = json!(150.0);
        let custom = CapturePlan::freeze(raw.clone(), 1, hardware.clone(), &Value::Null, None).unwrap();
        assert!(custom.filter_policy.uses_custom_cutoff());
        assert_eq!(custom.filter_policy.cutoff_hz(), 150.0);
        raw["config"]["capture_highpass_20hz_enabled"] = json!(false);
        let off = CapturePlan::freeze(raw, 1, hardware, &Value::Null, None).unwrap();
        assert_eq!(
            off.filter_policy,
            CaptureFilterPolicy::new(false, &[2], 150_000)
        );
    }

    #[test]
    fn capture_plan_rejects_oversized_persisted_vibration_list_without_panicking() {
        let (mut raw, mut hardware) = inputs();
        hardware.descriptor.input_channels = 8;
        let trusted = hardware.calibration.channels[0].clone();
        hardware.calibration.channels.extend((3..8).map(|channel_index| {
            crate::develop_managed_inputs::CalibrationChannel {
                channel_index,
                ..trusted.clone()
            }
        }));
        raw["config"]["selected_channels"] = json!("[0,7]");
        raw["channels"] = json!([{"channel_index":0}, {"channel_index":7}]);
        assert_eq!(
            CapturePlan::freeze(raw.clone(), 1, hardware.clone(), &Value::Null, None)
                .unwrap()
                .physical_columns,
            [0, 7]
        );

        raw["config"]["vibration_channel_indices"] = json!("[0,1,2,3,4,5,6]");
        raw["config"]["vibration_view_channel_index"] = json!(0);
        let error = CapturePlan::freeze(raw, 1, hardware, &Value::Null, None)
            .err()
            .expect("the oversized vibration list must be rejected");
        assert_eq!(error, ("CONFIG_ERROR", "至少保留 1 路声学通道".into()));
    }

    #[test]
    fn plan_preserves_output_order_and_includes_the_later_analysis_window() {
        let (raw, hardware) = inputs();
        let plan = CapturePlan::freeze(
            raw,
            1,
            hardware,
            &json!({"barcode": "S1", "product_model": "M1"}),
            None,
        )
        .unwrap();
        assert_eq!(plan.physical_columns, [2, 0]);
        assert_eq!(plan.spec.expected_frames, 1056);
        assert_eq!(
            plan.config_snapshot["config"]["channels"][0]["channel_index"],
            2
        );
        assert_eq!(
            plan.config_snapshot["config"]["fault_types"],
            json!(["敲击"])
        );
        assert_eq!(
            plan.config_snapshot["channel_mapping"]["channel_order"],
            json!([2, 0])
        );
        assert_eq!(
            plan.config_snapshot["workorder"],
            json!({"sn":"S1", "model":"M1"})
        );
        assert_eq!(
            plan.calibration_snapshot["channels"][2],
            json!([2, true, 3, 1.5])
        );
    }

    #[test]
    fn steady_segment_capture_freezes_channels_without_rows_and_rejects_text_null() {
        let (mut raw, hardware) = inputs();
        raw["channels"] = json!([{"channel_index":0,"steady_segment_config_json":null}]);
        let plan =
            CapturePlan::freeze(raw.clone(), 1, hardware.clone(), &Value::Null, None).unwrap();
        for row in plan.config_snapshot["config"]["channels"]
            .as_array()
            .unwrap()
        {
            assert_eq!(row["steady_segment_config"]["enabled"], true);
        }
        raw["channels"][0]["steady_segment_config_json"] = json!("null");
        assert!(CapturePlan::freeze(raw, 1, hardware, &Value::Null, None).is_err());
    }

    #[test]
    fn snapshot_includes_version_and_projects_trusted_reference_levels_separately() {
        let (raw, mut hardware) = inputs();
        let legacy = CapturePlan::freeze(raw.clone(), 1, hardware.clone(), &Value::Null, None)
            .unwrap()
            .calibration_snapshot;
        assert_eq!(
            legacy.to_string(),
            concat!(
                r#"{"hardware_id":3,"calibration_revision":5,"calibration_version":2,"channels":"#,
                r#"[[0,true,2,0.0],[1,false,0,null],[2,true,3,1.5]]}"#,
            ),
        );
        hardware.calibration.channels[1].standard_spl = Some(94.0);
        hardware.calibration.channels[2].standard_spl = Some(114.0);
        let mut measured = CapturePlan::freeze(raw, 1, hardware, &Value::Null, None)
            .unwrap()
            .calibration_snapshot;
        assert_eq!(
            measured.as_object_mut().unwrap().remove("channel_standard_spls"),
            Some(json!([[2, 114.0]])),
        );
        assert_eq!(measured.to_string(), legacy.to_string());
    }

    #[test]
    fn plan_requires_explicit_trusted_unique_columns_and_exact_record_rate() {
        for columns in ["[]", "[2,2]", "[1]", "[3]", "[\"2\"]"] {
            let (mut raw, hardware) = inputs();
            raw["config"]["selected_channels"] = json!(columns);
            assert!(
                CapturePlan::freeze(raw, 1, hardware, &Value::Null, None).is_err(),
                "{columns}"
            );
        }
        let (mut raw, hardware) = inputs();
        raw["config"]["input_device_samplerate"] = json!(44100);
        assert!(CapturePlan::freeze(raw, 1, hardware, &Value::Null, None).is_err());
    }

    #[test]
    fn unavailable_ai_preserves_pcm_geometry_and_its_known_binding_identity() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE test_config_ai_binding_table(
                 binding_id INTEGER, config_id INTEGER, enabled INTEGER, toolchain_id TEXT, timeout_ms INTEGER
             );
             INSERT INTO test_config_ai_binding_table VALUES(11,1,1,'missing-tool',2500);",
        ).unwrap();
        let tx = db.transaction().unwrap();
        let (raw, hardware) = inputs();
        let plan =
            CapturePlan::freeze(raw, 1, hardware, &Value::Null, read_capture_ai(&tx, 1)).unwrap();
        assert_eq!(plan.spec.expected_frames, 1056);
        let snapshot = plan.config_snapshot;
        let ai = &snapshot["config"]["ai_binding"];
        assert_eq!(ai["enabled"], true);
        assert_eq!(ai["binding_id"], 11);
        assert_eq!(ai["toolchain_id"], "missing-tool");
        assert_eq!(ai["timeout_ms"], 2500);
        assert_eq!(ai["state"], "unavailable");
        assert_eq!(
            snapshot["analysis"]["algorithm_revision"],
            AI_UNAVAILABLE_REVISION
        );
        assert!(snapshot["analysis"]["toolchain"].is_null());
        tx.execute("UPDATE test_config_ai_binding_table SET enabled=0", [])
            .unwrap();
        assert!(read_capture_ai(&tx, 1).is_none());
        tx.execute(
            "INSERT INTO test_config_ai_binding_table VALUES(12,1,1,'other',NULL)",
            [],
        )
        .unwrap();
        let ambiguous = read_capture_ai(&tx, 1).unwrap();
        assert!(ambiguous.binding["enabled"].is_null());
        assert_eq!(ambiguous.binding["state"], "unavailable");
    }

    #[test]
    fn valid_metadata_uses_registry_params_and_binding_timeout_without_opening_the_package() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE test_config_ai_binding_table(
                 binding_id INTEGER, config_id INTEGER, enabled INTEGER, toolchain_id TEXT, timeout_ms INTEGER, params_json TEXT
             );
             CREATE TABLE ai_toolchain_table(
                 toolchain_id TEXT, enabled INTEGER, entrypoint TEXT, package_dir TEXT,
                 execution_mode TEXT, protocol_version INTEGER, default_timeout_ms INTEGER,
                 params_json TEXT, version TEXT, updated_time TEXT
             );
             INSERT INTO test_config_ai_binding_table VALUES(11,1,1,'tool',2500,'{\"ignored\":true}');",
        ).unwrap();
        let package = tempfile::tempdir().unwrap().path().join("not-installed");
        db.execute(
            "INSERT INTO ai_toolchain_table VALUES('tool',1,'python model.py',?1,'resident_process',1,
                6400,'{\"model\":\"sensor-v2\"}','2','2026-11-22T12:00:00')",
            [package.to_str().unwrap()],
        ).unwrap();
        let tx = db.transaction().unwrap();
        let (raw, hardware) = inputs();
        let plan =
            CapturePlan::freeze(raw, 1, hardware, &Value::Null, read_capture_ai(&tx, 1)).unwrap();
        let snapshot = plan.config_snapshot;
        assert_eq!(snapshot["config"]["ai_binding"]["state"], "metadata_frozen");
        let analysis = &snapshot["analysis"];
        assert_eq!(analysis["execution_timeout_seconds"], 32.5);
        let tool = &analysis["toolchain"];
        assert_eq!(tool.as_object().unwrap().len(), 7);
        assert_eq!(tool["toolchain_id"], "tool");
        assert_eq!(tool["params"], json!({"model":"sensor-v2"}));
        assert_eq!(tool["timeout_seconds"], 2.5);
        assert!(tool["execution_revision"]
            .as_str()
            .unwrap()
            .starts_with("rust-sha256:"));
        assert_eq!(plan.spec.expected_frames, 1056);
    }

    pub(crate) fn install_multi(db: &rusqlite::Connection) {
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS test_config_ai_binding_table(binding_id INTEGER,config_id INTEGER,enabled INTEGER);
             ALTER TABLE test_config_ai_binding_table ADD COLUMN toolchain_id TEXT;
             ALTER TABLE test_config_ai_binding_table ADD COLUMN timeout_ms INTEGER;
             ALTER TABLE test_config_ai_binding_table ADD COLUMN params_json TEXT;
             CREATE TABLE ai_toolchain_table(toolchain_id TEXT, display_name TEXT, enabled INTEGER,
                entrypoint TEXT, package_dir TEXT, execution_mode TEXT, protocol_version INTEGER,
                default_timeout_ms INTEGER, params_json TEXT);",
        ).unwrap();
        let models = json!([
            {"toolchain_id":"advice","enabled":true,"is_deciding":false,"timeout_ms":10000,"decision_threshold":0.6},
            {"toolchain_id":"missing","enabled":false,"is_deciding":true,"timeout_ms":null,"decision_threshold":null},
            {"toolchain_id":"main","enabled":true,"is_deciding":true,"timeout_ms":null,"decision_threshold":null}
        ]);
        db.execute(
            "INSERT INTO test_config_ai_binding_table VALUES(11,1,1,'main',NULL,?1)",
            [
                json!({"multi_ai_v1":{"strategy":"at_least_n","min_pass_count":1,"models":models}})
                    .to_string(),
            ],
        )
        .unwrap();
        for (id, name) in [("advice", "   "), ("main", "Primary")] {
            db.execute(
                "INSERT INTO ai_toolchain_table VALUES(?1,?2,1,'python mock.py',?3,
                'resident_process',1,15000,'{\"decision_threshold\":0.55}')",
                params![id, name, std::env::current_dir().unwrap().to_str()],
            )
            .unwrap();
        }
    }

    pub(crate) fn multi_plan(db: &rusqlite::Connection) -> CapturePlan {
        let tx = db.unchecked_transaction().unwrap();
        let (raw, hardware) = inputs();
        CapturePlan::freeze(raw, 1, hardware, &Value::Null, read_capture_ai(&tx, 1)).unwrap()
    }

    #[test]
    fn multi_ai_freezes_enabled_recipes_and_trims_without_changing_legacy_keys() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        install_multi(&db);
        let plan = multi_plan(&db);
        let snapshot = &plan.config_snapshot;
        let analysis = &snapshot["analysis"];
        assert_eq!(analysis.as_object().unwrap().len(), 8);
        let models = analysis["ai_models"].as_array().unwrap();
        assert_eq!(models.len(), 2);
        for (i, id, name, threshold, seconds) in [
            (0, "advice", "advice", 0.6, 10.0),
            (1, "main", "Primary", 0.55, 15.0),
        ] {
            let m = &models[i];
            assert_eq!(m["order"], i);
            assert_eq!(m["toolchain_id"], id);
            assert_eq!(m["display_name"], name);
            assert_eq!(m["is_deciding"], i == 1);
            assert_eq!(m["recipe"]["params"]["decision_threshold"], threshold);
            assert_eq!(m["recipe"]["timeout_seconds"], seconds);
        }
        assert_eq!(analysis["toolchain"], models[1]["recipe"]);
        assert_eq!(analysis["execution_timeout_seconds"], 55.0);
        assert_eq!(
            analysis["ai_strategy"],
            json!({"strategy":"at_least_n","min_pass_count":1})
        );
        assert!(snapshot["config"]["ai_binding"]["multi_ai"].is_object());
        let mut context = json!({"config":snapshot});
        let budget = context.to_string().len() - 1;
        fit_capture_ai_context(&mut context, budget);
        let trimmed = &context["config"]["analysis"];
        assert_eq!(trimmed["algorithm_revision"], AI_UNAVAILABLE_REVISION);
        assert_eq!(trimmed["execution_timeout_seconds"], 30.0);
        for key in ["toolchain", "ai_models", "ai_strategy"] {
            assert_eq!(trimmed.get(key), Some(&Value::Null));
        }
        let (raw, hardware) = inputs();
        let baseline = CapturePlan::freeze(raw, 1, hardware, &Value::Null, None).unwrap();
        let tight = json!({"config":baseline.config_snapshot}).to_string().len();
        fit_capture_ai_context(&mut context, tight);
        assert!(context.to_string().len() <= tight);
        assert_eq!(context["config"]["analysis"].as_object().unwrap().len(), 6);
        db.execute(
            "UPDATE test_config_ai_binding_table SET params_json='{}'",
            [],
        )
        .unwrap();
        let legacy = multi_plan(&db).config_snapshot;
        assert_eq!(legacy["analysis"].as_object().unwrap().len(), 6);
        assert_eq!(legacy["analysis"]["toolchain"]["toolchain_id"], "main");
    }

    #[test]
    fn multi_ai_frozen_strategy_requires_a_string_not_an_externally_tagged_object() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        install_multi(&db);
        let mut analysis = multi_plan(&db).config_snapshot["analysis"].take();
        analysis["ai_strategy"] = json!({"strategy":"all_pass","min_pass_count":null});
        assert!(frozen_multi_ai(&analysis).is_ok());
        analysis["ai_strategy"]["strategy"] = json!({"all_pass":null});
        assert!(frozen_multi_ai(&analysis).is_err());
    }

    #[test]
    fn multi_ai_bad_metadata_never_runs_the_legacy_mirror() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        install_multi(&db);
        for sql in [
            "UPDATE ai_toolchain_table SET enabled=0 WHERE toolchain_id='advice'",
            "UPDATE ai_toolchain_table SET enabled=1; UPDATE test_config_ai_binding_table SET params_json=json_set(params_json,'$.multi_ai_v1.min_pass_count',2)",
            "UPDATE test_config_ai_binding_table SET params_json='{\"multi_ai_v1\":null}'",
            "UPDATE test_config_ai_binding_table SET params_json='{\"multi_ai_v1\":{\"bad\":1}}'",
        ] {
            db.execute_batch(sql).unwrap();
            let plan = multi_plan(&db);
            assert_eq!(plan.spec.expected_frames, 1056);
            let snapshot = &plan.config_snapshot;
            assert_eq!(snapshot["config"]["ai_binding"]["state"], "unavailable", "{sql}");
            assert!(snapshot["config"]["ai_binding"]["detail"].is_string());
            assert_eq!(snapshot["analysis"]["algorithm_revision"], AI_UNAVAILABLE_REVISION);
            for key in ["toolchain", "ai_models", "ai_strategy"] {
                assert_eq!(snapshot["analysis"].get(key), Some(&Value::Null));
            }
        }
    }

    #[test]
    fn oversized_ai_metadata_falls_back_without_consuming_the_base_context_budget() {
        let (raw, hardware) = inputs();
        let plan = CapturePlan::freeze(raw, 1, hardware, &Value::Null, None).unwrap();
        let baseline =
            json!({"config":plan.config_snapshot,"calibration":plan.calibration_snapshot});
        let baseline_bytes = serde_json::to_vec(&baseline).unwrap().len();
        let mut context = baseline.clone();
        context["config"]["config"]["ai_binding"] = json!({"enabled":true,"toolchain_id":"tool"});
        context["config"]["analysis"]["toolchain"] = json!({"params":{"long":"a".repeat(1024)}});
        let mut tight = context.clone();
        fit_capture_ai_context(&mut context, baseline_bytes + 512);
        assert!(context["config"]["analysis"]["toolchain"].is_null());
        assert_eq!(
            context["config"]["config"]["ai_binding"]["toolchain_id"],
            "tool"
        );
        assert_eq!(
            context["config"]["analysis"]["algorithm_revision"],
            AI_UNAVAILABLE_REVISION
        );
        fit_capture_ai_context(&mut tight, baseline_bytes);
        assert!(serde_json::to_vec(&tight).unwrap().len() <= baseline_bytes);
        assert!(tight["config"]["config"].get("ai_binding").is_none());
        assert_eq!(
            tight["config"]["analysis"]["algorithm_revision"],
            AI_UNAVAILABLE_REVISION
        );
        assert_eq!(
            tight["config"]["channel_mapping"],
            baseline["config"]["channel_mapping"]
        );
    }
}
