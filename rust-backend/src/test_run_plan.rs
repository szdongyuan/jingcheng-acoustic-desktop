//! Read-only preparation of a possible future test run.
//!
//! This module reads a consistent configuration/hardware snapshot and a
//! same-snapshot CPAL binding. It does not enumerate or open a device, reserve
//! a stream, validate live device formats or authorize production recording.
//! A future arbiter must prevent changes or revalidate this plan before use.

use std::fmt;
use std::io::{self, Write};
use std::path::{Component, Path, Prefix};

use jingchen_backend::config_id_history::SelectionGenerations;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use rusqlite::{Connection, Transaction};
use serde::Serialize;
use serde_json::{json, Map, Value};

use jingchen_backend::audio::{frames_for_duration, CaptureFilterPolicy, SESSION_WARMUP_SECONDS};
use jingchen_backend::audio_output::{legacy_output_fields_usable, FrozenOutput, OutputRoute};
use jingchen_backend::capture_manifest::{CaptureManifest, LegacyMetadata};
use jingchen_backend::config_read;
use jingchen_backend::config_timing::window_fits;
use jingchen_backend::cpal_input::{HostKind, InputConfig};
use jingchen_backend::legacy_config::MAX_SELECTED_CHANNELS;
use jingchen_backend::wav_store::WavSpec;

use crate::current_meter_io::MeterPlan;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlanError {
    code: &'static str,
    message: String,
}

