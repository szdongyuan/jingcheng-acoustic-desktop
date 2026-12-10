//! Compare-and-save a portable configuration in the legacy SQLite tables.
//!
//! The caller owns authorization, storage exclusion and publication of
//! verified local golden WAVs and an optional staged AI program directory.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use jingchen_backend::config_id_history::next_config_id;
use jingchen_backend::config_package_export::AiBinding;
use jingchen_backend::config_read::{
    get_config_in_transaction, get_import_dependencies_in_transaction,
};
use jingchen_backend::config_timing::window_fits;
use jingchen_backend::dashboard_layout;
use jingchen_backend::fault_type_codec;
use jingchen_backend::golden_assets::GoldenBinding;
use jingchen_backend::legacy_channel::{
    derive_stft_win_hop, normalize_channel, DEFAULT_SPL_TIME_CONSTANT,
};
use jingchen_backend::legacy_config::{
    normalize_config, parse_config_channel_roles, parse_raw_selected_channels,
    valid_capture_highpass_cutoff_hz, validate_channel_roles, ChannelRoles,
    CAPTURE_HIGHPASS_20HZ_COLUMN, CAPTURE_HIGHPASS_CUTOFF_HZ_COLUMN,
    DEFAULT_CAPTURE_HIGHPASS_CUTOFF_HZ, VIBRATION_CHANNEL_INDICES_COLUMN,
};
use jingchen_backend::record_analysis::golden_frame_options;
use rusqlite::{
    params, params_from_iter,
    types::{Value as SqlValue, ValueRef},
    Connection, OptionalExtension, Transaction, TransactionBehavior,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::ai_registry::{self, ToolchainRecipe};
use crate::config_input::{add_vibration_channel_indices_column, order_vibration_channels};

type RpcError = (&'static str, String);
type Result<T> = std::result::Result<T, RpcError>;
type Fields = Map<String, Value>;

const CONFIG: &str = "test_config_table";
const CHANNEL: &str = "channel_config_table";
const AI_BINDING: &str = "test_config_ai_binding_table";
const GOLDEN_FIELDS: &[&str] = &[
    "golden_sample_path",
    "golden_sample_label",
    "golden_sample_source_channel",
    "golden_sample_start_sample",
    "golden_sample_num_samples",
    "golden_sample_start_ms",
    "golden_sample_duration_ms",
    "golden_sample_sample_rate",
];
const METER_FIELDS: &[&str] = &[
    "enabled",
    "source",
    "host",
    "port",
    "unit_id",
    "register_type",
    "register_address",
    "register_count",
    "data_type",
    "byte_order",
    "word_order",
    "scale",
    "offset",
    "poll_interval_ms",
    "timeout_ms",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ConfigAction {
    Create,
    Overwrite,
    Keep,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AiAction {
    Reuse,
    Clear,
    Install,
}

#[derive(Debug, Serialize)]
pub(crate) struct ImportPreview {
    pub(crate) config_name: String,
    pub(crate) config_id: Option<String>,
    pub(crate) revision: String,
    pub(crate) ai_toolchain_id: Option<String>,
    pub(crate) reusable_ai: bool,
    pub(crate) ai_conflict: bool,
    pub(crate) ai_linked_count: usize,
    pub(crate) warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ImportResult {
    pub(crate) status: &'static str,
    pub(crate) config_id: String,
    pub(crate) config_name: String,
    pub(crate) ai_binding_status: &'static str,
    pub(crate) warnings: Vec<String>,
}

struct PreparedConfig {
    config: Fields,
    selected_channels: Vec<u16>,
    roles: ChannelRoles,
    channels: BTreeMap<u16, Fields>,
    archived_golden: BTreeSet<u16>,
    ai: AiBinding,
    warnings: Vec<String>,
}

impl PreparedConfig {
    fn name(&self) -> &str {
        self.config["config_name"].as_str().expect("validated name")
    }
}

struct Destination {
    id: Option<i64>,
    existing: Option<Value>,
    matching_hardware_id: Option<i64>,
    reusable_ai: bool,
    ai_conflict: bool,
    ai_linked_count: usize,
    revision: String,
}

pub(crate) fn inspect(
    conn: &Connection,
    config: &Value,
    ai_binding: &Value,
) -> Result<ImportPreview> {
    let mut prepared = prepare(config, ai_binding)?;
    let tx = conn.unchecked_transaction().map_err(db_error)?;
    let destination = destination(&tx, &mut prepared, config, ai_binding)?;
    tx.commit().map_err(db_error)?;
    Ok(ImportPreview {
        config_name: prepared.name().to_owned(),
        config_id: destination.id.map(|id| id.to_string()),
        revision: destination.revision,
        ai_toolchain_id: prepared.ai.toolchain_id,
        reusable_ai: destination.reusable_ai,
        ai_conflict: destination.ai_conflict,
        ai_linked_count: destination.ai_linked_count,
        warnings: prepared.warnings,
    })
}

/// Restore callbacks may publish only already verified clips. The returned
/// guards stay live until SQLite has returned a commit outcome.
pub(crate) fn apply<P>(
    conn: &mut Connection,
    config: &Value,
    ai_binding: &Value,
    expected_revision: &str,
    action: ConfigAction,
    ai_action: AiAction,
    staged_recipe: Option<&ToolchainRecipe>,
    restore: impl FnOnce(i64) -> Result<(BTreeMap<u16, GoldenBinding>, P)>,
) -> Result<ImportResult> {
    let mut prepared = prepare(config, ai_binding)?;
    if !conn.is_autocommit() {
        return Err((
            "EXISTING_TRANSACTION",
            "已有数据库事务，无法导入配置".into(),
        ));
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    let destination = destination(&tx, &mut prepared, config, ai_binding)?;
    if destination.revision != expected_revision {
        return Err((
            "STALE_CONFIG",
            "配置、相关本地设备或 AI 工具链已更新，请重新预览导入".into(),
        ));
    }
    let config_name = prepared.name().to_owned();
    match (action, destination.id) {
        (ConfigAction::Keep, Some(id)) => {
            tx.rollback().map_err(db_error)?;
            return Ok(ImportResult {
                status: "kept_existing",
                config_id: id.to_string(),
                config_name,
                ai_binding_status: "unchanged",
                warnings: Vec::new(),
            });
        }
        (ConfigAction::Create, None) | (ConfigAction::Overwrite, Some(_)) => {}
        _ => return Err(invalid("所选导入方式与当前配置不符")),
    }

    let (binding, ai_binding_status) = match ai_action {
        AiAction::Reuse if destination.reusable_ai => (prepared.ai, "used_existing_toolchain"),
        AiAction::Reuse => {
            return Err(invalid(
                "请先安装并核对同名的本地 AI 工具链，或选择清除 AI 绑定",
            ))
        }
        AiAction::Clear => {
            let had_local_ai = destination
                .existing
                .as_ref()
                .is_some_and(|existing| !existing["ai_binding"]["toolchain_id"].is_null());
            if prepared.ai.toolchain_id.is_some() || prepared.ai.enabled || had_local_ai {
                prepared
                    .warnings
                    .push("导入配置已清除 AI 工具链绑定。".into());
            }
            (
                AiBinding {
                    enabled: false,
                    toolchain_id: None,
                    timeout_ms: prepared.ai.timeout_ms,
                },
                "cleared_binding",
            )
        }
        AiAction::Install => {
            let recipe = staged_recipe
                .filter(|recipe| {
                    prepared.ai.toolchain_id.as_deref() == Some(recipe.toolchain_id.as_str())
                })
                .ok_or_else(|| invalid("所选配置包没有可安装的匹配 AI 程序"))?;
            ai_registry::write_recipe(&tx, recipe)?;
            if prepared.ai.enabled
                && !ai_registry::usable_recipe(&tx, &recipe.toolchain_id, prepared.ai.timeout_ms)
            {
                return Err(invalid("随包 AI 工具链无法用于该配置"));
            }
            let status = if destination.ai_conflict {
                "replaced_toolchain"
            } else {
                "installed_toolchain"
            };
            (prepared.ai, status)
        }
    };
    let timestamp: String = tx
        .query_row("SELECT datetime('now','+8 hours')", [], |row| row.get(0))
        .map_err(db_error)?;
    let mut config_table = Table::load(
        &tx,
        CONFIG,
        "config_id",
        &[
            "config_name",
            "record_duration",
            "analysis_duration",
            "selected_channels",
        ],
    )?;
    let mut channel_table = Table::load(
        &tx,
        CHANNEL,
        "channel_config_id",
        &["config_id", "channel_index"],
    )?;
    let stft_columns = ["stft_win_length", "stft_hop"];
    // Preserve a legacy schema when every imported pair can be reconstructed
    // from the compatibility fields that actually survive the write.
    if stft_columns
        .iter()
        .any(|name| !channel_table.columns.contains(*name))
        && prepared.channels.values().any(|channel| {
            let stored = |name| {
                channel
                    .get(name)
                    .filter(|_| channel_table.columns.contains(name))
            };
            let (size, hop) = derive_stft_win_hop(
                stored("stft_nfft").and_then(Value::as_u64),
                stored("stft_overlap").and_then(Value::as_f64),
            );
            channel["stft_win_length"].as_u64() != Some(size as u64)
                || channel["stft_hop"].as_u64() != Some(hop as u64)
        })
    {
        for name in stft_columns {
            if channel_table.columns.insert(name.into()) {
                tx.execute_batch(&format!(
                    "ALTER TABLE main.{CHANNEL} ADD COLUMN {name} INTEGER"
                ))
                .map_err(db_error)?;
            }
        }
    }
    let spl_time_constant = "spl_time_constant";
    if !channel_table.columns.contains(spl_time_constant)
        && prepared.channels.values().any(|channel| {
            channel
                .get(spl_time_constant)
                .and_then(Value::as_f64)
                .is_some_and(|seconds| seconds != DEFAULT_SPL_TIME_CONSTANT)
        })
    {
        tx.execute_batch(&format!(
            "ALTER TABLE main.{CHANNEL} ADD COLUMN {spl_time_constant} REAL DEFAULT {DEFAULT_SPL_TIME_CONSTANT}"
        ))
        .map_err(db_error)?;
        channel_table.columns.insert(spl_time_constant.into());
    }
    let binding_table = Table::load(
        &tx,
        AI_BINDING,
        "binding_id",
        &["config_id", "enabled", "toolchain_id", "timeout_ms"],
    )?;
    let mut old_channels = channel_ids(destination.existing.as_ref())?;
    let old_binding = destination
        .existing
        .as_ref()
        .and_then(|raw| raw.get("ai_binding"))
        .filter(|binding| !binding.is_null())
        .map(|binding| row_id(binding, "binding_id"))
        .transpose()?;
    let mut config_fields =
        config_fields(prepared.config.clone(), destination.matching_hardware_id)?;
    let highpass = CAPTURE_HIGHPASS_20HZ_COLUMN;
    match (
        config_fields.contains_key(highpass),
        config_table.columns.contains(highpass),
    ) {
        // Overwrite must reset an existing OFF value for an older package.
        (false, true) => {
            config_fields.insert(highpass.into(), Value::Bool(true));
        }
        (false, false) => {} // Default ON without changing the old schema.
        (true, true) => {}   // The explicit value is already in config_fields.
        (true, false) => {
            crate::config_input::add_capture_highpass_column(&tx).map_err(db_error)?;
            config_table.columns.insert(highpass.into());
        }
    }
    let cutoff_col = CAPTURE_HIGHPASS_CUTOFF_HZ_COLUMN;
    match (
        config_fields.contains_key(cutoff_col),
        config_table.columns.contains(cutoff_col),
    ) {
        (false, true) => {
            config_fields.insert(cutoff_col.into(), json!(DEFAULT_CAPTURE_HIGHPASS_CUTOFF_HZ));
        }
        (false, false) => {}
        (true, true) => {}
        (true, false) => {
            crate::config_input::add_capture_highpass_cutoff_column(&tx).map_err(db_error)?;
            config_table.columns.insert(cutoff_col.into());
        }
    }
    let vibration = VIBRATION_CHANNEL_INDICES_COLUMN;
    match (
        config_fields.contains_key(vibration),
        config_table.columns.contains(vibration),
    ) {
        // A legacy overwrite must not inherit the old row's role list.
        (false, true) => {
            config_fields.insert(vibration.into(), Value::Null);
        }
        (false, false) => {}
        (true, true) => {}
        (true, false) => {
            add_vibration_channel_indices_column(&tx).map_err(db_error)?;
            config_table.columns.insert(vibration.into());
        }
    }
    let defaults = default_config_fields()?;
    if action == ConfigAction::Create {
        config_fields.insert("created_time".into(), json!(timestamp));
        if let Some(id) = next_config_id(&tx).map_err(db_error)? {
            config_fields.insert("config_id".into(), json!(id));
        }
    }
    config_fields.insert("updated_time".into(), json!(timestamp));
    if let Some(id) = destination.id {
        if crate::config_output::retire_on_overwrite(&tx, id)? {
            prepared
                .warnings
                .push("导入配置已撤销本机输出绑定，请按需重新绑定。".into());
        }
    }
    let id = config_table.write(&tx, destination.id, &config_fields, &defaults)?;
    let mut binding_fields = object(serde_json::to_value(&binding).map_err(db_error)?)?;
    binding_fields.insert("config_id".into(), json!(id));
    binding_fields.insert("params_json".into(), json!("{}"));
    binding_fields.insert("updated_time".into(), json!(timestamp));
    if old_binding.is_none() && binding_table.columns.contains("analysis_window_offset_ms") {
        binding_fields.insert("analysis_window_offset_ms".into(), json!(0));
    }
    binding_table.write(&tx, old_binding, &binding_fields, &Fields::new())?;

    let (mut golden, published) = restore(id)?;
    let channel_defaults = object(normalize_channel(&Fields::new()).map_err(invalid)?)?;
    for (index, mut channel) in prepared.channels {
        channel.insert("config_id".into(), json!(id));
        if let Some(binding) = golden.remove(&index) {
            install_golden(index, &prepared.config, &mut channel, binding)?;
        } else {
            let pending_limits = detach_missing_golden(&mut channel);
            if pending_limits {
                prepared.warnings.push(format!(
                    "通道 {index} 保留黄金样本限值，相关判定等待重新绑定匹配样本。"
                ));
            } else if prepared.archived_golden.contains(&index) {
                prepared.warnings.push(format!(
                    "通道 {index} 未包含黄金样本，已清除关联和叠加曲线。"
                ));
            }
        }
        // Omit only derived fields that the legacy columns can reconstruct.
        // The table writer must still reject missing nondefault legacy fields.
        for name in stft_columns {
            if !channel_table.columns.contains(name) {
                channel.remove(name);
            }
        }
        channel_table.write(
            &tx,
            old_channels.remove(&index),
            &channel,
            &channel_defaults,
        )?;
    }
    if !golden.is_empty() {
        return Err(invalid("黄金样本未对应任何导入通道"));
    }
    for old_id in old_channels.into_values() {
        let before = tx.total_changes();
        let changed = tx
            .execute(
                "DELETE FROM main.channel_config_table WHERE channel_config_id=?1 AND config_id=?2",
                params![old_id, id],
            )
            .map_err(db_error)?;
        check_changes(&tx, before, changed)?;
    }
    tx.commit().map_err(|error| {
        (
            "COMMIT_UNCERTAIN",
            format!("导入提交结果未确认，请重新查询配置：{error}"),
        )
    })?;
    drop(published);
    Ok(ImportResult {
        status: if action == ConfigAction::Create {
            "created"
        } else {
            "overwritten"
        },
        config_id: id.to_string(),
        config_name,
        ai_binding_status,
        warnings: prepared.warnings,
    })
}

fn destination(
    tx: &Transaction<'_>,
    prepared: &mut PreparedConfig,
    package: &Value,
    package_ai: &Value,
) -> Result<Destination> {
    if prepared.config["result_dashboard_layout"]["version"] == 2 {
        // A legacy store that cannot represent develop's fault settings
        // also cannot be assumed to understand its chart-only v2 layout.
        // Refuse in the read snapshot, before any restore or publication.
        let table = Table::load(tx, CONFIG, "config_id", &["config_name"])?;
        if ["fault_types_json", "manual_judgment_buttons_visible", "result_dashboard_layout"]
            .iter().any(|column| !table.columns.contains(*column))
        {
            return Err(("INVALID_SCHEMA",
                "目标配置库缺少 develop 故障或布局字段，无法保真导入 v2 布局".into()));
        }
    }
    let mut statement = tx
        .prepare("SELECT config_id FROM main.test_config_table WHERE config_name=?1 LIMIT 2")
        .map_err(db_error)?;
    let mut rows = statement.query([prepared.name()]).map_err(db_error)?;
    let id = rows
        .next()
        .map_err(db_error)?
        .map(|row| row.get::<_, i64>(0))
        .transpose()
        .map_err(db_error)?;
    if rows.next().map_err(db_error)?.is_some() || id.is_some_and(|id| id <= 0) {
        return Err(("INVALID_SCHEMA", "同名配置记录不唯一或 ID 无效".into()));
    }
    let existing = id
        .map(|id| get_config_in_transaction(tx, id))
        .transpose()
        .map_err(db_error)?;
    let package_hardware_id = prepared
        .config
        .get("input_hardware_device_id")
        .and_then(Value::as_i64)
        .filter(|&id| id > 0);
    // A develop hardware ID names a managed input, not a legacy input row.
    // Never bind it by coincidence to an old table with the same numeric ID.
    let managed: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
         WHERE type='table' AND name='managed_audio_input_table')",
        [], |row| row.get(0),
    ).map_err(db_error)?;
    let (hardware, ai) = get_import_dependencies_in_transaction(
        tx,
        if managed { None } else { package_hardware_id },
        prepared.ai.toolchain_id.as_deref(),
    )
    .map_err(db_error)?;
    let matching_hardware_id = if let Some(local) = hardware
        .as_ref()
        .filter(|local| !managed && hardware_identity_matches(&prepared.config, local))
    {
        let count = local["channel_count"]
            .as_u64()
            .expect("matched hardware channel count");
        if prepared.selected_channels.is_empty() {
            return Err(invalid("请选择 1 至 6 个不重复的输入通道"));
        }
        validate_channel_roles(
            &prepared.selected_channels,
            &prepared.roles.vibration_channels,
            prepared.roles.primary_vibration,
            u16::try_from(count).ok(), // Larger counts contain every u16 index.
        )
        .map_err(invalid)?;
        if prepared.config["monitor_channel_index"]
            .as_u64()
            .is_some_and(|index| index >= count)
        {
            return Err(invalid("监听通道超出输入硬件范围"));
        }
        package_hardware_id
    } else {
        None
    };
    if matching_hardware_id.is_none()
        && ["input_hardware_device_id", "input_device_name"]
            .iter()
            .any(|key| {
                prepared
                    .config
                    .get(*key)
                    .is_some_and(|value| !value.is_null())
            })
    {
        prepared.warnings.push(
            "输入设备需要重新绑定。导入保留了设备设置，但包内硬件编号与本地设备不匹配。".into(),
        );
    }
    let ai_conflict = ai.is_some();
    let (ai_linked_count, ai_binding_revision) = prepared
        .ai
        .toolchain_id
        .as_deref()
        .map(|id| ai_registry::binding_revision(tx, id))
        .transpose()?
        .unwrap_or_default();
    let reusable_ai = ai_conflict
        && (!prepared.ai.enabled
            || prepared
                .ai
                .toolchain_id
                .as_deref()
                .is_some_and(|id| ai_registry::usable_recipe(tx, id, prepared.ai.timeout_ms)));
    let output_revision = id
        .map(|id| crate::config_output::import_revision(tx, id))
        .transpose()?;
    let bytes = serde_json::to_vec(&(
        package,
        package_ai,
        id,
        &existing,
        hardware,
        ai,
        ai_binding_revision,
        output_revision,
    ))
    .map_err(db_error)?;
    Ok(Destination {
        id,
        existing,
        matching_hardware_id,
        reusable_ai,
        ai_conflict,
        ai_linked_count,
        revision: format!("{:x}", Sha256::digest(bytes)),
    })
}

fn hardware_identity_matches(config: &Fields, hardware: &Value) -> bool {
    hardware["channel_count"]
        .as_u64()
        .is_some_and(|count| count > 0)
        && exact_device_text(config.get("input_device_name"), &hardware["device_name"])
        && exact_device_text(config.get("input_device_hostapi"), &hardware["hostapi"])
        && config
            .get("input_device_samplerate")
            .and_then(Value::as_f64)
            .is_some_and(|rate| rate > 0.0 && hardware["samplerate"].as_f64() == Some(rate))
}

fn exact_device_text(imported: Option<&Value>, local: &Value) -> bool {
    imported
        .and_then(Value::as_str)
        .is_some_and(|name| !name.is_empty() && local.as_str() == Some(name))
}

fn prepare(config: &Value, ai_binding: &Value) -> Result<PreparedConfig> {
    let mut raw = config
        .as_object()
        .cloned()
        .ok_or_else(|| invalid("配置数据必须是对象"))?;
    // v1 packages did not contain develop fault settings. Preserve their
    // original layout default before adding database defaults below.
    let legacy_package = !raw.contains_key("fault_types")
        && !raw.contains_key("manual_judgment_buttons_visible");
    let blank_layout = raw.get("result_dashboard_layout").is_none_or(|layout| {
        layout.is_null() || layout.as_str().is_some_and(|text| text.trim().is_empty())
    });
    if legacy_package && blank_layout {
        raw.insert(
            "result_dashboard_layout".into(),
            jingchen_backend::dashboard_layout::default_layout(),
        );
    }
    if raw.contains_key("fault_types_json") {
        return Err(invalid("配置包必须使用 fault_types 数组，而不是数据库字段"));
    }
    let names = match raw.remove("fault_types") {
        Some(value) => fault_type_codec::normalize_json_fault_types(&value).map_err(invalid)?,
        None => Vec::new(), // v1 has no fault-type field
    };
    let visible = match raw.remove("manual_judgment_buttons_visible") {
        None => false,
        Some(Value::Bool(value)) => value,
        _ => return Err(invalid("人工判定按钮显示状态必须是布尔值")),
    };
    raw.insert("fault_types_json".into(), json!(fault_type_codec::encode_names(&names).map_err(invalid)?));
    raw.insert("manual_judgment_buttons_visible".into(), json!(visible));
    let name = raw
        .get("config_name")
        .and_then(Value::as_str)
        .map(|name| {
            name.trim_matches(|ch: char| ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch))
        })
        .filter(|name| !name.is_empty() && name.len() <= 4096 && !name.contains('\0'))
        .ok_or_else(|| invalid("导入配置名称为空、过长或包含无效字符"))?;
    raw.insert("config_name".into(), json!(name));
    let mut discarded_plc = false;
    for key in ["plc_id", "plc_device_key", "plc_device_label"] {
        discarded_plc |= raw.remove(key).is_some_and(|value| !value.is_null());
    }
    // The local primary key always comes from the selected action.
    raw.remove("config_id");
    let mut warnings = Vec::new();
    if discarded_plc {
        warnings.push("导入配置已清除 PLC 绑定，请按需重新绑定本地 PLC。".into());
    }
    let channel_values = raw.remove("channels");
    let channels = match channel_values {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(channels)) if channels.len() <= 65_536 => channels,
        _ => return Err(invalid("导入通道列表无效")),
    };
    let raw_selection =
        parse_raw_selected_channels(raw.get("selected_channels")).map_err(invalid)?;
    let mut archived_golden = BTreeSet::new();
    let mut raw_channels = Vec::new();
    let mut row_indices = Vec::new();
    let mut seen = BTreeSet::new();
    for channel in channels {
        let mut channel = object(channel)?;
        let index = channel
            .get("channel_index")
            .and_then(channel_index)
            .ok_or_else(|| invalid("导入通道序号无效"))?;
        if !seen.insert(index) {
            return Err(invalid("导入通道序号重复"));
        }
        row_indices.push(index);
        if GOLDEN_FIELDS
            .iter()
            .any(|key| channel.get(*key).is_some_and(|value| !value.is_null()))
            || ["fft_golden_mode", "oct_golden_mode"].iter().any(|key| {
                channel
                    .get(*key)
                    .and_then(Value::as_str)
                    .is_some_and(|mode| mode != "off")
            })
            || ["fft_show_golden_overlay", "oct_show_golden_overlay"]
                .iter()
                .any(|key| channel.get(*key) == Some(&Value::Bool(true)))
        {
            archived_golden.insert(index);
        }
        for key in GOLDEN_FIELDS {
            channel.remove(*key);
        }
        for (key, array) in [
            ("fft_band_limits", true),
            ("oct_band_limits", true),
            ("ai_config", false),
        ] {
            json_field(&mut channel, key, array)?;
        }
        raw_channels.push(Value::Object(channel));
    }
    // Only a missing selection can inherit legacy channel rows. An explicit
    // empty list is portable and must never become a bound selection by inference.
    let selected_channels = raw_selection.unwrap_or(row_indices);
    let source = Value::Object(raw);
    let mut roles = parse_config_channel_roles(&source).map_err(invalid)?;
    validate_channel_roles(
        &selected_channels,
        &roles.vibration_channels,
        roles.primary_vibration,
        None,
    )
    .map_err(invalid)?;
    let mut raw = object(source)?;
    raw.insert(
        "selected_channels".into(),
        json!(serde_json::to_string(&selected_channels).map_err(db_error)?),
    );
    json_field(&mut raw, "result_dashboard_layout", false)?;
    if let Some(meter) = raw.remove("current_meter").filter(|value| !value.is_null()) {
        let mut meter = object(meter)?;
        for key in METER_FIELDS {
            if let Some(value) = meter.remove(*key) {
                raw.insert(format!("current_meter_{key}"), value);
            }
        }
    }
    if let Some(value) = raw.get("analysis_window_offset_ms") {
        if value.as_u64().is_none_or(|value| value > i64::MAX as u64) {
            return Err(invalid("分析窗偏移必须为不小于 0 的整数"));
        }
    }
    for key in [
        "allow_incomplete_recording_analysis",
        "scan_triggers_test",
        CAPTURE_HIGHPASS_20HZ_COLUMN,
    ] {
        if raw.get(key).is_some_and(|value| !value.is_boolean()) {
            return Err(invalid(format!("导入字段 {key} 必须为布尔值")));
        }
    }
    if let Some(value) = raw.get(CAPTURE_HIGHPASS_CUTOFF_HZ_COLUMN) {
        if !value
            .as_f64()
            .is_some_and(valid_capture_highpass_cutoff_hz)
        {
            return Err(invalid("导入字段 capture_highpass_cutoff_hz 必须为 5 至 2000 Hz 的数值"));
        }
    }
    let monitor = raw
        .get("monitor_channel_index")
        .cloned()
        .unwrap_or(Value::Null);
    if !monitor.is_null() && channel_index(&monitor).is_none() {
        return Err(invalid("监听通道无效"));
    }
    let mut normalized =
        normalize_config(&json!({"config": raw, "channels": raw_channels}), Some(0))
            .map_err(invalid)?;
    // Legacy normalization infers rows even for explicit []; restore the
    // validated selection and check the layout against its real slot count.
    if selected_channels.is_empty() {
        dashboard_layout::normalize_layout(&normalized["result_dashboard_layout"], Some(0))
            .map_err(invalid)?;
    }
    normalized["selected_channels"] = json!(selected_channels);
    normalized["monitor_channel_index"] = monitor;
    if roles.explicit_list {
        order_vibration_channels(&selected_channels, &mut roles.vibration_channels);
        normalized[VIBRATION_CHANNEL_INDICES_COLUMN] = json!(roles.vibration_channels);
    }
    let mut config = object(normalized)?;
    let channels = config.remove("channels").expect("normalized channel list");
    validate_config(&config)?;
    let meter = config
        .get_mut("current_meter")
        .expect("normalized current meter");
    if meter["enabled"] == json!(true) {
        if meter["source"] == "plc" {
            meter["enabled"] = json!(false);
            warnings.push("PLC 电流表已停用，重新绑定本地 PLC 后可启用。".into());
        } else if meter["host"] == "" {
            return Err(invalid("启用电流表时必须填写 IP 或主机"));
        } else if matches!(
            meter["data_type"].as_str(),
            Some("uint32" | "int32" | "float32")
        ) && meter["register_count"].as_i64().unwrap_or(0) < 2
        {
            return Err(invalid("电流表 32 位数据至少需要读取 2 个寄存器"));
        }
    }
    let channels = channels
        .as_array()
        .expect("normalized channels")
        .iter()
        .map(|channel| {
            Ok((
                channel_index(&channel["channel_index"]).expect("validated index"),
                object(channel.clone())?,
            ))
        })
        .collect::<Result<_>>()?;
    let ai = if ai_binding.is_null() {
        AiBinding {
            enabled: false,
            toolchain_id: None,
            timeout_ms: None,
        }
    } else {
        serde_json::from_value::<AiBinding>(ai_binding.clone())
            .map_err(|_| invalid("导入 AI 绑定字段无效"))?
    };
    if ai
        .toolchain_id
        .as_deref()
        .is_some_and(|id| id.is_empty() || id.len() > 4096 || id.contains('\0'))
        || ai.timeout_ms.is_some_and(|timeout| timeout <= 0)
    {
        return Err(invalid("导入 AI 工具链编号或超时时间无效"));
    }
    Ok(PreparedConfig {
        config,
        selected_channels,
        roles,
        channels,
        archived_golden,
        ai,
        warnings,
    })
}

fn validate_config(config: &Fields) -> Result<()> {
    let timing = || invalid("分析窗偏移加分析时长不能超过录音时长，两个时长必须为正数");
    let record = positive_number(config.get("record_duration")).ok_or_else(timing)?;
    let analysis = positive_number(config.get("analysis_duration")).ok_or_else(timing)?;
    let offset = config["analysis_window_offset_ms"]
        .as_u64()
        .ok_or_else(timing)?;
    if !window_fits(record, analysis, offset) {
        return Err(timing());
    }
    if !config["monitor_gain_db"]
        .as_f64()
        .is_some_and(|gain| (-60.0..=35.0).contains(&gain))
    {
        return Err(invalid("监听增益必须在 -60 到 35 dB 之间"));
    }
    for key in [
        "input_device_name",
        "input_device_hostapi",
        "output_device_name",
        "output_device_hostapi",
    ] {
        if !config[key].is_null()
            && !config[key]
                .as_str()
                .is_some_and(|text| !text.contains('\0'))
        {
            return Err(invalid(format!("导入设备字段 {key} 无效")));
        }
    }
    for key in ["input_device_samplerate", "output_device_samplerate"] {
        if !config[key].is_null() && positive_number(config.get(key)).is_none() {
            return Err(invalid(format!("导入设备采样率 {key} 无效")));
        }
    }
    Ok(())
}

fn install_golden(
    index: u16,
    config: &Fields,
    channel: &mut Fields,
    binding: GoldenBinding,
) -> Result<()> {
    let invalid_binding = || invalid(format!("通道 {index} 的黄金样本与分析窗口或本地绑定不符"));
    let path = binding
        .golden_sample_path
        .to_str()
        .ok_or_else(invalid_binding)?;
    if !Path::new(path).is_absolute()
        || path.contains('\0')
        || binding.golden_sample_label.trim().is_empty()
        || binding.golden_sample_label.contains('\0')
        || binding.golden_sample_source_channel > u16::MAX as usize
        || binding.golden_sample_num_samples == 0
    {
        return Err(invalid_binding());
    }
    let sample_rate = binding.golden_sample_sample_rate;
    if config["input_device_samplerate"].as_f64() != Some(f64::from(sample_rate)) {
        return Err(invalid_binding());
    }
    let frames = golden_frame_options(&Value::Object(config.clone()), sample_rate)
        .map_err(|_| invalid_binding())?;
    if !frames.accepts(binding.golden_sample_num_samples) {
        return Err(invalid_binding());
    }
    for (mode, overlay) in [
        ("fft_golden_mode", "fft_show_golden_overlay"),
        ("oct_golden_mode", "oct_show_golden_overlay"),
    ] {
        if !matches!(channel[mode].as_str(), Some("off" | "absolute" | "delta"))
            || (channel[mode] == "delta" && channel[overlay] == json!(true))
        {
            return Err(invalid(format!("通道 {index} 的黄金样本对比设置无效")));
        }
    }
    channel.extend(object(serde_json::to_value(binding).map_err(db_error)?)?);
    Ok(())
}

fn detach_missing_golden(channel: &mut Fields) -> bool {
    let mut pending_limits = false;
    for (mode, limits, overlay) in [
        (
            "fft_golden_mode",
            "fft_band_limits",
            "fft_show_golden_overlay",
        ),
        (
            "oct_golden_mode",
            "oct_band_limits",
            "oct_show_golden_overlay",
        ),
    ] {
        let has_limits = channel
            .get(limits)
            .and_then(Value::as_array)
            .is_some_and(|tables| !tables.is_empty());
        let relative = matches!(
            channel.get(mode).and_then(Value::as_str),
            Some("absolute" | "delta")
        );
        if has_limits && relative {
            // The sample is unavailable. Keep the original interpretation of
            // the saved curves so judgment requires a matching reference.
            pending_limits = true;
        } else {
            channel.insert(mode.into(), json!("off"));
        }
        channel.insert(overlay.into(), Value::Bool(false));
    }
    pending_limits
}

fn config_fields(mut config: Fields, hardware_id: Option<i64>) -> Result<Fields> {
    config.remove("config_id");
    let names = match config.remove("fault_types") {
        Some(value) => fault_type_codec::normalize_json_fault_types(&value).map_err(invalid)?,
        None => Vec::new(),
    };
    config.insert("fault_types_json".into(), json!(fault_type_codec::encode_names(&names).map_err(invalid)?));
    config.entry("manual_judgment_buttons_visible").or_insert(json!(false));
    config.insert("input_hardware_device_id".into(), json!(hardware_id));
    for key in ["plc_id", "plc_device_key", "plc_device_label"] {
        config.insert(key.into(), Value::Null);
    }
    let mut meter = object(config.remove("current_meter").expect("normalized meter"))?;
    for key in METER_FIELDS {
        config.insert(
            format!("current_meter_{key}"),
            meter.remove(*key).expect("normalized meter field"),
        );
    }
    Ok(config)
}

fn default_config_fields() -> Result<Fields> {
    let default =
        normalize_config(&json!({"config": {}, "channels": []}), Some(0)).map_err(invalid)?;
    let mut config = object(default)?;
    config.remove("channels");
    config_fields(config, None)
}

fn object(value: Value) -> Result<Fields> {
    match value {
        Value::Object(fields) => Ok(fields),
        _ => Err(invalid("导入字段必须为 JSON 对象")),
    }
}

fn json_field(row: &mut Fields, key: &str, array: bool) -> Result<()> {
    let Some(field) = row.remove(key).filter(|value| !value.is_null()) else {
        return Ok(());
    };
    let value = match field {
        Value::String(text) => serde_json::from_str(&text)
            .map_err(|_| invalid(format!("导入字段 {key} 的 JSON 无效")))?,
        other => other,
    };
    if (array && !value.is_array()) || (!array && !value.is_object()) {
        return Err(invalid(format!("导入字段 {key} 的类型无效")));
    }
    row.insert(
        key.into(),
        Value::String(serde_json::to_string(&value).map_err(db_error)?),
    );
    Ok(())
}

fn channel_index(value: &Value) -> Option<u16> {
    u16::try_from(value.as_u64()?).ok()
}

fn positive_number(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|&value| value.is_finite() && value > 0.0)
}

fn row_id(row: &Value, column: &str) -> Result<i64> {
    let value = &row[column];
    value
        .as_i64()
        .or_else(|| value["$sqlite_integer"].as_str()?.parse::<i64>().ok())
        .filter(|&id| id > 0)
        .ok_or_else(|| ("INVALID_SCHEMA", format!("配置数据库 {column} 无效")))
}

fn channel_ids(existing: Option<&Value>) -> Result<BTreeMap<u16, i64>> {
    let mut channels = BTreeMap::new();
    if let Some(rows) = existing.and_then(|existing| existing["channels"].as_array()) {
        for row in rows {
            let index = channel_index(&row["channel_index"])
                .ok_or_else(|| ("INVALID_SCHEMA", "现有配置通道序号无效".into()))?;
            if channels
                .insert(index, row_id(row, "channel_config_id")?)
                .is_some()
            {
                return Err(("INVALID_SCHEMA", "现有配置的通道序号重复".into()));
            }
        }
    }
    Ok(channels)
}

struct Table {
    name: &'static str,
    key: &'static str,
    columns: BTreeSet<String>,
}

impl Table {
    fn load(
        tx: &Transaction<'_>,
        name: &'static str,
        key: &'static str,
        required: &[&str],
    ) -> Result<Self> {
        let mut statement = tx
            .prepare(&format!("PRAGMA main.table_info({name})"))
            .map_err(db_error)?;
        let columns = statement
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(db_error)?
            .collect::<rusqlite::Result<BTreeSet<_>>>()
            .map_err(db_error)?;
        for name in std::iter::once(key).chain(required.iter().copied()) {
            if !columns.contains(name) {
                return Err(("INVALID_SCHEMA", format!("旧库缺少导入所需字段 {name}")));
            }
        }
        Ok(Self { name, key, columns })
    }

    fn write(
        &self,
        tx: &Transaction<'_>,
        id: Option<i64>,
        fields: &Fields,
        defaults: &Fields,
    ) -> Result<i64> {
        let mut values = Vec::new();
        for (key, value) in fields {
            if self.columns.contains(key) {
                values.push((format!("\"{key}\""), sql_value(value)?));
            } else if !matches!(
                key.as_str(),
                "created_time" | "updated_time" | "params_json"
            ) && !value.is_null()
                && defaults.get(key) != Some(value)
            {
                return Err((
                    "INVALID_SCHEMA",
                    format!("旧库缺少 {key}，无法完整导入配置"),
                ));
            }
        }
        let names = values
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let mut arguments: Vec<_> = values.iter().map(|(_, value)| value.clone()).collect();
        let table = self.name;
        let key = self.key;
        let sql = if let Some(id) = id {
            let assignments = values
                .iter()
                .map(|(name, _)| format!("{name}=?"))
                .collect::<Vec<_>>()
                .join(",");
            arguments.push(id.into());
            format!("UPDATE OR ABORT main.{table} SET {assignments} WHERE {key}=?")
        } else {
            let placeholders = vec!["?"; values.len()].join(",");
            format!("INSERT OR ABORT INTO main.{table} ({names}) VALUES ({placeholders})")
        };
        let before = tx.total_changes();
        let changed = tx
            .execute(&sql, params_from_iter(arguments.iter()))
            .map_err(db_error)?;
        check_changes(tx, before, changed)?;
        let id = id.unwrap_or_else(|| tx.last_insert_rowid());
        if id <= 0 {
            return Err(side_effect());
        }
        let actual = tx
            .query_row(
                &format!("SELECT {names} FROM main.{table} WHERE {key}=?1"),
                [id],
                |row| {
                    for (index, (_, value)) in values.iter().enumerate() {
                        if !same_value(value, row.get_ref(index)?) {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                },
            )
            .optional()
            .map_err(db_error)?;
        if actual != Some(true) {
            return Err(side_effect());
        }
        Ok(id)
    }
}

fn sql_value(value: &Value) -> Result<SqlValue> {
    Ok(match value {
        Value::Null => SqlValue::Null,
        Value::Bool(value) => i64::from(*value).into(),
        Value::Number(number) => match (number.as_i64(), number.as_u64(), number.as_f64()) {
            (Some(value), _, _) => value.into(),
            (None, None, Some(value)) if value.is_finite() => value.into(),
            _ => return Err(invalid("导入数字超出数据库支持范围")),
        },
        Value::String(text) => text.clone().into(),
        Value::Array(_) | Value::Object(_) => {
            serde_json::to_string(value).map_err(db_error)?.into()
        }
    })
}

fn same_value(expected: &SqlValue, actual: ValueRef<'_>) -> bool {
    match (expected, actual) {
        (SqlValue::Null, ValueRef::Null) => true,
        (SqlValue::Integer(expected), ValueRef::Integer(actual)) => *expected == actual,
        (SqlValue::Real(expected), ValueRef::Real(actual)) => *expected == actual,
        (SqlValue::Integer(integer), ValueRef::Real(real)) => integer_real_match(*integer, real),
        (SqlValue::Real(real), ValueRef::Integer(integer)) => integer_real_match(integer, *real),
        (SqlValue::Text(expected), ValueRef::Text(actual)) => expected.as_bytes() == actual,
        _ => false,
    }
}

fn integer_real_match(integer: i64, real: f64) -> bool {
    integer.unsigned_abs() <= 9_007_199_254_740_991 && integer as f64 == real
}

fn check_changes(tx: &Transaction<'_>, before: u64, changed: usize) -> Result<()> {
    if changed != 1 || tx.total_changes().checked_sub(before) != Some(1) {
        return Err(side_effect());
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> RpcError {
    ("INVALID_ARGUMENT", message.into())
}

fn db_error(error: impl std::fmt::Display) -> RpcError {
    ("DATABASE_ERROR", format!("配置导入数据库操作失败：{error}"))
}

fn side_effect() -> RpcError {
    (
        "UNEXPECTED_SIDE_EFFECT",
        "导入触发了额外或异常数据库修改，已回滚".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use jingchen_backend::config_package_import::read_config_package;
    use jingchen_backend::config_read::get_config;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    fn fixture() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys=ON;
            CREATE TABLE test_config_table (
                config_id INTEGER PRIMARY KEY, config_name TEXT NOT NULL UNIQUE,
                record_duration REAL NOT NULL, analysis_duration REAL NOT NULL,
                selected_channels TEXT NOT NULL, analysis_window_offset_ms INTEGER NOT NULL,
                input_hardware_device_id INTEGER, input_device_name TEXT,
                input_device_hostapi TEXT, input_device_samplerate REAL,
                output_device_name TEXT, output_device_hostapi TEXT, output_device_samplerate REAL,
                plc_id INTEGER, plc_device_label TEXT, plc_device_key TEXT,
                monitor_channel_index INTEGER, monitor_gain_db REAL, vibration_view_channel_index INTEGER,
                current_meter_enabled BOOLEAN NOT NULL, current_meter_source TEXT NOT NULL,
                current_meter_host TEXT, current_meter_data_type TEXT, current_meter_register_count INTEGER,
                created_time TEXT NOT NULL, updated_time TEXT NOT NULL, extra TEXT DEFAULT 'keep me'
            );
            CREATE TABLE channel_config_table (
                channel_config_id INTEGER PRIMARY KEY, config_id INTEGER NOT NULL REFERENCES test_config_table,
                channel_index INTEGER NOT NULL, fft_band_limits TEXT NOT NULL, spl_weighting TEXT NOT NULL,
                golden_sample_path TEXT, golden_sample_label TEXT, golden_sample_source_channel INTEGER,
                golden_sample_start_sample INTEGER, golden_sample_num_samples INTEGER, golden_sample_start_ms INTEGER,
                golden_sample_duration_ms INTEGER, golden_sample_sample_rate REAL, fft_golden_mode TEXT NOT NULL,
                fft_show_golden_overlay BOOLEAN NOT NULL, oct_golden_mode TEXT NOT NULL,
                oct_show_golden_overlay BOOLEAN NOT NULL, UNIQUE(config_id, channel_index)
            );
            CREATE TABLE ai_toolchain_table (
                toolchain_id TEXT PRIMARY KEY, enabled BOOLEAN NOT NULL, display_name TEXT NOT NULL,
                version TEXT NOT NULL, entrypoint TEXT NOT NULL, package_dir TEXT NOT NULL,
                protocol_version INTEGER NOT NULL, execution_mode TEXT NOT NULL,
                default_timeout_ms INTEGER NOT NULL, params_json TEXT, description TEXT,
                created_time TEXT NOT NULL, updated_time TEXT NOT NULL
            );
            CREATE TABLE test_config_ai_binding_table (
                binding_id INTEGER PRIMARY KEY, config_id INTEGER NOT NULL UNIQUE REFERENCES test_config_table,
                enabled BOOLEAN NOT NULL, toolchain_id TEXT REFERENCES ai_toolchain_table, timeout_ms INTEGER,
                analysis_window_offset_ms INTEGER NOT NULL,
                params_json TEXT NOT NULL, updated_time TEXT NOT NULL
            );
            CREATE TABLE input_hardware_table (
                hardware_id INTEGER PRIMARY KEY, device_name TEXT, hostapi TEXT,
                samplerate REAL, channel_count INTEGER
            );
            INSERT INTO input_hardware_table VALUES (8, 'Fixture Input', 'ASIO', 48000, 2);
            INSERT INTO ai_toolchain_table VALUES (
                'local-ai', 1, 'AI', '1', 'python.exe test.py', 'C:/mock-ai',
                1, 'oneshot_process', 2000, '{}', '', '0', '0'
            );
            ",
        )
        .unwrap();
        conn
    }

    fn archive() -> Value {
        json!({
            "config_id": 900,
            "config_name": "  导入工位  ",
            "record_duration": 0.2,
            "analysis_duration": 0.1,
            "analysis_window_offset_ms": 100,
            "plc_id": 4,
            "input_hardware_device_id": 8,
            "input_device_name": "Fixture Input",
            "input_device_hostapi": "ASIO",
            "input_device_samplerate": 48000.0,
            "output_device_name": "Playback Output",
            "output_device_hostapi": "Windows WASAPI",
            "output_device_samplerate": 44100.0,
            "selected_channels": [1, 0],
            "vibration_view_channel_index": 0,
            "monitor_channel_index": 1,
            "monitor_gain_db": -12.0,
            "current_meter": {
                "enabled": true,
                "host": " meter.local ",
                "data_type": "float32",
                "register_count": 2
            },
            "channels": [
                {"channel_index": 1, "spl_weighting": "C"},
                {
                    "channel_index": 0,
                    "fft_band_limits": [{"freq": 100, "lower": 20.0, "upper": 30.0}],
                    "golden_sample_path": "C:\\source\\golden.wav",
                    "fft_golden_mode": "absolute",
                    "fft_show_golden_overlay": true
                }
            ]
        })
    }

    fn binding() -> Value {
        json!({"enabled": true, "toolchain_id": "local-ai", "timeout_ms": 12345})
    }

    fn no_golden(_: i64) -> Result<(BTreeMap<u16, GoldenBinding>, ())> {
        Ok((BTreeMap::new(), ()))
    }

    use crate::config_input::tests::{six_slot_layout, SIX_CHANNELS};
    const ROLES: &str = jingchen_backend::legacy_config::VIBRATION_CHANNEL_INDICES_COLUMN;
    const HPF: &str = jingchen_backend::legacy_config::CAPTURE_HIGHPASS_20HZ_COLUMN;

    fn six_channel_package() -> Value {
        let mut config = archive();
        config["selected_channels"] = json!(SIX_CHANNELS);
        config[ROLES] = json!([2, 3]);
        config["vibration_view_channel_index"] = json!(2);
        config["result_dashboard_layout"] = six_slot_layout(1);
        config
    }

    #[test]
    fn matching_six_channel_hardware_round_trips_roles_and_layout_and_legacy_overwrite_clears_roles(
    ) {
        use jingchen_backend::config_package_export::write_config_only_package;
        use std::io::Cursor;

        let mut conn = fixture();
        conn.execute_batch(
            "ALTER TABLE test_config_table ADD COLUMN result_dashboard_layout TEXT;
            UPDATE input_hardware_table SET channel_count=8",
        )
        .unwrap();
        let config = six_channel_package();
        let ai = serde_json::from_value::<AiBinding>(binding()).unwrap();
        let mut bytes = Cursor::new(Vec::new());
        let before = conn.total_changes();
        let preview = inspect(&conn, &config, &Value::Null).unwrap();
        assert!(!preview
            .warnings
            .iter()
            .any(|warning| warning.contains("输入设备需要重新绑定")));
        assert_eq!(conn.total_changes(), before);
        conn.execute_batch(
            "CREATE TRIGGER reject_import BEFORE INSERT ON channel_config_table
            BEGIN SELECT RAISE(ABORT, 'test channel failure'); END;",
        )
        .unwrap();
        assert!(apply(
            &mut conn,
            &config,
            &Value::Null,
            &preview.revision,
            ConfigAction::Create,
            AiAction::Clear,
            None,
            no_golden
        )
        .unwrap_err()
        .1
        .contains("test channel failure"));
        let columns = Table::load(
            &conn.unchecked_transaction().unwrap(),
            CONFIG,
            "config_id",
            &[],
        )
        .unwrap()
        .columns;
        assert!(!columns.contains(ROLES));
        assert!(inspect(&conn, &config, &Value::Null)
            .unwrap()
            .config_id
            .is_none());
        conn.execute_batch("DROP TRIGGER reject_import").unwrap();
        let id = import_highpass(&mut conn, &config, ConfigAction::Create);
        let raw = get_config(&conn, id).unwrap();
        assert_eq!(raw["config"]["input_hardware_device_id"], 8);
        assert_eq!(raw["config"][ROLES], "[3,2]");
        let normalized = normalize_config(&raw, Some(8)).unwrap();
        write_config_only_package(
            &mut bytes,
            &normalized,
            &ai,
            "2026-12-10T00:00:00Z",
            &|| false,
        )
        .unwrap();
        bytes.set_position(0);
        let exported = read_config_package(bytes, &|| false).unwrap().config;
        assert_eq!(exported["selected_channels"], json!(SIX_CHANNELS));
        assert_eq!(exported[ROLES], json!([3, 2]));
        assert_eq!(exported["vibration_view_channel_index"], 2);
        assert_eq!(exported["result_dashboard_layout"], six_slot_layout(1));
        assert_eq!(
            import_highpass(&mut conn, &exported, ConfigAction::Overwrite),
            id
        );
        assert_eq!(
            import_highpass(&mut conn, &archive(), ConfigAction::Overwrite),
            id
        );
        let legacy = get_config(&conn, id).unwrap();
        assert_eq!(legacy["config"].get(ROLES), Some(&Value::Null));
        assert_eq!(legacy["config"]["vibration_view_channel_index"], 0);
        assert!(normalize_config(&legacy, Some(8))
            .unwrap()
            .get(ROLES)
            .is_none());
    }

    #[test]
    fn unmatched_and_managed_imports_keep_portable_channels_and_roles_unbound() {
        for managed in [false, true] {
            let mut conn = fixture();
            if managed {
                conn.execute_batch("CREATE TABLE managed_audio_input_table(hardware_id INTEGER)")
                    .unwrap();
            } else {
                conn.execute_batch(
                    "UPDATE input_hardware_table SET device_name='Different device'",
                )
                .unwrap();
            }
            let mut config = six_channel_package();
            config
                .as_object_mut()
                .unwrap()
                .remove("result_dashboard_layout");
            let preview = inspect(&conn, &config, &Value::Null).unwrap();
            let saved = apply(
                &mut conn,
                &config,
                &Value::Null,
                &preview.revision,
                ConfigAction::Create,
                AiAction::Clear,
                None,
                no_golden,
            )
            .unwrap();
            for warnings in [preview.warnings, saved.warnings] {
                assert!(warnings
                    .iter()
                    .any(|warning| warning.contains("输入设备需要重新绑定")));
            }
            let raw = get_config(&conn, saved.config_id.parse().unwrap()).unwrap();
            assert!(raw["config"]["input_hardware_device_id"].is_null());
            assert_eq!(raw["config"]["selected_channels"], "[7,3,6,2,1,0]");
            assert_eq!(raw["config"][ROLES], "[3,2]");
            assert_eq!(raw["config"]["vibration_view_channel_index"], 2);
        }
    }

    fn assert_import_rejected(conn: &mut Connection, package: &Value) {
        let before = conn.total_changes();
        assert_eq!(
            inspect(conn, package, &Value::Null).unwrap_err().0,
            "INVALID_ARGUMENT",
            "{package}"
        );
        assert_eq!(
            apply(
                conn,
                package,
                &Value::Null,
                "unused revision",
                ConfigAction::Create,
                AiAction::Clear,
                None,
                |_| -> Result<(BTreeMap<u16, GoldenBinding>, ())> {
                    panic!("invalid package must not publish files");
                }
            )
            .unwrap_err()
            .0,
            "INVALID_ARGUMENT",
            "{package}"
        );
        assert_eq!(conn.total_changes(), before);
    }

    #[test]
    fn matching_hardware_rejects_out_of_bounds_inputs_and_explicit_empty_before_fallback() {
        let mut conn = fixture();
        for (field, value) in [
            ("selected_channels", json!([2, 0])),
            ("monitor_channel_index", json!(2)),
        ] {
            let mut package = archive();
            package[field] = value;
            assert_import_rejected(&mut conn, &package);
        }
        let mut package = archive();
        package["selected_channels"] = json!([]);
        package["vibration_view_channel_index"] = Value::Null;
        assert_import_rejected(&mut conn, &package);
        // With nonmatching hardware the same explicit empty selection stays empty.
        package["input_device_name"] = json!("Remote device");
        let id = import_highpass(&mut conn, &package, ConfigAction::Create);
        let raw = get_config(&conn, id).unwrap();
        assert_eq!(raw["config"]["selected_channels"], "[]");
        assert_eq!(raw["channels"].as_array().unwrap().len(), 2);
        assert!(raw["config"]["input_hardware_device_id"].is_null());
    }

    #[test]
    fn unbind_export_import_preserves_empty_selection_and_seven_dormant_rows() {
        use crate::develop_config_input;
        use develop_config_input::tests::{fixture as develop_fixture, multi_edit};
        use jingchen_backend::{config_package_io::export_config_only, export::ExportControl};

        let (root, mut source) = develop_fixture();
        source.execute_batch(
            "CREATE TABLE audio_data_table(file_path TEXT);
             UPDATE test_config_table SET input_hardware_device_id=7 WHERE config_id=1;
             DELETE FROM channel_config_table;
             WITH RECURSIVE idx(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM idx WHERE i<6)
             INSERT INTO channel_config_table(channel_config_id,config_id,channel_index,stft_nfft,
                 fft_nfft,fft_band_limits,fft_show_golden_overlay,fft_golden_mode)
             SELECT i+1,1,i,1024,4096,'[]',0,'off' FROM idx;",
        )
        .unwrap();
        let before = serde_json::to_value(
            develop_config_input::inspect(&source, 1, root.path()).unwrap(),
        )
        .unwrap();
        let mut unbind = multi_edit(json!([]), json!([]), Value::Null);
        unbind["hardware_id"] = Value::Null;
        unbind["expected_hardware_revision"] = Value::Null;
        develop_config_input::update(
            &mut source,
            1,
            before["revision"].as_str().unwrap(),
            serde_json::from_value(unbind).unwrap(),
        )
        .unwrap();

        let path = root.path().join("unbound.dy");
        export_config_only(&source, 1, &path, &ExportControl::new()).unwrap();
        let package = read_config_package(std::fs::File::open(path).unwrap(), &|| false).unwrap();
        assert_eq!(package.config["selected_channels"], json!([]));
        assert_eq!(package.config[ROLES], json!([]));
        assert_eq!(package.config["channels"].as_array().unwrap().len(), 7);

        let mut destination = fixture();
        let id = import_highpass(&mut destination, &package.config, ConfigAction::Create);
        let saved = get_config(&destination, id).unwrap();
        assert_eq!(saved["config"]["selected_channels"], "[]");
        assert_eq!(saved["config"][ROLES], "[]");
        assert!(saved["config"]["input_hardware_device_id"].is_null());
        assert!(saved["config"]["vibration_view_channel_index"].is_null());
        let indices: Vec<_> = saved["channels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["channel_index"].as_u64().unwrap())
            .collect();
        assert_eq!(indices, [0, 1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn pre_upgrade_detached_layout_repairs_in_export_and_round_trips_through_import() {
        use jingchen_backend::{config_package_io::export_config_only, export::ExportControl};

        let root = tempfile::tempdir().unwrap();
        let mut source = fixture();
        source.execute_batch(
            "ALTER TABLE test_config_table ADD COLUMN result_dashboard_layout TEXT;
             CREATE TABLE device_table(id INTEGER PRIMARY KEY, input_channel_count TEXT);",
        )
        .unwrap();
        let id = import_highpass(&mut source, &archive(), ConfigAction::Create);
        let layout = json!({"version":1,"columns":3,"rows":2,"panels":[
            {"id":"summary","type":"result_summary","channel":"none",
             "row":0,"column":0,"row_span":1,"column_span":3},
            {"id":"sound","type":"stft","channel":"selected_1",
             "row":1,"column":0,"row_span":1,"column_span":2},
            {"id":"vibration","type":"vibration_stft","channel":"selected_2",
             "row":1,"column":2,"row_span":1,"column_span":1}
        ]});
        // Old unbinds left the channel settings and layout intact.
        source.execute(
            "UPDATE test_config_table SET input_hardware_device_id=NULL, input_device_name=NULL,
             input_device_hostapi=NULL, input_device_samplerate=NULL, selected_channels='[]',
             vibration_view_channel_index=NULL, monitor_channel_index=NULL,
             result_dashboard_layout=?1 WHERE config_id=?2",
            params![layout.to_string(), id],
        )
        .unwrap();
        let detached = get_config(&source, id).unwrap();
        assert_eq!(detached["channels"].as_array().unwrap().len(), 2);

        let path = root.path().join("pre-upgrade-detached.dy");
        export_config_only(&source, id, &path, &ExportControl::new()).unwrap();
        assert_eq!(
            get_config(&source, id).unwrap(), detached,
            "export is read-only"
        );
        let package = read_config_package(std::fs::File::open(path).unwrap(), &|| false).unwrap();
        let mut expected = layout;
        expected["panels"][1]["channel"] = json!("primary_acoustic");
        expected["panels"][2]["channel"] = json!("vibration");
        assert_eq!(package.config["selected_channels"], json!([]));
        assert_eq!(package.config["result_dashboard_layout"], expected);
        assert_eq!(package.config["channels"].as_array().unwrap().len(), 2);

        let mut destination = fixture();
        destination
            .execute_batch("ALTER TABLE test_config_table ADD COLUMN result_dashboard_layout TEXT")
            .unwrap();
        let imported_id = import_highpass(&mut destination, &package.config, ConfigAction::Create);
        let saved = get_config(&destination, imported_id).unwrap();
        assert!(saved["config"]["input_hardware_device_id"].is_null());
        assert_eq!(saved["config"]["selected_channels"], "[]");
        let channels = saved["channels"].as_array().unwrap();
        assert_eq!(channels.len(), 2);
        assert_eq!(channels[0]["channel_index"], 0);
        assert_eq!(channels[1]["channel_index"], 1);
        assert_eq!(channels[1]["spl_weighting"], "C");
        let saved_layout: Value = serde_json::from_str(
            saved["config"]["result_dashboard_layout"].as_str().unwrap(),
        )
        .unwrap();
        assert_eq!(saved_layout, expected);
    }

    #[test]
    fn rejects_invalid_portable_selection_and_roles_even_without_local_hardware() {
        let mut conn = fixture();
        for (selected, roles, primary) in [
            (json!([0, 1, 2, 3, 4, 5, 6]), json!([]), Value::Null),
            (json!([0, 0]), json!([]), Value::Null),
            (json!([0, 1]), json!([0, 1]), json!(0)),
            (json!([0]), Value::Null, json!(0)),
            (json!([]), json!([1]), json!(1)),
            (json!([0, 1]), json!([]), json!(0)),
            (json!([0, 1]), json!([0, 0]), json!(0)),
            (json!([0, 1]), json!([0]), json!(1)),
            (json!([0, 1]), json!("bad"), Value::Null),
        ] {
            let mut package = archive();
            package["input_device_name"] = json!("Remote device");
            package["selected_channels"] = selected;
            package[ROLES] = roles;
            package["vibration_view_channel_index"] = primary;
            assert_import_rejected(&mut conn, &package);
        }
    }

    fn import_highpass(conn: &mut Connection, config: &Value, action: ConfigAction) -> i64 {
        let preview = inspect(conn, config, &Value::Null).unwrap();
        apply(
            conn,
            config,
            &Value::Null,
            &preview.revision,
            action,
            AiAction::Clear,
            None,
            no_golden,
        )
        .unwrap()
        .config_id
        .parse()
        .unwrap()
    }

    #[test]
    fn legacy_package_only_defaults_on_when_the_destination_column_exists() {
        let mut conn = fixture();
        let legacy = archive();
        let id = import_highpass(&mut conn, &legacy, ConfigAction::Create);
        assert!(get_config(&conn, id).unwrap()["config"].get(HPF).is_none());
        conn.execute_batch("ALTER TABLE test_config_table ADD COLUMN capture_highpass_20hz_enabled INTEGER DEFAULT 0").unwrap();
        assert_eq!(get_config(&conn, id).unwrap()["config"][HPF], 0);
        assert_eq!(
            import_highpass(&mut conn, &legacy, ConfigAction::Overwrite),
            id
        );
        assert_eq!(get_config(&conn, id).unwrap()["config"][HPF], 1);
    }

    #[test]
    fn explicit_highpass_values_migrate_and_survive_reexport() {
        use jingchen_backend::config_package_export::{write_config_only_package, AiBinding};
        use std::io::Cursor;

        for enabled in [true, false] {
            let mut conn = fixture();
            let mut package = archive();
            package[HPF] = json!(enabled);
            let id = import_highpass(&mut conn, &package, ConfigAction::Create);
            let raw = get_config(&conn, id).unwrap();
            assert_eq!(raw["config"][HPF], i64::from(enabled));
            let saved = normalize_config(&raw, Some(0)).unwrap();
            let ai: AiBinding = serde_json::from_value(binding()).unwrap();
            let mut bytes = Cursor::new(Vec::new());
            write_config_only_package(&mut bytes, &saved, &ai, "2026-11-17T00:00:00Z", &|| false)
                .unwrap();
            bytes.set_position(0);
            assert_eq!(
                read_config_package(bytes, &|| false).unwrap().config[HPF],
                enabled
            );

            package[HPF] = json!(!enabled);
            assert_eq!(
                import_highpass(&mut conn, &package, ConfigAction::Overwrite),
                id
            );
            assert_eq!(
                get_config(&conn, id).unwrap()["config"][HPF],
                i64::from(!enabled)
            );
        }
    }

    #[test]
    fn malformed_highpass_is_rejected_before_normalization_or_any_write() {
        let mut conn = fixture();
        let legacy = archive();
        let id = import_highpass(&mut conn, &legacy, ConfigAction::Create);
        let original = get_config(&conn, id).unwrap();
        let preview = inspect(&conn, &legacy, &Value::Null).unwrap();
        let changes = conn.total_changes();
        for bad in [json!("false"), json!(123), Value::Null] {
            let mut package = legacy.clone();
            package[HPF] = bad;
            let err = inspect(&conn, &package, &Value::Null).err().unwrap();
            assert_eq!(err.0, "INVALID_ARGUMENT");
            assert!(err.1.contains(HPF));
            let err = apply(
                &mut conn,
                &package,
                &Value::Null,
                &preview.revision,
                ConfigAction::Overwrite,
                AiAction::Clear,
                None,
                no_golden,
            )
            .err()
            .unwrap();
            assert_eq!(err.0, "INVALID_ARGUMENT");
            assert_eq!(get_config(&conn, id).unwrap(), original);
            assert_eq!(conn.total_changes(), changes);
        }
    }

    #[test]
    fn highpass_import_rolls_back_ddl_and_config_when_a_later_write_fails() {
        let mut conn = fixture();
        let mut package = archive();
        let id = import_highpass(&mut conn, &package, ConfigAction::Create);
        let original = get_config(&conn, id).unwrap();
        package[HPF] = json!(false);
        package["record_duration"] = json!(0.5);
        conn.execute_batch(
            "CREATE TRIGGER reject_channel BEFORE UPDATE ON channel_config_table
            WHEN EXISTS(SELECT 1 FROM pragma_table_info('test_config_table', 'main')
                WHERE name='capture_highpass_20hz_enabled')
            BEGIN SELECT RAISE(ABORT, 'fixture rollback'); END;",
        )
        .unwrap();
        let preview = inspect(&conn, &package, &Value::Null).unwrap();
        let before = conn.total_changes();
        let err = apply(
            &mut conn,
            &package,
            &Value::Null,
            &preview.revision,
            ConfigAction::Overwrite,
            AiAction::Clear,
            None,
            no_golden,
        )
        .err()
        .unwrap();
        assert_eq!(err.0, "DATABASE_ERROR");
        assert!(err.1.contains("fixture rollback"));
        assert!(
            conn.total_changes() > before,
            "the config write ran before the failure"
        );
        assert_eq!(get_config(&conn, id).unwrap(), original);
    }

    fn v1_package(source: &Value) -> jingchen_backend::config_package_import::ImportedConfigPackage {
        use jingchen_backend::config_package_export::write_config_only_package;
        use std::io::Cursor;

        let mut bytes = Cursor::new(Vec::new());
        let ai = serde_json::from_value(binding()).unwrap();
        let summary =
            write_config_only_package(&mut bytes, source, &ai, "2026-11-20T00:00:00Z", &|| false)
                .unwrap();
        assert_eq!(summary.format_version, 1);
        bytes.set_position(0);
        read_config_package(bytes, &|| false).unwrap()
    }

    #[test]
    fn v1_package_preserves_legacy_spl_time_constant_across_highpass_matrix() {
        for migrated_highpass in [false, true] {
            for highpass in [None, Some(false), Some(true)] {
                let mut conn = fixture();
                let mut legacy = archive();
                if migrated_highpass {
                    legacy[HPF] = json!(false);
                }
                let id = import_highpass(&mut conn, &legacy, ConfigAction::Create);
                legacy["config_name"] = json!("Existing sibling");
                legacy["channels"][0]["spl_time_constant"] = json!(0.035);
                legacy["channels"][1]["spl_time_constant"] = Value::Null;
                let sibling = import_highpass(&mut conn, &legacy, ConfigAction::Create);
                assert!(get_config(&conn, sibling).unwrap()["channels"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|row| row.get("spl_time_constant").is_none()));

                let mut source = archive();
                source["channels"][1]["spl_time_constant"] = json!(0.125);
                if let Some(enabled) = highpass {
                    source[HPF] = json!(enabled);
                }
                let package = v1_package(&source);
                assert_eq!(
                    import_highpass(&mut conn, &package.config, ConfigAction::Overwrite),
                    id
                );
                let raw = get_config(&conn, id).unwrap();
                let restored = normalize_config(&raw, Some(0)).unwrap();
                let channel = restored["channels"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|row| row["channel_index"] == 0)
                    .unwrap();
                assert_eq!(channel["spl_time_constant"], 0.125);
                let expected_highpass = highpass.map(i64::from).or(migrated_highpass.then_some(1));
                assert_eq!(
                    raw["config"].get(HPF).and_then(Value::as_i64),
                    expected_highpass
                );
                assert!(get_config(&conn, sibling).unwrap()["channels"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|row| row["spl_time_constant"] == 0.035));
            }
        }
    }

    #[test]
    fn v1_package_rolls_back_spl_and_highpass_migrations_on_later_channel_failure() {
        let mut conn = fixture();
        let mut source = archive();
        let id = import_highpass(&mut conn, &source, ConfigAction::Create);
        let original = get_config(&conn, id).unwrap();
        source[HPF] = json!(false);
        source["record_duration"] = json!(0.5);
        source["channels"][1]["spl_time_constant"] = json!(0.125);
        let package = v1_package(&source);
        conn.execute_batch(
            "CREATE TRIGGER reject_second_channel BEFORE UPDATE ON channel_config_table
            WHEN NEW.channel_index = 1
                AND EXISTS(SELECT 1 FROM pragma_table_info('channel_config_table', 'main')
                    WHERE name = 'spl_time_constant')
                AND EXISTS(SELECT 1 FROM pragma_table_info('test_config_table', 'main')
                    WHERE name = 'capture_highpass_20hz_enabled')
            BEGIN SELECT RAISE(ABORT, 'fixture rollback after SPL write'); END;",
        )
        .unwrap();
        let ai = serde_json::to_value(&package.ai_binding).unwrap();
        let preview = inspect(&conn, &package.config, &ai).unwrap();
        let before = conn.total_changes();
        let error = apply(
            &mut conn,
            &package.config,
            &ai,
            &preview.revision,
            ConfigAction::Overwrite,
            AiAction::Reuse,
            None,
            no_golden,
        )
        .unwrap_err();
        assert_eq!(error.0, "DATABASE_ERROR");
        assert!(error.1.contains("fixture rollback after SPL write"));
        assert!(
            conn.total_changes() >= before + 3,
            "config, AI binding and first channel were written"
        );
        assert_eq!(get_config(&conn, id).unwrap(), original);
    }

    #[test]
    fn package_layout_default_follows_original_generation_and_preserves_custom_v2() {
        let legacy = archive();
        let prepared = prepare(&legacy, &binding()).unwrap();
        assert_eq!(prepared.config["result_dashboard_layout"],
            jingchen_backend::dashboard_layout::default_layout());

        let mut develop = archive();
        develop["fault_types"] = json!(["异响"]);
        let prepared = prepare(&develop, &binding()).unwrap();
        assert_eq!(prepared.config["result_dashboard_layout"],
            jingchen_backend::dashboard_layout::default_develop_layout());

        let custom = json!({"version":2,"columns":2,"rows":1,"panels":[
            {"id":"声压","type":"spl","row":0,"column":0,"row_span":1,"column_span":1,"channel":"selected_1"},
            {"id":"振动","type":"vibration_stft","row":0,"column":1,"row_span":1,"column_span":1,"channel":"selected_2"}
        ]});
        develop["result_dashboard_layout"] = custom.clone();
        assert_eq!(prepare(&develop, &binding()).unwrap().config["result_dashboard_layout"], custom);
        develop["result_dashboard_layout"]["panels"][0]["type"] = json!("result_summary");
        assert!(prepare(&develop, &binding()).is_err());
    }

    #[test]
    fn v1_package_extensions_survive_import_with_the_original_default_layout() {
        use std::io::{Cursor, Write};
        use zip::{write::SimpleFileOptions, ZipWriter};

        let mut source = archive();
        source["fault_types"] = json!([" 异响 ", "转子碰擦"]);
        source["manual_judgment_buttons_visible"] = json!(true);
        let manifest = json!({"format":"jingcheng-config-package","format_version":1,
            "app":"JingChengMechanical","exported_at":"2026-11-20T00:00:00Z",
            "contents":{"config":true,"golden_samples":false,"ai_toolchain":false,"ai_package":false}});
        let payload = json!({"config":source,"ai_binding":binding(),"golden_sample_assets":{}});
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, content) in [
            ("manifest.json", manifest.to_string()),
            ("config/config.json", payload.to_string()),
        ] {
            zip.start_file(name, SimpleFileOptions::default()).unwrap();
            zip.write_all(content.as_bytes()).unwrap();
        }
        let package = read_config_package(zip.finish().unwrap(), &|| false).unwrap();
        let ai = serde_json::to_value(&package.ai_binding).unwrap();
        let mut conn = fixture();
        conn.execute_batch(
            "ALTER TABLE test_config_table ADD COLUMN fault_types_json TEXT NOT NULL DEFAULT '[]';
             ALTER TABLE test_config_table ADD COLUMN manual_judgment_buttons_visible INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE test_config_table ADD COLUMN result_dashboard_layout TEXT;"
        ).unwrap();
        let preview = inspect(&conn, &package.config, &ai).unwrap();
        let created = apply(
            &mut conn, &package.config, &ai, &preview.revision, ConfigAction::Create,
            AiAction::Reuse, None, no_golden,
        ).unwrap();
        let raw = get_config(&conn, created.config_id.parse::<i64>().unwrap()).unwrap();
        let saved = normalize_config(&raw, Some(0)).unwrap();
        assert_eq!(saved["fault_types"], json!(["异响", "转子碰擦"]));
        assert_eq!(saved["manual_judgment_buttons_visible"], true);
        assert_eq!(saved["result_dashboard_layout"], jingchen_backend::dashboard_layout::default_layout());
        let mut output = Cursor::new(Vec::new());
        let summary = jingchen_backend::config_package_export::write_config_only_package(
            &mut output, &saved, &package.ai_binding, "2026-11-20T00:00:00Z", &|| false,
        ).unwrap();
        assert_eq!(summary.format_version, 1);
        let exported = read_config_package(Cursor::new(output.into_inner()), &|| false).unwrap();
        assert_eq!(exported.config["fault_types"], json!(["异响", "转子碰擦"]));
        assert_eq!(exported.config["manual_judgment_buttons_visible"], true);
        assert_eq!(exported.config["result_dashboard_layout"], saved["result_dashboard_layout"]);
    }

    #[test]
    fn develop_fault_settings_create_and_overwrite_without_changing_plc_binding_rules() {
        let mut conn = fixture();
        conn.execute_batch(
            "ALTER TABLE test_config_table ADD COLUMN fault_types_json TEXT NOT NULL DEFAULT '[]';
             ALTER TABLE test_config_table ADD COLUMN manual_judgment_buttons_visible INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE test_config_table ADD COLUMN result_dashboard_layout TEXT;"
        ).unwrap();
        let mut config = archive();
        config["fault_types"] = json!([" 振动频率异常 ", "转子碰擦"]);
        config["manual_judgment_buttons_visible"] = json!(true);
        let ai = binding();
        let preview = inspect(&conn, &config, &ai).unwrap();
        let created = apply(
            &mut conn, &config, &ai, &preview.revision, ConfigAction::Create,
            AiAction::Reuse, None, no_golden,
        ).unwrap();
        let id = created.config_id.parse::<i64>().unwrap();
        let raw = get_config(&conn, id).unwrap();
        assert_eq!(raw["config"]["fault_types_json"], r#"["振动频率异常","转子碰擦"]"#);
        assert_eq!(raw["config"]["manual_judgment_buttons_visible"], 1);
        assert!(raw["config"]["plc_id"].is_null());
        let normalized = normalize_config(&raw, Some(0)).unwrap();
        assert_eq!(normalized["fault_types"], json!(["振动频率异常","转子碰擦"]));
        assert_eq!(normalized["manual_judgment_buttons_visible"], true);

        config["fault_types"] = json!(["转子碰擦"]);
        config["manual_judgment_buttons_visible"] = json!(false);
        let preview = inspect(&conn, &config, &ai).unwrap();
        let overwritten = apply(
            &mut conn, &config, &ai, &preview.revision, ConfigAction::Overwrite,
            AiAction::Reuse, None, no_golden,
        ).unwrap();
        assert_eq!(overwritten.config_id, created.config_id);
        let raw = get_config(&conn, id).unwrap();
        assert_eq!(raw["config"]["fault_types_json"], r#"["转子碰擦"]"#);
        assert_eq!(raw["config"]["manual_judgment_buttons_visible"], 0);
    }

    #[test]
    fn older_schema_never_silently_drops_nondefault_develop_fault_settings() {
        let mut conn = fixture();
        let mut config = archive();
        config["fault_types"] = json!(["异响"]);
        config["manual_judgment_buttons_visible"] = json!(true);
        let ai = binding();
        assert!(matches!(inspect(&conn, &config, &ai), Err(("INVALID_SCHEMA", _))));
        let result = apply(
            &mut conn, &config, &ai, "unusable", ConfigAction::Create,
            AiAction::Reuse, None, |_| -> Result<(BTreeMap<u16, GoldenBinding>, ())> {
                panic!("old-schema rejection must precede file restoration")
            },
        );
        assert!(matches!(result, Err(("INVALID_SCHEMA", _))));
        assert_eq!(conn.query_row("SELECT count(*) FROM test_config_table", [], |row| row.get::<_, i64>(0)).unwrap(), 0);
        assert_eq!(conn.query_row("SELECT count(*) FROM channel_config_table", [], |row| row.get::<_, i64>(0)).unwrap(), 0);
    }

    #[test]
    fn v2_layout_never_writes_to_old_store_even_with_default_fault_settings() {
        let mut conn = fixture();
        // A layout column by itself does not prove a v1 application can read v2.
        conn.execute_batch("ALTER TABLE test_config_table ADD COLUMN result_dashboard_layout TEXT;").unwrap();
        let mut config = archive();
        config["fault_types"] = json!([]);
        config["manual_judgment_buttons_visible"] = json!(false);
        config["result_dashboard_layout"] = json!({"version":2,"columns":1,"rows":1,"panels":[
            {"id":"频谱","type":"spectrum","row":0,"column":0,"row_span":1,"column_span":1,"channel":"selected_1"}
        ]});
        let ai = binding();
        assert!(matches!(inspect(&conn, &config, &ai), Err(("INVALID_SCHEMA", _))));
        let result = apply(
            &mut conn, &config, &ai, "unusable", ConfigAction::Create,
            AiAction::Reuse, None, |_| -> Result<(BTreeMap<u16, GoldenBinding>, ())> {
                panic!("old-schema rejection must precede file restoration")
            },
        );
        assert!(matches!(result, Err(("INVALID_SCHEMA", _))));
        for table in ["test_config_table", "channel_config_table", "test_config_ai_binding_table"] {
            assert_eq!(conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row.get::<_, i64>(0)).unwrap(), 0);
        }
    }

    #[test]
    fn develop_managed_identity_does_not_rebind_an_unrelated_legacy_device_id() {
        let mut conn = fixture();
        conn.execute_batch("CREATE TABLE managed_audio_input_table(hardware_id INTEGER PRIMARY KEY);
            INSERT INTO managed_audio_input_table VALUES(8);").unwrap();
        let config = archive(); // legacy row 8 also matches name/host/rate
        let ai = binding();
        let preview = inspect(&conn, &config, &ai).unwrap();
        assert!(preview.warnings.iter().any(|warning| warning.contains("重新绑定")));
        let created = apply(
            &mut conn, &config, &ai, &preview.revision, ConfigAction::Create,
            AiAction::Reuse, None, no_golden,
        ).unwrap();
        let id = created.config_id.parse::<i64>().unwrap();
        let raw = get_config(&conn, id).unwrap();
        assert!(raw["config"]["input_hardware_device_id"].is_null());
        assert_eq!(raw["config"]["input_device_name"], "Fixture Input");
    }

    #[test]
    fn package_create_does_not_reuse_the_highest_retired_config_id() {
        let mut conn = fixture();
        let config = archive();
        let ai = binding();
        let staged = inspect(&conn, &config, &ai).unwrap();
        let first = apply(
            &mut conn, &config, &ai, &staged.revision,
            ConfigAction::Create, AiAction::Reuse, None, no_golden,
        ).unwrap();
        let retired = first.config_id.parse::<i64>().unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute_batch(
            "DELETE FROM channel_config_table;
             DELETE FROM test_config_ai_binding_table;
             DELETE FROM test_config_table;",
        ).unwrap();
        jingchen_backend::config_id_history::record_deletion(&tx, retired).unwrap();
        tx.commit().unwrap();

        let staged = inspect(&conn, &config, &ai).unwrap();
        let next = apply(
            &mut conn, &config, &ai, &staged.revision,
            ConfigAction::Create, AiAction::Reuse, None, no_golden,
        ).unwrap();
        assert_eq!(next.config_id, (retired + 1).to_string());
    }

    #[test]
    fn overwrite_retires_local_output_even_when_the_portable_fields_match() {
        use jingchen_backend::audio_output::{FrozenOutput, OutputEndpoint, OutputHost};

        let mut conn = fixture();
        let mut config = archive();
        config["output_endpoint"] = json!({"device_id":"foreign endpoint"});
        let ai = binding();
        let create = inspect(&conn, &config, &ai).unwrap();
        let created = apply(
            &mut conn,
            &config,
            &ai,
            &create.revision,
            ConfigAction::Create,
            AiAction::Reuse,
            None,
            no_golden,
        )
        .unwrap();
        let id = created.config_id.parse().unwrap();
        assert!(crate::config_output::read_frozen_output(&conn, id)
            .unwrap()
            .is_none());
        conn.execute("UPDATE test_config_table SET updated_time=datetime('now','+8 hours') WHERE config_id=?1", [id]).unwrap();
        let preview = inspect(&conn, &config, &ai).unwrap();
        crate::config_output::bind_test_output(
            &mut conn,
            id,
            OutputEndpoint {
                host: OutputHost::Wasapi,
                device_id: "verified local playback".into(),
                device_name: "Playback Output".into(),
                sample_rate: 44100,
            },
        )
        .unwrap();
        assert_eq!(
            apply(
                &mut conn,
                &config,
                &ai,
                &preview.revision,
                ConfigAction::Overwrite,
                AiAction::Reuse,
                None,
                no_golden
            )
            .unwrap_err()
            .0,
            "STALE_CONFIG"
        );

        let preview = inspect(&conn, &config, &ai).unwrap();
        apply(
            &mut conn,
            &config,
            &ai,
            &preview.revision,
            ConfigAction::Keep,
            AiAction::Reuse,
            None,
            no_golden,
        )
        .unwrap();
        let bound = crate::config_output::read_frozen_output(&conn, id).unwrap();
        assert!(matches!(bound, Some(FrozenOutput::Bound { .. })));
        assert_eq!(
            apply(
                &mut conn,
                &config,
                &ai,
                &preview.revision,
                ConfigAction::Overwrite,
                AiAction::Reuse,
                None,
                |_| -> Result<(BTreeMap<u16, GoldenBinding>, ())> {
                    Err(("FIXTURE_FAILED", "after writing configuration".into()))
                }
            )
            .unwrap_err()
            .0,
            "FIXTURE_FAILED"
        );
        assert_eq!(
            crate::config_output::read_frozen_output(&conn, id).unwrap(),
            bound
        );

        let overwritten = apply(
            &mut conn,
            &config,
            &ai,
            &preview.revision,
            ConfigAction::Overwrite,
            AiAction::Reuse,
            None,
            no_golden,
        )
        .unwrap();
        assert_eq!(overwritten.config_id, created.config_id);
        assert_eq!(
            crate::config_output::read_frozen_output(&conn, id).unwrap(),
            Some(FrozenOutput::RebindRequired)
        );
        let saved = get_config(&conn, id).unwrap();
        assert_eq!(saved["config"]["output_device_name"], "Playback Output");
        assert_eq!(saved["config"]["output_device_samplerate"], 44100.0);
        assert!(saved["config"].get("output_endpoint").is_none());
    }

    fn import_stft_package(conn: &mut Connection, settings: Value) -> Result<ImportResult> {
        use jingchen_backend::config_package_export::write_config_only_package;
        use std::io::Cursor;

        let mut source = archive();
        source["channels"][1]
            .as_object_mut()
            .unwrap()
            .extend(object(settings).unwrap());
        let mut output = Cursor::new(Vec::new());
        let ai = serde_json::from_value(binding()).unwrap();
        write_config_only_package(&mut output, &source, &ai, "2026-11-20T00:00:00Z", &|| false)
            .unwrap();
        output.set_position(0);
        let package = read_config_package(output, &|| false).unwrap();
        let ai = serde_json::to_value(&package.ai_binding).unwrap();
        let preview = inspect(conn, &package.config, &ai)?;
        apply(
            conn,
            &package.config,
            &ai,
            &preview.revision,
            ConfigAction::Create,
            AiAction::Reuse,
            None,
            no_golden,
        )
    }

    fn stft_legacy_fixture() -> Connection {
        let conn = fixture();
        conn.execute_batch(
            "ALTER TABLE channel_config_table ADD COLUMN stft_nfft INTEGER;
             ALTER TABLE channel_config_table ADD COLUMN stft_overlap REAL;",
        )
        .unwrap();
        conn
    }

    #[test]
    fn legacy_stft_package_imports_losslessly_without_adding_columns() {
        let mut conn = stft_legacy_fixture();
        import_stft_package(&mut conn, json!({"stft_nfft":2048,"stft_overlap":0.75})).unwrap();
        let raw = get_config(&conn, 1).unwrap();
        let normalized = normalize_config(&raw, Some(0)).unwrap();
        let channel = normalized["channels"]
            .as_array()
            .unwrap()
            .iter()
            .find(|channel| channel["channel_index"] == 0)
            .unwrap();
        assert_eq!(channel["stft_win_length"], 2048);
        assert_eq!(channel["stft_hop"], 512);
        assert_eq!(channel["stft_nfft"], 2048);
        assert_eq!(channel["stft_overlap"], 0.75);
        for row in raw["channels"].as_array().unwrap() {
            assert!(row.get("stft_win_length").is_none());
            assert!(row.get("stft_hop").is_none());
        }
    }

    #[test]
    fn stft_package_adds_columns_for_custom_hops_in_legacy_schemas() {
        for has_win_length in [false, true] {
            let mut conn = stft_legacy_fixture();
            if has_win_length {
                conn.execute_batch(
                    "ALTER TABLE channel_config_table ADD COLUMN stft_win_length INTEGER",
                )
                .unwrap();
            }
            import_stft_package(&mut conn, json!({"stft_win_length":1024,"stft_hop":300})).unwrap();
            let raw = get_config(&conn, 1).unwrap();
            let channel = raw["channels"]
                .as_array()
                .unwrap()
                .iter()
                .find(|channel| channel["channel_index"] == 0)
                .unwrap();
            assert_eq!(channel["stft_win_length"], 1024);
            assert_eq!(channel["stft_hop"], 300);
        }
    }

    #[test]
    fn import_rejects_missing_columns_for_nondefault_legacy_stft_settings() {
        for (column, schema) in [
            (
                "stft_overlap",
                "ALTER TABLE channel_config_table ADD COLUMN stft_nfft INTEGER",
            ),
            (
                "stft_nfft",
                "ALTER TABLE channel_config_table ADD COLUMN stft_overlap REAL",
            ),
        ] {
            let mut conn = fixture();
            conn.execute_batch(schema).unwrap();
            let result =
                import_stft_package(&mut conn, json!({"stft_nfft":2048,"stft_overlap":0.75}));
            let error = result.expect_err("must not discard a nondefault legacy STFT setting");
            assert_eq!(error.0, "INVALID_SCHEMA");
            assert!(error.1.contains(column));
            assert_stft_import_rolled_back(&conn);
        }
    }

    #[test]
    fn failed_stft_package_import_rolls_back_lazy_columns_and_rows() {
        let mut conn = stft_legacy_fixture();
        conn.execute_batch(
            "CREATE TRIGGER fail_second_channel BEFORE INSERT ON channel_config_table
            WHEN NEW.channel_index = 1 BEGIN SELECT RAISE(ABORT, 'fixture rejected channel'); END;",
        )
        .unwrap();
        let error = import_stft_package(&mut conn, json!({"stft_win_length":1024,"stft_hop":300}))
            .unwrap_err();
        assert_eq!(error.0, "DATABASE_ERROR");
        assert!(error.1.contains("fixture rejected channel"));
        assert_stft_import_rolled_back(&conn);
    }

    fn assert_stft_import_rolled_back(conn: &Connection) {
        let stft_columns: i64 = conn.query_row(
            "SELECT count(*) FROM pragma_table_info('channel_config_table') WHERE name IN ('stft_win_length', 'stft_hop')",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(stft_columns, 0);
        for table in [CONFIG, CHANNEL, AI_BINDING] {
            let count: i64 = conn
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(count, 0, "{table}");
        }
    }

    #[test]
    fn configuration_only_package_imports_and_detaches_golden_assets() {
        use jingchen_backend::config_package_export::{write_config_only_package, AiBinding};
        use std::io::Cursor;

        let mut conn = fixture();
        let seed_config = archive();
        let seed_binding = binding();
        let seed_preview = inspect(&conn, &seed_config, &seed_binding).unwrap();
        let seed = apply(
            &mut conn,
            &seed_config,
            &seed_binding,
            &seed_preview.revision,
            ConfigAction::Create,
            AiAction::Reuse,
            None,
            no_golden,
        )
        .unwrap();
        let seed_raw = get_config(&conn, seed.config_id.parse::<i64>().unwrap()).unwrap();
        let saved = normalize_config(&seed_raw, Some(0)).unwrap();
        let ai_binding: AiBinding = serde_json::from_value(seed_binding).unwrap();
        let mut archive_bytes = Cursor::new(Vec::new());
        write_config_only_package(
            &mut archive_bytes,
            &saved,
            &ai_binding,
            "2026-11-17T00:00:00Z",
            &|| false,
        )
        .unwrap();
        archive_bytes.set_position(0);
        let imported = read_config_package(archive_bytes, &|| false).unwrap();
        assert!(imported.golden_samples.is_empty());
        let mut expected = imported.config;
        expected["config_name"] = json!("配置包导入");
        let imported_binding = serde_json::to_value(&imported.ai_binding).unwrap();
        let preview = inspect(&conn, &expected, &imported_binding).unwrap();
        assert!(preview.config_id.is_none());
        let applied = apply(
            &mut conn,
            &expected,
            &imported_binding,
            &preview.revision,
            ConfigAction::Create,
            AiAction::Clear,
            None,
            no_golden,
        )
        .unwrap();
        let id = applied.config_id.parse::<i64>().unwrap();
        let raw = get_config(&conn, id).unwrap();
        expected["config_id"] = json!(id);
        for channel in expected["channels"].as_array_mut().unwrap() {
            for name in GOLDEN_FIELDS {
                channel[*name] = Value::Null;
            }
            detach_missing_golden(channel.as_object_mut().unwrap());
        }
        assert_eq!(normalize_config(&raw, Some(0)).unwrap(), expected);
        assert_eq!(raw["ai_binding"]["enabled"], 0);
        assert!(raw["ai_binding"]["toolchain_id"].is_null());
        assert_eq!(raw["ai_binding"]["timeout_ms"], 12345);
    }

    #[test]
    fn legacy_values_roundtrip_and_overwrite_preserves_target_identity() {
        let mut conn = fixture();
        let config = archive();
        let ai = binding();
        let preview = inspect(&conn, &config, &ai).unwrap();
        assert!(preview.config_id.is_none() && preview.reusable_ai);
        let result = apply(
            &mut conn,
            &config,
            &ai,
            &preview.revision,
            ConfigAction::Create,
            AiAction::Reuse,
            None,
            no_golden,
        )
        .unwrap();
        assert_eq!(result.status, "created");
        assert_eq!(result.config_id, "1");
        assert_eq!(result.config_name, "导入工位");
        let saved = get_config(&conn, 1).unwrap();
        assert_eq!(saved["config"]["input_hardware_device_id"], 8);
        assert_eq!(saved["config"]["analysis_window_offset_ms"], 100);
        assert_eq!(saved["config"]["selected_channels"], "[1,0]");
        assert_eq!(saved["config"]["output_device_name"], "Playback Output");
        assert_eq!(saved["config"]["output_device_samplerate"], 44100.0);
        assert_eq!(saved["config"]["vibration_view_channel_index"], 0);
        assert_eq!(saved["config"]["monitor_channel_index"], 1);
        assert_eq!(saved["config"]["monitor_gain_db"], -12.0);
        assert_eq!(saved["config"]["current_meter_enabled"], 1);
        assert_eq!(saved["config"]["current_meter_host"], "meter.local");
        assert_eq!(saved["config"]["current_meter_register_count"], 2);
        assert!(saved["config"]["plc_id"].is_null());
        assert!(saved["channels"][0]["golden_sample_path"].is_null());
        assert_eq!(saved["channels"][0]["fft_golden_mode"], "absolute");
        assert_eq!(saved["channels"][0]["fft_show_golden_overlay"], 0);
        assert!(result
            .warnings
            .iter()
            .any(|warning| warning.contains("等待重新绑定")));
        let band: Value =
            serde_json::from_str(saved["channels"][0]["fft_band_limits"].as_str().unwrap())
                .unwrap();
        assert_eq!(band, config["channels"][1]["fft_band_limits"]);
        assert_eq!(saved["channels"][1]["spl_weighting"], "C");
        assert_eq!(saved["ai_binding"]["toolchain_id"], "local-ai");
        assert_eq!(saved["ai_binding"]["enabled"], 1);
        let last_channel_id = saved["channels"][1]["channel_config_id"].clone();

        conn.execute("UPDATE test_config_table SET plc_id=9, plc_device_label='target', plc_device_key='key' WHERE config_id=1", []).unwrap();
        let mut changed = config.clone();
        changed["input_device_hostapi"] = json!("Another host");
        changed["selected_channels"] = json!([1]);
        changed["vibration_view_channel_index"] = Value::Null;
        changed["channels"].as_array_mut().unwrap().pop();
        changed["current_meter"] = json!({"enabled":true, "source":"plc"});
        let preview = inspect(&conn, &changed, &ai).unwrap();
        assert_eq!(preview.config_id.as_deref(), Some("1"));
        let overwritten = apply(
            &mut conn,
            &changed,
            &ai,
            &preview.revision,
            ConfigAction::Overwrite,
            AiAction::Clear,
            None,
            no_golden,
        )
        .unwrap();
        assert_eq!(overwritten.status, "overwritten");
        assert_eq!(overwritten.config_id, result.config_id);
        let target = get_config(&conn, 1).unwrap();
        assert_eq!(target["config"]["extra"], "keep me");
        assert_eq!(
            target["config"]["created_time"],
            saved["config"]["created_time"]
        );
        assert!(target["config"]["plc_id"].is_null());
        assert!(target["config"]["plc_device_label"].is_null());
        assert!(target["config"]["plc_device_key"].is_null());
        assert!(target["config"]["input_hardware_device_id"].is_null());
        assert_eq!(target["config"]["input_device_hostapi"], "Another host");
        assert_eq!(target["config"]["current_meter_enabled"], 0);
        assert_eq!(target["config"]["current_meter_source"], "plc");
        assert_eq!(target["channels"].as_array().unwrap().len(), 1);
        assert_eq!(target["channels"][0]["channel_config_id"], last_channel_id);
        assert_eq!(target["ai_binding"]["enabled"], 0);
        assert!(target["ai_binding"]["toolchain_id"].is_null());
        assert_eq!(target["ai_binding"]["timeout_ms"], 12345);
    }

    #[test]
    fn keep_and_stale_plan_never_restore_or_write() {
        let mut conn = fixture();
        let config = archive();
        let ai = binding();
        let preview = inspect(&conn, &config, &ai).unwrap();
        apply(
            &mut conn,
            &config,
            &ai,
            &preview.revision,
            ConfigAction::Create,
            AiAction::Reuse,
            None,
            no_golden,
        )
        .unwrap();
        let preview = inspect(&conn, &config, &ai).unwrap();
        let saved = get_config(&conn, 1).unwrap();
        let reject_restore =
            |_| -> Result<(BTreeMap<u16, GoldenBinding>, ())> { panic!("restore must be skipped") };
        let kept = apply(
            &mut conn,
            &config,
            &ai,
            &preview.revision,
            ConfigAction::Keep,
            AiAction::Clear,
            None,
            reject_restore,
        )
        .unwrap();
        assert_eq!(kept.status, "kept_existing");
        assert_eq!(saved, get_config(&conn, 1).unwrap());
        conn.execute(
            "UPDATE channel_config_table SET spl_weighting='Z' WHERE config_id=1",
            [],
        )
        .unwrap();
        let edited = get_config(&conn, 1).unwrap();
        let stale = apply(
            &mut conn,
            &config,
            &ai,
            &preview.revision,
            ConfigAction::Overwrite,
            AiAction::Clear,
            None,
            reject_restore,
        )
        .unwrap_err();
        assert_eq!(stale.0, "STALE_CONFIG");
        assert_eq!(edited, get_config(&conn, 1).unwrap());

        let preview = inspect(&conn, &config, &ai).unwrap();
        conn.execute(
            "UPDATE ai_toolchain_table SET enabled=0 WHERE toolchain_id='local-ai'",
            [],
        )
        .unwrap();
        let stale = apply(
            &mut conn,
            &config,
            &ai,
            &preview.revision,
            ConfigAction::Overwrite,
            AiAction::Reuse,
            None,
            reject_restore,
        )
        .unwrap_err();
        assert_eq!(stale.0, "STALE_CONFIG");
        let preview = inspect(&conn, &config, &ai).unwrap();
        assert!(!preview.reusable_ai);
        let unavailable = apply(
            &mut conn,
            &config,
            &ai,
            &preview.revision,
            ConfigAction::Overwrite,
            AiAction::Reuse,
            None,
            reject_restore,
        )
        .unwrap_err();
        assert_eq!(unavailable.0, "INVALID_ARGUMENT");
        assert_eq!(edited, get_config(&conn, 1).unwrap());
    }

    #[test]
    fn installed_toolchain_and_config_share_one_transaction_and_binding_scope() {
        let mut conn = fixture();
        let config = archive();
        let binding = binding();
        let mut replacement = ai_registry::read_recipe(&conn, "local-ai")
            .unwrap()
            .unwrap();
        replacement.package_dir = "C:/new-package".into();
        replacement.version = "2".into();
        let old_preview = inspect(&conn, &config, &binding).unwrap();
        assert_eq!(old_preview.ai_linked_count, 0);

        let mut other = config.clone();
        other["config_name"] = json!("另一工位");
        let other_preview = inspect(&conn, &other, &binding).unwrap();
        let saved = apply(
            &mut conn,
            &other,
            &binding,
            &other_preview.revision,
            ConfigAction::Create,
            AiAction::Reuse,
            None,
            no_golden,
        )
        .unwrap();
        let saved = get_config(&conn, saved.config_id.parse().unwrap()).unwrap();
        assert_eq!(saved["ai_binding"]["analysis_window_offset_ms"], 0);
        assert_eq!(
            apply(
                &mut conn,
                &config,
                &binding,
                &old_preview.revision,
                ConfigAction::Create,
                AiAction::Install,
                Some(&replacement),
                no_golden
            )
            .unwrap_err()
            .0,
            "STALE_CONFIG",
        );

        let fresh = inspect(&conn, &config, &binding).unwrap();
        assert!(fresh.ai_conflict);
        assert_eq!(fresh.ai_linked_count, 1);
        let failed = apply(
            &mut conn,
            &config,
            &binding,
            &fresh.revision,
            ConfigAction::Create,
            AiAction::Install,
            Some(&replacement),
            |_: i64| -> Result<(BTreeMap<u16, GoldenBinding>, ())> {
                Err(("FIXTURE", "asset unavailable".into()))
            },
        );
        assert_eq!(failed.unwrap_err().0, "FIXTURE");
        assert_eq!(
            inspect(&conn, &config, &binding).unwrap().revision,
            fresh.revision
        );
        assert_eq!(
            ai_registry::read_recipe(&conn, "local-ai")
                .unwrap()
                .unwrap()
                .version,
            "1"
        );

        let replaced = apply(
            &mut conn,
            &config,
            &binding,
            &fresh.revision,
            ConfigAction::Create,
            AiAction::Install,
            Some(&replacement),
            no_golden,
        )
        .unwrap();
        assert_eq!(replaced.ai_binding_status, "replaced_toolchain");
        assert_eq!(
            ai_registry::read_recipe(&conn, "local-ai")
                .unwrap()
                .unwrap()
                .version,
            "2"
        );
        assert_eq!(
            inspect(&conn, &config, &binding).unwrap().ai_linked_count,
            2
        );
    }

    fn golden(path: std::path::PathBuf, frames: u64) -> GoldenBinding {
        GoldenBinding {
            golden_sample_path: path,
            golden_sample_label: "local sample".into(),
            golden_sample_source_channel: 3,
            golden_sample_start_sample: 13_000,
            golden_sample_num_samples: frames,
            golden_sample_start_ms: 270,
            golden_sample_duration_ms: 100,
            golden_sample_sample_rate: 48_000,
        }
    }

    #[test]
    fn bad_clip_cannot_modify_any_saved_fields() {
        let mut conn = fixture();
        let config = archive();
        let ai = binding();
        let preview = inspect(&conn, &config, &ai).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("local.wav");
        apply(
            &mut conn,
            &config,
            &ai,
            &preview.revision,
            ConfigAction::Create,
            AiAction::Reuse,
            None,
            |_| Ok((BTreeMap::from([(0, golden(path.clone(), 4800))]), ())),
        )
        .unwrap();
        let saved = get_config(&conn, 1).unwrap();
        assert_eq!(saved["channels"][0]["golden_sample_path"], json!(path));
        assert_eq!(saved["channels"][0]["golden_sample_start_sample"], 13_000);
        assert_eq!(saved["channels"][0]["golden_sample_source_channel"], 3);
        assert_eq!(saved["channels"][0]["fft_golden_mode"], "absolute");
        assert_eq!(saved["channels"][0]["fft_show_golden_overlay"], 1);

        let mut changed = config;
        changed["monitor_gain_db"] = json!(-24.0);
        let preview = inspect(&conn, &changed, &ai).unwrap();
        let error = apply(
            &mut conn,
            &changed,
            &ai,
            &preview.revision,
            ConfigAction::Overwrite,
            AiAction::Clear,
            None,
            |_| Ok((BTreeMap::from([(0, golden(path, 4799))]), ())),
        )
        .unwrap_err();
        assert_eq!(error.0, "INVALID_ARGUMENT");
        assert_eq!(saved, get_config(&conn, 1).unwrap());
    }

    #[test]
    fn imports_legacy_round_to_nearest_clip_length_at_fractional_endpoint() {
        let mut conn = fixture();
        let mut config = archive();
        config["input_device_samplerate"] = json!(44_100.0);
        config["analysis_duration"] = json!(0.106);
        config["analysis_window_offset_ms"] = json!(1);
        let ai = binding();
        let preview = inspect(&conn, &config, &ai).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let mut clip = golden(directory.path().join("legacy.wav"), 4_675);
        clip.golden_sample_sample_rate = 44_100;
        clip.golden_sample_start_sample = 441;
        clip.golden_sample_start_ms = 10;
        clip.golden_sample_duration_ms = 106;
        apply(
            &mut conn,
            &config,
            &ai,
            &preview.revision,
            ConfigAction::Create,
            AiAction::Reuse,
            None,
            |_| Ok((BTreeMap::from([(0, clip)]), ())),
        )
        .unwrap();
        let raw = get_config(&conn, 1).unwrap();
        assert_eq!(raw["channels"][0]["golden_sample_num_samples"], 4_675);
        assert_eq!(raw["channels"][0]["fft_golden_mode"], "absolute");
    }

    #[test]
    fn extra_trigger_updates_roll_back_the_import() {
        let mut conn = fixture();
        let config = archive();
        let ai = binding();
        let preview = inspect(&conn, &config, &ai).unwrap();
        apply(
            &mut conn,
            &config,
            &ai,
            &preview.revision,
            ConfigAction::Create,
            AiAction::Reuse,
            None,
            no_golden,
        )
        .unwrap();
        conn.execute_batch(
            "CREATE TABLE audit_note(message TEXT);
             CREATE TRIGGER extra_ai_change AFTER UPDATE ON test_config_ai_binding_table
             BEGIN INSERT INTO audit_note VALUES ('unexpected'); END;",
        )
        .unwrap();
        let saved = get_config(&conn, 1).unwrap();
        let mut changed = config;
        changed["monitor_gain_db"] = json!(-24.0);
        let preview = inspect(&conn, &changed, &ai).unwrap();
        let error = apply(
            &mut conn,
            &changed,
            &ai,
            &preview.revision,
            ConfigAction::Overwrite,
            AiAction::Clear,
            None,
            no_golden,
        )
        .unwrap_err();
        assert_eq!(error.0, "UNEXPECTED_SIDE_EFFECT");
        assert_eq!(saved, get_config(&conn, 1).unwrap());
        assert_eq!(
            conn.query_row("SELECT count(*) FROM audit_note", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn commit_error_keeps_publication_pinned_until_the_outcome() {
        struct PublicationGuard(Arc<AtomicBool>);
        impl Drop for PublicationGuard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let mut conn = fixture();
        let config = archive();
        let ai = binding();
        let preview = inspect(&conn, &config, &ai).unwrap();
        let guard_dropped = Arc::new(AtomicBool::new(false));
        let pinned_at_commit = Arc::new(AtomicBool::new(false));
        let dropped = guard_dropped.clone();
        let pinned = pinned_at_commit.clone();
        conn.commit_hook(Some(move || {
            pinned.store(!dropped.load(Ordering::SeqCst), Ordering::SeqCst);
            true
        }));
        let error = apply(
            &mut conn,
            &config,
            &ai,
            &preview.revision,
            ConfigAction::Create,
            AiAction::Reuse,
            None,
            |_| Ok((BTreeMap::new(), PublicationGuard(guard_dropped.clone()))),
        )
        .unwrap_err();
        assert_eq!(error.0, "COMMIT_UNCERTAIN");
        assert!(pinned_at_commit.load(Ordering::SeqCst));
        assert!(guard_dropped.load(Ordering::SeqCst));
        assert!(conn.is_autocommit());
        assert_eq!(
            conn.query_row("SELECT count(*) FROM test_config_table", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
}
