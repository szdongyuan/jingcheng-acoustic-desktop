//! Local AI registry authority and saved test-level binding settings.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use jingchen_backend::capture_manifest::FrozenAiTool;
use rusqlite::{
    params_from_iter,
    types::{Value as SqlValue, ValueRef},
    Connection, Row, TransactionBehavior,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

type Error = (&'static str, String);
type Result<T> = std::result::Result<T, Error>;

const MAX_BINDING_TIMEOUT_MS: i64 = 600_000;
const MAX_TOOL_TIMEOUT_MS: i64 = i32::MAX as i64;
pub(crate) const MAX_ID_BYTES: usize = 4096;
pub(crate) const MAX_TEXT_BYTES: usize = 32 * 1024;
pub(crate) const MAX_PARAMS_BYTES: usize = 1024 * 1024;
const MAX_TOOLS: usize = 1024;
const MAX_CATALOG_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const MAX_REVISION_BYTES: usize = 8 * 1024 * 1024;

pub(crate) const MAX_MULTI_AI_MODELS: usize = 16;
pub(crate) const MULTI_AI_KEY: &str = "multi_ai_v1";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MultiAiStrategy {
    AllPass,
    AnyPass,
    AtLeastN,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MultiAiModelConfig {
    pub toolchain_id: String,
    pub enabled: bool,
    pub is_deciding: bool,
    pub decision_threshold: Option<f64>,
    pub timeout_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MultiAiConfig {
    pub strategy: MultiAiStrategy,
    pub min_pass_count: Option<u32>,
    pub models: Vec<MultiAiModelConfig>,
}

pub(crate) fn parse_multi_ai_from_params(
    params_json: Option<&str>,
    allow_opaque_legacy: bool,
) -> std::result::Result<Option<MultiAiConfig>, &'static str> {
    let Some(raw) = params_json else {
        return Ok(None);
    };
    if raw.len() > MAX_PARAMS_BYTES {
        return Err("AI 绑定参数超出长度限制");
    }
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let map = match serde_json::from_str(raw) {
        Ok(Value::Object(map)) => map,
        Err(_)
            if allow_opaque_legacy
                && !raw.trim_start().starts_with('{')
                && !raw.contains(MULTI_AI_KEY) =>
        {
            return Ok(None);
        }
        _ => return Err("AI 绑定参数 JSON 无效"),
    };
    let Some(raw_multi) = map.get(MULTI_AI_KEY) else {
        return Ok(None);
    };
    MultiAiConfig::parse(raw_multi).map(Some)
}

impl MultiAiConfig {
    fn parse(raw: &Value) -> std::result::Result<Self, &'static str> {
        let obj = raw.as_object().ok_or("AI 模型或策略格式无效")?;
        if !obj.contains_key("min_pass_count") || !raw["strategy"].is_string() {
            return Err("AI 策略或最少通过数量字段无效");
        }
        let models = obj
            .get("models")
            .and_then(Value::as_array)
            .ok_or("AI 模型列表无效")?;
        if models.len() > MAX_MULTI_AI_MODELS {
            return Err("AI 模型数量不能超过 16 个");
        }
        // These keys are nullable, not optional. Serde's Option also accepts omission.
        if models.iter().any(|model| {
            model.get("decision_threshold").is_none() || model.get("timeout_ms").is_none()
        }) {
            return Err("AI 模型缺少判定阈值或超时字段");
        }
        let cfg = Self::deserialize(raw).map_err(|_| "AI 模型或策略字段无效")?;
        match (cfg.strategy, cfg.min_pass_count) {
            (MultiAiStrategy::AllPass | MultiAiStrategy::AnyPass, None) => {}
            (MultiAiStrategy::AtLeastN, Some(n))
                if (1..=MAX_MULTI_AI_MODELS).contains(&(n as usize)) => {}
            _ => return Err("AI 策略的最少通过数量无效"),
        }
        let mut ids = BTreeSet::new();
        for model in &cfg.models {
            if !valid_id(&model.toolchain_id) || !ids.insert(&model.toolchain_id) {
                return Err("AI 工具链编号无效或重复");
            }
            if model
                .decision_threshold
                .is_some_and(|v| !(0.0..=1.0).contains(&v))
            {
                return Err("AI 判定阈值须为 0 至 1 之间的数值");
            }
            if model.timeout_ms.is_some_and(|ms| ms <= 0) {
                return Err("AI 超时须为正整数毫秒");
            }
        }
        Ok(cfg)
    }

    // Only AtLeastN has a count. An unsatisfied draft remains readable for repair.
    pub(crate) fn runnable(&self) -> bool {
        match self.min_pass_count {
            None => self.models.iter().any(|m| m.enabled),
            Some(n) => {
                let deciding = self.models.iter().filter(|m| m.enabled && m.is_deciding);
                deciding.count() >= n as usize
            }
        }
    }
}

pub(crate) fn primary_mirror(models: &[MultiAiModelConfig]) -> Option<&MultiAiModelConfig> {
    models
        .iter()
        .find(|m| m.enabled && m.is_deciding)
        .or_else(|| models.iter().find(|m| m.enabled))
        .or_else(|| models.first())
}

pub struct InstalledTool {
    pub entrypoint: String,
    pub package_dir: PathBuf,
    pub execution_mode: String,
    pub display_name: String,
    pub version: String,
    pub params: Value,
}

#[derive(Default, Serialize)]
struct Binding {
    row_id: Option<i64>,
    enabled: i64,
    toolchain_id: Option<String>,
    timeout_ms: Option<i64>,
    decision_threshold: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    multi_ai: Option<MultiAiConfig>,
}

#[derive(Clone, Copy)]
enum DecisionThresholdEdit {
    Keep,
    Set(Option<f64>),
}

struct BindingEdit {
    enabled: bool,
    toolchain_id: Option<String>,
    timeout_ms: Option<i64>,
    decision_threshold: DecisionThresholdEdit,
    multi_ai: Option<MultiAiConfig>,
}

#[derive(Serialize)]
struct RegistryRow {
    toolchain_id: String,
    display_name: String,
    version: String,
    entrypoint: String,
    package_dir: String,
    protocol_version: i64,
    execution_mode: String,
    default_timeout_ms: i64,
    params_json: Option<String>,
    enabled: i64,
}

pub fn call(method: &str, db_path: &Path, params: &Value) -> Result<Value> {
    let write = match method {
        "config.ai_status" => false,
        "config.update_ai" => true,
        _ => return Err(("METHOD_NOT_FOUND", "未知的 AI 绑定操作".into())),
    };
    let config_id = params["config_id"]
        .as_str()
        .filter(|id| !id.starts_with('0') && id.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|id| id.parse::<i64>().ok())
        .filter(|&id| id > 0)
        .ok_or_else(|| invalid("配置编号无效"))?;
    let mut conn =
        crate::database::open_device_settings(db_path, !write).map_err(database_error)?;
    if write {
        let (revision, edit) = binding_edit(params)?;
        update(&mut conn, config_id, revision, edit)
    } else {
        let tx = conn.unchecked_transaction().map_err(database_error)?;
        let (scope, toolchains) = editor_scope(&tx, config_id, true)?;
        let binding = read_binding(&tx, config_id)?;
        let mut wire = binding.wire(config_id, &scope)?;
        wire["toolchains"] = Value::Array(toolchains);
        tx.commit().map_err(database_error)?;
        Ok(wire)
    }
}

/// Capture a local executable identity within the caller's configuration
/// snapshot. An unconfigured or invalid enabled binding must never become
/// a disabled AI requirement. This function only reads SQLite.
pub fn frozen_tool(
    conn: &Connection,
    config_id: i64,
) -> std::result::Result<Option<FrozenAiTool>, String> {
    let binding = read_binding(conn, config_id).map_err(|(_, detail)| detail)?;
    if !binding.is_enabled() {
        return Ok(None);
    }
    let id = binding
        .toolchain_id
        .as_deref()
        .ok_or("已启用 AI 的配置未选择工具链")?;
    let tool = read_registry_row(conn, id)?;
    let timeout_ms = tool.effective_timeout(binding.timeout_ms)?;
    let revision = tool.revision()?;
    tool.into_installed()?;
    Ok(Some(FrozenAiTool {
        toolchain_id: id.to_owned(),
        revision,
        timeout_ms,
    }))
}

/// Read the exact local registry row authorised by the recording snapshot.
/// The current test-level binding is irrelevant after the capture is frozen.
pub fn load_frozen(
    conn: &Connection,
    frozen: &FrozenAiTool,
) -> std::result::Result<InstalledTool, String> {
    if frozen.timeout_ms == 0 || frozen.timeout_ms > MAX_TOOL_TIMEOUT_MS as u64 {
        return Err("录音冻结的 AI 超时无效".into());
    }
    let tool = read_registry_row(conn, &frozen.toolchain_id)?;
    if tool.revision()? != frozen.revision {
        return Err("AI 工具链自录音冻结后已变化".into());
    }
    tool.into_installed()
}

impl Binding {
    fn is_enabled(&self) -> bool {
        self.enabled != 0
    }

    fn revision(&self, scope: &Sha256) -> Result<String> {
        let mut digest = scope.clone();
        digest.update(serde_json::to_vec(self).map_err(database_error)?);
        Ok(format!("{:x}", digest.finalize()))
    }

    fn projected(&self) -> Cow<'_, MultiAiConfig> {
        if let Some(cfg) = &self.multi_ai {
            return Cow::Borrowed(cfg);
        }
        Cow::Owned(MultiAiConfig {
            strategy: MultiAiStrategy::AllPass,
            min_pass_count: None,
            models: self
                .toolchain_id
                .iter()
                .map(|id| MultiAiModelConfig {
                    toolchain_id: id.clone(),
                    enabled: true,
                    is_deciding: true,
                    decision_threshold: self.decision_threshold,
                    timeout_ms: self.timeout_ms.filter(|&ms| valid_timeout(ms).is_some()),
                })
                .collect(),
        })
    }

    fn wire(&self, config_id: i64, scope: &Sha256) -> Result<Value> {
        let timeout_ms = self.timeout_ms.and_then(valid_timeout);
        let cfg = self.projected();
        let mut wire = json!({
            "config_id":config_id.to_string(),
            "revision":self.revision(scope)?,
            "enabled":self.is_enabled(),
            "toolchain_id":self.toolchain_id,
            "timeout_ms":timeout_ms,
            "decision_threshold":self.decision_threshold,
            "strategy":cfg.strategy,
            "min_pass_count":cfg.min_pass_count,
            "models":cfg.models,
            "is_legacy_projected":self.multi_ai.is_none() && self.toolchain_id.is_some(),
        });
        if self.timeout_ms.is_some() && timeout_ms.is_none() {
            wire["detail"] = json!("已保存的 AI 超时无效，请重新填写或使用工具链默认值");
        }
        Ok(wire)
    }
}

fn binding_edit(params: &Value) -> Result<(&str, BindingEdit)> {
    let object = params
        .as_object()
        .ok_or_else(|| invalid("AI 设置必须是对象"))?;
    let multi = object.contains_key("models");
    if object.keys().any(|name| match name.as_str() {
        "config_id" | "revision" | "enabled" | "toolchain_id" | "timeout_ms"
        | "decision_threshold" => false,
        "models" | "strategy" | "min_pass_count" => !multi,
        _ => true,
    }) {
        return Err(invalid("AI 绑定包含不支持的字段"));
    }
    let revision = params["revision"]
        .as_str()
        .filter(|token| {
            token.len() == 64
                && token
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
        .ok_or_else(|| invalid("AI 绑定版本无效"))?;
    let enabled = params["enabled"]
        .as_bool()
        .ok_or_else(|| invalid("需要指定 AI 启用状态"))?;
    if multi {
        let min_pass_count = params
            .get("min_pass_count")
            .ok_or_else(|| invalid("缺少 AI 策略的最少通过数量字段"))?;
        let cfg = MultiAiConfig::parse(&json!({
            "strategy":params["strategy"], "min_pass_count":min_pass_count,
            "models":params["models"],
        }))
        .map_err(invalid)?;
        let primary = primary_mirror(&cfg.models);
        return Ok((
            revision,
            BindingEdit {
                enabled,
                toolchain_id: primary.map(|m| m.toolchain_id.clone()),
                timeout_ms: primary.and_then(|m| m.timeout_ms),
                decision_threshold: DecisionThresholdEdit::Set(
                    primary.and_then(|m| m.decision_threshold),
                ),
                multi_ai: Some(cfg),
            },
        ));
    }
    let toolchain_id = match params.get("toolchain_id") {
        Some(Value::Null) => None,
        Some(Value::String(id)) if valid_id(id) => Some(id.clone()),
        _ => return Err(invalid("AI 工具链编号无效")),
    };
    let timeout_ms = match params.get("timeout_ms") {
        Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_i64()
                .filter(|&timeout| valid_timeout(timeout).is_some())
                .ok_or_else(|| invalid("AI 超时须为正整数毫秒或使用默认值"))?,
        ),
        None => return Err(invalid("需要指定 AI 超时或使用默认值")),
    };
    let decision_threshold = match params.get("decision_threshold") {
        None => DecisionThresholdEdit::Keep,
        Some(Value::Null) => DecisionThresholdEdit::Set(None),
        Some(value) => {
            let threshold = value
                .as_f64()
                .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
                .ok_or_else(|| invalid("AI 判定阈值须为 0 至 1 之间的数值或留空使用默认值"))?;
            DecisionThresholdEdit::Set(Some(threshold))
        }
    };
    Ok((
        revision,
        BindingEdit {
            enabled,
            toolchain_id,
            timeout_ms,
            decision_threshold,
            multi_ai: None,
        },
    ))
}

pub(crate) fn update_params_json(
    existing: Option<&str>,
    desired: Option<f64>,
    multi_ai: Option<&MultiAiConfig>,
) -> Result<String> {
    let raw = existing.filter(|s| !s.trim().is_empty()).unwrap_or("{}");
    let mut map: serde_json::Map<String, Value> = serde_json::from_str(raw)
        .map_err(|_| ("INVALID_SCHEMA", "AI 绑定参数 JSON 无效".into()))?;
    if let Some(cfg) = multi_ai {
        map.insert(MULTI_AI_KEY.into(), json!(cfg));
    } else {
        map.remove(MULTI_AI_KEY);
    }
    match desired {
        Some(threshold) => {
            map.insert("decision_threshold".into(), json!(threshold));
        }
        None => {
            map.remove("decision_threshold");
        }
    }
    let encoded = serde_json::to_string(&Value::Object(map)).map_err(database_error)?;
    if encoded.len() > MAX_PARAMS_BYTES {
        return Err(invalid("AI 绑定参数超出长度限制"));
    }
    Ok(encoded)
}

fn validate_timeout_change(prior: Option<i64>, desired: Option<i64>) -> Result<()> {
    if desired != prior && desired.is_some_and(|ms| ms > MAX_BINDING_TIMEOUT_MS) {
        return Err(invalid("AI 绑定超时须为 1 至 600000 毫秒"));
    }
    Ok(())
}

fn update(
    conn: &mut Connection,
    config_id: i64,
    revision: &str,
    edit: BindingEdit,
) -> Result<Value> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(database_error)?;
    let (scope, _) = editor_scope(&tx, config_id, false)?;
    let columns = table_columns(&tx, "test_config_ai_binding_table")?;
    let (before, before_params) = read_binding_with_params(&tx, config_id, &columns)?;
    if before.revision(&scope)? != revision {
        return Err((
            "STALE_CONFIG",
            "配置或本机 AI 工具链已变化，请重新读取后保存".into(),
        ));
    }
    let changed_tool = edit.toolchain_id != before.toolchain_id;
    if let Some(cfg) = &edit.multi_ai {
        if edit.enabled && !cfg.runnable() {
            return Err(invalid("已启用的 AI 模型或决定项数量不足"));
        }
        let previous = before.projected();
        for model in &cfg.models {
            let id = model.toolchain_id.as_str();
            let prior = previous.models.iter().find(|m| m.toolchain_id == id);
            validate_timeout_change(prior.and_then(|m| m.timeout_ms), model.timeout_ms)?;
            let new_primary = changed_tool && edit.toolchain_id.as_deref() == Some(id);
            if (edit.enabled && model.enabled) || (!edit.enabled && prior.is_none()) {
                validate_installed(&tx, id, model.timeout_ms).map_err(invalid)?;
            } else if prior.is_none() || new_primary {
                // Dormant rows need not run, but neither a new reference nor a
                // changed foreign key may point at a missing registry entry.
                let exists: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM main.ai_toolchain_table
                         WHERE toolchain_id=?1 COLLATE BINARY)",
                        [id],
                        |row| row.get(0),
                    )
                    .map_err(database_error)?;
                if !exists {
                    return Err(invalid("所选本机 AI 工具链不存在"));
                }
            }
        }
    } else {
        validate_timeout_change(before.timeout_ms, edit.timeout_ms)?;
        if edit.enabled || (changed_tool && edit.toolchain_id.is_some()) {
            let id = edit
                .toolchain_id
                .as_deref()
                .ok_or_else(|| invalid("请先选择 AI 工具链"))?;
            validate_installed(&tx, id, edit.timeout_ms).map_err(tool_unavailable)?;
        }
    }

    let threshold = match edit.decision_threshold {
        DecisionThresholdEdit::Keep => before.decision_threshold,
        DecisionThresholdEdit::Set(desired) => desired,
    };
    // Compare the encoded mirrors too: a stale null/invalid threshold is not
    // distinguishable from an absent override in the projected binding.
    let next_params_json = if edit.multi_ai.is_some()
        || before.multi_ai.is_some()
        || threshold != before.decision_threshold
    {
        if !columns.contains("params_json") {
            return Err(("INVALID_SCHEMA", "旧库 AI 绑定表缺少参数字段".into()));
        }
        let encoded =
            update_params_json(before_params.as_deref(), threshold, edit.multi_ai.as_ref())?;
        (Some(&encoded) != before_params.as_ref()).then_some(encoded)
    } else {
        None
    };

    let fields = [
        (
            "enabled",
            (edit.enabled != before.is_enabled())
                .then(|| SqlValue::Integer(i64::from(edit.enabled))),
        ),
        (
            "toolchain_id",
            changed_tool.then(|| {
                edit.toolchain_id
                    .clone()
                    .map_or(SqlValue::Null, SqlValue::Text)
            }),
        ),
        (
            "timeout_ms",
            (edit.timeout_ms != before.timeout_ms)
                .then(|| edit.timeout_ms.map_or(SqlValue::Null, SqlValue::Integer)),
        ),
        ("params_json", next_params_json.clone().map(SqlValue::Text)),
    ];
    let changes: Vec<_> = fields
        .into_iter()
        .filter_map(|(name, value)| value.map(|value| (name, value)))
        .collect();
    if changes.is_empty() {
        let mut wire = before.wire(config_id, &scope)?;
        wire["changed"] = json!(false);
        tx.commit().map_err(database_error)?;
        return Ok(wire);
    }
    let previous_count = tx.total_changes();
    let (affected, row_id) = if let Some(id) = before.row_id {
        let mut assignments: Vec<_> = changes
            .iter()
            .map(|(name, _)| format!("{name}=?"))
            .collect();
        if columns.contains("updated_time") {
            assignments.push("updated_time=datetime('now','+8 hours')".into());
        }
        let values = changes
            .into_iter()
            .map(|(_, value)| value)
            .chain([SqlValue::Integer(config_id), SqlValue::Integer(id)]);
        let affected = tx.execute(
            &format!("UPDATE OR ABORT main.test_config_ai_binding_table SET {} WHERE config_id=? AND binding_id=?",
                assignments.join(",")),
            params_from_iter(values),
        ).map_err(database_error)?;
        (affected, id)
    } else {
        let affected =
            insert_binding(&tx, &columns, config_id, &edit, next_params_json.as_deref())?;
        (affected, tx.last_insert_rowid())
    };
    if affected != 1 || tx.total_changes().checked_sub(previous_count) != Some(1) {
        return Err(side_effect());
    }
    let (saved, saved_params) = read_binding_with_params(&tx, config_id, &columns)?;
    if saved.row_id != Some(row_id)
        || saved.is_enabled() != edit.enabled
        || saved.toolchain_id != edit.toolchain_id
        || saved.timeout_ms != edit.timeout_ms
        || saved.decision_threshold != threshold
        || saved.multi_ai != edit.multi_ai
        || (next_params_json.is_some() && saved_params != next_params_json)
    {
        return Err(side_effect());
    }
    let mut wire = saved.wire(config_id, &scope)?;
    wire["changed"] = json!(true);
    tx.commit().map_err(|error| {
        (
            "COMMIT_UNCERTAIN",
            format!("AI 绑定提交结果待核对（{error}）"),
        )
    })?;
    Ok(wire)
}