impl PlanError {
    pub(crate) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<String> for PlanError {
    fn from(message: String) -> Self {
        Self::new("CONFIG_SNAPSHOT_ERROR", message)
    }
}

impl From<(&'static str, String)> for PlanError {
    fn from((code, message): (&'static str, String)) -> Self {
        Self { code, message }
    }
}

impl From<PlanError> for (&'static str, String) {
    fn from(value: PlanError) -> Self {
        (value.code, value.message)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputHost {
    Wasapi,
    Asio,
}

#[derive(Clone)]
pub(crate) struct InputPlan {
    pub(crate) hardware_id: i64,
    pub(crate) device_id: String,
    pub(crate) device_name: String,
    pub(crate) host: InputHost,
    pub(crate) sample_rate: u32,
    pub(crate) input_channels: u16,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ChannelPlan {
    /// Old selected_channels are physical source indexes, in output order.
    pub(crate) physical_index: usize,
    pub(crate) output_column: usize,
    /// Explicit zero means the old pipeline leaves the input uncalibrated.
    pub(crate) sensitivity_pa_per_v: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MonitorPlan {
    pub(crate) route: OutputRoute,
    pub(crate) source_channel: usize,
    pub(crate) gain_db: f64,
}

/// Keep raw configuration and machine identity internal; it is intentionally
/// not serializable. Its only UI projection is `summary()` below.
#[derive(Clone)]
pub(crate) struct TestRunPlan {
    config_id: i64,
    pub(crate) normalized_config: Value,
    filter_policy: CaptureFilterPolicy,
    pub(crate) calibration: Value,
    judgment_ai_required: Option<bool>,
    frozen_ai_tool: Option<jingchen_backend::capture_manifest::FrozenAiTool>,
    frozen_output: Option<FrozenOutput>,
    pub(crate) device: InputPlan,
    pub(crate) channels: Vec<ChannelPlan>,
    pub(crate) wav: WavSpec,
    pub(crate) warmup_frames: u64,
    pub(crate) analysis_seconds: f64,
    pub(crate) analysis_offset_ms: u64,
    pub(crate) current_meter: Result<Option<MeterPlan>, String>,
    pub(crate) monitor: Option<Result<MonitorPlan, String>>,
    summary: PlanSummary,
}

impl fmt::Debug for TestRunPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TestRunPlan")
            .field("summary", &self.summary)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct PlanSummary {
    config_id: String,
    config_name: String,
    channel_count: usize,
    sample_rate: u32,
    record_seconds: f64,
}

impl TestRunPlan {
    pub(crate) fn has_frozen_ai_tool(&self) -> bool {
        self.frozen_ai_tool.is_some()
    }

    pub(crate) fn config_id(&self) -> i64 {
        self.config_id
    }

    pub(crate) fn summary(&self) -> &PlanSummary {
        &self.summary
    }

    /// Build the exact bound input request without enumerating or opening a
    /// device. Native callback and total-pool limits are checked here.
    pub(crate) fn input_config(
        &self,
        limits: CaptureBufferLimits,
    ) -> Result<InputConfig, PlanError> {
        if self.device.device_id.trim().is_empty() {
            return Err(invalid("采集设备标识无效"));
        }
        let input = InputConfig {
            dyblue: None,
            host: match self.device.host {
                InputHost::Wasapi => HostKind::Wasapi,
                InputHost::Asio => HostKind::Asio,
            },
            device_id: self.device.device_id.clone(),
            sample_rate: self.device.sample_rate,
            channels: self.device.input_channels,
            channel_scales_v: vec![1.0; usize::from(self.device.input_channels)],
            max_callback_frames: limits.max_callback_frames,
            queue_capacity: limits.queue_capacity,
        };
        input
            .validate_buffers()
            .map_err(|error| invalid(format!("采集缓冲配置无效：{error}")))?;
        Ok(input)
    }
}

/// Callback pool limits are chosen by the capture owner, then checked against
/// the same bounds used by the input implementation before any device opens.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CaptureBufferLimits {
    pub(crate) max_callback_frames: usize,
    pub(crate) queue_capacity: usize,
}

pub(crate) const DEFAULT_CAPTURE_BUFFER_LIMITS: CaptureBufferLimits = CaptureBufferLimits {
    max_callback_frames: 4096,
    queue_capacity: 256,
};

/// Immutable inputs for one registry reservation and the matching source.
/// Constructing this value never opens a device or creates a file/DB row.
pub(crate) struct CapturePreparation {
    input: InputConfig,
    filter_policy: CaptureFilterPolicy,
    request_id: String,
    manifest: CaptureManifest,
    manifest_json: Vec<u8>,
    duration_seconds: f64,
    channels: Vec<usize>,
}

impl CapturePreparation {
    pub(crate) fn input_config(&self) -> &InputConfig {
        &self.input
    }
    pub(crate) fn filter_policy(&self) -> CaptureFilterPolicy {
        self.filter_policy
    }
    pub(crate) fn request_id(&self) -> &str {
        &self.request_id
    }
    pub(crate) fn manifest(&self) -> &CaptureManifest {
        &self.manifest
    }
    pub(crate) fn manifest_json(&self) -> &[u8] {
        &self.manifest_json
    }
    pub(crate) fn duration_seconds(&self) -> f64 {
        self.duration_seconds
    }
    pub(crate) fn channels(&self) -> &[usize] {
        &self.channels
    }
}

const MAX_RESERVATION_BYTES: usize = 128 * 1024;

struct ReservationBytes(Vec<u8>);
impl Write for ReservationBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_RESERVATION_BYTES.saturating_sub(self.0.len()) {
            return Err(io::Error::other("capture reservation exceeds size limit"));
        }
        self.0
            .try_reserve(bytes.len())
            .map_err(|_| io::Error::other("cannot allocate capture reservation"))?;
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn check_capture_snapshot(
    value: &Value,
    depth: usize,
    nodes: &mut usize,
    bytes: &mut usize,
) -> Result<(), PlanError> {
    if depth > 60 || *nodes >= 16_384 {
        return Err(invalid("采集快照嵌套或字段数量过多"));
    }
    *nodes += 1;
    let charge = |bytes: &mut usize, amount: usize| -> Result<(), PlanError> {
        *bytes = bytes
            .checked_add(amount)
            .filter(|size| *size <= MAX_RESERVATION_BYTES)
            .ok_or_else(|| invalid("采集快照过大"))?;
        Ok(())
    };
    match value {
        Value::String(text) => charge(bytes, text.len())?,
        Value::Array(values) => {
            for child in values {
                check_capture_snapshot(child, depth + 1, nodes, bytes)?;
            }
        }
        Value::Object(values) => {
            for (key, child) in values {
                charge(bytes, key.len())?;
                check_capture_snapshot(child, depth + 1, nodes, bytes)?;
            }
        }
        _ => charge(bytes, 1)?,
    }
    Ok(())
}

fn valid_recording_directory(directory: &Path) -> bool {
    let Some(text) = directory.to_str() else {
        return false;
    };
    if !directory.is_absolute()
        || text.is_empty()
        || text.trim() != text
        || text
            .split(['/', '\\'])
            .any(|part| part == "." || part == "..")
        || !matches!(directory.components().next(), Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
    {
        return false;
    }
    directory.components().all(|component| match component {
        Component::Normal(name) => name.to_str().is_some_and(|name| {
            let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
            !name.ends_with([' ', '.'])
                && !name.chars().any(|ch| {
                    ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*')
                })
                && !matches!(
                    stem.as_str(),
                    "CON"
                        | "PRN"
                        | "AUX"
                        | "NUL"
                        | "COM1"
                        | "COM2"
                        | "COM3"
                        | "COM4"
                        | "COM5"
                        | "COM6"
                        | "COM7"
                        | "COM8"
                        | "COM9"
                        | "LPT1"
                        | "LPT2"
                        | "LPT3"
                        | "LPT4"
                        | "LPT5"
                        | "LPT6"
                        | "LPT7"
                        | "LPT8"
                        | "LPT9"
                )
        }),
        Component::CurDir | Component::ParentDir => false,
        _ => true,
    })
}

/// Build a one-run frozen source/manifest request. The supplied timestamp is
/// the caller's actual metadata time, not an estimate of the physical trigger.
/// Random collisions are not retried: the registry must reject conflicts.
pub(crate) fn prepare_capture_inputs(
    plan: &TestRunPlan,
    output_dir: &Path,
    workorder: Value,
    record_date: String,
    limits: CaptureBufferLimits,
) -> Result<CapturePreparation, PlanError> {
    prepare_capture_inputs_with_entropy(plan, output_dir, workorder, record_date, limits, |bytes| {
        getrandom::fill(bytes)
            .map_err(|error| PlanError::new("RANDOM_ERROR", format!("无法生成录音标识：{error}")))
    })
}

fn prepare_capture_inputs_with_entropy(
    plan: &TestRunPlan,
    output_dir: &Path,
    workorder: Value,
    record_date: String,
    limits: CaptureBufferLimits,
    fill: impl FnOnce(&mut [u8; 16]) -> Result<(), PlanError>,
) -> Result<CapturePreparation, PlanError> {
    if !valid_recording_directory(output_dir) || record_date.trim().is_empty() {
        return Err(invalid("录音目录或记录时间无效"));
    }
    let input = plan.input_config(limits)?;
    let config = plan
        .normalized_config
        .as_object()
        .ok_or_else(|| invalid("配置快照缺失"))?;
    let duration_seconds = positive_number(config.get("record_duration"), "录音时长")?;
    let expected = frames_for_duration(plan.device.sample_rate, duration_seconds)
        .map_err(|_| invalid("录音时长超出采集支持范围"))?;
    if plan.device.device_id.trim().is_empty()
        || plan.device.input_channels == 0
        || plan.wav.sample_rate != plan.device.sample_rate
        || plan.wav.expected_frames != expected
        || usize::from(plan.wav.channels) != plan.channels.len()
        || !(1..=MAX_SELECTED_CHANNELS).contains(&plan.channels.len())
        || plan.wav.container().is_err()
        || config.get("config_id").and_then(Value::as_i64) != Some(plan.config_id())
        || config
            .get("input_hardware_device_id")
            .and_then(Value::as_i64)
            != Some(plan.device.hardware_id)
        || config.get("input_device_name").and_then(Value::as_str)
            != Some(plan.device.device_name.as_str())
    {
        return Err(invalid("采集计划与冻结设备或 WAV 规格不一致"));
    }
    let expected_host = match plan.device.host {
        InputHost::Wasapi => "Windows WASAPI",
        InputHost::Asio => "ASIO",
    };
    if config.get("input_device_hostapi").and_then(Value::as_str) != Some(expected_host) {
        return Err(invalid("采集计划中的驱动类型已变化"));
    }
    let selected = config
        .get("selected_channels")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("采集通道快照缺失"))?;
    let calibration = plan
        .calibration
        .as_object()
        .ok_or_else(|| invalid("校准快照缺失"))?;
    let mut channels = Vec::new();
    channels
        .try_reserve_exact(plan.channels.len())
        .map_err(|_| invalid("无法分配采集通道"))?;
    for (position, channel) in plan.channels.iter().enumerate() {
        if channel.output_column != position
            || channel.physical_index >= usize::from(plan.device.input_channels)
            || channels.contains(&channel.physical_index)
            || selected.get(position).and_then(Value::as_u64) != Some(channel.physical_index as u64)
        {
            return Err(invalid("采集通道与冻结顺序不一致"));
        }
        let value = calibration
            .get(&format!("In{}", channel.physical_index + 1))
            .and_then(Value::as_object)
            .and_then(|entry| entry.get("deviation_value"));
        let sensitivity = value.and_then(channel_sensitivity);
        if sensitivity.is_none_or(|value| value.to_bits() != channel.sensitivity_pa_per_v.to_bits())
        {
            return Err(invalid("采集校准与冻结快照不一致"));
        }
        channels.push(channel.physical_index);
    }
    if selected.len() != channels.len() {
        return Err(invalid("采集通道数量不一致"));
    }
    let order = workorder
        .as_object()
        .ok_or_else(|| invalid("工单必须是对象"))?;
    let model = match order.get("model") {
        None => "",
        Some(Value::String(value)) if !value.contains('\0') => value,
        _ => return Err(invalid("工单产品型号无效")),
    };
    let barcode = match order.get("sn") {
        None => Some(""),
        Some(Value::Null) => None,
        Some(Value::String(value)) if !value.contains('\0') => Some(value.as_str()),
        _ => return Err(invalid("工单条码无效")),
    };
    let name = config
        .get("config_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| invalid("配置名称无效"))?;
    let mut nodes = 0;
    let mut snapshot_bytes = 0;
    let mut config_snapshot = Value::Object(config.clone());
    let layout = config_snapshot.as_object_mut().expect("cloned configuration row")
        .remove("result_dashboard_layout");
    for value in [&config_snapshot, &plan.calibration, &workorder] {
        check_capture_snapshot(value, 0, &mut nodes, &mut snapshot_bytes)?;
    }
    if let Some(layout) = layout {
        if check_capture_snapshot(&layout, 1, &mut nodes, &mut snapshot_bytes).is_ok() {
            config_snapshot["result_dashboard_layout"] = layout;
        }
    }
    let mut random = [0u8; 16];
    fill(&mut random)?;
    let hex: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    let mut leaf_value = 0u64;
    for byte in &random[..5] {
        leaf_value = (leaf_value << 8) | u64::from(*byte);
    }
    let alphabet = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let leaf: String = (0..8)
        .map(|index| alphabet[((leaf_value >> ((7 - index) * 5)) & 31) as usize] as char)
        .collect();
    let wav_path = output_dir.join(format!("{leaf}.WAV"));
    if wav_path.as_os_str().len() > 4096 {
        return Err(invalid("录音路径过长"));
    }
    let mut manifest = CaptureManifest::new(
        format!("run_{hex}"),
        format!("audio_{hex}"),
        wav_path,
        plan.wav.sample_rate,
        channels.iter().map(|channel| *channel as u16).collect(),
        plan.wav.expected_frames,
        LegacyMetadata {
            product_model: model.to_owned(),
            record_date,
            barcode: barcode.map(str::to_owned),
            analyse_config: Some(name.to_owned()),
        },
        config_snapshot,
        workorder,
        plan.calibration.clone(),
    )
    .map_err(|error| invalid(format!("采集清单无效：{error}")))?;
    manifest.judgment_ai_required = plan.judgment_ai_required;
    manifest.frozen_ai_tool = plan.frozen_ai_tool.clone();
    manifest.frozen_output = plan.frozen_output.clone();
    let mut bytes = ReservationBytes(Vec::new());
    let mut encoded = serde_json::to_writer(&mut bytes, &manifest);
    if encoded.as_ref().is_err_and(|error| error.is_io())
        && manifest.config_snapshot.as_object_mut()
            .and_then(|config| config.remove("result_dashboard_layout")).is_some()
    {
        // Presentation consumes only the space left after recording data.
        bytes.0.clear();
        encoded = serde_json::to_writer(&mut bytes, &manifest);
    }
    encoded.map_err(|error| invalid(format!("采集清单过大或无法序列化：{error}")))?;
    Ok(CapturePreparation {
        input,
        filter_policy: plan.filter_policy,
        request_id: format!("request_{hex}"),
        manifest,
        manifest_json: bytes.0,
        duration_seconds,
        channels,
    })
}

/// The binding is checked through the sidecar's existing hardware code while
/// the configuration and hardware rows are still in the same read snapshot.
pub(crate) fn prepare(
    conn: &Connection,
    config_id: i64,
    machine_fingerprint: &str,
) -> Result<TestRunPlan, PlanError> {
    prepare_with(conn, config_id, machine_fingerprint, None, |_| Ok(())).map(|(plan, ())| plan)
}

/// Inspect related station settings in the transaction that freezes capture configuration.
pub(crate) fn prepare_with<T>(
    conn: &Connection,
    config_id: i64,
    machine_fingerprint: &str,
    generations: Option<&SelectionGenerations>,
    inspect: impl FnOnce(&Connection) -> Result<T, PlanError>,
) -> Result<(TestRunPlan, T), PlanError> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| format!("无法读取配置：{error}"))?;
    if let Some(generations) = generations {
        generations.verify(&tx)?;
    }
    let (snapshot, inspected) = read_snapshot(&tx, config_id, machine_fingerprint, inspect)?;
    tx.commit()
        .map_err(|error| format!("无法完成配置读取：{error}"))?;
    Ok((snapshot.into_plan()?, inspected))
}

struct CaptureSelection {
    input_channels: u16,
    selected_channels: Vec<u16>,
}

pub(crate) struct PlanSnapshot {
    config: config_read::ConsistentConfigSnapshot,
    selection: Result<CaptureSelection, PlanError>,
    config_id: i64,
    hardware_id: i64,
    device_id: String,
    machine_fingerprint: String,
    current_meter: Result<Option<MeterPlan>, String>,
    frozen_output: Option<FrozenOutput>,
    frozen_ai_tool: Option<jingchen_backend::capture_manifest::FrozenAiTool>,
}

impl PlanSnapshot {
    pub(crate) fn into_plan(self) -> Result<TestRunPlan, PlanError> {
        let selection = self.selection?;
        let mut plan = build_plan(
            self.config.normalize_recording()?,
            selection,
            self.config_id,
            self.hardware_id,
            self.device_id,
            self.current_meter,
            self.frozen_output,
            &self.machine_fingerprint,
        )?;
        plan.frozen_ai_tool = self.frozen_ai_tool;
        Ok(plan)
    }
}

/// Freeze the owned rows while the caller reads all other selected routes.
pub(crate) fn read_snapshot<T>(
    tx: &Transaction<'_>,
    config_id: i64,
    machine_fingerprint: &str,
    inspect: impl FnOnce(&Connection) -> Result<T, PlanError>,
) -> Result<(PlanSnapshot, T), PlanError> {
    let (config, (hardware_id, device_id, selection, inspected, current_meter, frozen_output)) =
        config_read::read_recording_config_in_transaction(
            tx,
            config_id,
            |tx, hardware_id, config| {
                let id = hardware_id.ok_or_else(|| {
                    PlanError::new(
                        "HARDWARE_REBIND_REQUIRED",
                        "配置未绑定受管输入硬件，请在硬件页面重新选择并确认校准。",
                    )
                })?;
                let device_id =
                    crate::hardware_assets::bound_device_id(tx, id, machine_fingerprint)
                        .map_err(PlanError::from)?;
                let inspected = inspect(tx)?;
                // Keep raw admission in this snapshot, but report its error
                // at plan construction so PLC route checks keep precedence.
                let selection = (|| {
                    let input_channels = tx
                        .query_row(
                            "SELECT channel_count FROM main.input_hardware_table WHERE hardware_id=?1",
                            [id],
                            |row| row.get::<_, u16>(0),
                        )
                        .map_err(|error| invalid(format!("输入硬件通道数无效：{error}")))?;
                    if input_channels == 0 {
                        return Err(invalid("输入硬件通道数无效"));
                    }
                    let selected_channels = crate::develop_capture_plan::capture_columns(
                        &Value::Object(config.clone()),
                        input_channels,
                    )
                    .map_err(invalid)?;
                    Ok(CaptureSelection {
                        input_channels,
                        selected_channels,
                    })
                })();
                Ok::<_, PlanError>((
                    id,
                    device_id,
                    selection,
                    inspected,
                    freeze_current_meter(tx, config_id, config),
                    if legacy_output_fields_usable(config) {
                        crate::config_output::read_frozen_output(tx, config_id)
                            .unwrap_or(Some(FrozenOutput::RebindRequired))
                    } else {
                        Some(FrozenOutput::RebindRequired)
                    },
                ))
            },
        )?;
    let frozen_ai_tool = if frozen_ai_requirement(Some(config.ai_binding())) == Some(true) {
        crate::ai_settings::frozen_tool(tx, config_id).ok().flatten()
    } else {
        None
    };
    Ok((
        PlanSnapshot {
            config,
            selection,
            config_id,
            hardware_id,
            device_id,
            machine_fingerprint: machine_fingerprint.to_owned(),
            current_meter,
            frozen_output,
            frozen_ai_tool,
        },
        inspected,
    ))
}

fn freeze_current_meter(
    conn: &Connection,
    config_id: i64,
    config: &Map<String, Value>,
) -> Result<Option<MeterPlan>, String> {
    let settings = jingchen_backend::legacy_config::normalize_current_meter(config)
        .map_err(|detail| format!("电流表设置无效（{detail}）"))?;
    let plc_id = if settings["enabled"] == true && settings["source"] == "plc" {
        conn.query_row(
            "SELECT plc_id FROM main.test_config_table WHERE config_id=?1",
            [config_id],
            |row| row.get::<_, Option<i64>>(0),
        )
        .map_err(|error| format!("无法读取电流表 PLC 绑定（{error}）"))?
    } else {
        None
    };
    MeterPlan::load(conn, &json!({"current_meter":settings,"plc_id":plc_id}))
}

fn invalid(message: impl Into<String>) -> PlanError {
    PlanError::new("INVALID_RUN_CONFIG", message)
}

fn positive_number(value: Option<&Value>, label: &str) -> Result<f64, PlanError> {
    let number = value
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .ok_or_else(|| invalid(format!("{label}必须是大于零的有限数值")))?;
    Ok(number)
}

fn monitor_plan(
    raw: &Value,
    frozen_output: Option<&FrozenOutput>,
    machine_fingerprint: &str,
    first_selected: usize,
    input_channels: u16,
) -> Option<Result<MonitorPlan, String>> {
    if [
        "output_device_name",
        "output_device_hostapi",
        "output_device_samplerate",
    ]
    .iter()
    .all(|&key| {
        let value = &raw[key];
        value.is_null() || value.as_str().is_some_and(|text| text.trim().is_empty())
    }) {
        return None;
    }
    Some((|| {
        let route = match OutputRoute::from_snapshot(frozen_output, raw, Some(machine_fingerprint))
        {
            OutputRoute::Unavailable(reason) => return Err(reason),
            route => route,
        };
        let channel = &raw["monitor_channel_index"];
        let source_channel = if channel.is_null() {
            first_selected
        } else {
            channel_sensitivity(channel)
                .filter(|index| {
                    index.fract() == 0.0 && *index >= 0.0 && *index < f64::from(input_channels)
                })
                .map(|index| index as usize)
                .ok_or("监听通道无效或超出输入硬件范围")?
        };
        let gain = &raw["monitor_gain_db"];
        let gain_db = if gain.is_null() {
            0.0
        } else {
            channel_sensitivity(gain)
                .filter(|gain| (-60.0..=35.0).contains(gain))
                .ok_or("监听增益必须是 -60 至 35 dB 的有限数值")?
        };
        Ok(MonitorPlan {
            route,
            source_channel,
            gain_db,
        })
    })())
}

fn build_plan(
    snapshot: Value,
    selection: CaptureSelection,
    config_id: i64,
    hardware_id: i64,
    device_id: String,
    current_meter: Result<Option<MeterPlan>, String>,
    frozen_output: Option<FrozenOutput>,
    machine_fingerprint: &str,
) -> Result<TestRunPlan, PlanError> {
    let config = snapshot
        .get("normalized")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("配置快照缺失"))?;
    let name = config
        .get("config_name")
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(|| invalid("配置名称无效"))?;
    if config.get("config_id").and_then(Value::as_i64) != Some(config_id)
        || config
            .get("input_hardware_device_id")
            .and_then(Value::as_i64)
            != Some(hardware_id)
    {
        return Err(invalid("配置和绑定硬件的身份不一致"));
    }
    for key in ["input_device_name", "input_device_hostapi"] {
        if config
            .get(key)
            .and_then(Value::as_str)
            .is_none_or(|s| s.trim().is_empty())
        {
            return Err(invalid("配置未选择输入设备，请重新保存配置"));
        }
    }
    // Legacy uses the hardware rate when it differs from the configuration's
    // saved positive rate; preserve the original config while freezing both.
    let _config_rate = positive_number(config.get("input_device_samplerate"), "配置采样率")?;
    let hardware = snapshot
        .get("hardware")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("输入硬件快照缺失"))?;
    if hardware.get("source").and_then(Value::as_str) != Some("managed") {
        return Err(PlanError::new(
            "HARDWARE_REBIND_REQUIRED",
            "配置未绑定受管输入硬件，请重新选择设备并确认校准。",
        ));
    }
    let row = hardware
        .get("row")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            PlanError::new(
                "HARDWARE_REBIND_REQUIRED",
                "配置绑定的输入硬件不存在，请重新选择设备并确认校准。",
            )
        })?;
    let device_name = row
        .get("device_name")
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(|| invalid("输入硬件名称无效"))?
        .to_owned();
    let host = match row.get("hostapi").and_then(Value::as_str) {
        Some("Windows WASAPI") => InputHost::Wasapi,
        Some("ASIO") => InputHost::Asio,
        _ => return Err(invalid("输入硬件驱动类型不受支持")),
    };
    if config.get("input_device_name").and_then(Value::as_str) != Some(device_name.as_str())
        || config.get("input_device_hostapi").and_then(Value::as_str)
            != row.get("hostapi").and_then(Value::as_str)
    {
        return Err(invalid(
            "配置中的输入设备与绑定硬件不一致，请重新选择并保存配置",
        ));
    }
    let rate = positive_number(row.get("samplerate"), "输入硬件采样率")?;
    if rate.fract() != 0.0 || rate > u32::MAX as f64 {
        return Err(invalid("输入硬件采样率必须是受支持的整数"));
    }
    let sample_rate = rate as u32;
    let CaptureSelection {
        input_channels,
        selected_channels,
    } = selection;
    if device_id.trim().is_empty() {
        return Err(PlanError::new(
            "HARDWARE_REBIND_REQUIRED",
            "设备绑定缺少稳定标识，请重新选择设备并确认校准。",
        ));
    }
    let record = positive_number(config.get("record_duration"), "录音时长")?;
    let analysis = positive_number(config.get("analysis_duration"), "分析时长")?;
    let offset = config
        .get("analysis_window_offset_ms")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid("分析窗起始偏移必须为不小于零的整数"))?;
    if !window_fits(record, analysis, offset) {
        return Err(invalid("分析窗起始偏移加分析时长不能超过录音时长"));
    }
    let frames = frames_for_duration(sample_rate, record)
        .map_err(|_| invalid("录音时长超出采集支持范围"))?;
    let wav = WavSpec {
        sample_rate,
        channels: selected_channels.len() as u16,
        expected_frames: frames,
    };
    wav.container()
        .map_err(|_| invalid("录音格式或帧数超出 WAV 支持范围"))?;
    let warmup_frames = frames_for_duration(sample_rate, SESSION_WARMUP_SECONDS)
        .map_err(|_| invalid("录音预热帧数无效"))?;
    frames
        .checked_add(warmup_frames)
        .ok_or_else(|| invalid("录音及预热帧数超出采集支持范围"))?;
    let raw_calibration = match row.get("mic_cal") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Object(value)) if value.len() == 1 => value
            .get("$sqlite_blob_base64")
            .and_then(Value::as_str)
            .and_then(|text| STANDARD.decode(text).ok())
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .ok_or_else(|| invalid("输入硬件校准数据不是有效 UTF-8"))?,
        _ => return Err(invalid("输入硬件校准数据不可读取，请在硬件页面检查")),
    };
    let calibration: Value = serde_json::from_str(&raw_calibration)
        .map_err(|_| invalid("输入硬件校准数据无效，请在硬件页面检查"))?;
    let calibration_map = calibration
        .as_object()
        .ok_or_else(|| invalid("输入硬件校准数据必须是对象"))?;
    let mut channels = Vec::with_capacity(selected_channels.len());
    for (output_column, physical_index) in selected_channels.iter().copied().map(usize::from).enumerate() {
        let key = format!("In{}", physical_index + 1);
        let entry = calibration_map
            .get(&key)
            .and_then(Value::as_object)
            .ok_or_else(|| invalid(format!("输入硬件缺少通道 {key} 的校准")))?;
        let value = entry
            .get("deviation_value")
            .ok_or_else(|| invalid(format!("通道 {key} 缺少校准值")))?;
        let sensitivity = channel_sensitivity(value)
            .ok_or_else(|| invalid(format!("通道 {key} 校准值无效，请在硬件页面检查")))?;
        channels.push(ChannelPlan {
            physical_index,
            output_column,
            sensitivity_pa_per_v: sensitivity,
        });
    }
    let summary = PlanSummary {
        config_id: config_id.to_string(),
        config_name: name.to_owned(),
        channel_count: channels.len(),
        sample_rate,
        record_seconds: record,
    };
    let monitor = monitor_plan(
        &snapshot["raw"]["config"],
        frozen_output.as_ref(),
        machine_fingerprint,
        usize::from(selected_channels[0]),
        input_channels,
    );
    let normalized_config = Value::Object(config.clone());
    Ok(TestRunPlan {
        config_id,
        filter_policy: CaptureFilterPolicy::from_config(&normalized_config),
        normalized_config,
        calibration,
        judgment_ai_required: frozen_ai_requirement(snapshot.pointer("/raw/ai_binding")),
        frozen_ai_tool: None,
        frozen_output,
        device: InputPlan {
            hardware_id,
            device_id,
            device_name,
            host,
            sample_rate,
            input_channels,
        },
        channels,
        wav,
        warmup_frames,
        analysis_seconds: analysis,
        analysis_offset_ms: offset,
        current_meter,
        monitor,
        summary,
    })
}

// Keep only the fact needed for judgment. Tool paths, model parameters and
// credentials belong to the configuration, not the recording manifest.
fn frozen_ai_requirement(binding: Option<&Value>) -> Option<bool> {
    match binding? {
        Value::Null => Some(false),
        binding => match binding.get("enabled")? {
            Value::Bool(enabled) => Some(*enabled),
            Value::Number(enabled) => enabled.as_i64().map(|flag| flag != 0),
            _ => None,
        },
    }
}

pub(crate) fn channel_sensitivity(value: &Value) -> Option<f64> {
    match value {
        Value::Number(value) => value.as_f64(),
        Value::String(text) => parse_python_float(text),
        _ => None,
    }
    .filter(|value| value.is_finite())
}

fn parse_python_float(text: &str) -> Option<f64> {
    let text = text.trim();
    let bytes = text.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'_'
            && (index == 0
                || index + 1 == bytes.len()
                || !bytes[index - 1].is_ascii_digit()
                || !bytes[index + 1].is_ascii_digit())
        {
            return None;
        }
    }
    text.replace('_', "").parse().ok()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn freezes_ai_requirement_without_copying_tool_parameters() {
        assert_eq!(frozen_ai_requirement(Some(&Value::Null)), Some(false));
        assert_eq!(
            frozen_ai_requirement(Some(&json!({"enabled":0}))),
            Some(false)
        );
        assert_eq!(
            frozen_ai_requirement(Some(&json!({"enabled":1,"params_json":"fixture"}))),
            Some(true)
        );
        assert_eq!(frozen_ai_requirement(Some(&json!({"enabled":"0"}))), None);
        assert_eq!(frozen_ai_requirement(None), None);
    }
    use serde_json::json;

    pub(crate) fn fixture() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE test_config_table (config_id INTEGER PRIMARY KEY, config_name TEXT, record_duration REAL, analysis_duration REAL, analysis_window_offset_ms INTEGER, input_hardware_device_id INTEGER, input_device_name TEXT, input_device_hostapi TEXT, input_device_samplerate REAL, selected_channels TEXT, vibration_view_channel_index INTEGER, monitor_channel_index INTEGER, monitor_gain_db REAL, result_dashboard_layout TEXT); \
             CREATE TABLE channel_config_table (channel_config_id INTEGER PRIMARY KEY, config_id INTEGER, channel_index INTEGER); \
             CREATE TABLE test_config_ai_binding_table (binding_id INTEGER PRIMARY KEY, config_id INTEGER); \
             CREATE TABLE input_hardware_table (hardware_id INTEGER PRIMARY KEY, alias TEXT UNIQUE, device_name TEXT, hostapi TEXT, samplerate REAL, channel_count INTEGER, mic_cal TEXT, created_time TEXT, updated_time TEXT); \
             CREATE TABLE device_table (id INTEGER PRIMARY KEY, input_channel_count TEXT);",
        ).unwrap();
        let identity = crate::hardware_assets::InputIdentity {
            name: "Dongyuan".into(),
            hostapi: "Windows WASAPI".into(),
            sample_rate: 48_000,
            channels: 4,
            device_id: "private-device-id".into(),
            machine_fingerprint: "this-machine".into(),
        };
        crate::hardware_assets::add(&mut conn, "设备", &identity).unwrap();
        conn.execute_batch(
            "INSERT INTO test_config_table VALUES (9007199254740993,'生产配置',0.3,0.2,100,1,'Dongyuan','Windows WASAPI',48000,'[3,0]',3,0,0,NULL); \
             INSERT INTO channel_config_table VALUES (1,9007199254740993,0); \
             INSERT INTO channel_config_table VALUES (2,9007199254740993,3);",
        ).unwrap();
        let calibration = json!({
            "In1":{"deviation_value":"2.5", "binding_index":3, "is_selected":0},
            "In2":{"deviation_value":"0", "binding_index":1, "is_selected":1},
            "In3":{"deviation_value":"0", "binding_index":2, "is_selected":1},
            "In4":{"deviation_value":"0", "binding_index":0, "is_selected":1}
        });
        conn.execute(
            "UPDATE input_hardware_table SET mic_cal=?1 WHERE hardware_id=1",
            [calibration.to_string()],
        )
        .unwrap();
        conn
    }

    const ID: i64 = 9_007_199_254_740_993;

    fn add_output_fields(conn: &Connection) {
        conn.execute_batch(
            "ALTER TABLE test_config_table ADD COLUMN output_device_name TEXT;
             ALTER TABLE test_config_table ADD COLUMN output_device_hostapi TEXT;
             ALTER TABLE test_config_table ADD COLUMN output_device_samplerate REAL;",
        )
        .unwrap();
    }

    fn limits() -> CaptureBufferLimits {
        CaptureBufferLimits {
            max_callback_frames: 4096,
            queue_capacity: 16,
        }
    }

    #[test]
    fn legacy_capture_preparation_keeps_the_original_filter_policy_after_a_db_edit() {
        let conn = fixture();
        let on = prepare(&conn, ID, "this-machine").unwrap();
        conn.execute_batch("ALTER TABLE test_config_table ADD COLUMN capture_highpass_20hz_enabled INTEGER DEFAULT 0;").unwrap();
        let off = prepare(&conn, ID, "this-machine").unwrap();
        let temp = tempfile::tempdir().unwrap();
        let path = std::fs::canonicalize(temp.path()).unwrap();
        let prepare_inputs = |plan| prepare_capture_inputs(plan, &path, json!({}), "2026-11-20".into(), limits()).unwrap();
        let on = prepare_inputs(&on);
        let off = prepare_inputs(&off);
        assert_eq!(on.filter_policy().first_exempt_channel(), Some(3));
        assert!(on.filter_policy().filters_channel(0));
        assert!(!on.filter_policy().filters_channel(3));
        assert!(!off.filter_policy().filters_channel(0));
    }

    #[test]
    fn capture_inputs_freeze_physical_binding_and_are_accepted_by_reserved_writer() {
        use jingchen_backend::capture_registry_v2::{CaptureRegistryV2, ReserveV2Outcome};
        use jingchen_backend::capture_worker::{CaptureEngine, PreparedReservedCapture};
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let directory = root.join("audio");
        std::fs::create_dir(&directory).unwrap();
        let db_path = root.join("legacy.db");
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY,file_path TEXT)",
        )
        .unwrap();
        drop(db);
        let conn = fixture();
        let mut plan = prepare(&conn, ID, "this-machine").unwrap();
        let default_input = plan.input_config(DEFAULT_CAPTURE_BUFFER_LIMITS).unwrap();
        assert_eq!(
            (
                default_input.max_callback_frames,
                default_input.queue_capacity
            ),
            (4096, 256)
        );
        let original_config = plan.normalized_config.clone();
        let original_calibration = plan.calibration.clone();
        let order = json!({"model":" M/测试 ", "sn":" SN/测试 ", "trigger_source":"plc"});
        let value = prepare_capture_inputs_with_entropy(
            &plan,
            &directory,
            order.clone(),
            "2026-11-20".into(),
            limits(),
            |bytes| {
                *bytes = [0x5a; 16];
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 0);
        assert_eq!(value.input_config().host, HostKind::Wasapi);
        assert_eq!(value.input_config().device_id, "private-device-id");
        assert_eq!(
            (
                value.input_config().sample_rate,
                value.input_config().channels
            ),
            (48_000, 4)
        );
        assert_eq!(
            (
                value.input_config().max_callback_frames,
                value.input_config().queue_capacity
            ),
            (4096, 16)
        );
        assert_eq!(value.channels(), &[3, 0]);
        assert_eq!(value.duration_seconds(), 0.3);
        let manifest = value.manifest();
        assert_eq!(manifest.source_channels, [3, 0]);
        assert_eq!(manifest.expected_frames, 14_400);
        assert_eq!(manifest.sample_rate, 48_000);
        assert_eq!(manifest.legacy.product_model, " M/测试 ");
        assert_eq!(manifest.legacy.barcode.as_deref(), Some(" SN/测试 "));
        assert_eq!(manifest.legacy.analyse_config.as_deref(), Some("生产配置"));
        assert_eq!(manifest.legacy.record_date, "2026-11-20");
        assert_eq!(manifest.workorder_snapshot, order);
        assert_eq!(manifest.config_snapshot, original_config);
        assert_eq!(manifest.calibration_snapshot, original_calibration);
        let leaf = manifest.wav_path.file_name().unwrap().to_str().unwrap();
        assert_eq!(leaf.len(), 12);
        assert!(
            leaf.ends_with(".WAV")
                && leaf[..8]
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        );
        assert!(!manifest.wav_path.to_string_lossy().contains("SN/测试"));
        assert_ne!(manifest.run_id, manifest.audio_data_id);
        assert_ne!(value.request_id(), manifest.run_id);
        assert_eq!(
            serde_json::from_slice::<CaptureManifest>(value.manifest_json()).unwrap(),
            *manifest
        );
        plan.normalized_config["config_name"] = json!("changed after freezing");
        plan.calibration["In1"]["deviation_value"] = json!("999");
        assert_eq!(value.manifest().config_snapshot, original_config);
        assert_eq!(value.manifest().calibration_snapshot, original_calibration);

        let mut registry = CaptureRegistryV2::open(&db_path).unwrap();
        let ReserveV2Outcome::New(permit) = registry
            .reserve(value.request_id(), value.manifest_json())
            .unwrap()
        else {
            panic!("fresh capture preparation must reserve exactly once");
        };
        let mut engine = CaptureEngine::new(
            value.input_config().sample_rate,
            usize::from(value.input_config().channels),
            8,
        )
        .unwrap();
        engine.set_stream_generation(7).unwrap();
        let writer =
            PreparedReservedCapture::create(engine.reserved_capture_owner(), permit).unwrap();
        assert_eq!(writer.logical_manifest(), value.manifest());
        assert!(writer.actual_wav_path().exists() && writer.manifest_path().exists());
    }

    #[test]
    fn capture_preparation_rejects_bad_inputs_and_bounds_pool_without_allocating_it() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let conn = fixture();
        let plan = prepare(&conn, ID, "this-machine").unwrap();
        let make = |plan: &TestRunPlan, path: &Path, order: Value, date: &str, limits| {
            prepare_capture_inputs_with_entropy(plan, path, order, date.into(), limits, |bytes| {
                *bytes = [1; 16];
                Ok(())
            })
        };
        for path in [
            r"relative\audio",
            r"\\server\share\audio",
            r"C:\bad\..\audio",
            r"C:\CON\audio",
            r"\\?\Volume{00000000-0000-0000-0000-000000000000}\audio",
        ] {
            assert!(
                make(&plan, Path::new(path), json!({}), "date", limits()).is_err(),
                "{path}"
            );
        }
        assert!(make(&plan, &directory, json!({}), "  ", limits()).is_err());
        assert!(make(&plan, &directory, json!({"model":7}), "date", limits()).is_err());
        assert!(make(
            &plan,
            &directory,
            json!({"sn":"x".repeat(MAX_RESERVATION_BYTES)}),
            "date",
            limits()
        )
        .is_err());
        for limit in [
            CaptureBufferLimits {
                max_callback_frames: 0,
                queue_capacity: 2,
            },
            CaptureBufferLimits {
                max_callback_frames: 1,
                queue_capacity: 1,
            },
            CaptureBufferLimits {
                max_callback_frames: 262_145,
                queue_capacity: 2,
            },
            CaptureBufferLimits {
                max_callback_frames: 262_144,
                queue_capacity: 129,
            },
        ] {
            assert!(make(&plan, &directory, json!({}), "date", limit).is_err());
        }
        assert!(make(
            &plan,
            &directory,
            json!({}),
            "date",
            CaptureBufferLimits {
                max_callback_frames: 262_144,
                queue_capacity: 128
            }
        )
        .is_ok());
        let mut bad = plan.clone();
        bad.device.device_id.clear();
        assert!(make(&bad, &directory, json!({}), "date", limits()).is_err());
        let mut bad = plan.clone();
        bad.wav.expected_frames += 1;
        assert!(make(&bad, &directory, json!({}), "date", limits()).is_err());
        let mut bad = plan.clone();
        bad.channels[0].physical_index = 1;
        assert!(make(&bad, &directory, json!({}), "date", limits()).is_err());
        let mut bad = plan.clone();
        bad.calibration["In4"]["deviation_value"] = json!("-0.0");
        assert!(make(&bad, &directory, json!({}), "date", limits()).is_err());
        let mut nested = json!(null);
        for _ in 0..62 {
            nested = json!([nested]);
        }
        assert!(make(
            &plan,
            &directory,
            json!({"nested":nested}),
            "date",
            limits()
        )
        .is_err());
        let error = prepare_capture_inputs_with_entropy(
            &plan,
            &directory,
            json!({}),
            "date".into(),
            limits(),
            |_| Err(PlanError::new("RANDOM_ERROR", "injected")),
        );
        assert!(matches!(
            error,
            Err(PlanError {
                code: "RANDOM_ERROR",
                ..
            })
        ));
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 0);
    }

    #[test]
    fn distinct_entropy_produces_distinct_safe_names_and_ids() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::canonicalize(temp.path()).unwrap();
        let conn = fixture();
        let plan = prepare(&conn, ID, "this-machine").unwrap();
        let first = prepare_capture_inputs_with_entropy(
            &plan,
            &directory,
            json!({}),
            "date".into(),
            limits(),
            |bytes| {
                *bytes = [0; 16];
                Ok(())
            },
        )
        .unwrap();
        let second = prepare_capture_inputs_with_entropy(
            &plan,
            &directory,
            json!({}),
            "date".into(),
            limits(),
            |bytes| {
                *bytes = [1; 16];
                Ok(())
            },
        )
        .unwrap();
        assert_ne!(first.request_id(), second.request_id());
        assert_ne!(first.manifest().run_id, second.manifest().run_id);
        assert_ne!(
            first.manifest().audio_data_id,
            second.manifest().audio_data_id
        );
        assert_ne!(first.manifest().wav_path, second.manifest().wav_path);
        assert_eq!(first.manifest().legacy.barcode.as_deref(), Some(""));
        assert_eq!(first.manifest().legacy.product_model, "");
    }

    #[test]
    fn manual_plan_checks_retirement_before_resolving_the_replacement_hardware() {
        use jingchen_backend::config_id_history::{record_deletion, CONFIG_SELECTION_CHANGED};

        let mut conn = fixture();
        let prior = SelectionGenerations::read(&conn, &[ID]).unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute("DELETE FROM main.test_config_table WHERE config_id=?1", [ID])
            .unwrap();
        record_deletion(&tx, ID).unwrap();
        tx.commit().unwrap();
        conn.execute(
            "INSERT INTO main.test_config_table(config_id,config_name)
             VALUES(?1,'replacement with no hardware')",
            [ID],
        ).unwrap();

        let plan = prepare_with(&conn, ID, "this-machine", Some(&prior), |_| Ok(()));
        let error = plan.unwrap_err();
        assert_eq!(error.code, CONFIG_SELECTION_CHANGED);
        assert!(error.message.contains("重新选择配置"));
    }

    #[test]
    fn plan_freezes_same_snapshot_and_preserves_physical_channel_order() {
        let conn = fixture();
        let (plan, config_name) = prepare_with(&conn, ID, "this-machine", None, |snapshot| {
            assert!(!snapshot.is_autocommit());
            snapshot
                .query_row(
                    "SELECT config_name FROM test_config_table WHERE config_id=?1",
                    [ID],
                    |row| row.get::<_, String>(0),
                )
                .map_err(|error| PlanError::from(error.to_string()))
        })
        .unwrap();
        assert_eq!(plan.config_id(), ID);
        assert_eq!(plan.normalized_config["config_name"], config_name);
        assert_eq!(plan.device.hardware_id, 1);
        assert_eq!(plan.device.device_id, "private-device-id");
        assert_eq!(plan.device.host, InputHost::Wasapi);
        assert_eq!(plan.device.input_channels, 4);
        assert_eq!(
            plan.channels,
            [
                ChannelPlan {
                    physical_index: 3,
                    output_column: 0,
                    sensitivity_pa_per_v: 0.0
                },
                ChannelPlan {
                    physical_index: 0,
                    output_column: 1,
                    sensitivity_pa_per_v: 2.5
                },
            ]
        );
        assert_eq!(plan.normalized_config["selected_channels"], json!([3, 0]));
        assert_eq!(plan.analysis_offset_ms, 100);
        assert_eq!(plan.analysis_seconds, 0.2);
        assert_eq!(plan.wav.expected_frames, 14_400);
        assert_eq!(plan.wav.channels, 2);
        assert_eq!(plan.warmup_frames, 2_400);
        let output = serde_json::to_value(plan.summary()).unwrap();
        assert_eq!(
            output,
            json!({"config_id":"9007199254740993", "config_name":"生产配置", "channel_count":2, "sample_rate":48000, "record_seconds":0.3})
        );
        assert!(!output.to_string().contains("private-device-id"));
        assert!(!format!("{plan:?}").contains("private-device-id"));
        assert!(!format!("{plan:?}").contains("normalized_config"));

        conn.execute("UPDATE input_hardware_table SET mic_cal='{}'", [])
            .unwrap();
        assert_eq!(plan.channels[1].sensitivity_pa_per_v, 2.5);
        assert_eq!(plan.calibration["In1"]["deviation_value"], "2.5");
    }

    #[test]
    fn optional_meter_validation_does_not_block_the_recording_plan() {
        let conn = fixture();
        assert!(prepare(&conn, ID, "this-machine")
            .unwrap()
            .current_meter
            .unwrap()
            .is_none());
        conn.execute_batch(
            "ALTER TABLE test_config_table ADD COLUMN current_meter_enabled INTEGER DEFAULT 1;
            ALTER TABLE test_config_table ADD COLUMN current_meter_host TEXT DEFAULT '127.0.0.1';",
        )
        .unwrap();
        let configured = prepare(&conn, ID, "this-machine").unwrap();
        assert_eq!(
            configured.normalized_config["current_meter"]["host"],
            "127.0.0.1"
        );
        assert_eq!(
            configured
                .current_meter
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap()
                .unit(),
            Some("mA")
        );

        conn.execute("UPDATE test_config_table SET current_meter_host=''", [])
            .unwrap();
        let missing_host = prepare(&conn, ID, "this-machine").unwrap();
        assert!(missing_host.current_meter.is_err());
        assert_eq!(missing_host.wav, configured.wav);

        conn.execute("UPDATE test_config_table SET current_meter_host=x'ff'", [])
            .unwrap();
        let malformed_meter = prepare(&conn, ID, "this-machine").unwrap();
        assert!(malformed_meter.current_meter.is_err());
        assert_eq!(malformed_meter.wav, configured.wav);
    }

    #[test]
    fn legacy_layout_failures_leave_recording_preparation_and_raw_config_intact() {
        let conn = fixture();
        let expected = jingchen_backend::dashboard_layout::default_layout();
        let directory = tempfile::tempdir().unwrap();
        use rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH;
        let original_limit = conn.limit(SQLITE_LIMIT_LENGTH);
        for (bytes, sql_type) in [("'{broken'", "text"), ("X'FF'", "blob"), ("zeroblob(9000000)", "blob")] {
            conn.set_limit(SQLITE_LIMIT_LENGTH, original_limit);
            conn.execute(&format!("UPDATE test_config_table SET result_dashboard_layout={bytes}"), []).unwrap();
            conn.set_limit(SQLITE_LIMIT_LENGTH, 8 * 1024 * 1024);
            let before: (String, i64) = conn.query_row("SELECT typeof(result_dashboard_layout), length(result_dashboard_layout) FROM test_config_table", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            }).unwrap();
            assert_eq!(before.0, sql_type);
            let plan = prepare(&conn, ID, "this-machine").unwrap();
            let request = prepare_capture_inputs(
                &plan, directory.path(), json!({"sn":"LAYOUT","model":"fixture","trigger_source":"manual"}),
                "2026-11-21".into(), limits(),
            ).unwrap();
            assert_eq!(request.input_config().sample_rate, 48_000);
            assert_eq!(request.channels(), &[3, 0]);
            assert_eq!(request.manifest().config_snapshot["result_dashboard_layout"], expected);
            let after: (String, i64) = conn.query_row("SELECT typeof(result_dashboard_layout), length(result_dashboard_layout) FROM test_config_table", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            }).unwrap();
            assert_eq!(after, before);
        }
    }

    #[test]
    fn frozen_layout_fits_in_the_space_left_after_recording_metadata() {
        let conn = fixture();
        let directory = tempfile::tempdir().unwrap();
        let layout = json!({"version":1,"columns":2,"rows":2,"panels":[
            {"id":"summary","type":"result_summary","row":0,"column":0,"row_span":1,"column_span":2,"channel":"none"},
            {"id":"selected","type":"spectrum","row":1,"column":0,"row_span":1,"column_span":2,"channel":"selected_2"},
        ]});
        conn.execute("UPDATE test_config_table SET result_dashboard_layout=?1", [layout.to_string()]).unwrap();
        let mut plan = prepare(&conn, ID, "this-machine").unwrap();
        conn.execute("UPDATE test_config_table SET result_dashboard_layout=NULL", []).unwrap();
        let build = |plan: &TestRunPlan| {
            prepare_capture_inputs_with_entropy(plan, directory.path(), json!({"sn":"LAYOUT","model":"fixture","trigger_source":"manual"}),
                "2026-11-21".into(), limits(), |bytes| { *bytes = [0x11; 16]; Ok(()) }).unwrap()
        };
        assert_eq!(build(&plan).manifest().config_snapshot["result_dashboard_layout"], layout);
        let frozen = plan.normalized_config.as_object_mut().unwrap().remove("result_dashboard_layout").unwrap();
        let base = build(&plan).manifest_json().len();
        plan.normalized_config["extra_snapshot"] = json!("a".repeat(MAX_RESERVATION_BYTES - base - 60));
        plan.normalized_config["result_dashboard_layout"] = frozen;
        let request = build(&plan);
        assert!(request.manifest().config_snapshot.get("result_dashboard_layout").is_none());
        assert_eq!(request.channels(), &[3, 0]);
        assert_eq!(request.manifest().expected_frames, 14_400);
    }

    #[test]
    fn oversized_optional_meter_host_cannot_exhaust_a_capture_reservation() {
        let conn = fixture();
        conn.execute_batch("ALTER TABLE test_config_table ADD COLUMN current_meter_enabled INTEGER DEFAULT 1;
            ALTER TABLE test_config_table ADD COLUMN current_meter_source TEXT DEFAULT 'modbus_tcp';
            ALTER TABLE test_config_table ADD COLUMN current_meter_host TEXT;
            ALTER TABLE test_config_table ADD COLUMN plc_id INTEGER DEFAULT 1;
            CREATE TABLE plc_table(id INTEGER PRIMARY KEY, plc_ip TEXT, plc_rack INTEGER,
                plc_slot INTEGER, plc_db_number INTEGER);
            INSERT INTO plc_table VALUES(1,'127.0.0.1',0,1,1);
            CREATE TABLE plc_field_offset_table(plc_id INTEGER PRIMARY KEY, current_value_offset TEXT);
            INSERT INTO plc_field_offset_table VALUES(1,'16.0');").unwrap();
        let host = "x".repeat(200 * 1024);
        conn.execute(
            "UPDATE test_config_table SET current_meter_host=?1",
            [&host],
        )
        .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().canonicalize().unwrap();
        for (enabled, source) in [(true, "modbus_tcp"), (false, "modbus_tcp"), (true, "plc")] {
            conn.execute(
                "UPDATE test_config_table SET current_meter_enabled=?1,current_meter_source=?2",
                rusqlite::params![enabled, source],
            )
            .unwrap();
            let plan = prepare(&conn, ID, "this-machine").unwrap();
            if !enabled {
                assert!(plan.current_meter.as_ref().unwrap().is_none());
            } else if source == "plc" {
                assert_eq!(
                    plan.current_meter
                        .as_ref()
                        .unwrap()
                        .as_ref()
                        .unwrap()
                        .unit(),
                    Some("A")
                );
            } else {
                assert!(plan.current_meter.is_err());
            }
            let input =
                prepare_capture_inputs(&plan, &directory, json!({}), "2026-11-20".into(), limits())
                    .unwrap();
            assert_eq!(
                input.manifest().config_snapshot["current_meter"]["host"],
                ""
            );
            assert_eq!(
                input.manifest().config_snapshot["current_meter"]["source"],
                source
            );
        }
        let editor_snapshot = config_read::get_consistent_config(&conn, ID).unwrap();
        assert!(
            editor_snapshot["normalized"]["current_meter"]["host"].as_str() == Some(host.as_str())
        );
    }

    #[test]
    fn unusable_optional_output_cannot_block_audio_reservation() {
        let conn = fixture();
        add_output_fields(&conn);
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().canonicalize().unwrap();
        let too_long = "x".repeat(800 * 1024);
        for (name, rate) in [("Speaker", "nan"), (too_long.as_str(), "48000")] {
            conn.execute("UPDATE test_config_table SET output_device_name=?1,output_device_hostapi='Windows WASAPI',output_device_samplerate=?2",
                rusqlite::params![name, rate]).unwrap();
            let plan = prepare(&conn, ID, "this-machine").unwrap();
            assert!(matches!(&plan.monitor, Some(Err(_))));
            let inputs =
                prepare_capture_inputs(&plan, &directory, json!({}), "2026-11-20".into(), limits())
                    .unwrap();
            assert_eq!(
                inputs.manifest().frozen_output,
                Some(FrozenOutput::RebindRequired)
            );
            assert_eq!(inputs.manifest().expected_frames, 14_400);
            assert!(inputs.manifest().config_snapshot["output_device_name"].is_null());
            let original: String = conn
                .query_row(
                    "SELECT output_device_name FROM test_config_table WHERE config_id=?1",
                    [ID],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(original, name);
        }

        conn.execute("UPDATE test_config_table SET output_device_name=' ',output_device_hostapi=NULL,output_device_samplerate=' '", []).unwrap();
        let plan = prepare(&conn, ID, "this-machine").unwrap();
        assert!(plan.frozen_output.is_none());
        assert!(plan.monitor.is_none());
        assert!(plan.normalized_config["output_device_samplerate"].is_null());
    }

    #[test]
    fn monitor_defaults_and_explicit_physical_channels_use_the_frozen_output() {
        use jingchen_backend::audio_output::{OutputEndpoint, OutputHost};

        let conn = fixture();
        add_output_fields(&conn);
        conn.execute(
            "UPDATE test_config_table SET output_device_name='Speaker',output_device_hostapi='Windows WASAPI',
             output_device_samplerate=48000, monitor_channel_index=NULL, monitor_gain_db=NULL",
            [],
        )
        .unwrap();
        let plan = prepare(&conn, ID, "this-machine").unwrap();
        assert_eq!(
            plan.monitor,
            Some(Ok(MonitorPlan {
                route: OutputRoute::Legacy {
                    host: OutputHost::Wasapi,
                    device_name: "Speaker".into(),
                    sample_rate: Some(48_000),
                },
                source_channel: 3,
                gain_db: 0.0,
            }))
        );

        conn.execute(
            "UPDATE test_config_table SET output_device_name='Driver',output_device_hostapi='ASIO',
             output_device_samplerate=44100, monitor_channel_index=1, monitor_gain_db=-6.25",
            [],
        )
        .unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        let (mut snapshot, ()) = read_snapshot(&tx, ID, "this-machine", |_| Ok(())).unwrap();
        tx.commit().unwrap();
        let endpoint = OutputEndpoint {
            host: OutputHost::Asio,
            device_id: "asio:device".into(),
            device_name: "Driver".into(),
            sample_rate: 44_100,
        };
        snapshot.frozen_output = Some(FrozenOutput::Bound {
            endpoint: endpoint.clone(),
            machine_fingerprint: "this-machine".into(),
        });
        conn.execute(
            "UPDATE test_config_table SET output_device_name='Other', monitor_channel_index=0",
            [],
        )
        .unwrap();
        let plan = snapshot.into_plan().unwrap();
        assert_eq!(
            plan.monitor,
            Some(Ok(MonitorPlan {
                route: OutputRoute::Bound(endpoint),
                source_channel: 1,
                gain_db: -6.25,
            }))
        );
        assert_eq!(plan.normalized_config["monitor_channel_index"], 1);
        assert_eq!(plan.normalized_config["monitor_gain_db"], -6.25);
        assert_eq!(plan.normalized_config["output_device_name"], "Driver");
        assert!(matches!(
            monitor_plan(
                &plan.normalized_config,
                plan.frozen_output.as_ref(),
                "another-machine",
                3,
                4,
            ),
            Some(Err(_))
        ));
    }

    #[test]
    fn malformed_monitor_fields_do_not_block_the_source_or_wav_preparation() {
        let conn = fixture();
        add_output_fields(&conn);
        conn.execute(
            "UPDATE test_config_table SET monitor_channel_index=?1, monitor_gain_db=x'FF'",
            ["x".repeat(800 * 1024)],
        )
        .unwrap();
        let plan = prepare(&conn, ID, "this-machine").unwrap();
        assert!(plan.monitor.is_none());
        conn.execute(
            "UPDATE test_config_table SET output_device_name='Speaker',output_device_hostapi='Windows WASAPI'",
            [],
        )
        .unwrap();
        let oversized = prepare(&conn, ID, "this-machine").unwrap();
        assert!(oversized.monitor.unwrap().unwrap_err().contains("监听通道"));

        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().canonicalize().unwrap();
        for (settings, expected_error) in [
            ("monitor_channel_index=4, monitor_gain_db=0", "监听通道"),
            ("monitor_channel_index=1.5, monitor_gain_db=0", "监听通道"),
            ("monitor_channel_index=x'FF', monitor_gain_db=0", "监听通道"),
            ("monitor_channel_index=0, monitor_gain_db=36", "监听增益"),
            ("monitor_channel_index=0, monitor_gain_db='NaN'", "监听增益"),
            ("monitor_channel_index=0, monitor_gain_db=x'FF'", "监听增益"),
        ] {
            conn.execute(&format!("UPDATE test_config_table SET {settings}"), [])
                .unwrap();
            let plan = prepare(&conn, ID, "this-machine").unwrap();
            let failure = plan.monitor.as_ref().unwrap().as_ref().unwrap_err();
            assert!(failure.contains(expected_error), "{settings}: {failure}");
            let input =
                prepare_capture_inputs(&plan, &directory, json!({}), "2026-11-20".into(), limits())
                    .unwrap();
            assert_eq!(input.manifest().expected_frames, 14_400);
            assert_eq!(
                input.manifest().config_snapshot["selected_channels"],
                json!([3, 0])
            );
        }
    }

    #[test]
    fn hardware_binding_must_belong_to_this_machine_and_be_guarded() {
        let conn = fixture();
        assert_eq!(
            prepare(&conn, ID, "another-machine").unwrap_err().code,
            "HARDWARE_REBIND_REQUIRED"
        );
        conn.execute(
            "UPDATE test_config_table SET input_hardware_device_id=NULL",
            [],
        )
        .unwrap();
        assert_eq!(
            prepare(&conn, ID, "this-machine").unwrap_err().code,
            "HARDWARE_REBIND_REQUIRED"
        );
        conn.execute(
            "UPDATE test_config_table SET input_hardware_device_id=1",
            [],
        )
        .unwrap();
        conn.execute_batch("DROP TRIGGER input_hardware_cpal_identity_after_insert;")
            .unwrap();
        assert_eq!(
            prepare(&conn, ID, "this-machine").unwrap_err().code,
            "HARDWARE_REBIND_REQUIRED"
        );
    }

    #[test]
    fn mismatched_config_device_never_selects_another_input() {
        let conn = fixture();
        conn.execute("UPDATE test_config_table SET input_device_name='other'", [])
            .unwrap();
        assert!(prepare(&conn, ID, "this-machine")
            .unwrap_err()
            .message
            .contains("不一致"));
        conn.execute(
            "UPDATE test_config_table SET input_device_name='Dongyuan',input_device_hostapi='ASIO'",
            [],
        )
        .unwrap();
        assert!(prepare(&conn, ID, "this-machine")
            .unwrap_err()
            .message
            .contains("不一致"));
    }

    fn eight_input_fixture() -> Connection {
        let mut conn = fixture();
        let identity = crate::hardware_assets::InputIdentity {
            name: "Eight inputs".into(),
            hostapi: "Windows WASAPI".into(),
            sample_rate: 48_000,
            channels: 8,
            device_id: "eight-input-fixture".into(),
            machine_fingerprint: "this-machine".into(),
        };
        crate::hardware_assets::add(&mut conn, "Eight inputs", &identity).unwrap();
        conn.execute_batch("ALTER TABLE test_config_table ADD COLUMN vibration_channel_indices TEXT;
             UPDATE test_config_table SET input_hardware_device_id=2, input_device_name='Eight inputs',
                 selected_channels='[7,3,6,2,1,0]', vibration_channel_indices='[3,2]', vibration_view_channel_index=2;").unwrap();
        conn
    }

    #[test]
    fn capture_admission_keeps_six_ordered_columns_on_an_eight_input_device() {
        let conn = eight_input_fixture();
        let directory = tempfile::tempdir().unwrap();
        let path = std::fs::canonicalize(directory.path()).unwrap();
        for roles in [vec![3, 2], vec![3, 6, 2, 1, 0]] {
            conn.execute("UPDATE test_config_table SET vibration_channel_indices=?1", [json!(roles).to_string()]).unwrap();
            let plan = prepare(&conn, ID, "this-machine").unwrap();
            let request = prepare_capture_inputs(&plan, &path, json!({}), "2026-11-20".into(), limits()).unwrap();
            assert_eq!(request.input_config().channels, 8);
            assert_eq!(request.channels(), [7, 3, 6, 2, 1, 0]);
            assert_eq!(request.manifest().source_channels, [7, 3, 6, 2, 1, 0]);
            let config = &request.manifest().config_snapshot;
            assert_eq!(config["vibration_channel_indices"], json!(roles));
            assert_eq!(config["vibration_view_channel_index"], 2);
            for &channel in request.channels() {
                let channel = channel as u16;
                assert_eq!(request.filter_policy().filters_channel(channel), !roles.contains(&channel));
            }
        }
    }

    #[test]
    fn capture_admission_rejects_invalid_raw_selections_and_roles_before_inference() {
        let conn = eight_input_fixture();
        let six = "[7,3,6,2,1,0]";
        for (selected, roles, primary, message) in [
            ("[]", None, None, "1 至 6"),
            ("[7,3,6,2,1,0,4]", None, None, "1 至 6"),
            ("[3,2]", Some("[3,2]"), Some(2), "声学通道"),
            ("[0]", None, Some(0), "声学通道"),
            (six, Some("oops"), Some(2), "振动"),
            (six, Some("[]"), Some(2), "主振动"),
            (six, Some("[3,2]"), Some(7), "主振动"),
            (six, Some("[4]"), Some(4), "已选"),
            ("[8,0]", None, None, "硬件通道范围"),
            ("[0,0]", None, None, "不重复"),
        ] {
            conn.execute("UPDATE test_config_table SET selected_channels=?1, vibration_channel_indices=?2,
                vibration_view_channel_index=?3", rusqlite::params![selected, roles, primary]).unwrap();
            let error = prepare(&conn, ID, "this-machine").unwrap_err();
            assert_eq!(error.code, "INVALID_RUN_CONFIG", "{selected}: {error:?}");
            assert!(error.message.contains(message), "{selected}: {error:?}");
        }
    }

    #[test]
    fn invalid_selected_channels_or_vibration_are_rejected() {
        let conn = fixture();
        for selected in ["[0,0]", "[0,1,2]", "[4]", "[true]", "[-1]"] {
            conn.execute(
                "UPDATE test_config_table SET selected_channels=?1",
                [selected],
            )
            .unwrap();
            assert!(prepare(&conn, ID, "this-machine").is_err(), "{selected}");
        }
        conn.execute(
            "UPDATE test_config_table SET selected_channels='[3,0]',vibration_view_channel_index=1",
            [],
        )
        .unwrap();
        assert!(prepare(&conn, ID, "this-machine").is_err());
    }

    #[test]
    fn invalid_calibration_is_visible_and_utf8_blob_is_supported() {
        let conn = fixture();
        for value in [
            "{}",
            "{bad",
            r#"{"In1":{"deviation_value":"NaN"},"In4":{"deviation_value":"0"}}"#,
        ] {
            conn.execute("UPDATE input_hardware_table SET mic_cal=?1", [value])
                .unwrap();
            assert!(prepare(&conn, ID, "this-machine").is_err(), "{value}");
        }
        let json = r#"{"In1":{"deviation_value":"1_0"},"In4":{"deviation_value":"-0.0"}}"#;
        conn.execute(
            "UPDATE input_hardware_table SET mic_cal=?1",
            [json.as_bytes()],
        )
        .unwrap();
        let plan = prepare(&conn, ID, "this-machine").unwrap();
        assert_eq!(plan.channels[1].sensitivity_pa_per_v, 10.0);
        assert_eq!(
            plan.channels[0].sensitivity_pa_per_v.to_bits(),
            (-0.0_f64).to_bits()
        );
    }

    #[test]
    fn duration_decimal_boundaries_and_legacy_rate_behavior() {
        assert!(window_fits(0.3, 0.2, 100));
        assert!(!window_fits(0.3, 0.2, 101));
        assert!(window_fits(1.0, 0.000_000_001, 999));
        assert!(!window_fits(1.0, 0.000_000_001, 1000));
        let conn = fixture();
        // The old manager takes its effective sample rate from the managed
        // hardware and only warns when the saved config rate differs.
        conn.execute(
            "UPDATE test_config_table SET input_device_samplerate=44100",
            [],
        )
        .unwrap();
        let plan = prepare(&conn, ID, "this-machine").unwrap();
        assert_eq!(plan.device.sample_rate, 48_000);
        assert_eq!(plan.normalized_config["input_device_samplerate"], 44_100.0);
        for sql in [
            "UPDATE test_config_table SET analysis_window_offset_ms=101",
            "UPDATE test_config_table SET analysis_window_offset_ms=-1",
            "UPDATE test_config_table SET analysis_window_offset_ms=0,record_duration=0",
            "UPDATE test_config_table SET record_duration=1,analysis_duration=2",
        ] {
            conn.execute(sql, []).unwrap();
            assert!(prepare(&conn, ID, "this-machine").is_err(), "{sql}");
        }
    }
}