fn insert_binding(
    conn: &Connection,
    columns: &BTreeSet<String>,
    config_id: i64,
    edit: &BindingEdit,
    params_override: Option<&str>,
) -> Result<usize> {
    let mut fields = vec!["config_id", "enabled", "toolchain_id", "timeout_ms"];
    let mut bound: Vec<SqlValue> = vec![
        SqlValue::Integer(config_id),
        SqlValue::Integer(i64::from(edit.enabled)),
        edit.toolchain_id
            .clone()
            .map_or(SqlValue::Null, SqlValue::Text),
        edit.timeout_ms.map_or(SqlValue::Null, SqlValue::Integer),
    ];
    let mut placeholders = vec![
        "?1".to_owned(),
        "?2".to_owned(),
        "?3".to_owned(),
        "?4".to_owned(),
    ];
    if columns.contains("params_json") {
        fields.push("params_json");
        bound.push(SqlValue::Text(params_override.unwrap_or("{}").to_owned()));
        placeholders.push(format!("?{}", bound.len()));
    }
    for (column, value) in [
        ("updated_time", "datetime('now','+8 hours')"),
        // This retired column was NOT NULL without a SQL default in older databases.
        ("analysis_window_offset_ms", "0"),
    ] {
        if columns.contains(column) {
            fields.push(column);
            placeholders.push(value.to_owned());
        }
    }
    conn.execute(
        &format!(
            "INSERT OR ABORT INTO main.test_config_ai_binding_table ({}) VALUES ({})",
            fields.join(","),
            placeholders.join(",")
        ),
        params_from_iter(bound),
    )
    .map_err(database_error)
}

fn editor_scope(
    conn: &Connection,
    config_id: i64,
    include_catalog: bool,
) -> Result<(Sha256, Vec<Value>)> {
    let mut digest = Sha256::new();
    digest.update(b"jingchen-ai-binding-v2\0");
    digest.update(config_id.to_le_bytes());
    let mut budget = MAX_REVISION_BYTES;
    hash_config_identity(conn, config_id, &mut digest, &mut budget)?;
    let tools = toolchain_catalog(conn, include_catalog, &mut digest, &mut budget)?;
    Ok((digest, tools))
}

fn hash_config_identity(
    conn: &Connection,
    config_id: i64,
    digest: &mut Sha256,
    budget: &mut usize,
) -> Result<()> {
    let columns = table_columns(conn, "test_config_table")?;
    let identity = optional_projection(
        &columns,
        &["config_name", "created_time", "updated_time"],
        digest,
    );
    let mut statement = conn
        .prepare(&format!(
            "SELECT {identity} FROM main.test_config_table WHERE config_id=?1 LIMIT 2"
        ))
        .map_err(database_error)?;
    let mut rows = statement.query([config_id]).map_err(database_error)?;
    let Some(row) = rows.next().map_err(database_error)? else {
        return Err(("NOT_FOUND", "配置不存在或已删除".into()));
    };
    hash_row(row, digest, budget)?;
    if rows.next().map_err(database_error)?.is_some() {
        return Err(("INVALID_SCHEMA", "旧库存在重复的配置编号".into()));
    }
    Ok(())
}

fn read_binding(conn: &Connection, config_id: i64) -> Result<Binding> {
    let columns = table_columns(conn, "test_config_ai_binding_table")?;
    read_binding_with_params(conn, config_id, &columns).map(|(binding, _)| binding)
}

fn read_binding_with_params(
    conn: &Connection,
    config_id: i64,
    columns: &BTreeSet<String>,
) -> Result<(Binding, Option<String>)> {
    let has_params_json = columns.contains("params_json");
    let query = if has_params_json {
        "SELECT binding_id,enabled,toolchain_id,timeout_ms,params_json
         FROM main.test_config_ai_binding_table WHERE config_id=?1 LIMIT 2"
    } else {
        "SELECT binding_id,enabled,toolchain_id,timeout_ms,NULL AS params_json
         FROM main.test_config_ai_binding_table WHERE config_id=?1 LIMIT 2"
    };
    let mut statement = conn.prepare(query).map_err(database_error)?;
    let mut rows = statement.query([config_id]).map_err(database_error)?;
    let Some(row) = rows.next().map_err(database_error)? else {
        return Ok((Binding::default(), None));
    };
    let params_json = read_text(row, "params_json", MAX_PARAMS_BYTES)
        .map_err(|detail| ("INVALID_SCHEMA", detail))?;
    let multi_ai = parse_multi_ai_from_params(params_json.as_deref(), false)
        .map_err(|detail| ("INVALID_SCHEMA", detail.into()))?;
    let decision_threshold = extract_decision_threshold(params_json.as_deref());
    let binding = Binding {
        row_id: Some(row.get(0).map_err(database_error)?),
        enabled: row.get(1).map_err(database_error)?,
        toolchain_id: read_text(row, "toolchain_id", MAX_ID_BYTES).map_err(database_error)?,
        timeout_ms: row.get(3).map_err(database_error)?,
        decision_threshold,
        multi_ai,
    };
    if rows.next().map_err(database_error)?.is_some() || binding.row_id.is_none_or(|id| id <= 0) {
        return Err((
            "INVALID_SCHEMA",
            "旧库的配置 AI 绑定不唯一或行号无效".into(),
        ));
    }
    Ok((binding, params_json))
}

fn extract_decision_threshold(params_json: Option<&str>) -> Option<f64> {
    let raw = params_json?.trim();
    if raw.is_empty() {
        return None;
    }
    let parsed: Value = serde_json::from_str(raw).ok()?;
    parsed
        .as_object()?
        .get("decision_threshold")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
}

// Table names are module constants at the call sites.
pub(crate) fn table_columns(conn: &Connection, table: &str) -> Result<BTreeSet<String>> {
    let mut statement = conn
        .prepare(&format!("PRAGMA main.table_info({table})"))
        .map_err(database_error)?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(database_error)?;
    columns
        .map(|column| column.map(|name| name.to_ascii_lowercase()))
        .collect::<rusqlite::Result<_>>()
        .map_err(database_error)
}

fn optional_projection(columns: &BTreeSet<String>, fields: &[&str], digest: &mut Sha256) -> String {
    fields
        .iter()
        .map(|&field| {
            let exists = columns.contains(field);
            digest.update([u8::from(exists)]);
            if exists {
                field
            } else {
                "NULL"
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn toolchain_catalog(
    conn: &Connection,
    include_metadata: bool,
    digest: &mut Sha256,
    budget: &mut usize,
) -> Result<Vec<Value>> {
    // Private recipe values are consumed only by the revision. Older tables
    // can list metadata even if their runtime recipe is incomplete.
    let columns = table_columns(conn, "ai_toolchain_table")?;
    let recipe = optional_projection(
        &columns,
        &[
            "entrypoint",
            "package_dir",
            "protocol_version",
            "params_json",
        ],
        digest,
    );
    let mut stmt = conn
        .prepare(&format!(
            "SELECT toolchain_id,display_name,version,execution_mode,default_timeout_ms,enabled,{recipe}
             FROM main.ai_toolchain_table ORDER BY toolchain_id COLLATE BINARY LIMIT ?1"
        ))
        .map_err(database_error)?;
    let mut rows = stmt
        .query([(MAX_TOOLS + 1) as i64])
        .map_err(database_error)?;
    let mut result = Vec::new();
    let mut metadata_budget = MAX_CATALOG_BYTES;
    let mut count = 0;
    while let Some(row) = rows.next().map_err(database_error)? {
        if count == MAX_TOOLS {
            return Err(catalog_too_large());
        }
        count += 1;
        hash_row(row, digest, budget)?;
        if !include_metadata {
            continue;
        }
        let id = required_text(row, "toolchain_id", MAX_ID_BYTES).map_err(database_error)?;
        let name = read_text(row, "display_name", MAX_TEXT_BYTES)
            .map_err(database_error)?
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| id.clone());
        let version = read_text(row, "version", MAX_TEXT_BYTES)
            .map_err(database_error)?
            .unwrap_or_default();
        let mode = read_text(row, "execution_mode", MAX_TEXT_BYTES)
            .map_err(database_error)?
            .unwrap_or_default();
        let timeout = row
            .get_ref("default_timeout_ms")
            .map_err(database_error)?
            .as_i64()
            .ok()
            .and_then(valid_timeout);
        let enabled = row
            .get_ref("enabled")
            .map_err(database_error)?
            .as_i64()
            .is_ok_and(|value| value != 0);
        let bytes = (id.len() + name.len() + version.len() + mode.len())
            .saturating_mul(6)
            .saturating_add(160);
        metadata_budget = metadata_budget
            .checked_sub(bytes)
            .ok_or_else(catalog_too_large)?;
        let mut item = json!({
            "toolchain_id":id, "display_name":name, "version":version,
            "execution_mode":mode, "default_timeout_ms":timeout, "enabled":enabled,
        });
        if columns.contains("params_json") {
            let params_text =
                read_text(row, "params_json", MAX_PARAMS_BYTES).map_err(database_error)?;
            if let Some(value) = extract_decision_threshold(params_text.as_deref()) {
                item["default_decision_threshold"] = json!(value);
            }
        }
        result.push(item);
    }
    Ok(result)
}

pub(crate) fn hash_row(row: &Row<'_>, digest: &mut Sha256, budget: &mut usize) -> Result<()> {
    digest.update([0xff]);
    for index in 0..row.as_ref().column_count() {
        let value = row.get_ref(index).map_err(database_error)?;
        let bytes = match value {
            ValueRef::Text(value) | ValueRef::Blob(value) => value.len(),
            _ => 8,
        };
        *budget = budget
            .checked_sub(bytes.saturating_add(9))
            .ok_or_else(catalog_too_large)?;
        match value {
            ValueRef::Null => digest.update([0]),
            ValueRef::Integer(value) => {
                digest.update([1]);
                digest.update(value.to_le_bytes());
            }
            ValueRef::Real(value) => {
                digest.update([2]);
                digest.update(value.to_bits().to_le_bytes());
            }
            ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
                digest.update([if matches!(value, ValueRef::Text(_)) {
                    3
                } else {
                    4
                }]);
                digest.update((bytes.len() as u64).to_le_bytes());
                digest.update(bytes);
            }
        }
    }
    Ok(())
}

fn catalog_too_large() -> Error {
    ("AI_CATALOG_TOO_LARGE", "AI 工具链目录超出读取范围".into())
}

fn read_registry_row(conn: &Connection, id: &str) -> std::result::Result<RegistryRow, String> {
    if !valid_id(id) {
        return Err("AI 工具链编号无效".into());
    }
    let db_error = |error: rusqlite::Error| format!("无法读取本机 AI 工具链（{error}）");
    let mut stmt = conn
        .prepare(
            "SELECT toolchain_id,display_name,version,entrypoint,package_dir,protocol_version,
            execution_mode,default_timeout_ms,params_json,enabled
         FROM main.ai_toolchain_table WHERE toolchain_id=?1 COLLATE BINARY LIMIT 2",
        )
        .map_err(db_error)?;
    let mut rows = stmt.query([id]).map_err(db_error)?;
    let row = rows
        .next()
        .map_err(db_error)?
        .ok_or("所选本机 AI 工具链不存在")?;
    let tool = RegistryRow {
        toolchain_id: required_text(row, "toolchain_id", MAX_ID_BYTES)?,
        display_name: required_text(row, "display_name", MAX_TEXT_BYTES)?,
        version: read_text(row, "version", MAX_TEXT_BYTES)?.unwrap_or_default(),
        entrypoint: required_text(row, "entrypoint", MAX_TEXT_BYTES)?,
        package_dir: required_text(row, "package_dir", MAX_TEXT_BYTES)?,
        protocol_version: row.get("protocol_version").map_err(db_error)?,
        execution_mode: required_text(row, "execution_mode", MAX_TEXT_BYTES)?,
        default_timeout_ms: row.get("default_timeout_ms").map_err(db_error)?,
        params_json: read_text(row, "params_json", MAX_PARAMS_BYTES)?,
        enabled: row.get("enabled").map_err(db_error)?,
    };
    if tool.toolchain_id != id || rows.next().map_err(db_error)?.is_some() {
        return Err("旧库中的 AI 工具链编号不唯一".into());
    }
    Ok(tool)
}

impl RegistryRow {
    fn revision(&self) -> std::result::Result<String, String> {
        revision("jingchen-local-ai-toolchain-v1", self)
    }

    fn effective_timeout(&self, override_ms: Option<i64>) -> std::result::Result<u64, String> {
        valid_timeout(self.default_timeout_ms).ok_or("本机 AI 工具链的默认超时无效")?;
        valid_timeout(override_ms.unwrap_or(self.default_timeout_ms))
            .ok_or_else(|| "配置 AI 超时无效".into())
    }

    fn into_installed(self) -> std::result::Result<InstalledTool, String> {
        if self.enabled == 0 {
            return Err("所选本机 AI 工具链已停用".into());
        }
        let (package_dir, params) = runtime_recipe(
            &self.entrypoint,
            &self.package_dir,
            self.protocol_version,
            &self.execution_mode,
            self.default_timeout_ms,
            self.params_json.as_deref(),
        )?;
        let display_name = if self.display_name.is_empty() {
            self.toolchain_id
        } else {
            self.display_name
        };
        Ok(InstalledTool {
            entrypoint: self.entrypoint,
            package_dir,
            execution_mode: self.execution_mode,
            display_name,
            version: self.version,
            params,
        })
    }
}

pub(crate) fn runtime_recipe(
    entrypoint: &str,
    package_dir: &str,
    protocol_version: i64,
    execution_mode: &str,
    default_timeout_ms: i64,
    params_json: Option<&str>,
) -> std::result::Result<(PathBuf, Value), String> {
    if protocol_version != 1 || !matches!(execution_mode, "resident_process" | "oneshot_process") {
        return Err("本机 AI 工具链的执行模式或协议版本不受支持".into());
    }
    valid_timeout(default_timeout_ms).ok_or("本机 AI 工具链的默认超时无效")?;
    let package_dir = PathBuf::from(package_dir);
    if entrypoint.trim().is_empty() || !package_dir.is_absolute() {
        return Err("本机 AI 工具链的启动命令或程序目录无效".into());
    }
    let text = params_json
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or("{}");
    let params: Value = serde_json::from_str(text).map_err(|_| "本机 AI 工具链的参数 JSON 无效")?;
    if !params.is_object() {
        return Err("本机 AI 工具链参数须为 JSON 对象".into());
    }
    Ok((package_dir, params))
}

fn validate_installed(
    conn: &Connection,
    id: &str,
    timeout_override: Option<i64>,
) -> std::result::Result<(), String> {
    let tool = read_registry_row(conn, id)?;
    tool.effective_timeout(timeout_override)?;
    tool.into_installed()?;
    Ok(())
}

pub(crate) fn usable_tool(conn: &Connection, id: &str, timeout_override: Option<i64>) -> bool {
    validate_installed(conn, id, timeout_override).is_ok()
}

pub(crate) fn read_text(
    row: &Row<'_>,
    field: &str,
    limit: usize,
) -> std::result::Result<Option<String>, String> {
    let raw = row
        .get_ref(field)
        .map_err(|_| format!("AI 字段 {field} 缺失"))?
        .as_str_or_null()
        .map_err(|_| format!("AI 字段 {field} 不是有效文本"))?;
    if raw.is_some_and(|value| value.len() > limit || value.contains('\0')) {
        return Err(format!("AI 字段 {field} 过长或含有无效字符"));
    }
    Ok(raw.map(str::to_owned))
}

fn required_text(row: &Row<'_>, field: &str, limit: usize) -> std::result::Result<String, String> {
    read_text(row, field, limit)?.ok_or_else(|| format!("AI 字段 {field} 未设置"))
}

pub(crate) fn valid_id(id: &str) -> bool {
    !id.trim().is_empty() && id.len() <= MAX_ID_BYTES && !id.contains('\0')
}

fn valid_timeout(timeout: i64) -> Option<u64> {
    (1..=MAX_TOOL_TIMEOUT_MS)
        .contains(&timeout)
        .then_some(timeout as u64)
}

fn revision(tag: &str, data: &impl Serialize) -> std::result::Result<String, String> {
    let bytes = serde_json::to_vec(&(tag, data)).map_err(|error| error.to_string())?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn invalid(detail: impl Into<String>) -> Error {
    ("INVALID_ARGUMENT", detail.into())
}

fn tool_unavailable(detail: String) -> Error {
    ("AI_TOOL_UNAVAILABLE", detail)
}

fn database_error(error: impl std::fmt::Display) -> Error {
    (
        "DATABASE_ERROR",
        format!("无法读取或保存 AI 绑定（{error}）"),
    )
}

fn side_effect() -> Error {
    (
        "UNEXPECTED_SIDE_EFFECT",
        "AI 绑定写入产生额外修改，事务已回滚".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    const CONFIG_ID: i64 = 9_007_199_254_740_993;
    const ID: &str = "9-local-AI";

    fn fixture() -> (tempfile::TempDir, Connection) {
        let directory = tempfile::tempdir().unwrap();
        let conn = Connection::open(directory.path().join("ai.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY);
             INSERT INTO test_config_table VALUES (9007199254740992),(9007199254740993),(1);
             CREATE TABLE ai_toolchain_table(
                toolchain_id TEXT PRIMARY KEY, display_name TEXT, version TEXT, entrypoint TEXT,
                package_dir TEXT, protocol_version INTEGER, execution_mode TEXT, default_timeout_ms INTEGER,
                params_json TEXT, enabled INTEGER, description TEXT
             );
             CREATE TABLE test_config_ai_binding_table(
                binding_id INTEGER PRIMARY KEY, config_id INTEGER NOT NULL UNIQUE REFERENCES test_config_table,
                enabled INTEGER NOT NULL, toolchain_id TEXT REFERENCES ai_toolchain_table, timeout_ms INTEGER,
                analysis_window_offset_ms INTEGER NOT NULL, params_json TEXT NOT NULL,
                score_threshold REAL, updated_time TEXT NOT NULL, extra TEXT DEFAULT 'keep'
             );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ai_toolchain_table VALUES
                (?1,'Local Label','2.0','private-entry --arg SECRET',?2,1,'resident_process',7777,
                 '{\"model_threshold\":0.5}',1,'secret description'),
                ('disabled','Disabled','', 'unused command',?2,1,'oneshot_process',-1,'{}',0,'')",
            params![
                ID,
                directory
                    .path()
                    .join("not-installed-on-disk")
                    .to_str()
                    .unwrap()
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO test_config_ai_binding_table VALUES
                (99,?1,0,?2,700000,250,'{\"portable\":\"do not use\"}',0.8,'old','original')",
            params![CONFIG_ID, ID],
        )
        .unwrap();
        (directory, conn)
    }

    fn status(db_path: &Path, id: i64) -> Value {
        call(
            "config.ai_status",
            db_path,
            &json!({"config_id":id.to_string()}),
        )
        .unwrap()
    }

    fn edit(
        db_path: &Path,
        before: &Value,
        enabled: bool,
        tool: Option<&str>,
        timeout: Option<i64>,
    ) -> Result<Value> {
        call(
            "config.update_ai",
            db_path,
            &json!({
                "config_id":before["config_id"], "revision":before["revision"], "enabled":enabled,
                "toolchain_id":tool, "timeout_ms":timeout,
            }),
        )
    }

    fn model(id: &str, enabled: bool, deciding: bool) -> Value {
        json!({"toolchain_id":id, "enabled":enabled, "is_deciding":deciding,
               "decision_threshold":null, "timeout_ms":null})
    }

    #[test]
    fn parser_limits_opaque_compatibility_to_legacy_registry_text() {
        for raw in [None, Some(" \n"), Some(r#"{"keep":true}"#)] {
            assert_eq!(parse_multi_ai_from_params(raw, false), Ok(None));
        }
        assert_eq!(
            parse_multi_ai_from_params(Some("keep-first"), true),
            Ok(None)
        );
        assert!(parse_multi_ai_from_params(Some("keep-first"), false).is_err());
        for raw in [
            "  {broken",
            "opaque multi_ai_v1",
            "null",
            "[]",
            r#"{"multi_ai_v1":null}"#,
            &"x".repeat(MAX_PARAMS_BYTES + 1),
        ] {
            assert!(parse_multi_ai_from_params(Some(raw), true).is_err());
        }
        let full = format!("{{}}{}", " ".repeat(MAX_PARAMS_BYTES - 2));
        assert_eq!(parse_multi_ai_from_params(Some(&full), false), Ok(None));
    }

    #[test]
    fn parser_rejects_malformed_models_and_strategies_but_accepts_repairable_drafts() {
        let parse = |value: &Value| {
            parse_multi_ai_from_params(Some(&json!({"multi_ai_v1":value}).to_string()), false)
        };
        let valid = json!({"strategy":"at_least_n", "min_pass_count":16,
                           "models":[model(ID, true, true)]});
        let cfg = parse(&valid).unwrap().unwrap();
        assert_eq!(json!(cfg), valid);
        for (field, value) in [
            ("unknown", json!(true)),
            ("strategy", json!("other")),
            ("min_pass_count", json!(null)),
            ("min_pass_count", json!(0)),
            ("min_pass_count", json!(17)),
            ("min_pass_count", json!(1.5)),
            ("strategy", json!("all_pass")),
            ("strategy", json!("any_pass")),
            ("models", json!(null)),
            ("models", json!([[ID, true, true, null, null]])),
            (
                "models",
                json!([model(ID, true, true), model(ID, false, false)]),
            ),
            (
                "models",
                json!((0..17)
                    .map(|i| model(&i.to_string(), true, true))
                    .collect::<Vec<_>>()),
            ),
        ] {
            let mut bad = valid.clone();
            bad[field] = value;
            assert!(parse(&bad).is_err(), "{bad}");
        }
        for (field, value) in [
            ("unknown", json!(true)),
            ("enabled", json!(1)),
            ("is_deciding", json!(null)),
            ("toolchain_id", json!("  ")),
            ("toolchain_id", json!("a\0b")),
            ("toolchain_id", json!("a".repeat(MAX_ID_BYTES + 1))),
            ("timeout_ms", json!(-1)),
            ("timeout_ms", json!(0)),
            ("timeout_ms", json!(0.5)),
            ("decision_threshold", json!(-0.1)),
            ("decision_threshold", json!(1.1)),
            ("decision_threshold", json!("NaN")),
        ] {
            let mut bad = valid.clone();
            bad["models"][0][field] = value;
            assert!(parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn mirror_prefers_first_enabled_decider_then_enabled_advisor_then_first_draft() {
        let mut models: Vec<MultiAiModelConfig> = serde_json::from_value(json!([
            model("off", false, true),
            model("advisor", true, false),
            model("one", true, true),
            model("two", true, true),
        ]))
        .unwrap();
        assert_eq!(primary_mirror(&models).unwrap().toolchain_id, "one");
        models.truncate(2);
        assert_eq!(primary_mirror(&models).unwrap().toolchain_id, "advisor");
        models[1].enabled = false;
        assert_eq!(primary_mirror(&models).unwrap().toolchain_id, "off");
        assert_eq!(primary_mirror(&[]), None);
    }

    #[test]
    fn status_projects_legacy_models_and_only_exposes_configured_catalog_defaults() {
        let (directory, conn) = fixture();
        let path = directory.path().join("ai.db");
        let empty = status(&path, 1);
        assert_eq!(empty["models"], json!([]));
        assert_eq!(empty["is_legacy_projected"], false);
        assert_eq!(empty["strategy"], "all_pass");
        assert_eq!(empty.get("min_pass_count"), Some(&Value::Null));
        assert!(empty["toolchains"][0]
            .get("default_decision_threshold")
            .is_none());

        conn.execute_batch(
            r#"UPDATE test_config_ai_binding_table SET enabled=1,timeout_ms=15000,
                    params_json='{"decision_threshold":0.6,"keep":1}';
               UPDATE ai_toolchain_table SET params_json='{"decision_threshold":0.45,"secret":1}'
                    WHERE enabled=1;"#,
        )
        .unwrap();
        let legacy = status(&path, CONFIG_ID);
        assert_eq!(legacy["is_legacy_projected"], true);
        assert_eq!(legacy["strategy"], "all_pass");
        assert_eq!(legacy.get("min_pass_count"), Some(&Value::Null));
        assert_eq!(
            legacy["models"],
            json!([{
                "toolchain_id": ID, "enabled": true, "is_deciding": true,
                "decision_threshold": 0.6, "timeout_ms": 15000,
            }])
        );
        assert_eq!(legacy["toolchains"][0]["default_decision_threshold"], 0.45);
        assert!(!legacy.to_string().contains("secret"));
        let disabled = edit(&path, &legacy, false, Some(ID), Some(15000)).unwrap();
        assert_eq!(disabled["models"], legacy["models"]);
    }

    #[test]
    fn invalid_saved_params_block_status_and_update_before_revision_check() {
        let (directory, conn) = fixture();
        let path = directory.path().join("ai.db");
        let before = status(&path, CONFIG_ID);
        for raw in [
            r#"{"multi_ai_v1":null}"#,
            r#"{"multi_ai_v1":{"bad":1}}"#,
            r#"{"multi_ai_v1":false}"#,
            "keep-first",
            "[]",
            "null",
            "{",
            &" ".repeat(MAX_PARAMS_BYTES + 1),
        ] {
            conn.execute(
                "UPDATE test_config_ai_binding_table SET params_json=?1",
                [raw],
            )
            .unwrap();
            assert_eq!(
                call(
                    "config.ai_status",
                    &path,
                    &json!({"config_id":CONFIG_ID.to_string()})
                )
                .unwrap_err()
                .0,
                "INVALID_SCHEMA"
            );
            assert_eq!(
                edit(&path, &before, false, None, None).unwrap_err().0,
                "INVALID_SCHEMA"
            );
        }
    }

    fn add_tool(conn: &Connection, id: &str) {
        conn.execute(
            "INSERT INTO ai_toolchain_table SELECT ?1,?1,version,entrypoint,package_dir,
             protocol_version,execution_mode,default_timeout_ms,params_json,enabled,description
             FROM ai_toolchain_table WHERE toolchain_id=?2",
            (id, ID),
        )
        .unwrap();
    }

    fn multi_request(before: &Value, enabled: bool, models: Value) -> Value {
        json!({"config_id":before["config_id"], "revision":before["revision"], "enabled":enabled,
               "strategy":"all_pass", "min_pass_count":null, "models":models})
    }

    fn saved_params(conn: &Connection) -> Value {
        let raw: String = conn
            .query_row(
                "SELECT params_json FROM test_config_ai_binding_table WHERE binding_id=99",
                [],
                |row| row.get(0),
            )
            .unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    fn omit_nullable_field(cfg: &mut Value, field: &str) {
        let target = if field == "min_pass_count" {
            cfg
        } else {
            &mut cfg["models"][1]
        };
        assert_eq!(
            target.as_object_mut().unwrap().remove(field),
            Some(Value::Null)
        );
    }

    #[test]
    fn multi_rpc_requires_explicit_nullable_fields_even_on_disabled_models() {
        let (directory, conn) = fixture();
        let path = directory.path().join("ai.db");
        let mut request = multi_request(
            &status(&path, CONFIG_ID),
            true,
            json!([model(ID, true, true), model("disabled", false, false)]),
        );
        let saved = call("config.update_ai", &path, &request).unwrap();
        request["revision"] = saved["revision"].clone();
        let before = saved_params(&conn);
        for field in ["min_pass_count", "decision_threshold", "timeout_ms"] {
            let mut incomplete = request.clone();
            omit_nullable_field(&mut incomplete, field);
            assert_eq!(
                call("config.update_ai", &path, &incomplete)
                    .expect_err(field)
                    .0,
                "INVALID_ARGUMENT",
                "missing {field}"
            );
        }
        assert_eq!(saved_params(&conn), before);
    }

    #[test]
    fn persisted_multi_requires_explicit_nullable_fields_on_read_and_write() {
        let (directory, conn) = fixture();
        let path = directory.path().join("ai.db");
        let before = status(&path, CONFIG_ID);
        for field in ["min_pass_count", "decision_threshold", "timeout_ms"] {
            let mut params = json!({"multi_ai_v1":{
                "strategy":"any_pass", "min_pass_count":null,
                "models":[model(ID,true,true),model("disabled",false,false)]
            }});
            omit_nullable_field(&mut params["multi_ai_v1"], field);
            conn.execute(
                "UPDATE test_config_ai_binding_table SET params_json=?1",
                [params.to_string()],
            )
            .unwrap();
            let query = json!({"config_id":CONFIG_ID.to_string()});
            assert_eq!(
                call("config.ai_status", &path, &query).expect_err(field).0,
                "INVALID_SCHEMA",
                "missing {field}"
            );
            assert_eq!(
                edit(&path, &before, false, None, None).unwrap_err().0,
                "INVALID_SCHEMA",
                "missing {field}"
            );
            assert_eq!(saved_params(&conn), params);
        }
    }

    #[test]
    fn multi_save_round_trips_mirrors_rejects_stale_reorder_and_converts_back_to_legacy() {
        let (directory, conn) = fixture();
        let path = directory.path().join("ai.db");
        add_tool(&conn, "advisor");
        add_tool(&conn, "other");
        let before = status(&path, CONFIG_ID);
        let mut req = multi_request(
            &before,
            true,
            json!([
                model("advisor", true, false),
                model(ID, true, true),
                model("other", true, true),
            ]),
        );
        req["strategy"] = json!("at_least_n");
        req["min_pass_count"] = json!(2);
        req["models"][1]["decision_threshold"] = json!(0.65);
        req["models"][1]["timeout_ms"] = json!(700000);
        req["models"][2]["timeout_ms"] = json!(600000);
        // Redundant mirrors cannot override the ordered models.
        req["toolchain_id"] = json!("other");
        req["timeout_ms"] = json!(5000);
        req["decision_threshold"] = json!(0.4);
        let save = |request: &Value| call("config.update_ai", &path, request);
        let saved = save(&req).unwrap();
        assert_eq!(saved["changed"], true);
        assert_eq!(saved["is_legacy_projected"], false);
        assert_eq!(saved["enabled"], true);
        assert_eq!(saved["toolchain_id"], ID);
        assert_eq!(saved["timeout_ms"], 700000);
        assert_eq!(saved["decision_threshold"], 0.65);
        assert_eq!(saved["models"], req["models"]);
        assert_eq!(saved["strategy"], "at_least_n");
        assert_eq!(saved["min_pass_count"], 2);
        assert_eq!(
            saved_params(&conn),
            json!({
                "portable":"do not use", "decision_threshold":0.65,
                "multi_ai_v1":{"strategy":"at_least_n", "min_pass_count":2, "models":req["models"]},
            })
        );
        let reopened = status(&path, CONFIG_ID);
        for (key, value) in saved.as_object().unwrap() {
            if key != "changed" {
                assert_eq!(&reopened[key], value, "{key}");
            }
        }
        req["revision"] = saved["revision"].clone();
        assert_eq!(save(&req).unwrap()["changed"], false);
        let stale = req.clone();
        req["models"].as_array_mut().unwrap().swap(0, 1);
        let reordered = save(&req).unwrap();
        assert_eq!(reordered["toolchain_id"], ID);
        assert_ne!(reordered["revision"], saved["revision"]);
        assert_eq!(save(&stale).unwrap_err().0, "STALE_CONFIG");
        req["revision"] = reordered["revision"].clone();
        req["enabled"] = json!(false);
        let off = save(&req).unwrap();
        assert_eq!(off["models"], reordered["models"]);
        assert_eq!(off["strategy"], "at_least_n");
        assert_eq!(off["min_pass_count"], 2);
        let legacy = edit(&path, &off, false, Some(ID), Some(700000)).unwrap();
        assert_eq!(legacy["changed"], true);
        assert_eq!(legacy["is_legacy_projected"], true);
        assert_eq!(
            saved_params(&conn),
            json!({"portable":"do not use", "decision_threshold":0.65})
        );
    }

    #[test]
    fn disabled_drafts_preserve_missing_references_but_cannot_promote_a_missing_primary() {
        let (directory, conn) = fixture();
        let path = directory.path().join("ai.db");
        conn.execute_batch(
            "PRAGMA foreign_keys=OFF;
             UPDATE test_config_ai_binding_table SET enabled=1,toolchain_id='missing';
             PRAGMA foreign_keys=ON;",
        )
        .unwrap();
        let before = status(&path, CONFIG_ID);
        let save = |req: &Value| call("config.update_ai", &path, req);
        let mut req = multi_request(&before, false, before["models"].clone());
        req["strategy"] = json!("at_least_n");
        req["min_pass_count"] = json!(2);
        let off = save(&req).unwrap();
        assert_eq!(off["enabled"], false);
        assert_eq!(off["models"], before["models"]);
        req["revision"] = off["revision"].clone();
        req["models"]
            .as_array_mut()
            .unwrap()
            .insert(0, model(ID, true, true));
        let moved = save(&req).unwrap();
        assert_eq!(moved["toolchain_id"], ID);
        req["revision"] = moved["revision"].clone();
        req["enabled"] = json!(true);
        assert_eq!(save(&req).unwrap_err().0, "INVALID_ARGUMENT");
        req["enabled"] = json!(false);
        req["models"].as_array_mut().unwrap().swap(0, 1);
        assert_eq!(save(&req).unwrap_err().0, "INVALID_ARGUMENT");
        assert_eq!(status(&path, CONFIG_ID)["revision"], moved["revision"]);
    }

    #[test]
    fn multi_edit_checks_new_references_and_each_enabled_recipe_without_requiring_deciders() {
        let (directory, conn) = fixture();
        let path = directory.path().join("ai.db");
        add_tool(&conn, "broken");
        conn.execute_batch(
            "UPDATE ai_toolchain_table SET default_timeout_ms=0 WHERE toolchain_id='broken';
             UPDATE ai_toolchain_table SET default_timeout_ms=100 WHERE toolchain_id='disabled';",
        )
        .unwrap();
        let before = status(&path, 1);
        let save = |req: &Value| call("config.update_ai", &path, req);
        for id in ["missing", "disabled", "broken"] {
            for enabled in [true, false] {
                let req = multi_request(
                    &before,
                    enabled,
                    json!([model(ID, true, false), model(id, enabled, true),]),
                );
                assert_eq!(save(&req).unwrap_err().0, "INVALID_ARGUMENT", "{req}");
            }
        }
        let mut req = multi_request(
            &before,
            true,
            json!([model("missing", false, true), model(ID, true, false),]),
        );
        assert_eq!(save(&req).unwrap_err().0, "INVALID_ARGUMENT");
        req["models"][0] = model("disabled", false, true);
        req["strategy"] = json!("any_pass");
        let saved = save(&req).unwrap();
        assert_eq!(saved["toolchain_id"], ID);
        assert_eq!(saved["enabled"], true);
        assert_eq!(saved["strategy"], "any_pass");
        req["revision"] = saved["revision"].clone();
        req["enabled"] = json!(false);
        req["models"][1]["enabled"] = json!(false);
        let draft = save(&req).unwrap();
        assert_eq!(draft["toolchain_id"], "disabled");
        let empty = save(&multi_request(&draft, false, json!([]))).unwrap();
        assert_eq!(empty["toolchain_id"], Value::Null);
        assert_eq!(empty["models"], json!([]));
        assert_eq!(empty["is_legacy_projected"], false);
    }

    #[test]
    fn multi_edit_rejects_invalid_values_including_transferred_legacy_timeout_without_writes() {
        let (directory, conn) = fixture();
        let path = directory.path().join("ai.db");
        add_tool(&conn, "other");
        let before = status(&path, CONFIG_ID);
        let reject = |req: &Value| {
            assert_eq!(
                call("config.update_ai", &path, req).unwrap_err().0,
                "INVALID_ARGUMENT",
                "{req}"
            );
        };
        for enabled in [false, true] {
            for models in [
                json!(null),
                json!([model(ID, true, true), model(ID, false, true)]),
                json!((0..17)
                    .map(|i| model(&i.to_string(), true, true))
                    .collect::<Vec<_>>()),
            ] {
                reject(&multi_request(&before, enabled, models));
            }
            for (field, value) in [
                ("toolchain_id", json!("")),
                ("decision_threshold", json!(-0.01)),
                ("decision_threshold", json!(1.01)),
                ("timeout_ms", json!(0)),
                ("timeout_ms", json!(600001)),
                ("timeout_ms", json!(700000)),
                ("extra", json!(1)),
            ] {
                let mut req = multi_request(
                    &before,
                    enabled,
                    json!([model(ID, true, true), model("other", false, true)]),
                );
                req["models"][1][field] = value;
                reject(&req);
            }
            let mut req = multi_request(&before, enabled, before["models"].clone());
            req["models"][0]["timeout_ms"] = json!(700001);
            reject(&req);
            req["models"][0]["timeout_ms"] = json!(null);
            for (strategy, n) in [
                ("all_pass", json!(1)),
                ("any_pass", json!(1)),
                ("invalid", json!(null)),
                ("at_least_n", json!(0)),
                ("at_least_n", json!(17)),
                ("at_least_n", json!(null)),
            ] {
                req["strategy"] = json!(strategy);
                req["min_pass_count"] = n;
                reject(&req);
            }
        }
        reject(&multi_request(&before, true, json!([])));
        reject(&multi_request(
            &before,
            true,
            json!([model(ID, false, true)]),
        ));
        let mut req = multi_request(
            &before,
            true,
            json!([model(ID, true, false), model("other", false, true)]),
        );
        req["strategy"] = json!("at_least_n");
        req["min_pass_count"] = json!(1);
        reject(&req);
        req["models"][0]["is_deciding"] = json!(true);
        req["min_pass_count"] = json!(2);
        reject(&req);
        assert_eq!(status(&path, CONFIG_ID), before);
        assert_eq!(saved_params(&conn), json!({"portable":"do not use"}));
    }

    #[test]
    fn multi_save_accepts_the_full_sixteen_model_boundary_and_repairs_stale_mirrors() {
        let (directory, conn) = fixture();
        let path = directory.path().join("ai.db");
        let mut models = Vec::new();
        for i in 0..17 {
            let id = format!("model-{i}");
            add_tool(&conn, &id);
            models.push(model(&id, true, true));
        }
        let before = status(&path, CONFIG_ID);
        let save = |req: &Value| call("config.update_ai", &path, req);
        assert_eq!(
            save(&multi_request(&before, true, json!(models)))
                .unwrap_err()
                .0,
            "INVALID_ARGUMENT"
        );
        models.pop();
        models[0]["timeout_ms"] = json!(1);
        models[1]["decision_threshold"] = json!(0.0);
        models[2]["decision_threshold"] = json!(1.0);
        let mut req = multi_request(&before, true, json!(models));
        req["strategy"] = json!("at_least_n");
        req["min_pass_count"] = json!(16);
        let saved = save(&req).unwrap();
        assert_eq!(saved["models"], req["models"]);
        assert_eq!(saved["timeout_ms"], 1);
        conn.execute_batch(
            "UPDATE test_config_ai_binding_table SET
             params_json=json_set(params_json,'$.decision_threshold','invalid')",
        )
        .unwrap();
        req["revision"] = status(&path, CONFIG_ID)["revision"].clone();
        save(&req).unwrap();
        assert!(saved_params(&conn).get("decision_threshold").is_none());
    }

    #[test]
    fn multi_edit_rolls_back_trigger_writes_and_refuses_oversize_or_missing_params_storage() {
        let (directory, conn) = fixture();
        let path = directory.path().join("ai.db");
        let save = || {
            let req = multi_request(
                &status(&path, CONFIG_ID),
                true,
                json!([model(ID, true, true)]),
            );
            call("config.update_ai", &path, &req).unwrap_err().0
        };
        conn.execute_batch(
            "CREATE TRIGGER extra AFTER UPDATE ON test_config_ai_binding_table
             BEGIN UPDATE ai_toolchain_table SET enabled=0; END;",
        )
        .unwrap();
        assert_eq!(save(), "UNEXPECTED_SIDE_EFFECT");
        assert_eq!(saved_params(&conn), json!({"portable":"do not use"}));
        conn.execute_batch("DROP TRIGGER extra").unwrap();
        let large = json!({"keep":"a".repeat(MAX_PARAMS_BYTES - 20)});
        conn.execute(
            "UPDATE test_config_ai_binding_table SET params_json=?1",
            [large.to_string()],
        )
        .unwrap();
        assert_eq!(save(), "INVALID_ARGUMENT");
        assert_eq!(saved_params(&conn), large);
        conn.execute_batch("ALTER TABLE test_config_ai_binding_table DROP COLUMN params_json")
            .unwrap();
        assert_eq!(save(), "INVALID_SCHEMA");
    }

    #[test]
    fn binding_status_and_update_keep_exact_id_and_private_legacy_fields() {
        let (directory, conn) = fixture();
        let path = directory.path().join("ai.db");
        let before = status(&path, CONFIG_ID);
        assert_eq!(before["config_id"], "9007199254740993");
        assert_eq!(before["toolchain_id"], ID);
        assert_eq!(before["timeout_ms"], 700000);
        assert_eq!(
            before["toolchains"][0],
            json!({
                "toolchain_id":ID, "display_name":"Local Label", "version":"2.0",
                "execution_mode":"resident_process", "default_timeout_ms":7777, "enabled":true,
            })
        );
        assert_eq!(before["toolchains"][1]["default_timeout_ms"], Value::Null);
        assert_eq!(before["toolchains"][1]["enabled"], false);
        assert!(!before.to_string().contains("SECRET"));

        let saved = edit(&path, &before, true, Some(ID), Some(700000)).unwrap();
        assert_eq!(saved["changed"], true);
        assert_ne!(saved["revision"], before["revision"]);
        assert_eq!(
            edit(&path, &saved, true, Some(ID), Some(700001))
                .unwrap_err()
                .0,
            "INVALID_ARGUMENT"
        );
        assert_eq!(
            edit(&path, &saved, true, Some(ID), Some(700000)).unwrap()["changed"],
            false
        );
        assert_eq!(
            edit(&path, &before, false, None, None).unwrap_err().0,
            "STALE_CONFIG"
        );
        let preserved: (i64, String, f64, String) = conn
            .query_row(
                "SELECT analysis_window_offset_ms,params_json,score_threshold,extra
             FROM test_config_ai_binding_table WHERE binding_id=99",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            preserved,
            (
                250,
                "{\"portable\":\"do not use\"}".into(),
                0.8,
                "original".into()
            )
        );
    }

    #[test]
    fn first_binding_uses_legacy_defaults_and_untrusted_params_are_rejected() {
        let (directory, conn) = fixture();
        let path = directory.path().join("ai.db");
        let before = status(&path, 1);
        assert_eq!(before["enabled"], false);
        assert_eq!(
            edit(&path, &before, false, None, None).unwrap()["changed"],
            false
        );
        assert_eq!(
            edit(&path, &before, true, Some("disabled"), None)
                .unwrap_err()
                .0,
            "AI_TOOL_UNAVAILABLE"
        );
        assert_eq!(
            call(
                "config.update_ai",
                &path,
                &json!({
                    "config_id":"1", "revision":before["revision"], "enabled":true,
                    "toolchain_id":ID, "timeout_ms":null, "params_json":{"unexpected":true},
                })
            )
            .unwrap_err()
            .0,
            "INVALID_ARGUMENT"
        );
        let saved = edit(&path, &before, true, Some(ID), None).unwrap();
        assert_eq!(saved["timeout_ms"], Value::Null);
        assert_eq!(
            conn.query_row(
                "SELECT analysis_window_offset_ms,params_json,length(updated_time)
             FROM test_config_ai_binding_table WHERE config_id=1",
                [],
                |row| Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?
                )),
            )
            .unwrap(),
            (0, "{}".to_owned(), 19)
        );
    }

    #[test]
    fn binding_revision_rejects_a_replaced_config_or_changed_executable_recipe() {
        let (directory, conn) = fixture();
        let path = directory.path().join("ai.db");
        conn.execute_batch(
            "ALTER TABLE test_config_table ADD COLUMN config_name TEXT;
             ALTER TABLE test_config_table ADD COLUMN created_time TEXT;
             UPDATE test_config_table SET config_name='Initial config',created_time='first' WHERE config_id=1;",
        )
        .unwrap();
        let mut seen = status(&path, 1);
        for change in [
            "UPDATE ai_toolchain_table SET entrypoint='replacement --secret' WHERE toolchain_id='9-local-AI'",
            "UPDATE ai_toolchain_table SET params_json='{\"threshold\":0.9}' WHERE toolchain_id='9-local-AI'",
            "UPDATE test_config_table SET config_name='Renamed config' WHERE config_id=1",
            "UPDATE test_config_table SET created_time='recreated' WHERE config_id=1",
        ] {
            conn.execute_batch(change).unwrap();
            let newer = status(&path, 1);
            assert_eq!(seen["toolchains"], newer["toolchains"]);
            assert_ne!(seen["revision"], newer["revision"]);
            assert_eq!(
                edit(&path, &seen, true, Some(ID), None).unwrap_err().0,
                "STALE_CONFIG"
            );
            assert_eq!(newer["enabled"], false);
            seen = newer;
        }
        let saved = edit(&path, &seen, true, Some(ID), None).unwrap();
        assert_eq!(saved["enabled"], true);
        assert_eq!(status(&path, 1)["revision"], saved["revision"]);
    }

    #[test]
    fn frozen_identity_ignores_binding_payload_and_rejects_any_registry_change() {
        let (_directory, conn) = fixture();
        assert!(frozen_tool(&conn, CONFIG_ID).unwrap().is_none());
        conn.execute(
            "UPDATE test_config_ai_binding_table SET enabled=1,timeout_ms=NULL WHERE config_id=?1",
            [CONFIG_ID],
        )
        .unwrap();
        let frozen = frozen_tool(&conn, CONFIG_ID).unwrap().unwrap();
        assert_eq!(frozen.toolchain_id, ID);
        assert_eq!(frozen.timeout_ms, 7777);
        let installed = load_frozen(&conn, &frozen).unwrap();
        assert_eq!(installed.execution_mode, "resident_process");
        assert_eq!(installed.params, json!({"model_threshold":0.5}));
        assert_eq!(installed.entrypoint, "private-entry --arg SECRET");
        assert!(!installed.package_dir.exists());
        conn.execute(
            "UPDATE test_config_ai_binding_table SET timeout_ms=12345 WHERE config_id=?1",
            [CONFIG_ID],
        )
        .unwrap();
        assert_eq!(
            frozen_tool(&conn, CONFIG_ID).unwrap().unwrap().timeout_ms,
            12345
        );
        assert!(load_frozen(&conn, &frozen).is_ok());
        conn.execute(
            "UPDATE ai_toolchain_table SET params_json='{}' WHERE toolchain_id=?1",
            [ID],
        )
        .unwrap();
        assert!(load_frozen(&conn, &frozen)
            .err()
            .unwrap()
            .contains("已变化"));
        conn.execute(
            "UPDATE ai_toolchain_table SET protocol_version=2 WHERE toolchain_id=?1",
            [ID],
        )
        .unwrap();
        assert!(frozen_tool(&conn, CONFIG_ID).is_err());
    }

    #[test]
    fn binding_edit_can_disable_an_old_missing_tool_without_reassigning_it() {
        let (directory, conn) = fixture();
        let path = directory.path().join("ai.db");
        conn.execute_batch(
            "PRAGMA foreign_keys=OFF;
            UPDATE test_config_ai_binding_table SET enabled=1,toolchain_id='missing';
            PRAGMA foreign_keys=ON;",
        )
        .unwrap();
        let before = status(&path, CONFIG_ID);
        assert!(frozen_tool(&conn, CONFIG_ID).is_err());
        let saved = edit(&path, &before, false, Some("missing"), Some(700000)).unwrap();
        assert_eq!(saved["toolchain_id"], "missing");
        assert_eq!(saved["enabled"], false);
        assert!(frozen_tool(&conn, CONFIG_ID).unwrap().is_none());
        let cleared = edit(&path, &saved, false, None, None).unwrap();
        assert_eq!(cleared["toolchain_id"], Value::Null);
    }

    #[test]
    fn binding_edit_sets_and_clears_decision_threshold_while_preserving_other_params() {
        let (directory, conn) = fixture();
        let path = directory.path().join("ai.db");
        let before = status(&path, CONFIG_ID);
        assert_eq!(before["decision_threshold"], Value::Null);

        let updated = call(
            "config.update_ai",
            &path,
            &json!({
                "config_id": before["config_id"],
                "revision": before["revision"],
                "enabled": false,
                "toolchain_id": ID,
                "timeout_ms": 700000,
                "decision_threshold": 0.65,
            }),
        )
        .unwrap();
        assert_eq!(updated["changed"], true);
        assert_eq!(updated["decision_threshold"], 0.65);
        assert_ne!(updated["revision"], before["revision"]);
        let raw_params: String = conn
            .query_row(
                "SELECT params_json FROM test_config_ai_binding_table WHERE config_id=?1",
                [CONFIG_ID],
                |row| row.get(0),
            )
            .unwrap();
        let parsed: Value = serde_json::from_str(&raw_params).unwrap();
        assert_eq!(parsed["portable"], "do not use");
        assert_eq!(parsed["decision_threshold"], 0.65);

        assert_eq!(
            call(
                "config.update_ai",
                &path,
                &json!({
                    "config_id": updated["config_id"],
                    "revision": updated["revision"],
                    "enabled": false,
                    "toolchain_id": ID,
                    "timeout_ms": 700000,
                    "decision_threshold": 1.2,
                }),
            )
            .unwrap_err()
            .0,
            "INVALID_ARGUMENT"
        );

        let cleared = call(
            "config.update_ai",
            &path,
            &json!({
                "config_id": updated["config_id"],
                "revision": updated["revision"],
                "enabled": false,
                "toolchain_id": ID,
                "timeout_ms": 700000,
                "decision_threshold": null,
            }),
        )
        .unwrap();
        assert_eq!(cleared["changed"], true);
        assert_eq!(cleared["decision_threshold"], Value::Null);
        let raw_after: String = conn
            .query_row(
                "SELECT params_json FROM test_config_ai_binding_table WHERE config_id=?1",
                [CONFIG_ID],
                |row| row.get(0),
            )
            .unwrap();
        let parsed_after: Value = serde_json::from_str(&raw_after).unwrap();
        assert_eq!(parsed_after, json!({"portable": "do not use"}));
    }
}
