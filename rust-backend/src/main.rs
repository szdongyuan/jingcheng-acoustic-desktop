mod auth;
mod ai_read;
#[cfg(windows)]
mod ai_settings;
#[cfg(windows)]
mod ai_registry;
#[cfg(windows)]
mod ai_package_files;
#[cfg(windows)]
mod ai_runtime;
#[cfg(windows)]
mod ai_inference;
#[cfg(windows)]
mod ai_dataset_eval;
#[cfg(windows)]
mod ai_dataset_eval_rpc;
#[cfg(windows)]
mod csv_text;
#[cfg(windows)]
mod capture_rpc;
mod database;
#[cfg(windows)]
mod fault_types;
#[cfg(windows)]
mod develop_run_history;
#[cfg(windows)]
mod develop_run_audio_export;
#[cfg(windows)]
mod develop_excel_export;
#[cfg(windows)]
mod develop_run_data_export;
#[cfg(windows)]
mod develop_archive_ai;
#[cfg(windows)]
mod develop_archive_ai_rpc;
#[cfg(windows)]
mod develop_run_delete;
#[cfg(all(windows, feature = "production-audio"))]
mod develop_import_audio;
#[cfg(all(windows, feature = "production-audio"))]
mod develop_import_rpc;
#[cfg(all(windows, feature = "production-audio"))]
mod develop_import_analysis;
#[cfg(windows)]
mod develop_historical_dashboard;
#[cfg(all(windows, feature = "production-audio"))]
mod develop_historical_stft;
#[cfg(windows)]
mod develop_today_statistics;
#[cfg(windows)]
mod develop_analysis_artifacts;
#[cfg(windows)]
mod develop_analysis_store;
#[cfg(all(windows, feature = "production-audio"))]
mod develop_ai_analysis;
#[cfg(all(windows, feature = "production-audio"))]
mod develop_analysis_result;
#[cfg(all(windows, feature = "production-audio"))]
mod develop_analysis_rpc;
#[cfg(windows)]
mod develop_run_judgment;
#[cfg(windows)]
mod develop_managed_inputs;
#[cfg(windows)]
mod develop_managed_input_write;
#[cfg(windows)]
mod develop_channel_workbench;
#[cfg(windows)]
mod develop_config_input;
#[cfg(windows)]
mod develop_config_global;
#[cfg(windows)]
mod develop_native_binding;
#[cfg(windows)]
mod develop_capture_plan;
#[cfg(windows)]
mod develop_capture_store;
#[cfg(windows)]
mod develop_capture_recovery_rpc;
#[cfg(windows)]
mod develop_playback_input;
#[cfg(all(windows, feature = "production-audio"))]
mod develop_live_monitor;
#[cfg(all(windows, feature = "production-audio"))]
mod develop_capture_rpc;
#[cfg(all(windows, feature = "production-audio"))]
mod develop_resident_actor;
#[cfg(all(windows, feature = "production-audio"))]
mod develop_volatile_recovery;
#[cfg(all(windows, feature = "production-audio"))]
mod develop_stream_generation;
#[cfg(windows)]
mod develop_plc_layout;
#[cfg(windows)]
mod develop_plc_standby;
#[cfg(all(windows, any(feature = "production-audio", test)))]
mod develop_plc_trigger_input;
#[cfg(all(windows, any(feature = "production-audio", test)))]
mod develop_station_worker;
#[cfg(all(windows, any(feature = "production-audio", test)))]
mod develop_station_plan;
#[cfg(all(windows, feature = "production-audio"))]
mod develop_factory;
#[cfg(all(windows, feature = "production-audio"))]
mod develop_factory_runtime;
#[cfg(all(windows, feature = "production-audio"))]
mod develop_plc_contracts;
#[cfg(all(windows, feature = "production-audio"))]
mod develop_plc_result;
#[cfg(all(windows, any(feature = "production-audio", test)))]
mod develop_plc_effects;
#[cfg(all(windows, any(feature = "production-audio", test)))]
mod develop_plc_feedback;
#[cfg(all(windows, any(feature = "production-audio", test)))]
mod develop_plc_output_plan;
#[cfg(windows)]
mod config_channel_metrics;
#[cfg(windows)]
mod config_channel_metrics_rpc;
#[cfg(windows)]
mod config_current_meter;
#[cfg(windows)]
mod config_dashboard_layout;
#[cfg(windows)]
mod config_deletion;
#[cfg(windows)]
mod current_meter_io;
#[cfg(windows)]
mod current_meter_rpc;
#[cfg(windows)]
mod config_import_store;
#[cfg(windows)]
mod config_input;
#[cfg(windows)]
mod config_input_rpc;
#[cfg(windows)]
mod config_output;
#[cfg(windows)]
mod config_output_rpc;
#[cfg(windows)]
mod config_scan;
#[cfg(windows)]
mod golden_config;
#[cfg(windows)]
mod golden_rpc;
#[cfg(windows)]
mod import_audio_rpc;
#[cfg(windows)]
mod package_rpc;
mod hardware_assets;
#[cfg(windows)]
mod historical_report;
mod report_label_statistics;
#[cfg(windows)]
mod record_analysis_rpc;
#[cfg(windows)]
mod spectrum_csv_rpc;
#[cfg(windows)]
mod partial_analysis_rpc;
#[cfg(windows)]
mod record_deletion_rpc;
#[cfg(windows)]
mod live_preview_rpc;
#[cfg(windows)]
mod live_monitor_rpc;
#[cfg(windows)]
mod mic_calibration_rpc;
#[cfg(windows)]
mod playback_rpc;
#[cfg(windows)]
mod factory_rpc;
#[cfg(windows)]
mod factory_plan;
#[cfg(windows)]
mod plc_profile;
#[cfg(windows)]
mod plc_settings;
#[cfg(windows)]
mod plc_link;
#[cfg(windows)]
mod config_plc;
#[cfg(windows)]
mod plc_transport;
#[cfg(windows)]
mod plc_limit_sync;
#[cfg(windows)]
mod plc_limit_values;
#[cfg(windows)]
mod process_plc;
#[cfg(windows)]
mod process_plc_settings;
#[cfg(windows)]
mod develop_torque;
mod runtime_resources;
#[cfg(all(windows, test))]
mod rpc_dispatch_tests;
#[cfg(all(test, windows, feature = "production-audio"))]
mod dyblue_voltage_e2e_tests;
#[cfg(windows)]
mod test_run_plan;
mod users;

use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
#[cfg(windows)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
#[cfg(windows)]
use std::sync::mpsc::{self, SyncSender};
use std::thread;
#[cfg(windows)]
use jingchen_backend::audio_process_lease::{AudioProcessLease, AudioShutdownError};
use jingchen_backend::export::ExportControl;
use jingchen_backend::config_read;
use runtime_resources::{RuntimeResources, Work};

// Electron applies this limit to the complete UTF-8 request including its
// newline. Enforce it while reading, before allocating or parsing the JSON.
const MAX_REQUEST_BYTES: usize = 1024 * 1024;

enum IncomingRequest {
    Valid(Value),
    Invalid,
}

/// Read at most one bounded newline-delimited request. Oversized input is
/// drained through its newline (or EOF) without accumulating it, allowing a
/// following request to be processed on the same connection.
fn read_request<R: BufRead>(reader: &mut R, limit: usize) -> io::Result<Option<IncomingRequest>> {
    read_request_with_reserve(reader, limit, |bytes, additional| bytes.try_reserve_exact(additional).is_ok())
}

fn read_request_with_reserve<R, F>(reader: &mut R, limit: usize, mut reserve: F) -> io::Result<Option<IncomingRequest>>
where
    R: BufRead,
    F: FnMut(&mut Vec<u8>, usize) -> bool,
{
    let mut bytes = Vec::new();
    let mut oversized = false;
    loop {
        let available = match reader.fill_buf() {
            Ok(available) => available,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if available.is_empty() {
            if oversized { return Ok(Some(IncomingRequest::Invalid)); }
            if bytes.is_empty() { return Ok(None); }
            return Ok(Some(match serde_json::from_slice(&bytes) {
                Ok(request) => IncomingRequest::Valid(request),
                Err(_) => IncomingRequest::Invalid,
            }));
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let count = newline.map_or(available.len(), |index| index + 1);
        if !oversized {
            if count > limit.saturating_sub(bytes.len()) {
                oversized = true;
                bytes = Vec::new();
            } else {
                let required = bytes.len() + count;
                if required > bytes.capacity() {
                    let capacity = required.max(bytes.capacity().saturating_mul(2)).max(8192).min(limit);
                    let additional = capacity - bytes.len();
                    if !reserve(&mut bytes, additional) {
                        // A transient allocation failure must not tear down the
                        // backend or strand active capture. Drop this request,
                        // then consume to its line boundary with bounded memory.
                        oversized = true;
                        bytes = Vec::new();
                    }
                }
                if !oversized {
                    bytes.extend_from_slice(&available[..count]);
                }
            }
        }
        reader.consume(count);
        if newline.is_some() {
            if oversized { return Ok(Some(IncomingRequest::Invalid)); }
            return Ok(Some(match serde_json::from_slice(&bytes) {
                Ok(request) => IncomingRequest::Valid(request),
                Err(_) => IncomingRequest::Invalid,
            }));
        }
    }
}

#[cfg(windows)]
#[derive(Debug, Default)]
struct ReadSessionEpoch {
    shutting_down: AtomicBool,
    session_generation: AtomicU64,
}

#[cfg(windows)]
#[derive(Debug)]
struct DeviceWriteGate {
    shutting_down: bool,
    session_generation: u64,
    read_epoch: Arc<ReadSessionEpoch>,
    process_nonce: String,
}

#[cfg(windows)]
impl DeviceWriteGate {
    fn new() -> Result<Self, String> {
        let mut bytes = [0_u8; 16];
        getrandom::fill(&mut bytes).map_err(|error| format!("无法初始化会话门禁：{error}"))?;
        let process_nonce = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        Ok(Self { shutting_down: false, session_generation: 0, read_epoch: Arc::default(), process_nonce })
    }

    fn revoke_session(&mut self) -> Result<(), (&'static str, String)> {
        match self.session_generation.checked_add(1) {
            Some(next) => {
                self.session_generation = next;
                self.read_epoch.session_generation.store(next, Ordering::Release);
                Ok(())
            }
            None => {
                self.stop_admission();
                Err(("SESSION_ERROR", "会话代数耗尽，请重启程序".into()))
            }
        }
    }

    fn stop_admission(&mut self) {
        self.shutting_down = true;
        self.read_epoch.shutting_down.store(true, Ordering::Release);
    }

    fn close(&mut self) {
        self.stop_admission();
        let _ = self.revoke_session();
    }
}

#[cfg(windows)]
fn read_session_epoch(mirror: &ReadSessionEpoch) -> Result<u64, (&'static str, String)> {
    let generation = mirror.session_generation.load(Ordering::Acquire);
    if mirror.shutting_down.load(Ordering::Acquire) {
        return Err(("SHUTTING_DOWN", "应用正在关闭".into()));
    }
    Ok(generation)
}

#[cfg(windows)]
fn binding_revision_token(gate: &DeviceWriteGate, database_revision: &str) -> String {
    format!("{}:{}:{}", gate.process_nonce, gate.session_generation, database_revision)
}

#[cfg(windows)]
fn validate_binding_revision(gate: &Mutex<DeviceWriteGate>, token: &str) -> Result<(u64, String), (&'static str, String)> {
    let guard = try_device_write_gate(gate)?;
    let prefix = format!("{}:{}:", guard.process_nonce, guard.session_generation);
    let revision = token.strip_prefix(&prefix).filter(|value| value.len() == 32 && value.bytes().all(|c| c.is_ascii_hexdigit()))
        .ok_or(("STALE_BINDING_CONFIRMATION", "确认已失效，请重新读取设备和校准状态".into()))?;
    Ok((guard.session_generation, revision.to_owned()))
}

#[cfg(windows)]
fn device_write_epoch(gate: &Mutex<DeviceWriteGate>) -> Result<u64, (&'static str, String)> {
    Ok(try_device_write_gate(gate)?.session_generation)
}

#[cfg(windows)]
fn try_device_write_gate(gate: &Mutex<DeviceWriteGate>) -> Result<std::sync::MutexGuard<'_, DeviceWriteGate>, (&'static str, String)> {
    let guard = gate.try_lock().map_err(|error| match error {
        std::sync::TryLockError::WouldBlock => ("BACKEND_BUSY", "已有后台操作正在完成，请稍后重试".into()),
        std::sync::TryLockError::Poisoned(_) => ("SESSION_ERROR", "登录会话门禁异常".into()),
    })?;
    if guard.shutting_down { return Err(("SHUTTING_DOWN", "应用正在关闭".into())); }
    Ok(guard)
}

#[cfg(windows)]
fn read_session_revoked(gate: &Mutex<DeviceWriteGate>, expected: u64) -> bool {
    match gate.try_lock() {
        Ok(guard) => guard.shutting_down || guard.session_generation != expected,
        // A response publisher can briefly hold the gate. Its contention
        // does not revoke a read, whose reply is authorized under the gate.
        Err(std::sync::TryLockError::WouldBlock) => false,
        Err(std::sync::TryLockError::Poisoned(_)) => true,
    }
}

#[cfg(windows)]
fn config_picker_ticket(gate: &Mutex<DeviceWriteGate>) -> Result<(u64, String), (&'static str, String)> {
    let guard = try_device_write_gate(gate)?;
    let epoch = guard.session_generation;
    Ok((epoch, format!("{}:{epoch}", guard.process_nonce)))
}

#[cfg(windows)]
fn device_write_guard(gate: &Mutex<DeviceWriteGate>, expected: u64) -> Result<std::sync::MutexGuard<'_, DeviceWriteGate>, (&'static str, String)> {
    let guard = gate.lock().map_err(|_| ("SESSION_ERROR", "硬件写入门禁异常".into()))?;
    if guard.shutting_down { return Err(("SHUTTING_DOWN", "应用正在关闭".into())); }
    if guard.session_generation != expected { return Err(("AUTH_SESSION_CHANGED", "登录会话已变化，请重新操作".into())); }
    Ok(guard)
}

#[cfg(windows)]
fn confirm_hardware_shutdown(gate: &Mutex<DeviceWriteGate>) -> Result<(), (&'static str, String)> {
    let mut guard = gate.lock().map_err(|_| ("SESSION_ERROR", "硬件写入门禁异常".into()))?;
    AudioProcessLease::seal_for_shutdown().map_err(|error| match error {
        AudioShutdownError::Pending => ("AUDIO_SHUTDOWN_PENDING", "音频驱动仍在释放，请稍后退出".into()),
        AudioShutdownError::Quarantined(reason) => ("AUDIO_DRIVER_QUARANTINED", format!("音频驱动仍未确认关闭。{reason}")),
    })?;
    guard.close();
    Ok(())
}

#[cfg(windows)]
fn call_with_session_gate(backend: &mut Backend, gate: &Mutex<DeviceWriteGate>, method: &str, params: &Value) -> Result<Value, (&'static str, String)> {
    if method == "devices.binding_status" {
        let guard = try_device_write_gate(gate)?;
        let mut result = backend.call(method, params)?;
        let revision = result.get("revision").and_then(Value::as_str)
            .ok_or(("SESSION_ERROR", "设备确认令牌缺失".into()))?;
        let token = binding_revision_token(&guard, revision);
        result["revision"] = Value::String(token);
        return Ok(result);
    }
    if !matches!(method, "auth.login" | "auth.logout") { return backend.call(method, params); }
    let mut guard = match gate.lock() {
        Ok(guard) => guard,
        Err(_) => { backend.clear_session(); return Err(("SESSION_ERROR", "硬件写入门禁异常".into())); }
    };
    if let Err(error) = guard.revoke_session() { backend.clear_session(); return Err(error); }
    backend.call(method, params)
}

struct Backend {
    db_path: PathBuf,
    user: Option<(String, String)>,
    direct_operator: bool,
}

fn detect_develop_configuration(db_path: &Path) -> Result<bool, String> {
    database::open_configuration(db_path, true)
        .and_then(|db| database::uses_managed_audio_input(&db))
}

impl Backend {
    fn new(db_path: PathBuf) -> Self {
        Self { db_path, user: None, direct_operator: false }
    }

    fn clear_session(&mut self) {
        self.user = None;
        self.direct_operator = false;
    }

    fn database_status(&self) -> Value {
        match detect_develop_configuration(&self.db_path) {
            Ok(true) => json!({"path":self.db_path.to_string_lossy(),"ready":true,"schema":"develop"}),
            Ok(false) => json!({"path":self.db_path.to_string_lossy(),"ready":true}),
            Err(error) => json!({"path":self.db_path.to_string_lossy(),"ready":false,"error":error}),
        }
    }

    fn call(&mut self, method: &str, params: &Value) -> Result<Value, (&'static str, String)> {
        match method {
            "system.shutdown" => Ok(json!({"ok":true})),
            "auth.logout" => { self.clear_session(); Ok(json!({"ok":true})) }
            "auth.login" => self.login(params),
            "test.config_choices" | "test.restore_config_selection" => {
                match self.user.as_ref().map(|(_, role)| role.as_str()) {
                    None => return Err(("UNAUTHENTICATED", "请先登录".into())),
                    Some("管理员" | "工程师" | "操作员") => {},
                    _ => return Err(("FORBIDDEN", "当前用户没有访问配置名称的权限".into())),
                }
                let db = database::open_test_config_choices(&self.db_path).map_err(|e| ("DATABASE_ERROR", e))?;
                if method == "test.restore_config_selection" {
                    database::restore_test_config_selection(&db, params)
                } else {
                    database::test_config_choices(&db, params)
                }
            }
            "config.update_timing" => {
                match self.user.as_ref().map(|(_, role)| role.as_str()) {
                    None => return Err(("UNAUTHENTICATED", "请先登录".into())),
                    Some("管理员" | "工程师") => {},
                    _ => return Err(("FORBIDDEN", "当前用户没有修改配置的权限".into())),
                }
                let id = positive_config_id(&params["config_id"])?;
                let expected = serde_json::from_value(params.get("expected").cloned().unwrap_or(Value::Null))
                    .map_err(|_| ("INVALID_ARGUMENT", "原配置快照无效，请刷新后重试".into()))?;
                let edit = serde_json::from_value(params.get("timing").cloned().unwrap_or(Value::Null))
                    .map_err(|_| ("INVALID_ARGUMENT", "录音及分析时长无效".into()))?;
                let name = params.get("config_name").map(|value| value.as_str()
                    .ok_or(("INVALID_ARGUMENT", "请输入有效的配置名称".into()))).transpose()?;
                let mut db = database::open_configuration(&self.db_path, false).map_err(|e| ("DATABASE_ERROR", e))?;
                let changed = if let Some(name) = name {
                    jingchen_backend::config_timing::update_global(&mut db, id, &expected, edit, Some(name))?
                } else {
                    jingchen_backend::config_timing::update_timing(&mut db, id, &expected, edit)?
                };
                Ok(json!({"config_id":config_reply_id(id, &params["config_id"]),"changed":changed}))
            }
            "config.create" | "config.rename" => {
                match self.user.as_ref().map(|(_, role)| role.as_str()) {
                    None => return Err(("UNAUTHENTICATED", "请先登录".into())),
                    Some("管理员" | "工程师") => {},
                    _ => return Err(("FORBIDDEN", "当前用户没有修改配置的权限".into())),
                }
                save_config_name(&self.db_path, method, params)
            }
            #[cfg(windows)]
            "fault_types.list" | "fault_types.add" | "fault_types.delete" | "config.fault_types" | "config.update_fault_types" => {
                match self.user.as_ref().map(|(_, role)| role.as_str()) {
                    None => return Err(("UNAUTHENTICATED", "请先登录".into())),
                    Some("管理员" | "工程师") => {},
                    _ => return Err(("FORBIDDEN", "当前用户没有管理故障类型的权限".into())),
                }
                fault_types::call(method, &self.db_path, params)
            }
            #[cfg(windows)]
            "devices.managed_inputs" => {
                match self.user.as_ref().map(|(_, role)| role.as_str()) {
                    None => return Err(("UNAUTHENTICATED", "请先登录".into())),
                    Some("管理员" | "工程师") => {},
                    _ => return Err(("FORBIDDEN", "当前用户没有访问硬件管理的权限".into())),
                }
                develop_managed_inputs::list_enriched(&self.db_path, &default_develop_data_dir())
            }
            "devices.binding_status" => {
                match self.user.as_ref().map(|(_, role)| role.as_str()) {
                    None => return Err(("UNAUTHENTICATED", "请先登录".into())),
                    Some("操作员") => return Err(("FORBIDDEN", "当前用户没有管理硬件的权限".into())),
                    _ => {}
                }
                let id = params.get("hardware_id").and_then(Value::as_i64).filter(|id| *id > 0)
                    .ok_or(("INVALID_ARGUMENT", "输入硬件 ID 无效".into()))?;
                let mut db = database::open_writable(&self.db_path).map_err(|e| ("DATABASE_ERROR", e))?;
                let machine = auth::device_binding_fingerprint().map_err(|e| ("AUTH_DEVICE_ERROR", e))?;
                hardware_assets::binding_snapshot(&mut db, id, &machine)
            }
            "users.list" | "users.add" | "users.delete" | "auth.change_password" => {
                self.call_user_operation(method, params, auth::mac_address)
            }
            "devices.rename" | "devices.delete" | "devices.set_channel_enabled" | "devices.set_calibration" => {
                match self.user.as_ref().map(|(_, role)| role.as_str()) {
                    None => return Err(("UNAUTHENTICATED", "请先登录".into())),
                    Some("操作员") => return Err(("FORBIDDEN", "当前用户没有管理硬件的权限".into())),
                    _ => {}
                }
                let id = params.get("hardware_id").and_then(Value::as_i64).filter(|id| *id > 0)
                    .ok_or(("INVALID_ARGUMENT", "输入硬件 ID 无效".into()))?;
                let mut db = database::open_writable(&self.db_path).map_err(|e| ("DATABASE_ERROR", e))?;
                match method {
                    "devices.rename" => {
                        let alias = params.get("alias").and_then(Value::as_str).unwrap_or("");
                        hardware_assets::rename(&mut db, id, alias)
                    }
                    "devices.delete" => hardware_assets::delete(&mut db, id),
                    "devices.set_channel_enabled" | "devices.set_calibration" => {
                        let index = params.get("channel_index").and_then(Value::as_u64)
                            .ok_or(("INVALID_ARGUMENT", "输入通道无效".into()))?;
                        if method == "devices.set_channel_enabled" {
                            let enabled = params.get("enabled").and_then(Value::as_bool)
                                .ok_or(("INVALID_ARGUMENT", "通道启用状态无效".into()))?;
                            hardware_assets::set_channel_enabled(&mut db, id, index, enabled)
                        } else {
                            let value = params.get("deviation").and_then(Value::as_str)
                                .ok_or(("INVALID_ARGUMENT", "校准值无效".into()))?;
                            hardware_assets::set_calibration(&mut db, id, index, value)
                        }
                    }
                    _ => unreachable!(),
                }
            }
            _ => {
                if self.user.is_none() { return Err(("UNAUTHENTICATED", "请先登录".into())); }
                if !is_database_query(method) {
                    return Err(("METHOD_NOT_FOUND", format!("功能尚未迁移：{method}")));
                }
                if matches!(method, "records.list" | "records.models" | "records.export" | "config.list" | "config.get" | "devices.list" | "ai.list_toolchains")
                    && self.user.as_ref().map(|(_, role)| role.as_str()) == Some("操作员") {
                    return Err(("FORBIDDEN", "当前用户没有访问此页面的权限".into()));
                }
                let db = if matches!(method, "config.list" | "config.get" | "ai.list_toolchains") {
                    database::open_configuration(&self.db_path, true)
                } else {
                    database::open(&self.db_path)
                }.map_err(|e| ("DATABASE_ERROR", e))?;
                match method {
                    "records.list" => database::records(&db, params),
                    "records.models" => database::models(&db),
                    "test.today_statistics" => database::today_statistics(&db),
                    "config.list" => database::configs(&db, params),
                    "config.get" => {
                        let requested = &params["config_id"];
                        let id = positive_config_id(requested)?;
                        config_read::get_config(&db, id).map(|mut result| {
                            result["config"]["config_id_exact"] = json!(id.to_string());
                            result
                        })
                    }
                    "devices.list" => database::devices(&db),
                    "ai.list_toolchains" => ai_read::list_toolchains(&db, params),
                    _ => return Err(("METHOD_NOT_FOUND", format!("功能尚未迁移：{method}"))),
                }.map_err(|e| ("DATABASE_ERROR", e))
            }
        }
    }

    fn authorize_password_change(&self) -> Result<(), (&'static str, String)> {
        if self.direct_operator {
            return Err(("FORBIDDEN", "当前操作员会话未绑定数据库账号，不能修改密码".into()));
        }
        Ok(())
    }

    fn call_user_operation(
        &self,
        method: &str,
        params: &Value,
        mac_address: impl FnOnce() -> Result<String, String>,
    ) -> Result<Value, (&'static str, String)> {
        let (username, role) = self.user.as_ref().ok_or(("UNAUTHENTICATED", "请先登录".into()))?;
        if method == "auth.change_password" {
            self.authorize_password_change()?;
        }
        if method.starts_with("users.") && role != "管理员" {
            return Err(("FORBIDDEN", "当前用户没有管理用户的权限".into()));
        }
        let mut db = database::open_configuration(&self.db_path, method == "users.list")
            .map_err(|e| ("DATABASE_ERROR", e))?;
        let mac = if matches!(method, "users.add" | "auth.change_password") {
            mac_address().map_err(|e| ("AUTH_DEVICE_ERROR", e))?
        } else {
            String::new()
        };
        users::call(&mut db, username, role, method, params, &mac)
    }

    fn login(&mut self, params: &Value) -> Result<Value, (&'static str, String)> {
        // A failed login must never leave a previous session active.
        self.clear_session();
        let username = params.get("username").and_then(Value::as_str).unwrap_or("").trim();
        let password = params.get("password").and_then(Value::as_str).unwrap_or("").trim();
        let requested_role = params.get("role").and_then(Value::as_str).unwrap_or("");
        let (stored_role, display_role) = match requested_role {
            "管理员" | "Admin" => ("Admin", "管理员"),
            "工程师" | "Engineer" => ("Engineer", "工程师"),
            "操作员" | "Operator" => ("Operator", "操作员"),
            _ => return Err(("INVALID_ARGUMENT", "请选择有效权限".into())),
        };
        if stored_role == "Operator" && username.is_empty() && password.is_empty() {
            let _db = database::open_configuration(&self.db_path, true).map_err(|e| ("DATABASE_ERROR", e))?;
            self.user = Some(("操作员".to_string(), "操作员".to_string()));
            self.direct_operator = true;
            return Ok(json!({"username":"操作员","role":"操作员"}));
        }
        if username.is_empty() || password.is_empty() {
            return Err(("INVALID_ARGUMENT", "请输入账号和密码".into()));
        }
        let db = database::open_configuration(&self.db_path, true).map_err(|e| ("DATABASE_ERROR", e))?;
        let stored: Option<String> = db.query_row(
            "SELECT password FROM users_table WHERE user_name = ?1 AND access_level = ?2",
            [username, stored_role], |row| row.get(0),
        ).optional().map_err(|e| ("DATABASE_ERROR", e.to_string()))?;
        let mac = auth::mac_address().map_err(|e| ("AUTH_DEVICE_ERROR", e))?;
        let actual = auth::legacy_hash(&mac, username, password);
        if !stored.as_deref().map(|expected| auth::equal_hash(expected, &actual)).unwrap_or(false) {
            return Err(("AUTH_FAILED", "账号、密码或权限不正确".into()));
        }
        self.user = Some((username.to_string(), display_role.to_string()));
        Ok(json!({"username":username,"role":display_role}))
    }
}

fn positive_config_id(value: &Value) -> Result<i64, (&'static str, String)> {
    value.as_i64().or_else(|| value.as_str()
        .filter(|id| (1..=19).contains(&id.len()) && !id.starts_with('0') && id.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|id| id.parse().ok()))
        .filter(|id| *id > 0)
        .ok_or(("INVALID_ARGUMENT", "配置 ID 无效".into()))
}

fn config_reply_id(id: i64, request: &Value) -> Value {
    if request.is_string() || id > 9_007_199_254_740_991 {
        json!(id.to_string())
    } else {
        json!(id)
    }
}

fn save_config_name(db_path: &std::path::Path, method: &str, params: &Value)
    -> Result<Value, (&'static str, String)>
{
    let name = params.get("config_name").and_then(Value::as_str)
        .ok_or(("INVALID_ARGUMENT", "请输入配置名称".into()))?;
    let config_id = if method == "config.rename" {
        Some(positive_config_id(&params["config_id"])?)
    } else {
        None
    };
    let mut db = database::open_configuration(db_path, false).map_err(|error| ("DATABASE_ERROR", error))?;
    if let Some(id) = config_id {
        let changed = jingchen_backend::config_create::rename_config(&mut db, id, name)?;
        Ok(json!({"config_id":config_reply_id(id, &params["config_id"]),"changed":changed}))
    } else {
        let id = jingchen_backend::config_create::create_config(&mut db, name)?;
        Ok(json!({"config_id":config_reply_id(id, &Value::Null)}))
    }
}

fn pin_database_status_schema(database: &mut Value, develop_configuration: bool) {
    let Some(database) = database.as_object_mut() else { return; };
    // A cached status may have been pinned to an earlier session already.
    let live_is_develop = database.get("live_schema").or_else(|| database.get("schema"))
        .and_then(Value::as_str) == Some("develop");
    if develop_configuration {
        database.insert("schema".into(), json!("develop"));
    } else {
        database.remove("schema");
    }
    if database.get("ready").and_then(Value::as_bool) == Some(true)
        && live_is_develop != develop_configuration
    {
        database.insert("schema_mismatch".into(), json!(true));
        database.insert("live_schema".into(), json!(if live_is_develop { "develop" } else { "legacy" }));
    } else {
        database.remove("schema_mismatch");
        database.remove("live_schema");
    }
}

fn system_status(
    database: Value,
    capture_holds_resources: bool,
    #[cfg(all(windows, feature = "production-audio"))] develop_data_dir: &Path,
) -> Value {
    let develop = database["schema"] == "develop";
    #[cfg(windows)]
    let (capture_diagnostics_available, manual_capture) = (capture_rpc::enabled(), capture_rpc::MANUAL_CAPTURE_AVAILABLE);
    #[cfg(not(windows))]
    let (capture_diagnostics_available, manual_capture) = (false, false);
    let phase = if manual_capture && !develop { "idle" } else { "unavailable" };
    let mut status = json!({"database":database,"recording":{"phase":phase,"resources_busy":capture_holds_resources},"capabilities":{
        "recording":manual_capture,"manual_capture":manual_capture,"live_preview":manual_capture,"record_analysis":manual_capture,"record_review":manual_capture,"manual_judgment":manual_capture,"golden_config":cfg!(windows),"config_package_import":cfg!(windows),"config_package_golden_export":cfg!(windows),"analysis":false,"plc":manual_capture,"ai":manual_capture,"config_ai_edit":cfg!(windows),
        "records_read":true,"config_read":true,"devices_read":true,"config_check":cfg!(windows),"config_input_edit":cfg!(windows),"config_output_edit":cfg!(windows),"config_scan_edit":cfg!(windows),"scan_trigger":cfg!(all(windows, feature = "production-audio")),"config_channel_metrics_edit":cfg!(windows),"config_current_meter_edit":cfg!(windows),"plc_settings":cfg!(windows),"plc_links":cfg!(windows),"plc_limit_sync":cfg!(windows),"process_plc":cfg!(windows),"config_plc_edit":cfg!(windows),"imported_audio_analysis":cfg!(windows),
        "playback":cfg!(windows),"imported_audio_clip_playback":cfg!(windows),"capture_diagnostics":capture_diagnostics_available,"recorded_calibration":manual_capture,
        "records_barcode_regex":true,"recording_recovery_lookup":cfg!(windows),"recording_pending_recovery":cfg!(windows),"records_delete":cfg!(windows),"historical_report":cfg!(windows)
    }});
    status["capabilities"]["ai_registry_edit"] = json!(cfg!(windows));
    status["capabilities"]["config_package_ai"] = json!(cfg!(windows));
    status["capabilities"]["config_dashboard_layout_edit"] = json!(cfg!(windows));
    status["capabilities"]["config_delete"] = json!(cfg!(windows));
    if develop {
        // This store supplies configuration data. Production actions need the
        // separate run database and its own recording/analysis transaction.
        if let Some(capabilities) = status["capabilities"].as_object_mut() {
            for (name, enabled) in capabilities {
                *enabled = json!(name == "config_read");
            }
        }
        status["capabilities"]["develop_run_history"] = json!(cfg!(windows));
        status["capabilities"]["develop_run_archive"] = json!(cfg!(windows));
        status["capabilities"]["develop_archive_fault_types"] = json!(cfg!(windows));
        status["capabilities"]["develop_offline_import"] = json!(cfg!(all(windows, feature = "production-audio")));
        status["capabilities"]["develop_import_preview"] = json!(cfg!(all(windows, feature = "production-audio")));
        status["capabilities"]["develop_run_audio_export"] = json!(cfg!(windows));
        status["capabilities"]["develop_run_data_export"] = json!(cfg!(windows));
        status["capabilities"]["develop_run_delete"] = json!(cfg!(windows));
        status["capabilities"]["develop_archive_select_ids"] = json!(cfg!(windows));
        status["capabilities"]["develop_historical_dashboard"] = json!(cfg!(windows));
        status["capabilities"]["develop_today_statistics"] = json!(cfg!(windows));
        status["capabilities"]["develop_manual_judgment"] = json!(cfg!(windows));
        status["capabilities"]["develop_plc_standby"] = json!(cfg!(windows));
        status["capabilities"]["develop_native_input_binding"] = json!(cfg!(windows));
        status["capabilities"]["develop_recorded_calibration"] = json!(cfg!(all(windows, feature = "production-audio")));
        status["capabilities"]["develop_managed_input_write"] = json!(cfg!(windows));
        status["capabilities"]["develop_managed_input_remove"] = json!(cfg!(windows));
        status["capabilities"]["develop_channel_workbench"] = json!(cfg!(windows));
        status["capabilities"]["config_input_edit"] = json!(cfg!(windows));
        status["capabilities"]["config_output_edit"] = json!(cfg!(windows));
        status["capabilities"]["develop_global_config_edit"] = json!(cfg!(windows));
        status["capabilities"]["plc_settings"] = json!(cfg!(windows));
        status["capabilities"]["plc_limit_sync"] = json!(cfg!(windows));
        status["capabilities"]["process_plc"] = json!(cfg!(windows));
        status["capabilities"]["develop_torque"] = json!(cfg!(windows));
        status["capabilities"]["config_plc_edit"] = json!(cfg!(windows));
        status["capabilities"]["ai_registry_edit"] = json!(cfg!(windows));
        status["capabilities"]["config_ai_edit"] = json!(cfg!(windows));
        status["capabilities"]["config_scan_edit"] = json!(cfg!(windows));
        status["capabilities"]["develop_scan_trigger"] = json!(cfg!(all(windows, feature = "production-audio")));
        status["capabilities"]["develop_live_preview"] = json!(cfg!(all(windows, feature = "production-audio")));
        status["capabilities"]["golden_config"] = json!(cfg!(windows));
        status["capabilities"]["config_package_import"] = json!(cfg!(windows));
        status["capabilities"]["config_package_golden_export"] = json!(cfg!(windows));
        status["capabilities"]["config_package_ai"] = json!(cfg!(windows));
        status["capabilities"]["config_dashboard_layout_edit"] = json!(cfg!(windows));
        status["capabilities"]["config_channel_metrics_edit"] = json!(cfg!(windows));
        status["capabilities"]["config_current_meter_edit"] = json!(cfg!(windows));
        status["capabilities"]["develop_manual_recording"] = json!(cfg!(all(windows, feature = "production-audio")));
        status["capabilities"]["develop_record_analysis"] = json!(cfg!(all(windows, feature = "production-audio")));
        status["capabilities"]["develop_capture_recovery"] = json!(cfg!(windows));
        status["capabilities"]["develop_playback"] = json!(cfg!(windows));
        status["capabilities"]["develop_archive_ai_inference"] = json!(cfg!(windows));
        status["capabilities"]["develop_factory"] = json!(cfg!(all(windows, feature = "production-audio")));
        status["capabilities"]["develop_factory_commissioning"] = json!(cfg!(all(windows, feature = "production-audio")));
        #[cfg(all(windows, feature = "production-audio"))]
        if !capture_holds_resources {
            status["capabilities"]["develop_factory_startup"] =
                json!(develop_plc_contracts::site_protocol_present(develop_data_dir));
        }
        status["capabilities"]["config_dashboard_layout_read"] = json!(cfg!(windows));
        status["capabilities"]["config_delete"] = json!(cfg!(windows));
    }
    status["capabilities"]["ai_dataset_eval"] = json!(cfg!(windows));
    status["capabilities"]["fault_type_config"] = json!(cfg!(windows));
    status
}

#[cfg(all(windows, feature = "production-audio"))]
fn release_idle_monitor_on_admission(
    method: &str,
    result: &Result<Value, (&'static str, String)>,
    release_idle: impl FnOnce(),
) {
    if method == "develop.playback_start" && result.is_ok() {
        release_idle();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(windows, feature = "production-audio"))]
    #[test]
    fn develop_live_monitor_releases_grace_only_on_admitted_replay_start() {
        let mut releases = 0;
        let mut release = || releases += 1;
        release_idle_monitor_on_admission(
            "develop.playback_start",
            &Err(("PLAYBACK_BUSY", String::new())),
            &mut release,
        );
        for method in ["develop.playback_stop", "develop.playback_status"] {
            release_idle_monitor_on_admission(method, &Ok(json!({})), &mut release);
        }
        assert_eq!(releases, 0);
        release_idle_monitor_on_admission("develop.playback_start", &Ok(json!({})), || releases += 1);
        assert_eq!(releases, 1);
    }

    fn login_fixture() -> (tempfile::TempDir, Backend, rusqlite::Connection) {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("settings.db");
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute_batch("CREATE TABLE managed_audio_input_table(hardware_id INTEGER);
            CREATE TABLE test_config_table(config_id INTEGER,config_name TEXT);
            CREATE TABLE channel_config_table(channel_config_id INTEGER,config_id INTEGER,channel_index INTEGER);
            CREATE TABLE test_config_ai_binding_table(config_id INTEGER);
            CREATE TABLE users_table(user_name TEXT,access_level TEXT,password TEXT);").unwrap();
        (temp, Backend::new(db_path), db)
    }

    #[test]
    fn direct_operator_login_needs_no_user_row_or_credentials() {
        let (_temp, mut backend, mut db) = login_fixture();
        for params in [
            json!({"role":"操作员"}),
            json!({"username":"","password":"","role":"操作员"}),
            json!({"role":"Operator"}),
        ] {
            assert_eq!(
                backend.call("auth.login", &params).unwrap(),
                json!({"username":"操作员","role":"操作员"})
            );
            assert_eq!(backend.user, Some(("操作员".into(), "操作员".into())));
        }
        let (username, role) = backend.user.as_ref().unwrap();
        let error = users::call(
            &mut db, username, role, "auth.change_password",
            &json!({"old_password":"old","new_password":"new"}),
            "aa:bb:cc:dd:ee:ff",
        ).unwrap_err();
        assert_eq!(error.0, "FORBIDDEN");
    }

    #[test]
    fn direct_operator_password_change_is_forbidden_even_for_a_matching_database_user() {
        let (temp, mut backend, db) = login_fixture();
        let request = json!({"old_password":"old","new_password":"new"});
        let forbidden = ("FORBIDDEN", "当前操作员会话未绑定数据库账号，不能修改密码".into());
        for account_exists in [false, true] {
            if account_exists {
                db.execute("INSERT INTO users_table VALUES('操作员','Operator','unchanged')", []).unwrap();
            }
            backend.call("auth.login", &json!({"role":"Operator"})).unwrap();
            assert_eq!(backend.call("auth.change_password", &request), Err(forbidden.clone()));
        }
        let saved_hash: String = db.query_row("SELECT password FROM users_table", [], |row| row.get(0)).unwrap();
        assert_eq!(saved_hash, "unchanged");

        let configured_path = std::mem::replace(&mut backend.db_path, temp.path().join("unavailable.db"));
        assert_eq!(backend.call("auth.change_password", &request), Err(forbidden));
        backend.call("auth.logout", &json!({})).unwrap();
        assert!(!backend.direct_operator);
        assert_eq!(backend.call("auth.change_password", &request).unwrap_err().0, "UNAUTHENTICATED");

        backend.db_path = configured_path;
        backend.call("auth.login", &json!({"role":"Operator"})).unwrap();
        assert!(backend.call("auth.login", &json!({"role":"invalid"})).is_err());
        assert!(!backend.direct_operator);
        assert!(backend.user.is_none());
    }

    #[test]
    fn direct_operator_password_change_does_not_depend_on_mac_lookup() {
        let (_temp, mut backend, _) = login_fixture();
        backend.call("auth.login", &json!({"role":"操作员"})).unwrap();
        let request = json!({"old_password":"old","new_password":"new"});
        let mac = || Err("no eligible adapters".to_owned());
        assert_eq!(
            backend.call_user_operation("auth.change_password", &request, mac).unwrap_err().0,
            "FORBIDDEN"
        );
    }

    #[test]
    fn direct_operator_login_still_requires_a_readable_configuration_database() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("settings.db");
        let mut backend = Backend::new(db_path.clone());
        for corrupt in [false, true] {
            if corrupt {
                std::fs::write(&db_path, b"not a SQLite database").unwrap();
            }
            backend.user = Some(("prior".into(), "管理员".into()));
            assert_eq!(
                backend.login(&json!({"role":"操作员"})).unwrap_err().0,
                "DATABASE_ERROR"
            );
            assert!(backend.user.is_none());
            assert_eq!(db_path.exists(), corrupt);
        }
    }

    #[cfg(windows)]
    #[test]
    fn credentialed_operator_login_still_checks_legacy_passwords_and_rejects_partial_credentials() {
        let (_temp, mut backend, db) = login_fixture();
        let hash = auth::legacy_hash(&auth::mac_address().unwrap(), "legacy", "secret");
        db.execute("INSERT INTO users_table VALUES('legacy','Operator',?1)", [hash]).unwrap();
        assert_eq!(
            backend.login(&json!({"username":"legacy","password":"secret","role":"Operator"})).unwrap(),
            json!({"username":"legacy","role":"操作员"})
        );
        assert_eq!(
            backend.login(&json!({"username":"legacy","password":"wrong","role":"操作员"})).unwrap_err().0,
            "AUTH_FAILED"
        );
        assert!(backend.user.is_none());
        for params in [
            json!({"username":"legacy","role":"Operator"}),
            json!({"password":"secret","role":"操作员"}),
            json!({"role":"Admin"}),
            json!({"role":"Engineer"}),
        ] {
            assert_eq!(
                backend.login(&params).unwrap_err(),
                ("INVALID_ARGUMENT", "请输入账号和密码".into())
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn credentialed_operator_password_change_remains_available_after_direct_login() {
        let (_temp, mut backend, db) = login_fixture();
        db.execute_batch("ALTER TABLE users_table ADD COLUMN user_updated_time TEXT").unwrap();
        let mac = auth::mac_address().unwrap();
        let old_hash = auth::legacy_hash(&mac, "操作员", "old");
        db.execute("INSERT INTO users_table (user_name,access_level,password) VALUES('操作员','Operator',?1)", [old_hash]).unwrap();
        let request = json!({"old_password":"old","new_password":"new"});
        backend.call("auth.login", &json!({"role":"Operator"})).unwrap();
        assert_eq!(backend.call("auth.change_password", &request).unwrap_err().0, "FORBIDDEN");
        backend.call("auth.login", &json!({"role":"Operator","username":"操作员","password":"old"})).unwrap();
        assert_eq!(backend.call("auth.change_password", &request).unwrap(), json!({"updated":true}));
        let saved_hash: String = db.query_row("SELECT password FROM users_table", [], |row| row.get(0)).unwrap();
        assert_eq!(saved_hash, auth::legacy_hash(&mac, "操作员", "new"));
    }

    #[cfg(windows)]
    #[test]
    fn a_short_response_lock_does_not_cancel_a_history_read() {
        let gate = Mutex::new(DeviceWriteGate::new().unwrap());
        let mut response_guard = gate.lock().unwrap();
        let original = response_guard.session_generation;
        assert!(!read_session_revoked(&gate, original));
        response_guard.revoke_session().unwrap();
        drop(response_guard);
        assert!(read_session_revoked(&gate, original));
    }

    #[cfg(windows)]
    #[test]
    fn factory_arm_waits_for_review_output_before_acquiring_capture_resources() {
        let backend = Backend {
            user: Some(("fixture".into(), "操作员".into())),
            ..Backend::new("unused.sqlite".into())
        };
        let resources = Arc::new(RuntimeResources::default());
        let mut factory = factory_rpc::FactoryController::default();
        let result = factory.call(
            "factory.arm",
            &backend,
            &json!({"config_id":"1"}),
            &resources,
            &Arc::new(AtomicBool::new(false)),
            &mut plc_link::IdleLinks::default(),
            || {
                assert!(!resources.capture_active());
                Err(("PLAYBACK_STOPPING", "片段播放正在关闭".into()))
            },
        );

        assert_eq!(result.unwrap_err().0, "PLAYBACK_STOPPING");
        assert!(!factory.armed());
        assert!(!resources.capture_active());
    }

    #[cfg(all(windows, feature = "production-audio"))]
    #[test]
    fn plc_profiles_reads_saved_inventory_while_develop_factory_is_in_use() {
        use std::io::BufRead;
        use std::process::{Child, Command, Stdio};
        use std::time::{Duration, Instant};

        // Run the real dispatcher in an isolated subprocess of the test binary.
        const CHILD: &str = "JINGCHEN_TEST_ARMED_PROFILE_DISPATCHER";
        const HELD: &str = "factory-preparation-held";
        if std::env::var_os(CHILD).is_some() {
            develop_factory::PREPARATION_BARRIER.set(|canceled| {
                println!("{}", json!({"fixture":HELD}));
                while !canceled.load(Ordering::Acquire) {
                    thread::park_timeout(Duration::from_millis(10));
                }
                Err(("FACTORY_CANCELED", "工位准备已取消".into()))
            }).expect("only this child test sets the preparation barrier");
            main();
            return;
        }
        struct Dispatcher(Child);
        impl Drop for Dispatcher {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let path = data.join("jingchen.db");
        let config = rusqlite::Connection::open(&path).unwrap();
        config.execute_batch("CREATE TABLE managed_audio_input_table(hardware_id INTEGER);
            CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, config_name TEXT);
            CREATE TABLE channel_config_table(channel_config_id INTEGER, config_id INTEGER, channel_index INTEGER);
            CREATE TABLE test_config_ai_binding_table(config_id INTEGER);
            CREATE TABLE users_table(user_name TEXT, access_level TEXT, password TEXT);
            CREATE TABLE plc_table(id INTEGER PRIMARY KEY, plc_name TEXT, plc_ip TEXT, plc_open_state INTEGER);
            INSERT INTO plc_table VALUES(7,'工位 A','127.0.0.1:11021',0),(9,'工位 B','127.0.0.1:11022',0);").unwrap();
        let hash = auth::legacy_hash(&auth::mac_address().unwrap(), "fixture", "fixture");
        config.execute("INSERT INTO users_table VALUES('fixture','Engineer',?1)", [hash]).unwrap();
        std::fs::write(data.join("develop_plc_protocols.json"), json!({
            "schema":"develop-plc-protocols/v1", "stations":[{
                "config_id":"1", "config_generation":null, "plc_id":"7", "revision":"1",
                "layout_sha256":"0".repeat(64), "protocol_reference":"Dispatcher test",
                "handshake":"held_request_until_reset_and_finish", "timing_authority":"host_observed_cursor",
                "error_encoding":{"kind":"int16"},
                "capacities":{"input_sn":null,"input_model":null,"output_sn":null,"output_model":null}
            }]
        }).to_string()).unwrap();
        let mut child = Dispatcher(Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::plc_profiles_reads_saved_inventory_while_develop_factory_is_in_use", "--nocapture"])
            .env(CHILD, "1").env("JINGCHEN_BASE_DIR", root.path()).env("APP_DB_PATH", &path)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap());
        let mut input = child.0.stdin.take().unwrap();
        let output = child.0.stdout.take().unwrap();
        let (send, receive) = mpsc::channel();
        let reader = thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                if let Ok(reply) = serde_json::from_str::<Value>(&line) {
                    if send.send(reply).is_err() { break; }
                }
            }
        });
        let reply = || receive.recv_timeout(Duration::from_secs(5)).unwrap();
        writeln!(input, "{}", json!({"id":1,"method":"auth.login","params":{
            "username":"fixture","password":"fixture","role":"Engineer"
        }})).unwrap();
        let login = reply();
        assert_eq!(login["result"]["role"], "工程师", "{login}");

        writeln!(input, "{}", json!({"id":2,"method":"develop.factory_arm","params":{"selections":[{"config_id":"1"}]}})).unwrap();
        // Wait for both admission and the worker holding its DevelopArm lease.
        // The preparation barrier stays closed until EOF cancels the worker.
        let first = reply();
        let second = receive.recv_timeout(Duration::from_secs(5))
            .expect("expected the arm reply and the preparation barrier signal");
        let (arm, held) = if first["id"] == 2 { (first, second) } else { (second, first) };
        assert_eq!(arm["result"]["phase"], "preparing", "{arm}");
        assert_eq!(held["fixture"], HELD, "{held}");

        writeln!(input, "{}", json!({"id":3,"method":"plc.profiles"})).unwrap();
        assert_eq!(reply(), json!({"id":3,"result":{"startup_supported":true,"profiles":[
            {"plc_id":"7","name":"工位 A","ip":"127.0.0.1:11021"},
            {"plc_id":"9","name":"工位 B","ip":"127.0.0.1:11022"}
        ]}}));
        writeln!(input, "{}", json!({"id":4,"method":"plc.save_profile"})).unwrap();
        let edit = reply();
        assert_eq!(edit["id"], 4);
        assert_eq!(edit["error"]["code"], "FACTORY_BUSY", "{edit}");
        writeln!(input, "{}", json!({"id":5,"method":"develop.import_audio_picker_ticket",
            "params":{"config_id":"1","config_generation":null}})).unwrap();
        let picker = reply();
        assert_eq!(picker["id"], 5);
        assert!(picker["result"]["ticket"].is_string(), "{picker}");

        // Pending arm must reject dataset playback before resolving a sample or
        // attempting to acquire the playback lease, even with a stale job ID.
        writeln!(input, "{}", json!({"id":6,"method":"ai.dataset_eval_play_sample",
            "params":{"job_id":"stale-job","sample_id":1,"channel_index":0}})).unwrap();
        let play = reply();
        assert_eq!(play["id"], 6);
        assert_eq!(play["error"]["code"], "CAPTURE_BUSY", "{play}");
        writeln!(input, "{}", json!({"id":7,"method":"ai.dataset_eval_playback_status"})).unwrap();
        let playback = reply();
        assert_eq!(playback["id"], 7);
        assert_eq!(playback["result"]["phase"], "idle", "{playback}");
        drop(input);
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "dispatcher did not exit after EOF");
            thread::sleep(Duration::from_millis(10));
        };
        assert!(status.success());
        reader.join().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn pending_snapshot_does_not_hold_a_lease_during_previous_reply() {
        let mut workers = SnapshotWorkers::default();
        let (complete, wait_for_completion) = mpsc::channel();
        let (allow_completion, finish_work) = mpsc::channel();
        let (allow_publish, finish_publish) = mpsc::channel();
        workers.submit(move |permit| {
            finish_work.recv().unwrap();
            drop(permit);
            complete.send(()).unwrap();
            finish_publish.recv().unwrap();
        }).unwrap();

        assert_eq!(workers.check_available().unwrap_err().0, "BACKEND_BUSY");
        allow_completion.send(()).unwrap();
        wait_for_completion.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        assert!(workers.check_available().is_ok());
        let (next_result, wait_next_result) = mpsc::channel();
        let resources = Arc::new(RuntimeResources::default());
        let worker_resources = Arc::clone(&resources);
        workers.submit(move |permit| {
            let result = worker_resources.begin(Work::DatabaseRead).map(|_| ());
            drop(permit);
            next_result.send(result).unwrap();
        }).unwrap();
        assert!(matches!(wait_next_result.try_recv(), Err(mpsc::TryRecvError::Empty)));
        assert_eq!(workers.check_available().unwrap_err().0, "BACKEND_BUSY");
        let capture = resources.begin(Work::Capture).unwrap();
        allow_publish.send(()).unwrap();
        assert_eq!(wait_next_result.recv_timeout(std::time::Duration::from_secs(2)).unwrap().unwrap_err().0, "CAPTURE_BUSY");
        drop(capture);
        workers.shutdown();
    }
    use std::io::{BufReader, Cursor, Read};

    #[test]
    fn oversized_and_invalid_utf8_lines_do_not_interrupt_following_requests() {
        let mut input = vec![b'x'; 97];
        input.extend_from_slice(b"\n{\"id\":1}\r\n{\"name\":\"\xff\"}\n{\"id\":2}");
        let mut reader = BufReader::with_capacity(3, Cursor::new(input));
        assert!(matches!(read_request(&mut reader, 32).unwrap(), Some(IncomingRequest::Invalid)));
        assert!(matches!(read_request(&mut reader, 32).unwrap(), Some(IncomingRequest::Valid(v)) if v["id"] == 1));
        assert!(matches!(read_request(&mut reader, 32).unwrap(), Some(IncomingRequest::Invalid)));
        assert!(matches!(read_request(&mut reader, 32).unwrap(), Some(IncomingRequest::Valid(v)) if v["id"] == 2));
        assert!(read_request(&mut reader, 32).unwrap().is_none());
    }

    #[test]
    fn byte_limit_includes_newline_and_eof_partial_is_processed_once() {
        let mut input = b"{}".to_vec();
        input.resize(MAX_REQUEST_BYTES - 1, b' ');
        input.push(b'\n'); // exact Electron limit including newline
        input.extend_from_slice(b"{}");
        input.resize(input.len() + MAX_REQUEST_BYTES - 2, b' ');
        input.extend_from_slice(b"\n{\"id\":3}\n"); // one byte over the limit
        input.extend(std::iter::repeat_n(b'x', MAX_REQUEST_BYTES + 1)); // no final newline
        let mut reader = BufReader::with_capacity(4093, Cursor::new(input));
        assert!(matches!(read_request(&mut reader, MAX_REQUEST_BYTES).unwrap(), Some(IncomingRequest::Valid(_))));
        assert!(matches!(read_request(&mut reader, MAX_REQUEST_BYTES).unwrap(), Some(IncomingRequest::Invalid)));
        assert!(matches!(read_request(&mut reader, MAX_REQUEST_BYTES).unwrap(), Some(IncomingRequest::Valid(v)) if v["id"] == 3));
        assert!(matches!(read_request(&mut reader, MAX_REQUEST_BYTES).unwrap(), Some(IncomingRequest::Invalid)));
        assert!(read_request(&mut reader, MAX_REQUEST_BYTES).unwrap().is_none());
    }

    #[test]
    fn interrupted_reads_are_retried_without_discarding_the_request() {
        struct InterruptedOnce { inner: Cursor<Vec<u8>>, interrupted: bool }
        impl Read for InterruptedOnce {
            fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
                if !self.interrupted {
                    self.interrupted = true;
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                self.inner.read(output)
            }
        }
        let mut reader = BufReader::with_capacity(2, InterruptedOnce {
            inner: Cursor::new(b"{\"id\":4}\n".to_vec()), interrupted: false,
        });
        assert!(matches!(read_request(&mut reader, 32).unwrap(), Some(IncomingRequest::Valid(v)) if v["id"] == 4));
        assert!(read_request(&mut reader, 32).unwrap().is_none());
    }

    #[test]
    fn allocation_failure_discards_only_current_line_and_continues() {
        let mut input = b"{\"value\":\"".to_vec();
        input.extend(std::iter::repeat_n(b'x', 10_000));
        input.extend_from_slice(b"\"}\n{\"id\":5}\n");
        let mut reader = BufReader::with_capacity(257, Cursor::new(input));
        let mut attempts = 0;
        let request = read_request_with_reserve(&mut reader, 20_000, |buffer, additional| {
            attempts += 1;
            if attempts == 2 { false } else { buffer.try_reserve_exact(additional).is_ok() }
        }).unwrap();
        assert_eq!(attempts, 2);
        assert!(matches!(request, Some(IncomingRequest::Invalid)));
        assert!(matches!(read_request(&mut reader, 20_000).unwrap(), Some(IncomingRequest::Valid(v)) if v["id"] == 5));
        assert!(read_request(&mut reader, 20_000).unwrap().is_none());
    }

    #[test]
    fn business_methods_require_authentication_and_enforce_operator_permissions() {
        let mut backend = Backend::new("missing.db".into());
        assert_eq!(backend.call("records.list", &json!({})).unwrap_err().0, "UNAUTHENTICATED");
        backend.user = Some(("operator".into(), "操作员".into()));
        for method in ["records.list", "records.models", "config.list", "config.get", "devices.list"] {
            assert_eq!(backend.call(method, &json!({})).unwrap_err().0, "FORBIDDEN");
        }
        backend.call("auth.logout", &json!({})).unwrap();
        assert_eq!(backend.call("records.list", &json!({})).unwrap_err().0, "UNAUTHENTICATED");
    }

    #[test]
    fn test_config_choices_allow_only_logged_in_test_roles() {
        for method in ["test.config_choices", "test.restore_config_selection"] {
            let mut backend = Backend::new("missing.db".into());
            assert_eq!(backend.call(method, &json!({})).unwrap_err().0, "UNAUTHENTICATED");
            for role in ["管理员", "工程师", "操作员"] {
                backend.user = Some(("user".into(), role.into()));
                // The missing DB error proves these roles passed authorization.
                assert_eq!(backend.call(method, &json!({})).unwrap_err().0, "DATABASE_ERROR");
            }
            backend.user = Some(("user".into(), "unexpected".into()));
            assert_eq!(backend.call(method, &json!({})).unwrap_err().0, "FORBIDDEN");
        }
    }

    #[cfg(windows)]
    #[test]
    fn config_check_accepts_the_exact_selection_id_for_test_roles() {
        let mut backend = Backend::new(PathBuf::new());
        let params = json!({"config_id":"9007199254740993"});
        assert_eq!(config_check_request(&backend, &params).unwrap_err().0, "UNAUTHENTICATED");
        backend.user = Some(("test".into(), "操作员".into()));
        assert_eq!(config_check_request(&backend, &params).unwrap(), 9_007_199_254_740_993);
        assert_eq!(config_check_request(&backend, &json!({"config_id":1})).unwrap_err().0, "INVALID_ARGUMENT");
    }

    #[test]
    fn config_writes_require_an_engineer_or_administrator_before_accessing_the_database() {
        let mut backend = Backend::new("missing.db".into());
        for method in ["config.create", "config.rename", "config.update_timing"] {
            assert_eq!(backend.call(method, &json!({"config_id":1,"config_name":"test"})).unwrap_err().0, "UNAUTHENTICATED");
        }
        for role in ["操作员", "unexpected"] {
            backend.user = Some(("user".into(), role.into()));
            for method in ["config.create", "config.rename", "config.update_timing"] {
                assert_eq!(backend.call(method, &json!({"config_id":1,"config_name":"test"})).unwrap_err().0, "FORBIDDEN");
            }
        }
        for role in ["管理员", "工程师"] {
            backend.user = Some(("user".into(), role.into()));
            assert_eq!(backend.call("config.create", &json!({})).unwrap_err().0, "INVALID_ARGUMENT");
            assert_eq!(backend.call("config.rename", &json!({"config_id":0,"config_name":"name"})).unwrap_err().0, "INVALID_ARGUMENT");
            assert_eq!(backend.call("config.update_timing", &json!({"config_id":1})).unwrap_err().0, "INVALID_ARGUMENT");
        }
    }

    #[test]
    fn config_package_request_requires_authorized_role_and_exact_dy_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("config.DY");
        let params = json!({"config_id":7,"target_path":target});
        let mut backend = Backend::new("missing.db".into());
        assert_eq!(config_export_request(&backend, &params).unwrap_err().0, "UNAUTHENTICATED");
        for role in ["操作员", "unexpected"] {
            backend.user = Some(("user".into(), role.into()));
            assert_eq!(config_export_request(&backend, &params).unwrap_err().0, "FORBIDDEN");
        }
        for role in ["管理员", "工程师"] {
            backend.user = Some(("user".into(), role.into()));
            assert_eq!(config_export_request(&backend, &params).unwrap().0, 7);
            assert_eq!(config_export_request(&backend, &json!({"config_id":0,"target_path":target})).unwrap_err().0, "INVALID_ARGUMENT");
            assert_eq!(config_export_request(&backend, &json!({"config_id":7,"target_path":"relative.dy"})).unwrap_err().0, "INVALID_ARGUMENT");
            assert_eq!(config_export_request(&backend, &json!({"config_id":7,"target_path":dir.path().join("wrong.wav")})).unwrap_err().0, "INVALID_ARGUMENT");
        }
    }

    #[test]
    fn deletion_requires_an_engineer_or_administrator() {
        let mut backend = Backend::new("missing.db".into());
        assert_eq!(authorize_record_maintenance(&backend).unwrap_err().0, "UNAUTHENTICATED");
        for role in ["操作员", "unexpected"] {
            backend.user = Some(("user".into(), role.into()));
            assert_eq!(authorize_record_maintenance(&backend).unwrap_err().0, "FORBIDDEN");
        }
        for role in ["管理员", "工程师"] {
            backend.user = Some(("user".into(), role.into()));
            assert!(authorize_record_maintenance(&backend).is_ok());
        }
    }

    #[test]
    fn delete_and_export_share_one_exclusive_record_io_gate() {
        use std::sync::mpsc;
        use std::time::Duration;
        let resources = Arc::new(RuntimeResources::default());
        let worker_gate = Arc::clone(&resources);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let deletion = thread::spawn(move || {
            let _guard = worker_gate.begin(Work::Storage).unwrap();
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(resources.begin(Work::Storage), Err(("BACKEND_BUSY", _))));
        release_tx.send(()).unwrap();
        deletion.join().unwrap();
        assert!(resources.begin(Work::Storage).is_ok());
    }

    #[test]
    fn oversize_response_is_a_normal_error_not_a_broken_transport() {
        let request = json!({"id":17,"result":"x".repeat(1024)});
        let encoded = encode_response(&request, 100).unwrap();
        let response: Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(response["id"], 17);
        assert_eq!(response["error"]["code"], "RESPONSE_TOO_LARGE");
    }

    #[cfg(windows)]
    #[test]
    fn hardware_scan_requires_engineer_or_administrator_and_an_allowed_host() {
        let mut backend = Backend::new("missing.db".into());
        assert_eq!(device_request(&backend, &json!({"host":"Wasapi"})).unwrap_err().0, "UNAUTHENTICATED");
        backend.user = Some(("operator".into(), "操作员".into()));
        assert_eq!(device_request(&backend, &json!({"host":"Wasapi"})).unwrap_err().0, "FORBIDDEN");
        backend.user = Some(("engineer".into(), "工程师".into()));
        assert!(device_request(&backend, &json!({"host":"WASAPI"})).is_ok());
        assert!(device_request(&backend, &json!({"host":"ASIO"})).is_ok());
        assert_eq!(device_request(&backend, &json!({"host":"MME"})).unwrap_err().0, "INVALID_ARGUMENT");
    }

    #[cfg(windows)]
    #[test]
    fn logout_failed_login_and_shutdown_revoke_pending_device_writes() {
        let gate = Mutex::new(DeviceWriteGate::new().unwrap());
        let mut backend = Backend::new("missing.db".into());
        backend.user = Some(("engineer".into(), "工程师".into()));
        let before_logout = device_write_epoch(&gate).unwrap();
        call_with_session_gate(&mut backend, &gate, "auth.logout", &json!({})).unwrap();
        assert_eq!(device_write_guard(&gate, before_logout).unwrap_err().0, "AUTH_SESSION_CHANGED");
        backend.user = Some(("engineer".into(), "工程师".into()));
        let before_login = device_write_epoch(&gate).unwrap();
        assert!(call_with_session_gate(&mut backend, &gate, "auth.login", &json!({"role":"invalid"})).is_err());
        assert!(backend.user.is_none());
        assert_eq!(device_write_guard(&gate, before_login).unwrap_err().0, "AUTH_SESSION_CHANGED");
        let before_shutdown = device_write_epoch(&gate).unwrap();
        gate.lock().unwrap().close();
        assert_eq!(device_write_guard(&gate, before_shutdown).unwrap_err().0, "SHUTTING_DOWN");
    }

    #[cfg(windows)]
    #[test]
    fn a_golden_file_picker_cannot_cross_a_login_epoch() {
        let gate = Mutex::new(DeviceWriteGate::new().unwrap());
        let replacement = Mutex::new(DeviceWriteGate::new().unwrap());
        let mut backend = Backend::new("missing.db".into());
        backend.user = Some(("engineer".into(), "工程师".into()));
        assert!(golden_rpc::authorize(&backend).is_ok());
        let (_, previous) = config_picker_ticket(&gate).unwrap();
        {
            let _background_write = gate.lock().unwrap();
            assert_eq!(config_picker_ticket(&gate).unwrap_err().0, "BACKEND_BUSY");
            assert_eq!(device_write_epoch(&gate).unwrap_err().0, "BACKEND_BUSY");
            assert_eq!(validate_binding_revision(&gate, &previous).unwrap_err().0, "BACKEND_BUSY");
        }
        assert_ne!(config_picker_ticket(&replacement).unwrap().1, previous);
        call_with_session_gate(&mut backend, &gate, "auth.logout", &json!({})).unwrap();
        assert_eq!(golden_rpc::authorize(&backend).unwrap_err().0, "UNAUTHENTICATED");
        assert_ne!(config_picker_ticket(&gate).unwrap().1, previous);
        backend.user = Some(("operator".into(), "操作员".into()));
        assert_eq!(golden_rpc::authorize(&backend).unwrap_err().0, "FORBIDDEN");
    }

    #[cfg(windows)]
    #[test]
    fn logout_waits_for_inflight_write_and_rejects_older_scans_afterward() {
        use std::sync::mpsc;
        use std::time::Duration;
        let gate = Arc::new(Mutex::new(DeviceWriteGate::new().unwrap()));
        let ticket = device_write_epoch(&gate).unwrap();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let writing_gate = gate.clone();
        let writer = thread::spawn(move || {
            let _guard = device_write_guard(&writing_gate, ticket).unwrap();
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let (logout_tx, logout_rx) = mpsc::channel();
        let logout_gate = gate.clone();
        let logout = thread::spawn(move || {
            let mut backend = Backend::new("missing.db".into());
            backend.user = Some(("engineer".into(), "工程师".into()));
            let result = call_with_session_gate(&mut backend, &logout_gate, "auth.logout", &json!({}));
            logout_tx.send(result.is_ok()).unwrap();
        });
        assert!(logout_rx.recv_timeout(Duration::from_millis(20)).is_err());
        release_tx.send(()).unwrap();
        writer.join().unwrap();
        assert!(logout_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        logout.join().unwrap();
        assert_eq!(device_write_guard(&gate, ticket).unwrap_err().0, "AUTH_SESSION_CHANGED");
    }

    #[cfg(windows)]
    #[test]
    fn confirmation_revision_cannot_cross_sessions_or_process_instances() {
        let gate = Mutex::new(DeviceWriteGate::new().unwrap());
        let revision = "a".repeat(32);
        let token = { let guard = gate.lock().unwrap(); binding_revision_token(&guard, &revision) };
        assert_eq!(validate_binding_revision(&gate, &token).unwrap(), (0, revision));
        let next_process = Mutex::new(DeviceWriteGate::new().unwrap());
        assert_eq!(validate_binding_revision(&next_process, &token).unwrap_err().0, "STALE_BINDING_CONFIRMATION");
        let mut backend = Backend::new("missing.db".into());
        backend.user = Some(("engineer".into(), "工程师".into()));
        call_with_session_gate(&mut backend, &gate, "auth.logout", &json!({})).unwrap();
        assert_eq!(validate_binding_revision(&gate, &token).unwrap_err().0, "STALE_BINDING_CONFIRMATION");
    }

    #[cfg(windows)]
    #[derive(Clone, Default)]
    struct TestReplySink(Arc<Mutex<Vec<Value>>>);

    #[cfg(windows)]
    impl JsonReplySink for TestReplySink {
        fn send_reply(&self, response: &Value) {
            self.0.lock().unwrap().push(response.clone());
        }
    }

    #[cfg(windows)]
    #[test]
    fn latest_dashboard_worker_supersedes_pending_request_without_backend_busy() {
        let sink = TestReplySink::default();
        let mut worker = LatestDashboardWorker::default();
        let (started1_tx, started1_rx) = mpsc::channel();
        let (release1_tx, release1_rx) = mpsc::channel();
        worker
            .submit(&sink, json!(1), "已切换到新的运行记录", move || {
                let _ = started1_tx.send(());
                let _ = release1_rx.recv();
                json!({"id": 1, "result": "first"})
            })
            .unwrap();
        started1_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();

        let ran_2 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ran_2_worker = Arc::clone(&ran_2);
        let (done3_tx, done3_rx) = mpsc::channel();
        worker
            .submit(&sink, json!(2), "已切换到新的运行记录", move || {
                ran_2_worker.fetch_add(1, Ordering::AcqRel);
                json!({"id": 2, "result": "second"})
            })
            .unwrap();
        worker
            .submit(&sink, json!(3), "已切换到新的运行记录", move || {
                let _ = done3_tx.send(());
                json!({"id": 3, "result": "third"})
            })
            .unwrap();

        {
            let replies = sink.0.lock().unwrap();
            assert_eq!(replies.len(), 1);
            assert_eq!(replies[0]["id"], json!(2));
            assert_eq!(replies[0]["error"]["code"], json!("RUN_HISTORY_DASHBOARD_CANCELLED"));
            assert_eq!(replies[0]["error"]["message"], json!("已切换到新的运行记录"));
        }

        release1_tx.send(()).unwrap();
        done3_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        worker.shutdown();
        assert_eq!(ran_2.load(Ordering::Acquire), 0);
        let replies = sink.0.lock().unwrap();
        assert_eq!(replies.len(), 3);
        assert_eq!(replies[1]["id"], json!(1));
        assert_eq!(replies[1]["result"], json!("first"));
        assert_eq!(replies[2]["id"], json!(3));
        assert_eq!(replies[2]["result"], json!("third"));
    }

    #[cfg(windows)]
    #[test]
    fn snapshot_pool_allows_bounded_concurrent_reads() {
        let mut pool = SnapshotPool::new(3);
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));

        for index in 0..3 {
            pool.check_available().unwrap();
            let worker_started = started_tx.clone();
            let worker_done = done_tx.clone();
            let worker_gate = Arc::clone(&gate);
            pool.submit(move |_permit| {
                let _ = worker_started.send(index);
                let (lock, cvar) = &*worker_gate;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = cvar.wait(released).unwrap();
                }
                let _ = worker_done.send(index);
            })
            .unwrap();
        }

        let mut started = Vec::new();
        for _ in 0..3 {
            started.push(started_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap());
        }
        started.sort_unstable();
        assert_eq!(started, vec![0, 1, 2]);
        assert_eq!(pool.check_available().unwrap_err().0, "BACKEND_BUSY");

        {
            let (lock, cvar) = &*gate;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        let mut finished = Vec::new();
        for _ in 0..3 {
            finished.push(done_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap());
        }
        finished.sort_unstable();
        assert_eq!(finished, vec![0, 1, 2]);
        pool.shutdown();
        pool.check_available().unwrap();
    }
}

type SharedOutput = Arc<Mutex<io::BufWriter<Box<dyn Write + Send>>>>;

fn shared_output(writer: impl Write + Send + 'static) -> SharedOutput {
    Arc::new(Mutex::new(io::BufWriter::new(Box::new(writer))))
}
const MAX_RESPONSE_BYTES: usize = 15 * 1024 * 1024;

fn encode_response(response: &Value, max_bytes: usize) -> serde_json::Result<Vec<u8>> {
    // A large configuration or database row must not exceed Electron's line
    // limit and tear down the connection to a potentially recording backend.
    let mut encoded = serde_json::to_vec(response)?;
    if encoded.len() > max_bytes {
        let id = response.get("id").cloned().unwrap_or(Value::Null);
        encoded = serde_json::to_vec(&error_response(id, "RESPONSE_TOO_LARGE", "查询结果过大，请缩小查询范围"))?;
    }
    Ok(encoded)
}

fn send_response(output: &SharedOutput, response: &Value) -> io::Result<()> {
    let encoded = encode_response(response, MAX_RESPONSE_BYTES).map_err(io::Error::other)?;
    send_encoded_response(output, &encoded)
}

#[cfg(windows)]
fn encode_analysis_status(mut response: Value) -> serde_json::Result<Vec<u8>> {
    let limit = record_analysis_rpc::HD_REPLY_LIMIT - 1;
    let encoded = serde_json::to_vec(&response)?;
    if encoded.len() <= limit {
        return Ok(encoded);
    }
    // Keep judgment and sibling charts if the actual RPC id or meter trace
    // exceeds the allowance reserved by the background grid encoder.
    if let Some(status) = response.get_mut("result").and_then(Value::as_object_mut) {
        if status.remove("stft").is_some() {
            status.insert("stft_state".into(), json!("error"));
        }
    }
    encode_response(&response, limit)
}

fn send_encoded_response(output: &SharedOutput, encoded: &[u8]) -> io::Result<()> {
    let mut writer = output.lock().map_err(|_| io::Error::other("stdout lock poisoned"))?;
    writer.write_all(encoded)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn error_response(id: Value, code: &str, message: impl AsRef<str>) -> Value {
    json!({"id":id,"error":{"code":code,"message":message.as_ref()}})
}

fn export_request(
    backend: &Backend,
    params: &Value,
) -> Result<(Vec<String>, PathBuf), (&'static str, String)> {
    match backend.user.as_ref().map(|(_, role)| role.as_str()) {
        None => return Err(("UNAUTHENTICATED", "请先登录".into())),
        Some("操作员") => return Err(("FORBIDDEN", "当前用户没有访问此页面的权限".into())),
        _ => {}
    }
    let ids = params.get("ids").and_then(Value::as_array).ok_or(("INVALID_ARGUMENT", "请选择要导出的记录".into()))?;
    if ids.is_empty() || ids.len() > 10_000 {
        return Err(("INVALID_ARGUMENT", "请选择 1 到 10000 条记录".into()));
    }
    let ids = ids.iter().map(|id| id.as_str().filter(|v| !v.is_empty()).map(str::to_owned)
        .ok_or(("INVALID_ARGUMENT", "记录 ID 无效".into()))).collect::<Result<Vec<_>, _>>()?;
    let path = params.get("target_path").and_then(Value::as_str).filter(|v| !v.is_empty())
        .ok_or(("INVALID_ARGUMENT", "请指定导出文件".into()))?;
    Ok((ids, PathBuf::from(path)))
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
struct ConfigExportOptions {
    include_golden_samples: bool,
    include_ai_toolchain: bool,
    include_ai_package: bool,
}

fn config_export_request(
    backend: &Backend,
    params: &Value,
) -> Result<(i64, PathBuf, ConfigExportOptions), (&'static str, String)> {
    match backend.user.as_ref().map(|(_, role)| role.as_str()) {
        None => return Err(("UNAUTHENTICATED", "请先登录".into())),
        Some("管理员" | "工程师") => {},
        _ => return Err(("FORBIDDEN", "当前用户没有导出配置的权限".into())),
    }
    let id = positive_config_id(&params["config_id"])?;
    let path = params.get("target_path").and_then(Value::as_str).filter(|path| !path.is_empty())
        .map(PathBuf::from).ok_or(("INVALID_ARGUMENT", "请指定导出文件".into()))?;
    if !path.is_absolute() || !path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| ext.eq_ignore_ascii_case("dy")) {
        return Err(("INVALID_ARGUMENT", "配置包文件名必须以 .dy 结尾".into()));
    }
    let options: ConfigExportOptions = serde_json::from_value(params.clone())
        .map_err(|_| ("INVALID_ARGUMENT", "配置包导出选项无效".into()))?;
    if options.include_ai_package && !options.include_ai_toolchain {
        return Err(("INVALID_ARGUMENT", "导出 AI 程序需同时包含 AI 工具链".into()));
    }
    if (options.include_golden_samples || options.include_ai_toolchain) && !cfg!(windows) {
        return Err(("FEATURE_UNAVAILABLE", "当前平台不支持打包黄金样本和 AI 工具链".into()));
    }
    Ok((id, path, options))
}

#[cfg(windows)]
fn authorize_test_configuration(backend: &Backend) -> Result<(), (&'static str, String)> {
    match backend.user.as_ref().map(|(_, role)| role.as_str()) {
        None => Err(("UNAUTHENTICATED", "请先登录".into())),
        Some("管理员" | "工程师" | "操作员") => Ok(()),
        _ => Err(("FORBIDDEN", "当前用户没有访问检测配置的权限".into())),
    }
}

#[cfg(all(windows, feature = "production-audio"))]
fn authorize_plc_reconciliation(backend: &Backend) -> Result<(), (&'static str, String)> {
    match backend.user.as_ref().map(|(_, role)| role.as_str()) {
        None => Err(("UNAUTHENTICATED", "请先登录".into())),
        Some("管理员" | "工程师") => Ok(()),
        _ => Err(("FORBIDDEN", "当前用户没有核对重置 PLC 写入状态的权限".into())),
    }
}

#[cfg(windows)]
fn config_check_request(backend: &Backend, params: &Value) -> Result<i64, (&'static str, String)> {
    authorize_test_configuration(backend)?;
    params.get("config_id").and_then(Value::as_str)
        .filter(|value| !value.starts_with('0') && value.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|id| *id > 0)
        .ok_or(("INVALID_ARGUMENT", "配置 ID 无效".into()))
}

fn authorize_record_maintenance(backend: &Backend) -> Result<(), (&'static str, String)> {
    match backend.user.as_ref().map(|(_, role)| role.as_str()) {
        None => Err(("UNAUTHENTICATED", "请先登录".into())),
        Some("管理员" | "工程师") => Ok(()),
        _ => Err(("FORBIDDEN", "当前用户没有管理录音归档的权限".into())),
    }
}

fn is_record_deletion_method(method: &str) -> bool {
    matches!(method, "records.delete_prepare" | "records.delete_status" | "records.delete" | "records.delete_cancel")
}

#[cfg(windows)]
fn is_historical_report_method(method: &str) -> bool {
    matches!(method, "records.report_models" | "records.report_start" | "records.report_status"
        | "records.report_cancel" | "records.report_rows" | "records.report_publish")
}

fn synchronous_work(method: &str) -> Option<Work> {
    match method {
        "devices.set_calibration" => Some(Work::CalibrationSave),
        "config.update_timing" | "config.create" | "config.rename" | "devices.rename"
        | "devices.delete" | "devices.set_channel_enabled"
        | "devices.binding_status" | "users.add" | "users.delete" | "auth.change_password"
        | "fault_types.add" | "fault_types.delete" | "config.update_fault_types" => {
            Some(Work::Storage)
        }
        "system.status" | "auth.login" | "test.config_choices" | "test.restore_config_selection" | "users.list"
        | "fault_types.list" | "config.fault_types" | "devices.managed_inputs" => {
            Some(Work::DatabaseRead)
        }
        method if is_database_query(method) => Some(Work::DatabaseRead),
        _ => None,
    }
}

fn develop_method_available(method: &str) -> bool {
    matches!(method, "system.status" | "system.shutdown"
        | "auth.login" | "auth.logout" | "auth.change_password"
        | "users.list" | "users.add" | "users.delete"
        | "test.config_choices" | "test.restore_config_selection"
        | "config.list" | "config.get" | "config.create" | "config.rename" | "config.update_timing"
        | "config.delete_prepare" | "config.delete" | "config.delete_status"
        | "config.export" | "config.package_picker_ticket" | "config.package_open_import"
        | "config.package_status" | "config.package_apply" | "config.package_release"
        | "config.input_status" | "config.update_input" | "config.update_develop_global"
        | "config.output_status" | "config.update_output"
        | "config.plc_status" | "config.update_plc"
        | "config.ai_status" | "config.update_ai" | "ai.list_toolchains"
        | "config.scan_status" | "config.update_scan"
        | "config.golden_status" | "config.golden_picker_ticket" | "config.golden_open_source"
        | "config.golden_source_preview" | "config.golden_apply" | "config.golden_release_source"
        | "ai.toolchain_status" | "ai.save_toolchain" | "ai.delete_toolchain" | "ai.package_dir_picker_scope"
        | "ai.dataset_eval_picker_scope" | "ai.dataset_eval_scan" | "ai.dataset_eval_scan_status" | "ai.dataset_eval_scan_rows"
        | "ai.dataset_eval_start" | "ai.dataset_eval_status" | "ai.dataset_eval_results" | "ai.dataset_eval_cancel"
        | "ai.dataset_eval_stft_start" | "ai.dataset_eval_stft_status" | "ai.dataset_eval_play_sample"
        | "ai.dataset_eval_stop_playback" | "ai.dataset_eval_playback_status"
        | "ai.dataset_eval_export_errors" | "ai.dataset_eval_export_status" | "ai.dataset_eval_export_error_rows"
        | "ai.dataset_eval_export_csv_file" | "ai.dataset_eval_csv_status"
        | "plc.profiles" | "plc.profile_status" | "plc.save_profile" | "plc.delete_profile"
        | "plc.limit_status" | "plc.sync_limits"
        | "plc.process_status" | "plc.process_settings" | "plc.process_save"
        | "plc.process_set_link" | "plc.process_read_start" | "plc.process_read_status"
        | "plc.torque_config_get" | "plc.torque_config_save"
        | "plc.torque_rules_list" | "plc.torque_rule_save" | "plc.torque_rule_delete"
        | "fault_types.list" | "fault_types.add" | "fault_types.delete" | "config.fault_types" | "config.update_fault_types"
        | "runs.history" | "runs.archive" | "runs.archive_select_ids" | "runs.archive_delete" | "runs.manual_judgment_target" | "runs.judge_manual" | "runs.capture_recovery"
        | "runs.archive_fault_type_options" | "runs.archive_update_fault_type"
        | "runs.archive_ai_picker_scope" | "runs.archive_ai_toolchains" | "runs.archive_ai_start" | "runs.archive_ai_status"
        | "runs.archive_ai_results" | "runs.archive_ai_cancel" | "runs.archive_ai_export_start" | "runs.archive_ai_export_status"
        | "runs.capture_export_recovery" | "runs.historical_dashboard" | "runs.historical_stft"
        | "develop.export_run_audio_ticket" | "develop.export_run_audio"
        | "develop.export_run_data_ticket" | "develop.export_run_data"
        | "develop.import_audio_picker_ticket" | "develop.import_audio_open_source" | "develop.import_audio_save"
        | "develop.import_audio_status" | "develop.import_audio_release"
        | "runs.analyze_import_preview"
        | "test.dashboard_layout" | "test.today_statistics" | "devices.managed_inputs" | "develop.plc_standby"
        | "config.dashboard_layout_status" | "config.update_dashboard_layout"
        | "config.channel_metrics_status" | "config.update_channel_metrics"
        | "config.current_meter_status" | "config.update_current_meter"
        | "develop.capture_start" | "develop.capture_scan" | "develop.capture_stop" | "develop.capture_status" | "develop.live_preview"
        | "develop.analysis_start" | "develop.analysis_stop" | "develop.analysis_status"
        | "develop.playback_start" | "develop.playback_stop" | "develop.playback_status"
        | "develop.factory_arm" | "develop.factory_disarm" | "develop.factory_status" | "develop.factory_reconcile_pending"
        | "develop.factory_protocol_status" | "develop.factory_protocol_draft" | "develop.factory_install_protocol"
        | "develop.factory_update_protocol"
        | "devices.register_managed_input" | "devices.rename_managed_input" | "devices.remove_managed_input" | "devices.save_managed_calibration"
        | "devices.channel_workbench_get" | "devices.channel_workbench_save"
        | "devices.dyblue_endpoints_get" | "devices.dyblue_endpoints_save"
        | "devices.calibration_start" | "devices.calibration_status" | "devices.calibration_cancel" | "devices.calibration_apply"
        | "devices.enumerate" | "devices.enumerate_output" | "devices.native_binding" | "devices.bind_native_input")
}

fn is_database_query(method: &str) -> bool {
    matches!(method, "records.list" | "records.models" | "test.today_statistics" | "config.list"
        | "config.get" | "devices.list" | "ai.list_toolchains")
}

#[cfg(windows)]
fn device_request(backend: &Backend, params: &Value) -> Result<jingchen_backend::cpal_input::HostKind, (&'static str, String)> {
    use jingchen_backend::cpal_input::HostKind;
    match backend.user.as_ref().map(|(_, role)| role.as_str()) {
        None => return Err(("UNAUTHENTICATED", "请先登录".into())),
        Some("操作员") => return Err(("FORBIDDEN", "当前用户没有访问硬件管理的权限".into())),
        _ => {}
    }
    match params.get("host").and_then(Value::as_str) {
        Some("Wasapi" | "WASAPI") => Ok(HostKind::Wasapi),
        Some("Asio" | "ASIO") => Ok(HostKind::Asio),
        Some(host) if host.eq_ignore_ascii_case("dyblue") => Ok(HostKind::Dyblue),
        _ => Err(("INVALID_ARGUMENT", "请选择 WASAPI 或 ASIO".into())),
    }
}

#[cfg(windows)]
fn classic_hostapi(host: jingchen_backend::cpal_input::HostKind) -> Result<&'static str, (&'static str, String)> {
    use jingchen_backend::cpal_input::HostKind;
    match host {
        HostKind::Wasapi => Ok("Windows WASAPI"),
        HostKind::Asio => Ok("ASIO"),
        HostKind::Dyblue => Err(("INVALID_ARGUMENT", "dyblue 仅支持采集硬件管理模式".into())),
    }
}

#[cfg(windows)]
fn device_add_request(backend: &Backend, params: &Value) -> Result<(jingchen_backend::cpal_input::HostKind, String, String, u32, u16), (&'static str, String)> {
    let host = device_request(backend, params)?;
    let id = params.get("device_id").and_then(Value::as_str).filter(|s| !s.trim().is_empty())
        .ok_or(("INVALID_ARGUMENT", "请选择系统输入设备".into()))?;
    let alias = params.get("alias").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
        .ok_or(("INVALID_ARGUMENT", "设备别名不能为空".into()))?;
    let rate = params.get("sample_rate").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).filter(|n| *n > 0)
        .ok_or(("INVALID_ARGUMENT", "采样率无效".into()))?;
    let channels = params.get("channels").and_then(Value::as_u64).and_then(|n| u16::try_from(n).ok()).filter(|n| *n > 0)
        .ok_or(("INVALID_ARGUMENT", "输入通道数无效".into()))?;
    Ok((host,id.to_owned(),alias.to_owned(),rate,channels))
}

fn reap_finished_threads(workers: &mut Vec<thread::JoinHandle<()>>) {
    let mut index = 0;
    while index < workers.len() {
        if workers[index].is_finished() {
            let _ = workers.swap_remove(index).join();
        } else {
            index += 1;
        }
    }
}

#[cfg(windows)]
type SnapshotJob = Box<dyn FnOnce() + Send>;

#[cfg(windows)]
enum PreparedSnapshotEdit {
    Golden(golden_rpc::Pending),
    Package(package_rpc::Pending),
    Input(config_input_rpc::Pending),
    Output(config_output_rpc::Pending),
    Metrics(config_channel_metrics_rpc::Pending),
    ImportAudio(import_audio_rpc::Pending),
    Settings(Value),
}

#[cfg(windows)]
#[derive(Clone, Copy)]
enum SnapshotEditor {
    Golden,
    Package,
    Input,
    DevelopGlobal,
    Output,
    Metrics,
    DashboardLayout,
    DeleteConfig,
    ImportAudio,
    PlcSettings,
    CurrentMeter,
    Scan,
    AiBinding,
    AiRegistry,
}

#[cfg(windows)]
impl SnapshotEditor {
    fn for_method(method: &str) -> Option<Self> {
        match method {
            "config.input_status" | "config.update_input" => Some(Self::Input),
            "config.update_develop_global" => Some(Self::DevelopGlobal),
            "config.output_status" | "config.update_output" => Some(Self::Output),
            "config.channel_metrics_status" | "config.update_channel_metrics" => Some(Self::Metrics),
            "config.dashboard_layout_status" | "config.update_dashboard_layout" => Some(Self::DashboardLayout),
            "config.delete_prepare" | "config.delete" | "config.delete_status" => Some(Self::DeleteConfig),
            "config.current_meter_status" | "config.update_current_meter" => Some(Self::CurrentMeter),
            "config.scan_status" | "config.update_scan" => Some(Self::Scan),
            "config.ai_status" | "config.update_ai" => Some(Self::AiBinding),
            "ai.toolchain_status" | "ai.save_toolchain" | "ai.delete_toolchain"
            | "ai.package_dir_picker_scope" => Some(Self::AiRegistry),
            "plc.profiles" | "plc.profile_status" | "plc.save_profile" | "plc.delete_profile"
            | "config.plc_status" | "config.update_plc" | "config.rename" => Some(Self::PlcSettings),
            method if method.starts_with("config.golden_") => Some(Self::Golden),
            method if method.starts_with("config.package_") => Some(Self::Package),
            method if method.starts_with("test.import_audio_") => Some(Self::ImportAudio),
            _ => None,
        }
    }
}

#[cfg(windows)]
enum ConfigRead {
    Editor(SnapshotEditor),
    ProcessSettings,
    TorqueConfig,
    TorqueRules,
    CheckConfig(i64),
    #[cfg(feature = "production-audio")]
    ProtocolStatus,
}

#[cfg(windows)]
impl ConfigRead {
    fn admit(method: &str, backend: &Backend, params: &Value, develop: bool, legacy_factory_armed: bool)
        -> Option<Result<Self, (&'static str, String)>>
    {
        let read = match method {
            "config.input_status" | "config.output_status" | "config.channel_metrics_status"
            | "config.dashboard_layout_status" | "config.current_meter_status" | "config.scan_status"
            | "config.ai_status" | "ai.toolchain_status" | "config.golden_status"
            | "plc.profiles" | "plc.profile_status" | "config.plc_status" => {
                Self::Editor(SnapshotEditor::for_method(method).expect("snapshot status method"))
            }
            "plc.process_settings" => Self::ProcessSettings,
            "plc.torque_config_get" => Self::TorqueConfig,
            "plc.torque_rules_list" => Self::TorqueRules,
            "test.check_config" => return Some(config_check_request(backend, params).map(Self::CheckConfig)),
            #[cfg(feature = "production-audio")]
            "develop.factory_protocol_status" if develop => Self::ProtocolStatus,
            _ => return None,
        };
        let authorized = match read {
            Self::ProcessSettings => golden_rpc::authorize(backend).and_then(|()| {
                if !develop && legacy_factory_armed {
                    Err(("FACTORY_ARMED", "PLC 正在监听，请先停止监听".into()))
                } else {
                    Ok(())
                }
            }),
            Self::TorqueConfig | Self::TorqueRules => authorize_test_configuration(backend),
            #[cfg(feature = "production-audio")]
            Self::ProtocolStatus => authorize_record_maintenance(backend),
            _ => golden_rpc::authorize(backend),
        };
        Some(authorized.map(|()| read))
    }

    fn run(self, method: &str, params: Value, db_path: &Path, develop: bool, data_dir: &Path,
        resources: &Arc<RuntimeResources>, golden_editor: &golden_rpc::GoldenEditor, session: u64,
    ) -> Result<Value, (&'static str, String)> {
        // These prepare() handlers lease the database themselves. In particular,
        // metrics projection must be able to yield to capture after loading rows.
        let _lease = match self {
            Self::Editor(SnapshotEditor::Input) if !develop => None,
            Self::Editor(SnapshotEditor::Output | SnapshotEditor::Metrics | SnapshotEditor::Golden) => None,
            _ => Some(resources.begin(Work::DatabaseRead)?),
        };
        match self {
            Self::Editor(editor) => match editor {
                SnapshotEditor::Input if develop => {
                    let config_id = positive_config_id(&params["config_id"])?;
                    let connection = database::open_configuration(db_path, true)
                        .map_err(|detail| ("CONFIG_SNAPSHOT_ERROR", detail))?;
                    let bindings = data_dir.join("develop_cpal_bindings.db");
                    serde_json::to_value(develop_config_input::inspect(&connection, config_id, &bindings)?)
                        .map_err(|error| ("CONFIG_SNAPSHOT_ERROR", error.to_string()))
                }
                SnapshotEditor::Input => config_input_rpc::prepare(method, params, db_path, resources)?.finish(db_path, resources),
                SnapshotEditor::Output => config_output_rpc::prepare(method, params, db_path, resources)?.finish(db_path, resources),
                SnapshotEditor::Metrics => config_channel_metrics_rpc::prepare(method, params, db_path, resources)?.finish(db_path, resources),
                SnapshotEditor::Golden => golden_editor.prepare(session, method, params, db_path, resources)?
                    .finish(golden_editor, session, db_path, resources),
                SnapshotEditor::DashboardLayout => config_dashboard_layout::call(method, db_path, &params),
                SnapshotEditor::CurrentMeter => config_current_meter::call(method, db_path, &params),
                SnapshotEditor::Scan if develop => config_scan::call_develop(method, db_path, &params),
                SnapshotEditor::Scan => config_scan::call(method, db_path, &params),
                SnapshotEditor::AiBinding => ai_settings::call(method, db_path, &params),
                SnapshotEditor::AiRegistry => ai_registry::call(method, db_path, &params),
                SnapshotEditor::PlcSettings if method == "config.plc_status" => {
                    if develop { config_plc::call_develop(method, db_path, &params) }
                    else { config_plc::call(method, db_path, &params) }
                }
                SnapshotEditor::PlcSettings if develop => plc_settings::call_develop(method, db_path, &params, Some(data_dir)),
                SnapshotEditor::PlcSettings => plc_settings::call(method, db_path, &params).map(|reply| reply.value),
                _ => unreachable!("snapshot status method"),
            },
            Self::ProcessSettings => process_plc_settings::inspect(db_path).map(|snapshot| snapshot.wire()),
            Self::TorqueConfig => develop_torque::config_get(db_path, &params),
            Self::TorqueRules => develop_torque::rules_list(db_path),
            Self::CheckConfig(config_id) => {
                let db = database::open_config_check(db_path).map_err(|error| ("DATABASE_ERROR", error))?;
                let fingerprint = auth::device_binding_fingerprint().map_err(|error| ("AUTH_DEVICE_ERROR", error))?;
                let plan = test_run_plan::prepare(&db, config_id, &fingerprint).map_err(Into::<(&'static str, String)>::into)?;
                plan.input_config(test_run_plan::DEFAULT_CAPTURE_BUFFER_LIMITS)
                    .map_err(Into::<(&'static str, String)>::into)?;
                Ok(json!(plan.summary()))
            }
            #[cfg(feature = "production-audio")]
            Self::ProtocolStatus => develop_plc_contracts::installed_status(data_dir),
        }
    }
}

#[cfg(windows)]
enum MainEvent {
    Rpc(IncomingRequest),
    Wake,
    Closed,
}

#[derive(Clone, Default)]
pub(crate) struct WakeHandle {
    state: Arc<WakeState>,
}

#[derive(Default)]
struct WakeState {
    #[cfg_attr(not(windows), allow(dead_code))]
    pending: AtomicBool,
    #[cfg(windows)]
    sender: Mutex<Option<mpsc::Sender<MainEvent>>>,
}

impl WakeHandle {
    #[cfg(windows)]
    fn attach(&self, sender: mpsc::Sender<MainEvent>) {
        if let Ok(mut guard) = self.state.sender.lock() {
            *guard = Some(sender);
        }
        if self.state.pending.load(Ordering::Acquire) {
            if let Some(tx) = self.state.sender.lock().ok().and_then(|guard| guard.clone()) {
                let _ = tx.send(MainEvent::Wake);
            }
        }
    }

    #[cfg_attr(not(all(windows, feature = "production-audio")), allow(dead_code))]
    pub(crate) fn wake(&self) {
        if !self.state.pending.swap(true, Ordering::AcqRel) {
            #[cfg(windows)]
            if let Some(tx) = self.state.sender.lock().ok().and_then(|guard| guard.clone()) {
                let _ = tx.send(MainEvent::Wake);
            }
        }
    }

    #[cfg(windows)]
    fn acknowledge(&self) {
        self.state.pending.store(false, Ordering::Release);
    }
}

#[cfg(windows)]
trait JsonReplySink: Clone + Send + 'static {
    fn send_reply(&self, response: &Value);
}

#[cfg(windows)]
impl JsonReplySink for SharedOutput {
    fn send_reply(&self, response: &Value) {
        let _ = send_response(self, response);
    }
}

#[cfg(windows)]
struct PendingDashboardJob<O> {
    id: Value,
    sink: O,
    superseded_message: &'static str,
    run: Box<dyn FnOnce() -> Value + Send>,
}

#[cfg(windows)]
struct LatestDashboardState<O> {
    pending: Option<PendingDashboardJob<O>>,
    closed: bool,
}

#[cfg(windows)]
struct LatestDashboardWorker<O: JsonReplySink> {
    state: Arc<(Mutex<LatestDashboardState<O>>, std::sync::Condvar)>,
    worker: Option<thread::JoinHandle<()>>,
}

#[cfg(windows)]
impl<O: JsonReplySink> Default for LatestDashboardWorker<O> {
    fn default() -> Self {
        Self {
            state: Arc::new((
                Mutex::new(LatestDashboardState { pending: None, closed: false }),
                std::sync::Condvar::new(),
            )),
            worker: None,
        }
    }
}

#[cfg(windows)]
impl<O: JsonReplySink> LatestDashboardWorker<O> {
    fn submit(
        &mut self,
        sink: &O,
        id: Value,
        superseded_message: &'static str,
        run: impl FnOnce() -> Value + Send + 'static,
    ) -> io::Result<()> {
        if self.worker.is_none() {
            let shared = Arc::clone(&self.state);
            self.worker = Some(thread::Builder::new().name("develop-dashboard".into()).spawn(move || {
                let (lock, wake) = &*shared;
                loop {
                    let job = {
                        let Ok(mut guard) = lock.lock() else { break; };
                        loop {
                            if let Some(job) = guard.pending.take() {
                                break Some(job);
                            }
                            if guard.closed {
                                break None;
                            }
                            guard = match wake.wait(guard) {
                                Ok(guard) => guard,
                                Err(_) => return,
                            };
                        }
                    };
                    let Some(job) = job else { break };
                    let response = (job.run)();
                    job.sink.send_reply(&response);
                }
            })?);
        }
        let next = PendingDashboardJob {
            id,
            sink: sink.clone(),
            superseded_message,
            run: Box::new(run),
        };
        let previous = {
            let (lock, wake) = &*self.state;
            let mut guard = lock.lock().map_err(|_| io::Error::other("dashboard worker lock poisoned"))?;
            if guard.closed {
                return Err(io::Error::from(io::ErrorKind::BrokenPipe));
            }
            let previous = guard.pending.replace(next);
            wake.notify_one();
            previous
        };
        if let Some(prev) = previous {
            prev.sink.send_reply(&error_response(
                prev.id,
                "RUN_HISTORY_DASHBOARD_CANCELLED",
                prev.superseded_message,
            ));
        }
        Ok(())
    }

    fn shutdown(&mut self) {
        let pending = {
            let (lock, wake) = &*self.state;
            let Ok(mut guard) = lock.lock() else { return; };
            guard.closed = true;
            wake.notify_all();
            guard.pending.take()
        };
        if let Some(job) = pending {
            job.sink.send_reply(&error_response(
                job.id,
                "RUN_HISTORY_DASHBOARD_CANCELLED",
                job.superseded_message,
            ));
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(windows)]
impl<O: JsonReplySink> Drop for LatestDashboardWorker<O> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(windows)]
struct PoolPermit(Arc<std::sync::atomic::AtomicUsize>);

#[cfg(windows)]
impl Drop for PoolPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(windows)]
const CONFIG_READ_BUSY: &str = "同时进行的后台查询过多，请稍后再试";
#[cfg(windows)]
const QUERY_BUSY: &str = "已有后台查询或判定正在执行";

#[cfg(windows)]
struct SnapshotPool {
    max_workers: usize,
    busy_message: &'static str,
    active: Arc<std::sync::atomic::AtomicUsize>,
    sender: Option<SyncSender<SnapshotJob>>,
    workers: Vec<thread::JoinHandle<()>>,
}

#[cfg(windows)]
impl SnapshotPool {
    fn new(max_workers: usize) -> Self {
        Self::with_busy_message(max_workers, QUERY_BUSY)
    }

    fn with_busy_message(max_workers: usize, busy_message: &'static str) -> Self {
        Self {
            max_workers: max_workers.max(1),
            busy_message,
            active: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            sender: None,
            workers: Vec::new(),
        }
    }

    fn check_available(&self) -> Result<(), (&'static str, String)> {
        if self.active.load(Ordering::Acquire) >= self.max_workers {
            return Err(("BACKEND_BUSY", self.busy_message.into()));
        }
        Ok(())
    }

    fn submit(&mut self, run: impl FnOnce(PoolPermit) + Send + 'static) -> io::Result<()> {
        debug_assert!(self.check_available().is_ok());
        if self.sender.is_none() {
            let (sender, jobs) = mpsc::sync_channel::<SnapshotJob>(self.max_workers);
            let shared_jobs = Arc::new(Mutex::new(jobs));
            let mut workers = Vec::with_capacity(self.max_workers);
            for index in 0..self.max_workers {
                let worker_jobs = Arc::clone(&shared_jobs);
                let worker = thread::Builder::new()
                    .name(format!("snapshot-pool-{index}"))
                    .spawn(move || loop {
                        let job = {
                            let Ok(guard) = worker_jobs.lock() else { break; };
                            guard.recv()
                        };
                        match job {
                            Ok(job) => job(),
                            Err(_) => break,
                        }
                    })?;
                workers.push(worker);
            }
            self.sender = Some(sender);
            self.workers = workers;
        }
        self.active.fetch_add(1, Ordering::AcqRel);
        let permit = PoolPermit(Arc::clone(&self.active));
        #[cfg(test)]
        let run = rpc_dispatch_tests::hold_scheduled_work(run);
        let sender = self.sender.as_ref().expect("snapshot pool started above");
        sender.try_send(Box::new(move || run(permit))).map_err(|error| {
            let kind = match error {
                mpsc::TrySendError::Full(_) => io::ErrorKind::WouldBlock,
                mpsc::TrySendError::Disconnected(_) => io::ErrorKind::BrokenPipe,
            };
            io::Error::from(kind)
        })
    }

    fn shutdown(&mut self) {
        drop(self.sender.take());
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

#[cfg(windows)]
impl Drop for SnapshotPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(windows)]
#[derive(Clone, Copy)]
#[repr(u8)]
enum BusyKind {
    ReadOrJudgment = 1,
    WriteOrExport = 2,
}

#[cfg(windows)]
#[derive(Default)]
struct SnapshotWorkers {
    busy: Arc<AtomicU8>,
    worker: Option<(SyncSender<SnapshotJob>, thread::JoinHandle<()>)>,
}

#[cfg(windows)]
struct SnapshotPermit(Arc<AtomicU8>);

#[cfg(windows)]
impl Drop for SnapshotPermit {
    fn drop(&mut self) {
        self.0.store(0, Ordering::Release);
    }
}

#[cfg(windows)]
impl SnapshotWorkers {
    fn check_available(&self) -> Result<(), (&'static str, String)> {
        let message = match self.busy.load(Ordering::Acquire) {
            0 => return Ok(()),
            kind if kind == BusyKind::WriteOrExport as u8 => "已有后台保存或导出任务正在执行，请稍后再试",
            _ => QUERY_BUSY,
        };
        Err(("BACKEND_BUSY", message.into()))
    }

    fn submit(&mut self, run: impl FnOnce(SnapshotPermit) + Send + 'static) -> io::Result<()> {
        self.submit_with_kind(BusyKind::ReadOrJudgment, run)
    }

    fn submit_with_kind(&mut self, kind: BusyKind, run: impl FnOnce(SnapshotPermit) + Send + 'static) -> io::Result<()> {
        debug_assert!(self.check_available().is_ok());
        // A single worker permits one next job to wait while the previous
        // reply is published, without accumulating response publishers.
        if self.worker.is_none() {
            let (sender, jobs) = mpsc::sync_channel::<SnapshotJob>(1);
            let worker = thread::Builder::new().name("snapshot-query".into()).spawn(move || {
                for job in jobs { job(); }
            })?;
            self.worker = Some((sender, worker));
        }
        self.busy.store(kind as u8, Ordering::Release);
        let permit = SnapshotPermit(Arc::clone(&self.busy));
        #[cfg(test)]
        let run = rpc_dispatch_tests::hold_scheduled_work(run);
        let (sender, _) = self.worker.as_ref().expect("snapshot worker started above");
        sender.try_send(Box::new(move || run(permit))).map_err(|error| {
            let kind = match error {
                mpsc::TrySendError::Full(_) => io::ErrorKind::WouldBlock,
                mpsc::TrySendError::Disconnected(_) => io::ErrorKind::BrokenPipe,
            };
            io::Error::from(kind)
        })
    }

    fn shutdown(&mut self) {
        if let Some((sender, worker)) = self.worker.take() {
            drop(sender);
            let _ = worker.join();
        }
    }
}

#[cfg(windows)]
fn publish_snapshot_result<P>(
    output: &impl JsonReplySink,
    gate: &Mutex<DeviceWriteGate>,
    session: u64,
    permit: P,
    response: Value,
) {
    // Preserve the ordering against logout/shutdown. Release admission before
    // publishing so a reader of this reply can immediately submit another query.
    let session = device_write_guard(gate, session);
    let response = match &session {
        Ok(_) => response,
        Err((code, message)) => error_response(response["id"].clone(), code, message),
    };
    drop(permit);
    output.send_reply(&response);
}

#[cfg(windows)]
struct RpcSlotGate {
    max: usize,
    inflight: Mutex<usize>,
    ready: std::sync::Condvar,
}

#[cfg(windows)]
impl RpcSlotGate {
    fn new(max: usize) -> Self {
        Self { max, inflight: Mutex::new(0), ready: std::sync::Condvar::new() }
    }

    fn acquire(&self) -> bool {
        let Ok(mut guard) = self.inflight.lock() else { return false; };
        while *guard >= self.max {
            let Ok(next) = self.ready.wait(guard) else { return false; };
            guard = next;
        }
        *guard += 1;
        true
    }

    fn release(&self) {
        if let Ok(mut guard) = self.inflight.lock() {
            *guard = guard.saturating_sub(1);
            self.ready.notify_one();
        }
    }
}

#[cfg(windows)]
struct InputChannel {
    receiver: mpsc::Receiver<MainEvent>,
    slots: Arc<RpcSlotGate>,
}

#[cfg(windows)]
impl InputChannel {
    fn recv(&self) -> Result<MainEvent, mpsc::RecvError> {
        let event = self.receiver.recv()?;
        if matches!(event, MainEvent::Rpc(_)) {
            self.slots.release();
        }
        Ok(event)
    }

    fn recv_timeout(&self, timeout: std::time::Duration) -> Result<MainEvent, mpsc::RecvTimeoutError> {
        let event = self.receiver.recv_timeout(timeout)?;
        if matches!(event, MainEvent::Rpc(_)) {
            self.slots.release();
        }
        Ok(event)
    }
}

#[cfg(windows)]
fn request_input(closed: Arc<AtomicBool>) -> io::Result<(InputChannel, WakeHandle)> {
    let (send, receive) = mpsc::channel();
    let slots = Arc::new(RpcSlotGate::new(4));
    let reader_slots = Arc::clone(&slots);
    let wake = WakeHandle::default();
    wake.attach(send.clone());
    thread::Builder::new().name("sidecar-request-input".into()).spawn(move || {
        let stdin = io::stdin();
        let mut input = stdin.lock();
        while let Ok(Some(request)) = read_request(&mut input, MAX_REQUEST_BYTES) {
            if !reader_slots.acquire() {
                break;
            }
            if send.send(MainEvent::Rpc(request)).is_err() {
                reader_slots.release();
                break;
            }
        }
        closed.store(true, Ordering::Release);
        let _ = send.send(MainEvent::Closed);
    })?;
    Ok((InputChannel { receiver: receive, slots }, wake))
}

#[cfg(windows)]
fn conflicts_with_factory(method: &str) -> bool {
    matches!(SnapshotEditor::for_method(method), Some(SnapshotEditor::PlcSettings | SnapshotEditor::CurrentMeter | SnapshotEditor::Metrics | SnapshotEditor::Output | SnapshotEditor::Scan | SnapshotEditor::AiBinding | SnapshotEditor::DashboardLayout | SnapshotEditor::DeleteConfig))
    || matches!(method, "capture.prepare"
        | "records.play" | "test.import_audio_play_clip" | "test.record_review_open" | "test.partial_review_open" | "test.recovered_partial_review_open" | "test.dashboard_layout"
        | "devices.enumerate" | "devices.enumerate_output" | "devices.add" | "devices.bind" | "devices.delete"
        | "devices.set_channel_enabled" | "devices.set_calibration"
        | "devices.calibration_start" | "devices.calibration_apply"
        | "config.update_timing" | "config.update_input"
        | "config.rename" | "config.golden_apply" | "config.package_apply"
        | "config.update_fault_types" | "fault_types.add" | "fault_types.delete"
        | "test.judge_manual" | "config.export" | "records.export" | "records.delete_prepare" | "records.delete"
        | "records.report_start" | "records.report_models" | "records.report_publish")
}

#[cfg(windows)]
const CAPTURE_RELEASE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(150);

#[cfg(windows)]
#[derive(Default)]
struct LimitLayoutCoordination {
    plc_layout_epoch: AtomicU64,
    in_flight_layout_mutations: AtomicUsize,
    in_flight_limit_preps: AtomicUsize,
}

#[cfg(windows)]
struct LayoutMutation(Arc<LimitLayoutCoordination>);

#[cfg(windows)]
impl LayoutMutation {
    fn settle(self, outcome_may_have_changed_layout: bool, notify: impl FnOnce()) {
        if outcome_may_have_changed_layout {
            notify();
        }
        // Notify before releasing admission so the dispatcher drains the
        // invalidation before it can admit another limit job.
    }
}

#[cfg(windows)]
impl Drop for LayoutMutation {
    fn drop(&mut self) {
        self.0.plc_layout_epoch.fetch_add(1, Ordering::AcqRel);
        self.0.in_flight_layout_mutations.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(windows)]
struct LimitPrep(Arc<LimitLayoutCoordination>);

#[cfg(windows)]
impl Drop for LimitPrep {
    fn drop(&mut self) {
        self.0.in_flight_limit_preps.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(windows)]
impl LimitLayoutCoordination {
    fn reserve_mutation(self: &Arc<Self>) -> LayoutMutation {
        self.in_flight_layout_mutations.fetch_add(1, Ordering::AcqRel);
        self.plc_layout_epoch.fetch_add(1, Ordering::AcqRel);
        LayoutMutation(Arc::clone(self))
    }

    fn reserve_prep(self: &Arc<Self>) -> LimitPrep {
        self.in_flight_limit_preps.fetch_add(1, Ordering::AcqRel);
        LimitPrep(Arc::clone(self))
    }

    fn layout_mutating(&self) -> bool {
        self.in_flight_layout_mutations.load(Ordering::Acquire) != 0
    }

    fn prep_epoch(&self) -> Result<u64, (&'static str, String)> {
        if self.layout_mutating() {
            return Err(plc_limit_busy());
        }
        Ok(self.plc_layout_epoch.load(Ordering::Acquire))
    }
}

#[cfg(windows)]
struct LimitDelivery {
    reservation: LimitPrep,
    prep_epoch: Option<u64>,
    prepared: plc_limit_sync::Prepared,
}

#[cfg(windows)]
impl LimitDelivery {
    fn prepare(reservation: LimitPrep, prepare: impl FnOnce() -> plc_limit_sync::Prepared) -> Self {
        let (prep_epoch, prepared) = match reservation.0.prep_epoch() {
            Ok(epoch) => (Some(epoch), prepare()),
            Err(error) => (None, Err(error)),
        };
        Self { reservation, prep_epoch, prepared }
    }

    fn validate(self) -> (LimitPrep, plc_limit_sync::Prepared) {
        let stale = self.prep_epoch.is_some_and(|epoch| self.reservation.0.prep_epoch() != Ok(epoch));
        let prepared = if stale {
            Err(("PLC_LIMIT_CONFIG", "PLC 设置、扭矩或协议声明已变化，请重试限值下发".into()))
        } else {
            self.prepared
        };
        (self.reservation, prepared)
    }
}

#[cfg(windows)]
enum PlcChange {
    Profile(plc_settings::LinkChange),
    AutomaticLimits(i64, LimitDelivery),
    BindingLimits(i64, LimitDelivery),
    RequestedLimits(Arc<plc_limit_sync::Attempt>, LimitDelivery),
    LimitsRevoked(i64),
    LimitLayoutChanged(Option<i64>),
}

#[cfg(windows)]
impl PlcChange {
    fn automatic_limits(method: &str, develop: bool, config_id: i64, delivery: LimitDelivery) -> Self {
        if develop && method == "config.update_plc" {
            Self::BindingLimits(config_id, delivery)
        } else {
            Self::AutomaticLimits(config_id, delivery)
        }
    }
}

#[cfg(windows)]
fn apply_plc_changes(
    links: &mut plc_link::IdleLinks,
    changes: &mpsc::Receiver<(u64, PlcChange)>,
    session_epoch: Option<u64>,
) {
    for (epoch, change) in changes.try_iter() {
        if session_epoch == Some(epoch) {
            match change {
                PlcChange::Profile(plc_settings::LinkChange::Saved(profile)) => links.profile_saved(profile),
                PlcChange::Profile(plc_settings::LinkChange::Removed(id)) => links.profile_removed(id),
                PlcChange::AutomaticLimits(config_id, delivery) => {
                    let (_reservation, prepared) = delivery.validate();
                    links.apply_automatic_limits(config_id, prepared);
                }
                PlcChange::BindingLimits(config_id, delivery) => {
                    let (_reservation, prepared) = delivery.validate();
                    links.apply_binding_limits(config_id, prepared);
                }
                PlcChange::RequestedLimits(attempt, delivery) => {
                    let (_reservation, prepared) = delivery.validate();
                    links.offer_limits(attempt, prepared);
                }
                PlcChange::LimitsRevoked(config_id) => links.limits.unbound(config_id),
                PlcChange::LimitLayoutChanged(Some(plc_id)) => links.limits.cancel_profile(plc_id),
                PlcChange::LimitLayoutChanged(None) => links.limits.cancel_all(),
            }
        }
    }
}

#[cfg(windows)]
fn prepare_plc_limits(
    resources: &Arc<RuntimeResources>, db_path: &std::path::Path, config_id: i64,
    revision: Option<&str>, protocol_dir: &std::path::Path,
) -> plc_limit_sync::Prepared {
    std::panic::catch_unwind(|| plc_limit_sync::prepare(resources, db_path, config_id, revision, Some(protocol_dir)))
        .unwrap_or_else(|_| Err(("PLC_LIMIT_CONFIG", "无法准备 PLC 限值下发".into())))
}

#[cfg(windows)]
fn edits_plc_limits(method: &str) -> bool {
    matches!(method, "config.rename" | "config.update_input" | "config.update_channel_metrics" | "config.update_plc" | "config.update_ai")
}

#[cfg(windows)]
fn plc_limit_config_id(value: &Value) -> Option<i64> {
    positive_config_id(&value["config_id"]).ok()
}

#[cfg(windows)]
fn proposed_plc_connection(profile: &Value) -> Option<plc_profile::ConnectionSettings> {
    plc_profile::ConnectionSettings::parse(
        profile["ip"].as_str()?, profile["rack"].as_i64()?, profile["slot"].as_i64()?,
        profile["db_number"].as_i64()?, profile["poll_interval_ms"].as_i64()?, profile["reconnect_interval_ms"].as_i64()?,
    ).ok()
}

#[cfg(windows)]
fn mutates_plc_layout(method: &str) -> bool {
    matches!(method, "plc.save_profile" | "plc.delete_profile" | "plc.torque_config_save"
        | "config.update_plc" | "config.update_develop_global" | "config.package_apply" | "config.delete"
        | "develop.factory_arm" | "develop.factory_install_protocol" | "develop.factory_update_protocol")
}

#[cfg(windows)]
fn plc_limit_busy() -> (&'static str, String) {
    ("PLC_LIMIT_BUSY", "相关工位正在下发限值，请等本次下发结束后再修改".into())
}

// Torque saves carry the canonical ID from admission through commit and invalidation.
#[cfg(windows)]
fn check_plc_limit_edit(coordination: &LimitLayoutCoordination, links: &plc_link::IdleLinks, method: &str, params: &Value)
    -> Result<Option<i64>, (&'static str, String)>
{
    let torque_plc_id = (method == "plc.torque_config_save")
        .then(|| develop_torque::config_save_plc_id(params)).transpose()?;
    if mutates_plc_layout(method) {
        let busy = match method {
            "plc.torque_config_save" => links.limit_profile_busy(torque_plc_id, None),
            "plc.save_profile" | "plc.delete_profile" => {
                let id = plc_settings::id(&params["plc_id"]).ok();
                let proposed = proposed_plc_connection(&params["profile"]);
                links.limit_profile_busy(id, proposed.as_ref())
            }
            _ => links.any_limit_busy(),
        };
        if busy || coordination.layout_mutating()
            || coordination.in_flight_limit_preps.load(Ordering::Acquire) != 0
        {
            return Err(plc_limit_busy());
        }
    } else if edits_plc_limits(method) && (coordination.layout_mutating()
        || plc_limit_config_id(params).is_some_and(|id| links.limit_config_busy(id)))
    {
        return Err(plc_limit_busy());
    }
    Ok(torque_plc_id)
}

#[cfg(all(windows, test))]
#[test]
fn plc_pending_limit_blocks_protocol_replacement_and_unselected_torque_edit() {
    let mut links = plc_link::IdleLinks::new_develop_controlled(Arc::default());
    let coordination = Arc::new(LimitLayoutCoordination::default());
    let prep = coordination.reserve_prep();
    let (attempt, _) = links.limits.manual(1, "pending").unwrap();
    let params = json!({"plc_id":"2"});
    for method in ["plc.torque_config_save", "develop.factory_update_protocol", "develop.factory_arm"] {
        assert_eq!(check_plc_limit_edit(&coordination, &links, method, &params).unwrap_err().0, "PLC_LIMIT_BUSY");
    }
    attempt.finish("published", "");
    assert!(check_plc_limit_edit(&coordination, &links, "plc.torque_config_save", &params).is_err());
    assert_eq!(check_plc_limit_edit(&coordination, &links, "develop.factory_arm", &params).unwrap_err().0, "PLC_LIMIT_BUSY");
    drop(prep);
    assert!(check_plc_limit_edit(&coordination, &links, "plc.torque_config_save", &params).is_ok());

    let (queued, _) = links.limits.manual(1, "queued").unwrap();
    assert_eq!(check_plc_limit_edit(&coordination, &links, "develop.factory_arm", &params).unwrap_err().0, "PLC_LIMIT_BUSY");
    queued.finish("published", "");
    assert!(check_plc_limit_edit(&coordination, &links, "develop.factory_arm", &params).is_ok());
}

#[cfg(all(windows, test))]
#[test]
fn plc_protocol_first_blocks_preparation_and_stale_deliveries_never_enqueue() {
    let coordination = Arc::new(LimitLayoutCoordination::default());
    let mut links = plc_link::IdleLinks::new_develop_controlled(Arc::default());
    let (send, receive) = mpsc::channel();
    let params = json!({"config_id":"1"});
    let protocol_write = coordination.reserve_mutation();
    assert_eq!(coordination.prep_epoch().unwrap_err(), plc_limit_busy());
    assert_eq!(check_plc_limit_edit(&coordination, &links, "config.update_plc", &params).unwrap_err(), plc_limit_busy());
    assert_eq!(check_plc_limit_edit(&coordination, &links, "config.rename", &params).unwrap_err(), plc_limit_busy());
    let blocked = LimitDelivery::prepare(coordination.reserve_prep(), || panic!("opened SQLite during protocol mutation"));
    let (_, prepared) = blocked.validate();
    assert!(matches!(prepared, Err(("PLC_LIMIT_BUSY", _))));
    protocol_write.settle(true, || {});

    // Epoch validation also defends delivery if a mutation crossed a
    // preparation window, including a write with an uncertain outcome.
    for automatic in [false, true] {
        let delivery = LimitDelivery::prepare(coordination.reserve_prep(), || Ok(None));
        let change = if automatic {
            PlcChange::AutomaticLimits(1, delivery)
        } else {
            let (attempt, _) = links.limits.manual(1, "stale").unwrap();
            PlcChange::RequestedLimits(attempt, delivery)
        };
        let write = coordination.reserve_mutation();
        if automatic {
            write.settle(true, || {});
            send.send((4, change)).unwrap();
            apply_plc_changes(&mut links, &receive, Some(4));
        } else {
            send.send((4, change)).unwrap();
            apply_plc_changes(&mut links, &receive, Some(4));
            write.settle(true, || {});
        }
        let status = links.limits.status(1, None);
        assert_eq!(status["job"]["phase"], "failed");
        assert_eq!(status["job"]["detail"], "PLC 设置、扭矩或协议声明已变化，请重试限值下发");
        assert!(!links.any_limit_busy());
    }
}

#[cfg(windows)]
fn default_develop_data_dir() -> PathBuf {
    database::configured_base_directory().join("data")
}

#[cfg(windows)]
struct WindowsRpcContext {
    input: InputChannel,
    wake_handle: WakeHandle,
    input_closed: Arc<AtomicBool>,
    develop_data_dir: PathBuf,
    device_write_gate: Arc<Mutex<DeviceWriteGate>>,
    read_epoch: Arc<ReadSessionEpoch>,
    limit_layout: Arc<LimitLayoutCoordination>,
    #[cfg(feature = "production-audio")]
    live_monitor: Option<Arc<develop_live_monitor::DevelopLiveMonitor>>,
}

#[cfg(windows)]
impl WindowsRpcContext {
    fn new(input: InputChannel, wake_handle: WakeHandle, input_closed: Arc<AtomicBool>, develop_data_dir: PathBuf)
        -> Result<Self, String>
    {
        let gate = DeviceWriteGate::new()?;
        Ok(Self {
            input, wake_handle, input_closed, develop_data_dir,
            read_epoch: Arc::clone(&gate.read_epoch),
            device_write_gate: Arc::new(Mutex::new(gate)),
            limit_layout: Arc::default(),
            #[cfg(feature = "production-audio")]
            live_monitor: None,
        })
    }
}

fn main() {
    #[cfg(windows)]
    jingchen_backend::offline_dsp::enter_child_mode_if_requested();
    let backend = Backend::new(database::configured_path());
    let output = shared_output(io::stdout());
    let resources = Arc::new(RuntimeResources::default());
    #[cfg(windows)]
    if let Err(error) = jingchen_backend::offline_dsp::connect_capture_activity(resources.capture_activity()) {
        eprintln!("{error}");
        return;
    }
    #[cfg(windows)]
    let windows = {
        let closed = Arc::new(AtomicBool::new(false));
        let (input, wake) = match request_input(Arc::clone(&closed)) {
            Ok(input) => input,
            Err(error) => { eprintln!("无法启动请求读取线程：{error}"); return; }
        };
        match WindowsRpcContext::new(input, wake, closed, default_develop_data_dir()) {
            Ok(context) => context,
            Err(error) => { eprintln!("{error}"); return; }
        }
    };
    serve(backend, output, resources, #[cfg(windows)] windows);
}

#[cfg(windows)]
fn initialize_develop_runtime(
    db_path: &Path,
    data_dir: &Path,
    run_db: &Path,
    resources: &Arc<RuntimeResources>,
    initialized: &mut bool,
) {
    if *initialized {
        return;
    }
    let bootstrap = develop_capture_store::ensure_initialized(run_db);
    let replay = resources.begin(Work::DatabaseRead).and_then(|_lease| {
        develop_channel_workbench::replay_on_startup(db_path, data_dir)
    });
    *initialized = bootstrap.is_ok() && replay.is_ok();
    for (code, message) in [bootstrap, replay].into_iter().filter_map(Result::err) {
        eprintln!("{code}: {message}");
    }
}

fn serve(
    mut backend: Backend,
    output: SharedOutput,
    resources: Arc<RuntimeResources>,
    #[cfg(windows)] windows: WindowsRpcContext,
) {
    let mut develop_configuration = detect_develop_configuration(&backend.db_path).unwrap_or(false);
    #[cfg(windows)]
    let mut develop_initialized = false;
    #[cfg(windows)]
    let WindowsRpcContext { input, wake_handle, input_closed, develop_data_dir, device_write_gate, read_epoch, limit_layout,
        #[cfg(feature = "production-audio")] live_monitor,
    } = windows;
    #[cfg(windows)]
    let develop_run_db = develop_data_dir.join("run_v2.db");
    #[cfg(windows)]
    if develop_configuration {
        initialize_develop_runtime(&backend.db_path, &develop_data_dir, &develop_run_db, &resources, &mut develop_initialized);
    }
    let mut workers: Vec<(thread::JoinHandle<()>, Arc<ExportControl>)> = Vec::new();
    #[cfg(windows)]
    let mut device_workers: Vec<thread::JoinHandle<()>> = Vec::new();
    #[cfg(windows)]
    let mut deletion = record_deletion_rpc::RecordDeletion::default();
    #[cfg(windows)]
    let mut reports = historical_report::HistoricalReports::default();
    // Auth changes are dispatched here. Status polling must stay responsive
    // while a deletion worker holds the write gate for its current item.
    #[cfg(windows)]
    let mut session_epoch = None;
    #[cfg(windows)]
    let mut playback = playback_rpc::PlaybackJobs::default();
    #[cfg(windows)]
    let mut dataset_eval = ai_dataset_eval_rpc::AiDatasetEvalManager::default();
    #[cfg(windows)]
    let mut archive_ai = develop_archive_ai_rpc::ArchiveAiManager::default();
    #[cfg(windows)]
    let mut recording = capture_rpc::RecordingController::default();
    #[cfg(windows)]
    let mut calibration = mic_calibration_rpc::CalibrationJobs::default();
    #[cfg(windows)]
    let mut factory = factory_rpc::FactoryController::default();
    #[cfg(windows)]
    let mut plc_links = plc_link::IdleLinks::new(Arc::clone(&resources));
    #[cfg(windows)]
    let mut develop_standby = develop_plc_standby::Standby::new(Arc::clone(&resources));
    #[cfg(windows)]
    let develop_plc_configuration_changed = Arc::new(AtomicBool::new(false));
    #[cfg(all(windows, feature = "production-audio"))]
    let mut develop_recording = match live_monitor {
        Some(monitor) => develop_capture_rpc::ManualRecorder::with_monitor(resources.resident_sources(), develop_data_dir.clone(), monitor),
        None => develop_capture_rpc::ManualRecorder::new(resources.resident_sources(), develop_data_dir.clone()),
    };
    #[cfg(all(windows, feature = "production-audio"))]
    let mut develop_analysis = develop_analysis_rpc::AnalysisJobs::default();
    #[cfg(all(windows, feature = "production-audio"))]
    let mut develop_initial_analysis = develop_analysis_rpc::InitialAnalysisDispatch::default();
    #[cfg(all(windows, feature = "production-audio"))]
    let mut develop_factory = develop_factory_runtime::FactoryRuntime::default();
    #[cfg(all(windows, feature = "production-audio"))]
    let develop_import = develop_import_rpc::ImportSession::default();
    #[cfg(all(windows, feature = "production-audio"))]
    let develop_import_committed = Arc::new(AtomicBool::new(false));
    #[cfg(windows)]
    let mut process_plc = process_plc::ProcessStation::default();
    #[cfg(windows)]
    let (send_plc_change, receive_plc_change) = mpsc::channel();
    #[cfg(windows)]
    let mut snapshot_workers = SnapshotWorkers::default();
    #[cfg(windows)]
    let mut config_read_pool = SnapshotPool::with_busy_message(4, CONFIG_READ_BUSY);
    #[cfg(windows)]
    let mut partial_status_workers = SnapshotWorkers::default();
    #[cfg(windows)]
    let mut recovery_readers = SnapshotWorkers::default();
    #[cfg(windows)]
    let mut develop_dashboards = LatestDashboardWorker::<SharedOutput>::default();
    #[cfg(all(windows, feature = "production-audio"))]
    let mut historical_stft = develop_historical_stft::Worker::default();
    #[cfg(windows)]
    let mut develop_history_readers = SnapshotPool::new(3);
    #[cfg(windows)]
    let mut develop_judgment_workers = SnapshotWorkers::default();
    #[cfg(windows)]
    let mut develop_recovery_files = SnapshotWorkers::default();
    #[cfg(windows)]
    let mut develop_statistics = SnapshotWorkers::default();
    #[cfg(windows)]
    let dashboard_request = Arc::new(std::sync::atomic::AtomicU64::new(0));
    #[cfg(windows)]
    let mut layout_readers = SnapshotWorkers::default();
    #[cfg(windows)]
    let golden_editor = Arc::new(golden_rpc::GoldenEditor::default());
    #[cfg(windows)]
    let package_editor = Arc::new(package_rpc::PackageEditor::default());
    #[cfg(windows)]
    let import_audio_editor = Arc::new(import_audio_rpc::ImportAudioEditor::default());
    #[cfg(windows)]
    let config_deletion = Arc::new(config_deletion::ConfigDeletion::default());
    #[cfg(not(windows))]
    let stdin = io::stdin();
    #[cfg(not(windows))]
    let mut input = stdin.lock();
    #[cfg(all(windows, feature = "production-audio"))]
    {
        develop_recording.set_wake_handle(wake_handle.clone());
        develop_analysis.set_wake_handle(wake_handle.clone());
        develop_initial_analysis.set_wake_handle(wake_handle.clone());
    }
    let mut last_database_status: Option<Value> = None;
    loop {
        #[cfg(windows)]
        let snapshot_busy = snapshot_workers.check_available().is_err();
        #[cfg(windows)]
        {
            let limit_links = if develop_configuration { develop_standby.links_mut() } else { &mut plc_links };
            apply_plc_changes(limit_links, &receive_plc_change, session_epoch);
        }
        #[cfg(windows)]
        {
            // The worker signals catalog invalidation before sending binding
            // limits. Consume it after draining changes and before advancing them.
            if develop_plc_configuration_changed.swap(false, Ordering::AcqRel) && session_epoch.is_some() {
                develop_standby.invalidate_catalog();
            }
            if !factory.armed() {
                plc_links.resume();
            }
            plc_links.reap();
            develop_standby.maintain();
            process_plc.maintain();
        }
        #[cfg(all(windows, feature = "production-audio"))]
        let develop_arming = develop_factory.in_use();
        #[cfg(all(windows, not(feature = "production-audio")))]
        let develop_arming = false;
        #[cfg(all(windows, feature = "production-audio"))]
        if develop_import_committed.swap(false, Ordering::AcqRel)
            || develop_recording.take_saved_notification()
        {
            if let Some(session) = session_epoch { develop_initial_analysis.schedule_lookup(session); }
        }
        #[cfg(all(windows, feature = "production-audio"))]
        let develop_recording_active = develop_recording.has_active_workers();
        #[cfg(all(windows, not(feature = "production-audio")))]
        let develop_recording_active = false;
        #[cfg(all(windows, feature = "production-audio"))]
        let develop_initial_pending = if !develop_arming && !factory.armed() && !input_closed.load(Ordering::Acquire) {
            let paths = develop_analysis_rpc::AnalysisInputPaths { configuration: &backend.db_path, runs: &develop_run_db };
            develop_initial_analysis.advance(&mut develop_analysis, paths, &device_write_gate, &resources);
            develop_initial_analysis.pending()
        } else { false };
        #[cfg(all(windows, not(feature = "production-audio")))]
        let develop_initial_pending = false;
        #[cfg(windows)]
        let event = if factory.armed() || develop_arming {
            if input_closed.load(Ordering::Acquire) { break; }
            if factory.armed() && factory.advance(&mut recording, &resources) {
                import_audio_editor.cancel_active();
            }
            #[cfg(all(windows, feature = "production-audio"))]
            if develop_arming {
                let paths = develop_analysis_rpc::AnalysisInputPaths { configuration: &backend.db_path, runs: &develop_run_db };
                develop_factory.advance(session_epoch, &mut develop_standby, &mut develop_recording,
                    &mut develop_analysis, paths, &resources, &device_write_gate);
                develop_initial_analysis.advance(&mut develop_analysis, paths, &device_write_gate, &resources);
            }
            match input.recv_timeout(factory_rpc::TICK) {
                Ok(event) => event,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else if snapshot_busy || develop_initial_pending || develop_recording_active || plc_links.needs_maintenance() || develop_standby.links().needs_maintenance() || process_plc.needs_maintenance() {
            // Observe successful profile edits and retiring sockets even when
            // the renderer has no pending requests.
            match input.recv_timeout(std::time::Duration::from_millis(100)) {
                Ok(event) => event,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match input.recv() {
                Ok(event) => event,
                Err(_) => break,
            }
        };
        #[cfg(windows)]
        let request = match event {
            MainEvent::Rpc(request) => request,
            MainEvent::Wake => {
                wake_handle.acknowledge();
                #[cfg(all(windows, feature = "production-audio"))]
                develop_analysis.reap();
                continue;
            }
            MainEvent::Closed => break,
        };
        #[cfg(not(windows))]
        let request = match read_request(&mut input, MAX_REQUEST_BYTES) {
            Ok(Some(request)) => request,
            Ok(None) | Err(_) => break,
        };
        let mut index = 0;
        while index < workers.len() {
            if workers[index].0.is_finished() {
                let _ = workers.swap_remove(index).0.join();
            } else {
                index += 1;
            }
        }
        #[cfg(windows)]
        reap_finished_threads(&mut device_workers);
        let request = match request {
            IncomingRequest::Valid(value) => value,
            IncomingRequest::Invalid => { if send_response(&output, &error_response(Value::Null, "INVALID_REQUEST", "请求不是有效的 JSON 或超过长度限制")).is_err() { break; } continue; }
        };
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let method = request.get("method").and_then(Value::as_str).unwrap_or("");
        let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
        #[cfg(windows)]
        if params["host"].as_str().is_some_and(|s| s.eq_ignore_ascii_case("dyblue")) {
            let reason = match method {
                "devices.enumerate_output" => Some("输出设备仅支持 WASAPI 或 ASIO"),
                "devices.add" | "devices.bind" => Some("dyblue 仅支持采集硬件管理模式"),
                "devices.list" if params["binding_catalog"].as_bool() == Some(true) => Some("dyblue 仅支持采集硬件管理模式"),
                "devices.enumerate" if !develop_configuration => Some("dyblue 仅支持采集硬件管理模式"),
                _ => None,
            };
            if let Some(reason) = reason {
                let error = device_request(&backend, &params).err()
                    .unwrap_or(("INVALID_ARGUMENT", reason.into()));
                if send_response(&output, &error_response(id, error.0, error.1)).is_err() { break; }
                continue;
            }
        }
        if develop_configuration && !develop_method_available(method) {
            if send_response(&output, &error_response(id, "FEATURE_UNAVAILABLE",
                "此操作尚未适配 develop 的运行或配置协议。")).is_err() { break; }
            continue;
        }
        #[cfg(windows)]
        if method.starts_with("ai.dataset_eval_") {
            let result = (|| {
                ai_dataset_eval_rpc::authorize(backend.user.as_ref().map(|(_, role)| role.as_str()))?;
                let epoch = session_epoch.ok_or(("UNAUTHENTICATED", "请先登录".into()))?;
                let capture_busy = resources.capture_active() || resources.is_develop_armed() || develop_arming || factory.armed();
                match method {
                    "ai.dataset_eval_play_sample" if capture_busy => Err(("CAPTURE_BUSY", "当前正在录音或工位已布防".into())),
                    "ai.dataset_eval_play_sample" | "ai.dataset_eval_stop_playback" | "ai.dataset_eval_playback_status" => {
                        let sample = if method == "ai.dataset_eval_play_sample" { Some(dataset_eval.playback(&params)?) } else { None };
                        playback.call_dataset_sample(method, epoch, &params, sample, &resources, &output)
                    }
                    _ => dataset_eval.call(method, &params, &backend.db_path, epoch, capture_busy),
                }
            })();
            let response = match result {
                Ok(value) => json!({"id":id,"result":value}),
                Err((code, message)) => error_response(id, code, message),
            };
            if send_response(&output, &response).is_err() { break; }
            continue;
        }
        #[cfg(windows)]
        if develop_configuration && method.starts_with("runs.archive_ai_") {
            let auth = backend.user.as_ref().map(|(_, role)| role.as_str()).zip(session_epoch);
            let capture_busy = resources.capture_active() || resources.is_develop_armed() || develop_arming || factory.armed();
            let response = match archive_ai.call(method, &params, &backend.db_path, &develop_run_db, auth, capture_busy) {
                Ok(value) => json!({"id":id,"result":value}),
                Err((code, message)) => error_response(id, code, message),
            };
            if send_response(&output, &response).is_err() { break; }
            continue;
        }
        #[cfg(windows)]
        if matches!(method, "auth.login" | "auth.logout" | "system.shutdown") {
            let timeout = std::time::Duration::from_secs(2);
            let playback_done = playback.release_dataset_for_auth(std::time::Duration::ZERO);
            let workers_done = dataset_eval.try_shutdown(timeout);
            let archive_done = archive_ai.try_shutdown(timeout);
            let playback_done = playback_done || playback.release_dataset_for_auth(timeout);
            let pending = if !workers_done {
                Some(("DATASET_EVAL_SHUTDOWN_PENDING", "测试集评估仍在清理，请稍后重试"))
            } else if !archive_done {
                Some(("ARCHIVE_AI_SHUTDOWN_PENDING", "批量 AI 推理仍在清理，请稍后重试"))
            } else if !playback_done {
                Some(("PLAYBACK_SHUTDOWN_PENDING", "测试集播放设备仍在释放，请稍后重试"))
            } else { None };
            if let Some((code, message)) = pending {
                if send_response(&output, &error_response(id, code, message)).is_err() { break; }
                continue;
            }
        }
        #[cfg(all(windows, feature = "production-audio"))]
        if develop_configuration && matches!(method, "develop.import_audio_picker_ticket" | "develop.import_audio_open_source"
            | "develop.import_audio_save" | "develop.import_audio_status" | "develop.import_audio_release") {
            let release = method == "develop.import_audio_release";
            let track_capture = method != "develop.import_audio_status";
            let picker = matches!(method, "develop.import_audio_picker_ticket" | "develop.import_audio_open_source");
            let capture_generation = resources.capture_generation();
            let admitted = (|| {
                authorize_test_configuration(&backend)?;
                let (session, ticket) = config_picker_ticket(&device_write_gate)?;
                if !release && track_capture && capture_generation & 1 != 0 {
                    return Err(("CAPTURE_BUSY", "当前正在录音，请等待录音结束后再导入音频".into()));
                }
                let selection = if picker {
                    let id = positive_config_id(&params["config_id"])?;
                    let generation = match params.get("config_generation") {
                        Some(Value::Null) => None,
                        Some(Value::String(value)) if jingchen_backend::config_id_history::is_generation(value) => Some(value.clone()),
                        _ => return Err(("INVALID_ARGUMENT", "请重新选择导入配置".into())),
                    };
                    Some((id, generation))
                } else { None };
                Ok((session, ticket, selection))
            })();
            let (session, mut ticket, selection) = match admitted {
                Ok(value) => value,
                Err((code, detail)) => {
                    if send_response(&output, &error_response(id, code, detail)).is_err() { break; }
                    continue;
                }
            };
            if release {
                let response = match develop_import.release(session, &params) {
                    Ok(value) => json!({"id":id,"result":value}),
                    Err((code, detail)) => error_response(id, code, detail),
                };
                if send_response(&output, &response).is_err() { break; }
                continue;
            }
            if let Some((config_id, generation)) = &selection {
                ticket.push_str(&format!(":develop-import:{config_id}:{}", generation.as_deref().unwrap_or("legacy")));
            }
            if method == "develop.import_audio_picker_ticket" {
                if send_response(&output, &json!({"id":id,"result":{"ticket":ticket}})).is_err() { break; }
                continue;
            }
            let picked = if let Some((config_id, generation)) = selection {
                let path = params["source_path"].as_str().map(PathBuf::from).filter(|path| path.is_absolute());
                match path {
                    Some(path) if params["ticket"].as_str() == Some(ticket.as_str()) => Some((config_id, generation, path)),
                    _ => {
                        if send_response(&output, &error_response(id, "IMPORT_SOURCE_SELECTION", "请通过当前会话重新选择 WAV 文件")).is_err() { break; }
                        continue;
                    }
                }
            } else { None };
            if let Err((code, detail)) = snapshot_workers.check_available() {
                if send_response(&output, &error_response(id, code, detail)).is_err() { break; }
                continue;
            }
            let config_db = backend.db_path.clone();
            let run_db = develop_run_db.clone();
            let editor = develop_import.clone();
            let session_gate = Arc::clone(&device_write_gate);
            let worker_resources = Arc::clone(&resources);
            let worker_input = Arc::clone(&input_closed);
            let worker_output = Arc::clone(&output);
            let worker_id = id.clone();
            let saving = method == "develop.import_audio_save";
            let committed = Arc::clone(&develop_import_committed);
            let import_wake = wake_handle.clone();
            let work = move |permit| {
                let _background = runtime_resources::BackgroundIo::enter();
                let canceled = || {
                    worker_input.load(Ordering::Acquire)
                        || (track_capture && worker_resources.capture_generation() != capture_generation)
                        || read_session_revoked(&session_gate, session)
                };
                let result = std::panic::catch_unwind(|| {
                    if let Some((config_id, generation, source_path)) = picked {
                        editor.open(&config_db, &run_db, config_id, generation.as_deref(), &source_path, session, &canceled)
                            .map(|value| (value, None))
                    } else if saving {
                        editor.save(&run_db, session, &params, &canceled, || {
                            let storage = worker_resources.begin(Work::AnalysisCommit)?;
                            let authorization = device_write_guard(&session_gate, session)?;
                            Ok((storage, authorization))
                        }).map(|(value, authorization)| (value, Some(authorization)))
                    } else {
                        editor.status(&run_db, session, &params, &canceled).map(|value| (value, None))
                    }
                });
                let response = match result {
                    Ok(Ok((value, Some((storage, _authorization))))) => {
                        drop(storage);
                        committed.store(true, Ordering::Release);
                        import_wake.wake();
                        drop(permit);
                        let _ = send_response(&worker_output, &json!({"id":worker_id,"result":value}));
                        return;
                    }
                    Ok(Ok((value, None))) => {
                        if value["phase"] == "registered" {
                            committed.store(true, Ordering::Release);
                            import_wake.wake();
                        }
                        json!({"id":worker_id,"result":value})
                    }
                    Ok(Err((code, detail))) => error_response(worker_id, code, detail),
                    Err(_) if saving => error_response(worker_id, "IMPORT_COMMIT_UNCERTAIN", "导入工作线程异常退出，请核对原运行登记"),
                    Err(_) => error_response(worker_id, "IMPORT_ERROR", "无法核对离线音频"),
                };
                publish_snapshot_result(&worker_output, &session_gate, session, permit, response);
            };
            let worker = if saving { snapshot_workers.submit_with_kind(BusyKind::WriteOrExport, work) }
                else { snapshot_workers.submit(work) };
            if let Err(error) = worker {
                if send_response(&output, &error_response(id, "IMPORT_ERROR", error.to_string())).is_err() { break; }
            }
            continue;
        }
        #[cfg(windows)]
        if develop_configuration && matches!(method, "develop.export_run_audio_ticket" | "develop.export_run_audio") {
            let grant_only = method == "develop.export_run_audio_ticket";
            let capture_generation = resources.capture_generation();
            let admitted = (|| {
                authorize_test_configuration(&backend)?;
                if capture_generation & 1 == 1 || resources.capture_active() {
                    return Err(("CAPTURE_BUSY", "请在录音保存后导出录音".into()));
                }
                let run_identifier = |value: &Value| value.as_str().filter(|id| develop_run_judgment::develop_run_id(id))
                    .map(str::to_owned).ok_or(("INVALID_ARGUMENT", "请选择可核对的运行及音频".into()));
                let audio_identifier = |value: &Value| value.as_str().filter(|id| develop_run_judgment::develop_uuid(id))
                    .map(str::to_owned).ok_or(("INVALID_ARGUMENT", "请选择可核对的运行及音频".into()));
                let batch = params.get("selections").is_some();
                let selections: Vec<develop_run_audio_export::RunAudioExportSelection> = if batch {
                    if params.get("run_id").is_some() || params.get("audio_id").is_some() {
                        return Err(("INVALID_ARGUMENT", "请选择一种录音导出范围".into()));
                    }
                    let rows = params["selections"].as_array()
                        .filter(|rows| (1..=develop_run_audio_export::MAX_BATCH_RECORDS).contains(&rows.len()))
                        .ok_or(("INVALID_ARGUMENT", "请选择 1 至 100 条已登记录音".into()))?;
                    serde_json::from_value(Value::Array(rows.clone()))
                        .map_err(|_| ("INVALID_ARGUMENT", "批量导出的运行与音频编号无效".into()))?
                } else {
                    vec![develop_run_audio_export::RunAudioExportSelection {
                        run_id: run_identifier(&params["run_id"])?, audio_id: audio_identifier(&params["audio_id"])?,
                    }]
                };
                if batch { develop_run_audio_export::validate_selection(&selections)?; }
                let (session, ticket) = config_picker_ticket(&device_write_gate)?;
                if !grant_only {
                    develop_recovery_files.check_available()?;
                    if params["ticket"].as_str() != Some(ticket.as_str()) {
                        return Err(("AUTH_SESSION_CHANGED", "保存会话已变化，请重新选择路径".into()));
                    }
                }
                Ok((selections, batch, session, ticket))
            })();
            let (selections, batch, session, ticket) = match admitted {
                Ok(value) => value,
                Err((code, detail)) => {
                    if send_response(&output, &error_response(id, code, detail)).is_err() { break; }
                    continue;
                }
            };
            if grant_only {
                if send_response(&output, &json!({"id":id,"result":{"ticket":ticket}})).is_err() { break; }
                continue;
            }
            let Some(target) = params["target_zip"].as_str().map(PathBuf::from) else {
                if send_response(&output, &error_response(id, "INVALID_ARGUMENT", "请选择 ZIP 保存路径")).is_err() { break; }
                continue;
            };
            let db_path = develop_run_db.clone();
            let session_gate = Arc::clone(&device_write_gate);
            let worker_output = Arc::clone(&output);
            let worker_resources = Arc::clone(&resources);
            let worker_input = Arc::clone(&input_closed);
            let worker_id = id.clone();
            let worker = develop_recovery_files.submit_with_kind(BusyKind::WriteOrExport, move |permit| {
                let _background = runtime_resources::BackgroundIo::enter();
                let changed = Arc::clone(&worker_resources);
                let current_session = Arc::clone(&session_gate);
                let canceled = move || {
                    worker_input.load(Ordering::Acquire)
                        || changed.capture_generation() != capture_generation
                        || read_session_revoked(&current_session, session)
                };
                let result = std::panic::catch_unwind(|| {
                    let authorize = || {
                        let authorization = device_write_guard(&session_gate, session)?;
                        if worker_resources.capture_generation() != capture_generation {
                            return Err(("CAPTURE_BUSY", "新录音已接管，录音导出已取消".into()));
                        }
                        let revisions = selections.iter().map(|selection| worker_resources.protect_run_result(&selection.run_id))
                            .collect::<Result<Vec<_>, _>>()?;
                        Ok((authorization, revisions))
                    };
                    if batch {
                        develop_run_audio_export::export_batch_authorized(&db_path, &selections, &target, canceled, authorize)
                            .map(|(value, guard)| (json!(value), guard))
                    } else {
                        let first = &selections[0];
                        develop_run_audio_export::export_authorized(&db_path, &first.run_id, &first.audio_id, &target, canceled, authorize)
                            .map(|(value, guard)| (json!(value), guard))
                    }
                });
                let response = match result {
                    Ok(Ok((value, _authorization))) => {
                        drop(permit);
                        let _ = send_response(&worker_output, &json!({"id":worker_id,"result":value}));
                        return;
                    }
                    Ok(Err((code, detail))) => error_response(worker_id, code, detail),
                    Err(_) => error_response(worker_id, "RUN_AUDIO_EXPORT_UNCERTAIN", "录音 ZIP 导出异常结束，请核对所选路径"),
                };
                publish_snapshot_result(&worker_output, &session_gate, session, permit, response);
            });
            if let Err(error) = worker {
                if send_response(&output, &error_response(id, "RUN_AUDIO_EXPORT_ERROR", error.to_string())).is_err() { break; }
            }
            continue;
        }
        #[cfg(windows)]
        if develop_configuration && matches!(method, "develop.export_run_data_ticket" | "develop.export_run_data") {
            let grant_only = method == "develop.export_run_data_ticket";
            let capture_generation = resources.capture_generation();
            let admitted = (|| {
                authorize_test_configuration(&backend)?;
                if capture_generation & 1 == 1 || resources.capture_active() {
                    return Err(("CAPTURE_BUSY", "请在录音保存后导出数据".into()));
                }
                let run_ids: Vec<String> = serde_json::from_value(params["run_ids"].clone())
                    .map_err(|_| ("INVALID_ARGUMENT", "请选择要导出的运行记录".into()))?;
                develop_run_data_export::validate_run_ids(&run_ids)?;
                let options: develop_run_data_export::RunDataExportOptions =
                    serde_json::from_value(params["options"].clone())
                        .map_err(|_| ("INVALID_ARGUMENT", "导出选项无效".into()))?;
                options.validate()?;
                let (session, ticket) = config_picker_ticket(&device_write_gate)?;
                if !grant_only {
                    develop_recovery_files.check_available()?;
                    if params["ticket"].as_str() != Some(ticket.as_str()) {
                        return Err(("AUTH_SESSION_CHANGED", "保存会话已变化，请重新选择路径".into()));
                    }
                }
                Ok((run_ids, options, session, ticket))
            })();
            let (run_ids, options, session, ticket) = match admitted {
                Ok(value) => value,
                Err((code, detail)) => {
                    if send_response(&output, &error_response(id, code, detail)).is_err() { break; }
                    continue;
                }
            };
            if grant_only {
                if send_response(&output, &json!({"id":id,"result":{"ticket":ticket,"output_kind":options.output_kind()}})).is_err() { break; }
                continue;
            }
            let Some(target) = params["target_path"].as_str().map(PathBuf::from) else {
                if send_response(&output, &error_response(id, "INVALID_ARGUMENT", "请选择导出保存路径")).is_err() { break; }
                continue;
            };
            let db_path = develop_run_db.clone();
            let session_gate = Arc::clone(&device_write_gate);
            let worker_output = Arc::clone(&output);
            let worker_resources = Arc::clone(&resources);
            let worker_input = Arc::clone(&input_closed);
            let worker_id = id.clone();
            let worker = develop_recovery_files.submit_with_kind(BusyKind::WriteOrExport, move |permit| {
                let _background = runtime_resources::BackgroundIo::enter();
                let changed = Arc::clone(&worker_resources);
                let current_session = Arc::clone(&session_gate);
                let canceled = move || {
                    worker_input.load(Ordering::Acquire)
                        || changed.capture_generation() != capture_generation
                        || read_session_revoked(&current_session, session)
                };
                let result = std::panic::catch_unwind(|| {
                    let authorize = || {
                        let authorization = device_write_guard(&session_gate, session)?;
                        if worker_resources.capture_generation() != capture_generation {
                            return Err(("CAPTURE_BUSY", "新录音已接管，数据导出已取消".into()));
                        }
                        let revisions = run_ids.iter().map(|run_id| worker_resources.protect_run_result(run_id))
                            .collect::<Result<Vec<_>, _>>()?;
                        Ok((authorization, revisions))
                    };
                    develop_run_data_export::export_authorized(&db_path, &run_ids, options, &target, canceled, authorize)
                        .map(|(value, _guard)| json!(value))
                });
                let response = match result {
                    Ok(Ok(value)) => {
                        drop(permit);
                        let _ = send_response(&worker_output, &json!({"id":worker_id,"result":value}));
                        return;
                    }
                    Ok(Err((code, detail))) => error_response(worker_id, code, detail),
                    Err(_) => error_response(worker_id, "RUN_DATA_EXPORT_UNCERTAIN", "数据导出异常结束，请核对所选路径"),
                };
                publish_snapshot_result(&worker_output, &session_gate, session, permit, response);
            });
            if let Err(error) = worker {
                if send_response(&output, &error_response(id, "RUN_DATA_EXPORT_ERROR", error.to_string())).is_err() { break; }
            }
            continue;
        }
        #[cfg(all(windows, feature = "production-audio"))]
        if develop_configuration && matches!(method,
            "develop.factory_protocol_draft" | "develop.factory_install_protocol" | "develop.factory_update_protocol"
        ) {
            let install = method == "develop.factory_install_protocol";
            let update = method == "develop.factory_update_protocol";
            let mutates = install || update;
            let admitted = (|| {
                authorize_record_maintenance(&backend)?;
                if mutates && develop_factory.in_use() {
                    return Err(("FACTORY_BUSY", "请先停止自动检测，再更新或登记 PLC 协议".into()));
                }
                if mutates {
                    let links = develop_standby.links_mut();
                    apply_plc_changes(links, &receive_plc_change, session_epoch);
                    check_plc_limit_edit(&limit_layout, links, method, &params)?;
                }
                let session = device_write_epoch(&device_write_gate)?;
                let lease = resources.begin(if mutates { Work::Storage } else { Work::DatabaseRead })?;
                let mutation = mutates.then(|| limit_layout.reserve_mutation());
                Ok((session, lease, mutation))
            })();
            let (session, lease, mutation) = match admitted {
                Ok(value) => value,
                Err((code,message)) => {
                    if send_response(&output, &error_response(id, code, message)).is_err() { break; }
                    continue;
                }
            };
            let db_path = backend.db_path.clone();
            let data = develop_data_dir.clone();
            let gate = Arc::clone(&device_write_gate);
            let worker_output = Arc::clone(&output);
            let worker_id = id.clone();
            let document = params["document"].clone();
            let send_change = send_plc_change.clone();
            match thread::Builder::new().name("develop-plc-commissioning".into()).spawn(move || {
                let result = std::panic::catch_unwind(|| {
                    let connection = database::open_configuration(&db_path, true)
                        .map_err(|detail| ("CONFIG_SNAPSHOT_ERROR", detail))?;
                    if install {
                        let _session = device_write_guard(&gate, session)?;
                        develop_plc_contracts::install_first(&connection, &data, &document)
                    } else if update {
                        let _session = device_write_guard(&gate, session)?;
                        develop_plc_contracts::replace_installed(&connection, &data, &document)
                    } else {
                        develop_plc_contracts::draft(&connection, &data, document)
                    }
                });
                if let Some(mutation) = mutation {
                    mutation.settle(matches!(&result, Ok(Ok(_)) | Ok(Err(("PLC_PROTOCOL_INSTALL_UNCERTAIN", _))) | Err(_)), || {
                        let _ = send_change.send((session, PlcChange::LimitLayoutChanged(None)));
                    });
                }
                drop(lease);
                let response = match (device_write_guard(&gate, session), result) {
                    (Err((code, detail)), _) => error_response(worker_id, code, detail),
                    (Ok(_), Ok(Ok(value))) => json!({"id":worker_id,"result":value}),
                    (Ok(_), Ok(Err((code, detail)))) => error_response(worker_id, code, detail),
                    (Ok(_), Err(_)) => error_response(worker_id, "PLC_PROTOCOL_ERROR", "PLC 协议准备异常结束"),
                };
                let _ = send_response(&worker_output, &response);
            }) {
                Ok(worker) => device_workers.push(worker),
                Err(error) => if send_response(&output, &error_response(id, "PLC_PROTOCOL_ERROR", error.to_string())).is_err() { break; },
            }
            continue;
        }
        #[cfg(all(windows, feature = "production-audio"))]
        if develop_configuration && matches!(method, "develop.factory_arm" | "develop.factory_disarm" | "develop.factory_status" | "develop.factory_reconcile_pending") {
            let result = (|| {
                authorize_test_configuration(&backend)?;
                let session = session_epoch.ok_or(("UNAUTHENTICATED", "请先登录".into()))?;
                match method {
                    "develop.factory_arm" => {
                        // An already in-use factory will reject in start() without
                        // reserving another mutation or publishing a protocol.
                        if !develop_factory.in_use() {
                            let links = develop_standby.links_mut();
                            apply_plc_changes(links, &receive_plc_change, session_epoch);
                            check_plc_limit_edit(&limit_layout, links, method, &params)?;
                        }
                        playback.release_dataset_for_capture(CAPTURE_RELEASE_TIMEOUT)?;
                        playback.release_develop_for_capture(CAPTURE_RELEASE_TIMEOUT)?;
                        return develop_factory.start(
                            backend.db_path.clone(), develop_data_dir.clone(), &params, session, &resources,
                            || {
                                let mutation = limit_layout.reserve_mutation();
                                let send_change = send_plc_change.clone();
                                move |changed| mutation.settle(changed, || {
                                    let _ = send_change.send((session, PlcChange::LimitLayoutChanged(None)));
                                })
                            },
                        );
                    }
                    "develop.factory_disarm" => return develop_factory.disarm(&params, session),
                    "develop.factory_reconcile_pending" => {
                        authorize_plc_reconciliation(&backend)?;
                        if develop_factory.in_use() {
                            return Err(("FACTORY_BUSY", "请先停止当前自动检测工位".into()));
                        }
                        let _session = device_write_guard(&device_write_gate, session)?;
                        let routes_changed = || ("PLC_RECEIPT_CHANGED", "待核对的 PLC 路由已变化，请刷新后重新核对".into());
                        let mut expected = params["expected_routes"].as_array()
                            .filter(|routes| !routes.is_empty())
                            .and_then(|routes| routes.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
                            .ok_or_else(routes_changed)?;
                        expected.sort_unstable();
                        expected.dedup();
                        let pending = develop_plc_effects::PlcEffectJournal::list_unresolved(&develop_data_dir)
                            .map_err(|error| ("PLC_EFFECT_STORAGE", error.to_string()))?;
                        if !expected.into_iter().eq(pending.iter().map(|receipt| receipt.route.as_str())) {
                            return Err(routes_changed());
                        }
                        develop_plc_effects::PlcEffectJournal::reconcile_unresolved(&develop_data_dir)
                            .map_err(|error| ("PLC_EFFECT_STORAGE", error.to_string()))?;
                        develop_factory.clear_failure();
                    }
                    _ => {}
                }
                let pending = if develop_factory.in_use() {
                    Vec::new()
                } else {
                    develop_plc_effects::PlcEffectJournal::list_unresolved(&develop_data_dir)
                        .map_err(|error| ("PLC_EFFECT_STORAGE", error.to_string()))?
                };
                let mut status = develop_factory.status(session);
                status["pending_receipts"] = json!(pending);
                status["live_monitor"] = develop_recording.live_monitor_snapshot();
                Ok(status)
            })();
            let response = match result {
                Ok(value) => json!({"id":id,"result":value}),
                Err((code, message)) => error_response(id, code, message),
            };
            if send_response(&output, &response).is_err() { break; }
            continue;
        }
        #[cfg(all(windows, feature = "production-audio"))]
        if develop_configuration && develop_factory.in_use()
            && matches!(method,
                "develop.analysis_start"
                | "config.create" | "config.rename" | "config.update_timing"
                | "config.update_fault_types" | "config.update_input" | "config.update_output" | "config.update_develop_global" | "devices.bind_native_input"
                | "config.update_plc" | "plc.save_profile" | "plc.delete_profile" | "plc.torque_config_save"
                | "config.update_ai" | "ai.save_toolchain" | "ai.delete_toolchain"
                | "config.update_scan"
                | "config.golden_apply"
                | "config.update_dashboard_layout"
                | "config.update_channel_metrics"
                | "devices.register_managed_input" | "devices.rename_managed_input" | "devices.remove_managed_input" | "devices.save_managed_calibration"
                | "devices.channel_workbench_save"
                | "devices.calibration_start" | "devices.calibration_apply"
            )
        {
            let response = error_response(id, "FACTORY_BUSY", "请先停止自动检测，再执行此操作");
            if send_response(&output, &response).is_err() { break; }
            continue;
        }
        #[cfg(windows)]
        if develop_configuration && method == "develop.plc_standby" {
            let result = authorize_test_configuration(&backend)
                .and_then(|()| develop_standby.snapshot(&backend.db_path, &params));
            let response = match result {
                Ok(value) => json!({"id":id,"result":value}),
                Err((code, message)) => error_response(id, code, message),
            };
            if send_response(&output, &response).is_err() { break; }
            continue;
        }
        #[cfg(windows)]
        if develop_configuration && method == "test.today_statistics" {
            let admitted = authorize_test_configuration(&backend)
                .and_then(|()| develop_statistics.check_available())
                .and_then(|()| read_session_epoch(&read_epoch));
            let session = match admitted {
                Ok(session) => session,
                Err((code, message)) => {
                    if send_response(&output, &error_response(id, code, message)).is_err() { break; }
                    continue;
                }
            };
            let worker_output = Arc::clone(&output);
            let session_gate = Arc::clone(&device_write_gate);
            let lookup_session = Arc::clone(&session_gate);
            let worker_input = Arc::clone(&input_closed);
            let db_path = develop_run_db.clone();
            let worker_id = id.clone();
            let worker = develop_statistics.submit(move |permit| {
                let result = std::panic::catch_unwind(|| {
                    let _background = runtime_resources::BackgroundIo::enter();
                    develop_today_statistics::read_with_cancellation(&db_path, move || {
                        worker_input.load(Ordering::Acquire) || read_session_revoked(&lookup_session, session)
                    })
                });
                let response = match result {
                    Ok(Ok(data)) => json!({"id":worker_id,"result":data}),
                    Ok(Err((code, message))) => error_response(worker_id, code, message),
                    Err(_) => error_response(worker_id, "BACKEND_ERROR", "今日运行统计异常终止"),
                };
                publish_snapshot_result(&worker_output, &session_gate, session, permit, response);
            });
            if let Err(error) = worker {
                if send_response(&output, &error_response(id, "BACKEND_ERROR", format!("无法启动今日运行统计：{error}"))).is_err() { break; }
            }
            continue;
        }
        #[cfg(all(windows, feature = "production-audio"))]
        if develop_configuration && matches!(method, "develop.capture_start" | "develop.capture_scan" | "develop.capture_stop" | "develop.capture_status" | "develop.live_preview") {
            let result = (|| {
                authorize_test_configuration(&backend)?;
                let session = session_epoch.ok_or(("UNAUTHENTICATED", "请先登录".into()))?;
                if matches!(method, "develop.capture_start" | "develop.capture_scan")
                    && develop_factory.in_use() && !develop_factory.permits_local_capture(session)
                {
                    return Err(("FACTORY_BUSY", "请等候 PLC 工位空闲后再开始本地测试".into()));
                }
                match method {
                    "develop.capture_start" => {
                        playback.release_dataset_for_capture(CAPTURE_RELEASE_TIMEOUT)?;
                        let config_id = positive_config_id(&params["config_id"])?;
                        playback.release_develop_for_capture(CAPTURE_RELEASE_TIMEOUT)?;
                        let capture = develop_recording.start(backend.db_path.clone(), config_id,
                            params["workorder"].clone(), session, &resources)?;
                        develop_initial_analysis.schedule_lookup(session);
                        Ok(capture)
                    }
                    "develop.capture_scan" => {
                        playback.release_dataset_for_capture(CAPTURE_RELEASE_TIMEOUT)?;
                        playback.release_develop_for_capture(CAPTURE_RELEASE_TIMEOUT)?;
                        let capture = develop_recording.start_scan(backend.db_path.clone(), &params, session, &resources)?;
                        develop_initial_analysis.schedule_lookup(session);
                        Ok(capture)
                    }
                    "develop.capture_stop" => develop_recording.stop(session, &params["run_id"]),
                    "develop.live_preview" => {
                        let after = params.get("after").map(|value| value.as_str()
                            .and_then(|text| text.parse::<u64>().ok().filter(|revision| revision.to_string() == text))
                            .ok_or(("INVALID_ARGUMENT", "实时预览版本无效".into()))).transpose()?;
                        develop_recording.live_preview(session, &params["run_id"], after)
                    }
                    _ => develop_recording.status(session),
                }
            })();
            let response = match result {
                Ok(value) => json!({"id":id,"result":value}),
                Err((code, message)) => error_response(id, code, message),
            };
            if send_response(&output, &response).is_err() { break; }
            continue;
        }
        #[cfg(all(windows, feature = "production-audio"))]
        if develop_configuration && matches!(method, "develop.analysis_start" | "develop.analysis_stop" | "develop.analysis_status") {
            let result = (|| {
                authorize_test_configuration(&backend)?;
                let session = session_epoch.ok_or(("UNAUTHENTICATED", "请先登录".into()))?;
                match method {
                    "develop.analysis_start" => {
                        let paths = develop_analysis_rpc::AnalysisInputPaths { configuration: &backend.db_path, runs: &develop_run_db };
                        develop_analysis.start(paths, &params, session, Arc::clone(&device_write_gate), &resources, develop_analysis_rpc::AnalysisMode::Manual)
                    }
                    "develop.analysis_stop" => develop_analysis.stop(session, &params["attempt_id"]),
                    "develop.analysis_status" if params.get("run_id").is_some() || params.get("audio_id").is_some() => {
                        develop_analysis.status_for_run(session, &params["run_id"], &params["audio_id"])
                    }
                    _ => develop_analysis.status(session),
                }
            })();
            let response = match result {
                Ok(value) => json!({"id":id,"result":value}),
                Err((code, message)) => error_response(id, code, message),
            };
            if send_response(&output, &response).is_err() { break; }
            continue;
        }
        #[cfg(windows)]
        if develop_configuration && matches!(method, "devices.dyblue_endpoints_get" | "devices.dyblue_endpoints_save") {
            use jingchen_backend::dyblue_protocol::{load_endpoints, save_endpoints, validate_endpoints, DyblueEndpoint};
            let result = (|| {
                authorize_record_maintenance(&backend)?;
                let storage_error = |error: io::Error| ("STORAGE_ERROR", format!("无法访问网口设备配置：{error}"));
                if method == "devices.dyblue_endpoints_get" {
                    let _lease = resources.begin(Work::DatabaseRead)?;
                    return load_endpoints(&develop_data_dir).map(|doc| json!(doc)).map_err(storage_error);
                }
                let endpoints: Vec<DyblueEndpoint> = serde_json::from_value(params["endpoints"].clone())
                    .map_err(|error| ("INVALID_ARGUMENT", format!("网口设备地址无效：{error}")))?;
                let endpoints = validate_endpoints(&endpoints).map_err(|error| ("INVALID_ARGUMENT", error.to_string()))?;
                let _lease = resources.begin(Work::DyblueEndpointsWrite)?;
                let _session = try_device_write_gate(&device_write_gate)?;
                let doc = save_endpoints(&develop_data_dir, &endpoints).map_err(storage_error)?;
                #[cfg(feature = "production-audio")]
                resources.resident_sources().retire_unused();
                Ok(json!(doc))
            })();
            let response = match result {
                Ok(data) => json!({"id":id,"result":data}),
                Err((code, detail)) => error_response(id, code, detail),
            };
            if send_response(&output, &response).is_err() { break; }
            continue;
        }
        #[cfg(windows)]
        if develop_configuration && matches!(method, "devices.managed_inputs" | "devices.channel_workbench_get" | "devices.channel_workbench_save") {
            let result = (|| {
                authorize_record_maintenance(&backend)?;
                match method {
                    "devices.managed_inputs" => {
                        let _lease = resources.begin(Work::DatabaseRead)?;
                        develop_managed_inputs::list_enriched(&backend.db_path, &develop_data_dir)
                    }
                    "devices.channel_workbench_get" => {
                        let _lease = resources.begin(Work::DatabaseRead)?;
                        develop_channel_workbench::lock(&develop_data_dir)?.load_workbench()
                    }
                    _ => {
                        let _lease = resources.begin(Work::Storage)?;
                        let _session = try_device_write_gate(&device_write_gate)?;
                        let files = develop_channel_workbench::lock(&develop_data_dir)?;
                        let conn = database::open_device_settings(&backend.db_path, true).map_err(|e| ("DATABASE_ERROR", e))?;
                        files.save_workbench(&conn, &params)
                    }
                }
            })();
            let response = match result {
                Ok(data) => json!({"id":id,"result":data}),
                Err((code, detail)) => error_response(id, code, detail),
            };
            if send_response(&output, &response).is_err() { break; }
            continue;
        }
        #[cfg(windows)]
        if develop_configuration && matches!(method, "devices.rename_managed_input" | "devices.remove_managed_input" | "devices.save_managed_calibration") {
            let result = (|| {
                authorize_record_maintenance(&backend)?;
                let hardware_id = positive_config_id(&params["hardware_id"])?;
                let expected_hardware_revision = positive_config_id(&params["expected_hardware_revision"])? as u64;
                let work = match method {
                    "devices.remove_managed_input" => Work::DeviceChange,
                    "devices.save_managed_calibration" => Work::CalibrationSave,
                    _ => Work::Storage,
                };
                let _lease = resources.begin(work)?;
                let _session = try_device_write_gate(&device_write_gate)?;
                if work == Work::DeviceChange {
                    let pending = develop_managed_input_write::remove_and_prune(&backend.db_path, &develop_data_dir, hardware_id, expected_hardware_revision)?;
                    let mut reply = json!({"hardware_id":hardware_id.to_string(),
                        "hardware_revision":expected_hardware_revision.to_string(),"removed":true});
                    if pending { reply["sidecar_cleanup_pending"] = json!(true); }
                    return Ok(reply);
                }
                let asset = if method == "devices.rename_managed_input" {
                    let expected_alias = params["expected_alias"].as_str().ok_or(("INVALID_ARGUMENT", "请重新读取设备别名".into()))?;
                    let alias = params["alias"].as_str().ok_or(("INVALID_ARGUMENT", "请输入设备别名".into()))?;
                    develop_managed_input_write::rename_enriched(&backend.db_path, &develop_data_dir, hardware_id, expected_hardware_revision, expected_alias, alias)?
                } else {
                    let revision = &params["expected_calibration_revision"];
                    let expected_calibration_revision = if revision.as_str() == Some("0") { 0 } else { positive_config_id(revision)? as u64 };
                    let channel_index = params["channel_index"].as_u64().and_then(|index| u16::try_from(index).ok())
                        .ok_or(("INVALID_ARGUMENT", "请选择设备的物理通道".into()))?;
                    let range_only = params.get("range_only").map(|value| value.as_bool()
                        .ok_or(("INVALID_ARGUMENT", "range_only 必须为布尔值".into()))).transpose()?.unwrap_or(false);
                    let snapshot_copy = params.get("snapshot_copy").map(|value| value.as_bool()
                        .ok_or(("INVALID_ARGUMENT", "snapshot_copy 必须为布尔值".into()))).transpose()?.unwrap_or(false);
                    let (trusted, correction_db) = if range_only { (false, None) } else {
                        let trusted = match params.get("trusted") {
                            None => true,
                            Some(value) => value.as_bool().ok_or(("INVALID_ARGUMENT", "trusted 必须为布尔值".into()))?,
                        };
                        let correction_db = match params.get("correction_db") {
                            Some(Value::Null) if !trusted => None,
                            Some(value) if trusted => Some(value.as_f64().ok_or(("INVALID_ARGUMENT", "请输入声学校准修正值".into()))?),
                            _ => return Err(("INVALID_ARGUMENT", "未校准状态须明确提供 correction_db: null".into())),
                        };
                        (trusted, correction_db)
                    };
                    let range = |field| -> Result<Option<f64>, (&'static str, String)> {
                        params.get(field).map(|value| value.as_f64()
                            .ok_or(("INVALID_ARGUMENT", "请输入输入设备硬件量程".into()))).transpose()
                    };
                    let standard_spl = match params.get("standard_spl") {
                        None | Some(Value::Null) => None,
                        Some(value) => Some(value.as_f64().ok_or(("INVALID_ARGUMENT", "请输入标准声压级".into()))?),
                    };
                    let dyblue_input_type = serde::Deserialize::deserialize(&params["dyblue_input_type"])
                        .map_err(|_| ("INVALID_ARGUMENT", "请选择有效的网口输入模式".into()))?;
                    let request = develop_managed_input_write::SaveCalibration {
                        hardware_id, expected_hardware_revision, expected_calibration_revision, channel_index,
                        trusted, correction_db, standard_spl, range_only, dyblue_input_type,
                        full_scale_v_peak: range("full_scale_v_peak")?,
                        dyblue_full_scale_v_peak: range("dyblue_full_scale_v_peak")?,
                    };
                    let save = if snapshot_copy {
                        develop_managed_input_write::copy_calibration_snapshot
                    } else {
                        develop_managed_input_write::save_manual_calibration
                    };
                    save(&backend.db_path, &develop_data_dir, &request)?
                };
                Ok(json!({"managed_input":asset}))
            })();
            #[cfg(all(windows, feature = "production-audio"))]
            if result.is_ok() && !resources.capture_active() {
                resources.resident_sources().retire_unused();
            }
            let response = match result {
                Ok(data) => json!({"id":id,"result":data}),
                Err((code, detail)) => error_response(id, code, detail),
            };
            if send_response(&output, &response).is_err() { break; }
            continue;
        }
        #[cfg(windows)]
        if develop_configuration && matches!(method, "devices.native_binding" | "devices.bind_native_input") {
            let admitted = (|| {
                authorize_record_maintenance(&backend)?;
                let hardware_id = positive_config_id(&params["hardware_id"])?;
                let request = if method == "devices.bind_native_input" {
                    Some(develop_native_binding::BindNativeInput {
                        hardware_id,
                        expected_hardware_revision: positive_config_id(&params["expected_hardware_revision"])? as u64,
                        expected_binding_revision: if params["expected_binding_revision"].is_null() {
                            None
                        } else {
                            Some(positive_config_id(&params["expected_binding_revision"])? as u64)
                        },
                        host: device_request(&backend, &params)?,
                        device_id: params["device_id"].as_str().filter(|id| !id.is_empty())
                            .ok_or(("INVALID_ARGUMENT", "请选择本机系统输入设备".into()))?.to_owned(),
                    })
                } else { None };
                let epoch = device_write_epoch(&device_write_gate)?;
                let work = if request.is_some() { Work::DeviceChange } else { Work::DatabaseRead };
                Ok((hardware_id, request, epoch, resources.begin(work)?))
            })();
            let (hardware_id, binding_request, epoch, lease) = match admitted {
                Ok(work) => work,
                Err((code, message)) => {
                    if send_response(&output, &error_response(id, code, message)).is_err() { break; }
                    continue;
                }
            };
            let db_path = backend.db_path.clone();
            let session_gate = Arc::clone(&device_write_gate);
            let data = develop_data_dir.clone();
            #[cfg(feature = "production-audio")]
            let is_bind = binding_request.is_some();
            #[cfg(feature = "production-audio")]
            let worker_resources = Arc::clone(&resources);
            let worker_output = Arc::clone(&output);
            let worker_id = id.clone();
            let worker = thread::Builder::new().name("develop-native-binding".into()).spawn(move || {
                let result = std::panic::catch_unwind(|| -> Result<Value, (&'static str, String)> {
                    let sidecar = data.join("develop_cpal_bindings.db");
                    let store = develop_native_binding::NativeBindingStore::new(&sidecar);
                    let mut db = database::open_configuration(&db_path, true).map_err(|detail| ("DATABASE_ERROR", detail))?;
                    let tx = db.transaction().map_err(|error| ("DATABASE_ERROR", error.to_string()))?;
                    if let Some(request) = binding_request {
                        if request.host != jingchen_backend::cpal_input::HostKind::Dyblue {
                            lease.prepare_driver()?;
                        }
                        let devices = develop_native_binding::enumerate_inputs(&data, request.host, Some(&request.device_id))?;
                        let _session = device_write_guard(&session_gate, epoch)?;
                        let _files = develop_channel_workbench::lock(&data)?;
                        let binding = store.bind(&tx, &request, &devices)?;
                        Ok(json!({"binding": binding, "binding_revision": binding.binding_revision.to_string(), "state": "bound"}))
                    } else {
                        let _files = develop_channel_workbench::lock(&data)?;
                        let revision = store.binding_revision(hardware_id)?.map(|value| value.to_string());
                        match store.current(&tx, hardware_id) {
                            Ok(binding) => {
                                let state = if binding.is_some() { "bound" } else { "unbound" };
                                Ok(json!({"binding": binding, "binding_revision": revision, "state": state}))
                            }
                            Err(("NATIVE_BINDING_STALE", detail)) => Ok(json!({
                                "binding": null, "binding_revision": revision, "state": "stale", "detail": detail
                            })),
                            Err(error) => Err(error),
                        }
                    }
                });
                drop(lease);
                #[cfg(feature = "production-audio")]
                if is_bind && matches!(&result, Ok(Ok(_))) && !worker_resources.capture_active() {
                    worker_resources.resident_sources().retire_unused();
                }
                let response = match (device_write_guard(&session_gate, epoch), result) {
                    (Err((code, message)), _) | (Ok(_), Ok(Err((code, message)))) => error_response(worker_id, code, message),
                    (Ok(_), Ok(Ok(value))) => json!({"id":worker_id,"result":value}),
                    (Ok(_), Err(_)) => error_response(worker_id, "DEVICE_ERROR", "输入设备绑定异常终止"),
                };
                let _ = send_response(&worker_output, &response);
            });
            match worker {
                Ok(worker) => device_workers.push(worker),
                Err(error) => {
                    if send_response(&output, &error_response(id, "DEVICE_ERROR", format!("无法启动输入设备绑定：{error}"))).is_err() { break; }
                }
            }
            continue;
        }
        #[cfg(windows)]
        if develop_configuration && method == "runs.historical_stft" {
            let dispatched: Result<(), (&'static str, String)> = authorize_test_configuration(&backend)
                .and_then(|_| read_session_epoch(&read_epoch))
                .and_then(|session| {
                    #[cfg(feature = "production-audio")]
                    {
                        historical_stft.dispatch(id.clone(), &params, &develop_run_db, &output,
                            session, &device_write_gate, &read_epoch, &input_closed, &resources)
                    }
                    #[cfg(not(feature = "production-audio"))]
                    {
                        let _guard = device_write_guard(&device_write_gate, session)?;
                        Err(("FEATURE_UNAVAILABLE", "当前构建未启用历史时频图".into()))
                    }
                });
            if let Err((code, detail)) = dispatched {
                if send_response(&output, &error_response(id, code, detail)).is_err() { break; }
            }
            continue;
        }
        #[cfg(windows)]
        if develop_configuration && matches!(method, "runs.historical_dashboard" | "runs.analyze_import_preview") {
            let session = match authorize_test_configuration(&backend)
                .and_then(|_| read_session_epoch(&read_epoch)) {
                Ok(value) => value,
                Err((code, message)) => {
                    if send_response(&output, &error_response(id, code, message)).is_err() { break; }
                    continue;
                }
            };
            // A new selection supersedes any pending or in-flight dashboard
            // read without failing with BACKEND_BUSY.
            let expected_dashboard = dashboard_request.fetch_add(1, Ordering::AcqRel) + 1;
            let session_gate = Arc::clone(&device_write_gate);
            #[cfg(feature = "production-audio")]
            let worker_resources = Arc::clone(&resources);
            let worker_input = Arc::clone(&input_closed);
            let current_dashboard = Arc::clone(&dashboard_request);
            #[cfg(feature = "production-audio")]
            let capture_generation = resources.capture_generation();
            let db_path = develop_run_db.clone();
            let worker_id = id.clone();
            let operation = method.to_owned();
            let worker = develop_dashboards.submit(&output, id.clone(), "已切换到新的运行记录", move || {
                let result = std::panic::catch_unwind(|| {
                    let _background = runtime_resources::BackgroundIo::enter();
                    match operation.as_str() {
                        #[cfg(feature = "production-audio")]
                        "runs.analyze_import_preview" => {
                            let run_id = params["run_id"].as_str().ok_or(("INVALID_ARGUMENT", "请选择已登记的离线运行".into()))?;
                            let audio_id = params["audio_id"].as_str().ok_or(("INVALID_ARGUMENT", "请选择已登记的音频".into()))?;
                            let canceled = || {
                                capture_generation & 1 == 1
                                    || worker_resources.capture_generation() != capture_generation
                                    || worker_input.load(Ordering::Acquire)
                                    || read_session_revoked(&session_gate, session)
                                    || current_dashboard.load(Ordering::Acquire) != expected_dashboard
                            };
                            let mut source = develop_import_analysis::open(&db_path, run_id, audio_id, &canceled)?;
                            let preview = source.analyze(&canceled)?;
                            Ok(json!({
                                "run_id": run_id, "audio_id": audio_id, "analysis": preview.analysis,
                                "requires_ai": preview.requires_ai, "unverified_golden_channels": preview.unverified_golden_channels,
                            }))
                        }
                        #[cfg(not(feature = "production-audio"))]
                        "runs.analyze_import_preview" => Err(("FEATURE_UNAVAILABLE", "当前构建未启用离线声学分析".into())),
                        "runs.historical_dashboard" => {
                            let lookup_session = Arc::clone(&session_gate);
                            develop_historical_dashboard::read_with_cancellation(&db_path, &params, move || {
                                worker_input.load(Ordering::Acquire)
                                    || read_session_revoked(&lookup_session, session)
                                    || current_dashboard.load(Ordering::Acquire) != expected_dashboard
                            })
                        }
                        _ => unreachable!(),
                    }
                });
                match (device_write_guard(&session_gate, session), result) {
                    (Err((code, message)), _) => error_response(worker_id, code, message),
                    (Ok(_), Ok(Ok(data))) => json!({"id": worker_id, "result": data}),
                    (Ok(_), Ok(Err((code, message)))) => error_response(worker_id, code, message),
                    (Ok(_), Err(_)) => error_response(worker_id, "BACKEND_ERROR", "运行历史操作异常终止"),
                }
            });
            if let Err(error) = worker {
                if send_response(&output, &error_response(id, "BACKEND_BUSY", format!("无法启动运行历史操作：{error}"))).is_err() { break; }
            }
            continue;
        }
        #[cfg(windows)]
        if develop_configuration && matches!(method, "runs.history" | "runs.archive" | "runs.archive_select_ids" | "runs.archive_fault_type_options") {
            let session = match authorize_test_configuration(&backend)
                .and_then(|_| develop_history_readers.check_available())
                .and_then(|()| read_session_epoch(&read_epoch)) {
                Ok(value) => value,
                Err((code, message)) => {
                    if send_response(&output, &error_response(id, code, message)).is_err() { break; }
                    continue;
                }
            };
            let worker_output = Arc::clone(&output);
            let session_gate = Arc::clone(&device_write_gate);
            let worker_input = Arc::clone(&input_closed);
            let db_path = develop_run_db.clone();
            let worker_id = id.clone();
            let operation = method.to_owned();
            let worker = develop_history_readers.submit(move |permit| {
                let result = std::panic::catch_unwind(|| {
                    let _background = runtime_resources::BackgroundIo::enter();
                    let lookup_input = Arc::clone(&worker_input);
                    let lookup_session = Arc::clone(&session_gate);
                    let cancellation = move || {
                        lookup_input.load(Ordering::Acquire) || read_session_revoked(&lookup_session, session)
                    };
                    match operation.as_str() {
                        "runs.archive_select_ids" => develop_run_history::archive_select_ids_with_cancellation(&db_path, &params, cancellation),
                        "runs.archive" => develop_run_history::archive_with_cancellation(&db_path, &params, cancellation),
                        "runs.history" => develop_run_history::list_with_cancellation(&db_path, &params, cancellation),
                        "runs.archive_fault_type_options" => develop_run_judgment::archive_faults::options(&db_path, &params, cancellation),
                        _ => unreachable!(),
                    }
                });
                let response = match result {
                    Ok(Ok(data)) => json!({"id":worker_id,"result":data}),
                    Ok(Err((code, message))) => error_response(worker_id, code, message),
                    Err(_) => error_response(worker_id, "BACKEND_ERROR", "运行历史操作异常终止"),
                };
                publish_snapshot_result(&worker_output, &session_gate, session, permit, response);
            });
            if let Err(error) = worker {
                if send_response(&output, &error_response(id, "BACKEND_BUSY", format!("无法启动运行历史操作：{error}"))).is_err() { break; }
            }
            continue;
        }
        #[cfg(windows)]
        if develop_configuration && matches!(method, "runs.manual_judgment_target" | "runs.judge_manual"
            | "runs.archive_update_fault_type" | "runs.capture_recovery" | "runs.capture_export_recovery" | "runs.archive_delete") {
            let reader = match method {
                "runs.capture_recovery" | "runs.capture_export_recovery" | "runs.archive_delete" => &mut develop_recovery_files,
                _ => &mut develop_judgment_workers,
            };
            let capture_generation = resources.capture_generation();
            let session = match authorize_test_configuration(&backend)
                .and_then(|()| {
                    if method == "runs.archive_delete" && capture_generation & 1 != 0 {
                        return Err(("CAPTURE_BUSY", "当前正在录音，请等待录音结束后再删除记录".into()));
                    }
                    reader.check_available()
                })
                .and_then(|()| if method == "runs.manual_judgment_target" {
                    read_session_epoch(&read_epoch)
                } else {
                    device_write_epoch(&device_write_gate)
                }) {
                Ok(value) => value,
                Err((code, message)) => {
                    if send_response(&output, &error_response(id, code, message)).is_err() { break; }
                    continue;
                }
            };
            let worker_output = Arc::clone(&output);
            let session_gate = Arc::clone(&device_write_gate);
            let worker_resources = Arc::clone(&resources);
            let worker_input = Arc::clone(&input_closed);
            let db_path = develop_run_db.clone();
            let source_dir = develop_data_dir.join("run_audio");
            let worker_id = id.clone();
            let operation = method.to_owned();
            let work = move |permit| {
                let result = std::panic::catch_unwind(|| {
                    let _background = runtime_resources::BackgroundIo::enter();
                    let capture_cancelled = || {
                        capture_generation & 1 == 1 || worker_resources.capture_generation() != capture_generation
                    };
                    let session_cancelled = || {
                        worker_input.load(Ordering::Acquire) || read_session_revoked(&session_gate, session)
                    };
                    match operation.as_str() {
                        "runs.archive_delete" => {
                            let run_ids = develop_run_delete::parse_run_ids(&params)?;
                            let _file_locks = worker_resources.lock_runs_for_delete(&run_ids)?;
                            let _runs = run_ids.iter()
                                .map(|run_id| worker_resources.protect_run_result(run_id))
                                .collect::<Result<Vec<_>, _>>()?;
                            let _lease = worker_resources.begin(Work::RunJudgmentCommit)?;
                            let _session = device_write_guard(&session_gate, session)?;
                            develop_run_delete::delete_runs(&db_path, &run_ids, || {
                                capture_cancelled() || worker_input.load(Ordering::Acquire)
                                    || read_session_revoked(&session_gate, session)
                            }).and_then(|report| serde_json::to_value(report).map_err(|e| ("RUN_DELETE_ERROR", e.to_string())))
                        }
                        "runs.manual_judgment_target" => {
                            develop_run_judgment::target_with_cancellation(&db_path, &params, session_cancelled)
                        }
                        "runs.judge_manual" => {
                            let prepared = develop_run_judgment::prepare_judgment(&db_path, &params, session_cancelled)?;
                            let run_id = params["run_id"].as_str().ok_or(("INVALID_ARGUMENT", "请输入运行编号".into()))?;
                            let _result = worker_resources.protect_run_result(run_id)?;
                            let _lease = worker_resources.begin(Work::RunJudgmentCommit)?;
                            let _session = device_write_guard(&session_gate, session)?;
                            develop_run_judgment::commit(prepared, || worker_input.load(Ordering::Acquire))
                        }
                        "runs.archive_update_fault_type" => {
                            let prepared = develop_run_judgment::archive_faults::prepare(&db_path, &params, session_cancelled)?;
                            let _runs = prepared.run_ids()
                                .map(|run_id| worker_resources.protect_run_result(run_id))
                                .collect::<Result<Vec<_>, _>>()?;
                            let _lease = worker_resources.begin(Work::RunJudgmentCommit)?;
                            let _session = device_write_guard(&session_gate, session)?;
                            develop_run_judgment::archive_faults::commit(prepared, || worker_input.load(Ordering::Acquire))
                        }
                        "runs.capture_recovery" | "runs.capture_export_recovery" => {
                            let run_id = params["run_id"].as_str().ok_or(("INVALID_ARGUMENT", "请输入运行编号".into()))?;
                            let lookup_resources = Arc::clone(&worker_resources);
                            let lookup_session = Arc::clone(&session_gate);
                            let cancelled = move || {
                                worker_input.load(Ordering::Acquire) || capture_generation & 1 == 1
                                    || lookup_resources.capture_generation() != capture_generation
                                    || read_session_revoked(&lookup_session, session)
                            };
                            if operation == "runs.capture_export_recovery" {
                                develop_capture_recovery_rpc::copy_confirmed_prefix(&db_path, &source_dir, run_id, cancelled)
                            } else {
                                develop_capture_recovery_rpc::inspect_confirmed_prefix(&db_path, run_id, cancelled)
                            }
                        }
                        _ => unreachable!(),
                    }
                });
                let response = match result {
                    Ok(Ok(data)) => json!({"id":worker_id,"result":data}),
                    Ok(Err((code, message))) => error_response(worker_id, code, message),
                    Err(_) => error_response(worker_id, "BACKEND_ERROR", "运行历史操作异常终止"),
                };
                publish_snapshot_result(&worker_output, &session_gate, session, permit, response);
            };
            let worker = if matches!(method, "runs.capture_export_recovery" | "runs.archive_delete") {
                reader.submit_with_kind(BusyKind::WriteOrExport, work)
            } else {
                reader.submit(work)
            };
            if let Err(error) = worker {
                if send_response(&output, &error_response(id, "BACKEND_BUSY", format!("无法启动运行历史操作：{error}"))).is_err() { break; }
            }
            continue;
        }
        #[cfg(windows)]
        if matches!(method, "factory.status" | "factory.arm" | "factory.disarm") {
            let result = (|| {
                if !capture_rpc::MANUAL_CAPTURE_AVAILABLE {
                    return Err(("FEATURE_UNAVAILABLE", "当前构建未启用 PLC 录音".into()));
                }
                authorize_test_configuration(&backend)?;
                if method == "factory.arm" && !factory.armed() {
                    snapshot_workers.check_available()?;
                    if !develop_configuration {
                        apply_plc_changes(&mut plc_links, &receive_plc_change, session_epoch);
                    }
                }
                factory.call(method, &backend, &params, &resources, &input_closed, &mut plc_links, || {
                    playback.release_dataset_for_capture(CAPTURE_RELEASE_TIMEOUT)?;
                    reports.yield_for_capture(CAPTURE_RELEASE_TIMEOUT)?;
                    deletion.yield_for_capture(CAPTURE_RELEASE_TIMEOUT)?;
                    playback.release_clip_for_capture(CAPTURE_RELEASE_TIMEOUT)?;
                    import_audio_editor.cancel_active();
                    recording.yield_review_for_capture(CAPTURE_RELEASE_TIMEOUT)
                })
            })();
            if result.is_ok() && method == "factory.arm" {
                import_audio_editor.cancel_active();
            }
            let response = match result {
                Ok(value) => json!({"id":id,"result":value}),
                Err((code, message)) => error_response(id, code, message),
            };
            if send_response(&output, &response).is_err() { break; }
            continue;
        }
        #[cfg(windows)]
        if factory.armed() && (conflicts_with_factory(method) || matches!(method, "auth.login" | "auth.logout")) {
            if send_response(&output, &error_response(id, "FACTORY_ARMED", "PLC 正在监听，请先停止监听")).is_err() { break; }
            continue;
        }
        #[cfg(windows)]
        if matches!(method, "devices.calibration_start" | "devices.calibration_status"
            | "devices.calibration_cancel" | "devices.calibration_apply") {
            let result = (|| {
                if develop_configuration {
                    authorize_record_maintenance(&backend)?;
                } else {
                    golden_rpc::authorize(&backend)?;
                }
                if (develop_configuration && !cfg!(feature = "production-audio"))
                    || (!develop_configuration && !capture_rpc::MANUAL_CAPTURE_AVAILABLE) {
                    return Err(("FEATURE_UNAVAILABLE", "当前构建未启用录音校准".into()));
                }
                let epoch = session_epoch.ok_or(("SESSION_ERROR", "登录会话不可用，请重新登录".into()))?;
                match method {
                    #[cfg(feature = "production-audio")]
                    "devices.calibration_start" if develop_configuration => calibration.start_develop(
                        epoch, &backend.db_path, &develop_data_dir, &params, &resources),
                    "devices.calibration_start" => calibration.start(epoch, &backend.db_path, &params, &resources, || {
                        snapshot_workers.check_available()?;
                        reports.yield_for_capture(CAPTURE_RELEASE_TIMEOUT)?;
                        deletion.yield_for_capture(CAPTURE_RELEASE_TIMEOUT)?;
                        playback.release_clip_for_capture(CAPTURE_RELEASE_TIMEOUT)?;
                        import_audio_editor.cancel_active();
                        recording.yield_review_for_capture(CAPTURE_RELEASE_TIMEOUT)
                    }),
                    "devices.calibration_status" => calibration.status(epoch, &params),
                    "devices.calibration_cancel" => calibration.cancel(epoch, &params),
                    "devices.calibration_apply" => calibration.apply(epoch, &params, &resources, &device_write_gate),
                    _ => unreachable!("validated calibration method"),
                }
            })();
            let response = match result {
                Ok(data) => json!({"id":id,"result":data}),
                Err((code, message)) => error_response(id, code, message),
            };
            if send_response(&output, &response).is_err() { break; }
            continue;
        }
        #[cfg(windows)]
        if matches!(method, "plc.link_status" | "plc.set_link") {
            let result = (|| {
                golden_rpc::authorize(&backend)?;
                if method != "plc.link_status" {
                    if factory.armed() {
                        return Err(("FACTORY_ARMED", "PLC 正在监听，请先停止监听".into()));
                    }
                    snapshot_workers.check_available()?;
                }
                if !develop_configuration {
                    apply_plc_changes(&mut plc_links, &receive_plc_change, session_epoch);
                }
                if method == "plc.link_status" {
                    return Ok(plc_links.snapshot());
                }
                let _lease = resources.begin(Work::DatabaseRead)?;
                let id = plc_settings::id(&params["plc_id"])?;
                let revision = plc_settings::revision(&params["revision"])?;
                let connected = params["connected"].as_bool()
                    .ok_or(("INVALID_ARGUMENT", "需要指定 PLC 连接状态".into()))?;
                let profile = plc_settings::link_profile(&backend.db_path, id, revision)?;
                plc_links.set_link(profile, connected)
            })();
            let response = match result {
                Ok(data) => json!({"id":id,"result":data}),
                Err((code, message)) => error_response(id, code, message),
            };
            if send_response(&output, &response).is_err() { break; }
            continue;
        }
        #[cfg(windows)]
        if matches!(method, "plc.limit_status" | "plc.sync_limits") {
            let result = (|| {
                golden_rpc::authorize(&backend)?;
                let config_id = config_check_request(&backend, &params)?;
                let request = params.get("request_id").map(|value| {
                    import_audio_rpc::identifier(value, "限值下发编号无效")
                }).transpose()?;
                let develop_busy = {
                    #[cfg(all(windows, feature = "production-audio"))]
                    { develop_configuration && develop_factory.in_use() }
                    #[cfg(not(all(windows, feature = "production-audio")))]
                    { false }
                };
                if method == "plc.limit_status" {
                    let limit_links = if develop_configuration { develop_standby.links() } else { &plc_links };
                    return Ok(limit_links.limits.status(config_id, request));
                }
                let prep_epoch = limit_layout.prep_epoch()?;
                if factory.armed() || develop_busy {
                    return Err(("FACTORY_ARMED", "PLC 正在监听，请先停止监听".into()));
                }
                if resources.capture_active() {
                    return Err(("CAPTURE_BUSY", "请在录音保存后下发限值".into()));
                }
                let request = request.ok_or(("INVALID_ARGUMENT", "缺少限值下发编号".into()))?;
                let limit_links = if develop_configuration { develop_standby.links_mut() } else { &mut plc_links };
                let prior = limit_links.limits.status(config_id, Some(request));
                if !prior["job"].is_null() {
                    return Ok(prior);
                }
                // A settling mutation sends its invalidation before releasing
                // admission. Drain it before installing a new receipt.
                apply_plc_changes(limit_links, &receive_plc_change, session_epoch);
                if limit_links.limit_config_busy(config_id) {
                    return Err(plc_limit_busy());
                }
                let revision = plc_settings::revision(&params["revision"])?;
                let epoch = device_write_epoch(&device_write_gate)?;
                snapshot_workers.check_available()?;
                let (attempt, fresh) = limit_links.limits.manual(config_id, request)?;
                if fresh {
                    let send_change = send_plc_change.clone();
                    let db_path = backend.db_path.clone();
                    let revision = revision.to_owned();
                    let worker_resources = Arc::clone(&resources);
                    let device_gate = Arc::clone(&device_write_gate);
                    let worker_attempt = Arc::clone(&attempt);
                    let protocol_dir = develop_data_dir.clone();
                    let reservation = limit_layout.reserve_prep();
                    if let Err(error) = snapshot_workers.submit_with_kind(BusyKind::WriteOrExport, move |_permit| {
                        let prepared = match device_write_guard(&device_gate, epoch) {
                            Ok(_guard) => prepare_plc_limits(&worker_resources, &db_path, config_id, Some(&revision), &protocol_dir),
                            Err(error) => Err(error),
                        };
                        let delivery = LimitDelivery { reservation, prep_epoch: Some(prep_epoch), prepared };
                        let _ = send_change.send((epoch, PlcChange::RequestedLimits(worker_attempt, delivery)));
                    }) {
                        attempt.finish("failed", format!("无法启动 PLC 限值准备：{error}"));
                    }
                }
                Ok(limit_links.limits.status(config_id, Some(request)))
            })();
            let response = match result {
                Ok(value) => json!({"id":id,"result":value}),
                Err((code, message)) => error_response(id, code, message),
            };
            if send_response(&output, &response).is_err() { break; }
            continue;
        }
        #[cfg(windows)]
        if let Some(request) = ConfigRead::admit(method, &backend, &params, develop_configuration, factory.armed()) {
            let admitted = request.and_then(|read| {
                config_read_pool.check_available()?;
                Ok((read, read_session_epoch(&read_epoch)?))
            });
            let (read, session) = match admitted {
                Ok(work) => work,
                Err((code, message)) => {
                    if send_response(&output, &error_response(id, code, message)).is_err() { break; }
                    continue;
                }
            };
            let db_path = backend.db_path.clone();
            let data_dir = develop_data_dir.clone();
            let worker_output = Arc::clone(&output);
            let session_gate = Arc::clone(&device_write_gate);
            let mirror = Arc::clone(&read_epoch);
            let worker_resources = Arc::clone(&resources);
            let worker_input = Arc::clone(&input_closed);
            let golden_editor = Arc::clone(&golden_editor);
            let worker_id = id.clone();
            let operation = method.to_owned();
            let (failure_code, panic_message) = match method {
                "develop.factory_protocol_status" => ("PLC_PROTOCOL_ERROR", "PLC 协议准备异常结束"),
                "test.check_config" => ("BACKEND_ERROR", "配置检查异常终止"),
                _ => ("BACKEND_ERROR", "配置读取异常终止"),
            };
            let worker = config_read_pool.submit(move |permit| {
                let result = std::panic::catch_unwind(|| {
                    let check_cancelled = || {
                        if read_session_epoch(&mirror)? != session {
                            return Err(("AUTH_SESSION_CHANGED", "登录会话已变化，请重新操作".into()));
                        }
                        if worker_input.load(Ordering::Acquire) {
                            return Err(("SHUTTING_DOWN", "应用正在关闭".into()));
                        }
                        Ok(())
                    };
                    check_cancelled()?;
                    let result = read.run(&operation, params, &db_path, develop_configuration, &data_dir,
                        &worker_resources, &golden_editor, session);
                    check_cancelled()?;
                    result
                });
                let response = match result {
                    Ok(Ok(value)) => json!({"id":worker_id,"result":value}),
                    Ok(Err((code, message))) => error_response(worker_id, code, message),
                    Err(_) => error_response(worker_id, failure_code, panic_message),
                };
                publish_snapshot_result(&worker_output, &session_gate, session, permit, response);
            });
            if let Err(error) = worker {
                if send_response(&output, &error_response(id, failure_code, format!("无法启动配置读取：{error}"))).is_err() { break; }
            }
            continue;
        }
        #[cfg(windows)]
        if matches!(method, "plc.process_status" | "plc.process_save"
            | "plc.process_set_link" | "plc.process_read_start" | "plc.process_read_status") {
            let result = (|| {
                if method == "plc.process_status" {
                    authorize_test_configuration(&backend)?;
                    return Ok(process_plc.status());
                }
                golden_rpc::authorize(&backend)?;
                if method == "plc.process_read_status" {
                    let revision = plc_settings::revision(&params["revision"])?;
                    let request = import_audio_rpc::identifier(&params["request_id"], "工艺参数读取编号无效")?;
                    return process_plc.read_status(revision, request);
                }
                let develop_process_busy = {
                    #[cfg(all(windows, feature = "production-audio"))]
                    { develop_configuration && develop_factory.in_use() && method == "plc.process_save" }
                    #[cfg(not(all(windows, feature = "production-audio")))]
                    { false }
                };
                if (!develop_configuration && factory.armed()) || develop_process_busy {
                    return Err(("FACTORY_ARMED", "PLC 正在监听，请先停止监听".into()));
                }
                snapshot_workers.check_available()?;
                let _lease = resources.begin(if method == "plc.process_save" { Work::Storage } else { Work::DatabaseRead })?;
                let revision = plc_settings::revision(&params["revision"])?;
                match method {
                    "plc.process_save" => {
                        let (snapshot, changed) = process_plc_settings::save(&backend.db_path, revision, &params["settings"])
                            .inspect_err(|(code, _)| {
                                if *code == "COMMIT_UNCERTAIN" {
                                    process_plc.configuration_uncertain();
                                }
                            })?;
                        let mut response = snapshot.wire();
                        response["changed"] = json!(changed);
                        process_plc.saved(snapshot);
                        Ok(response)
                    }
                    "plc.process_set_link" => {
                        let connected = params["connected"].as_bool()
                            .ok_or(("INVALID_ARGUMENT", "需要指定工艺 PLC 连接状态".into()))?;
                        let snapshot = process_plc_settings::inspect(&backend.db_path)?;
                        process_plc.set_connected(snapshot, revision, connected)
                    }
                    "plc.process_read_start" => {
                        let request = import_audio_rpc::identifier(&params["request_id"], "工艺参数读取编号无效")?;
                        let snapshot = process_plc_settings::inspect(&backend.db_path)?;
                        if snapshot.revision != revision { return Err(process_plc::stale()); }
                        process_plc.read_start(revision, request)
                    }
                    _ => unreachable!("recognized process PLC method"),
                }
            })();
            let response = match result {
                Ok(value) => json!({"id":id,"result":value}),
                Err((code, message)) => error_response(id, code, message),
            };
            if send_response(&output, &response).is_err() { break; }
            continue;
        }
        #[cfg(windows)]
        if matches!(
            method,
            "plc.torque_config_save" | "plc.torque_rule_save"
                | "plc.torque_rule_delete"
        ) {
            let result = (|| {
                golden_rpc::authorize(&backend)?;
                let links = if develop_configuration { develop_standby.links_mut() } else { &mut plc_links };
                let torque_plc_id = if method == "plc.torque_config_save" {
                    apply_plc_changes(links, &receive_plc_change, session_epoch);
                    check_plc_limit_edit(&limit_layout, links, method, &params)?
                } else {
                    None
                };
                snapshot_workers.check_available()?;
                let _lease = resources.begin(Work::Storage)?;
                match (method, torque_plc_id) {
                    ("plc.torque_config_save", Some(plc_id)) => {
                        let mutation = limit_layout.reserve_mutation();
                        let result = develop_torque::config_save(&backend.db_path, plc_id, &params, Some(&develop_data_dir));
                        mutation.settle(matches!(&result, Ok(_) | Err(("COMMIT_UNCERTAIN", _))), || {
                            links.limits.cancel_profile(plc_id);
                        });
                        result
                    }
                    ("plc.torque_rule_save", _) => develop_torque::rule_save(&backend.db_path, &params),
                    ("plc.torque_rule_delete", _) => {
                        develop_torque::rule_delete(&backend.db_path, &params)
                    }
                    _ => unreachable!("recognized torque RPC"),
                }
            })();
            let response = match result {
                Ok(value) => json!({"id":id,"result":value}),
                Err((code, message)) => error_response(id, code, message),
            };
            if send_response(&output, &response).is_err() { break; }
            continue;
        }
        #[cfg(windows)]
        if matches!(method, "test.partial_analysis_status" | "test.analysis_spectrum_csv") {
            enum Read {
                Partial(capture_rpc::PartialAnalysisStatus),
                Spectrum(capture_rpc::RecordingSpectrumTarget, spectrum_csv_rpc::SpectrumCsvRequest),
            }
            let failure = if method == "test.analysis_spectrum_csv" { "无法导出录音图表" } else { "无法显示早停分析" };
            let admitted = (|| {
                let target = if method == "test.analysis_spectrum_csv" {
                    let request = spectrum_csv_rpc::SpectrumCsvRequest::parse(&params)?;
                    Read::Spectrum(recording.spectrum_target(&backend, &params, &resources)?, request)
                } else {
                    Read::Partial(recording.partial_analysis_target(&backend, &params)?)
                };
                partial_status_workers.check_available()?;
                Ok((target, device_write_epoch(&device_write_gate)?))
            })();
            let (target, epoch) = match admitted {
                Ok(value) => value,
                Err((code, message)) => {
                    if send_response(&output, &error_response(id, code, message)).is_err() { break; }
                    continue;
                }
            };
            let worker_output = Arc::clone(&output);
            let session_gate = Arc::clone(&device_write_gate);
            let worker_resources = Arc::clone(&resources);
            let worker_id = id.clone();
            let worker = partial_status_workers.submit(move |permit| {
                // Expand and encode charts away from the capture/PLC loop
                // and before taking the login gate.
                let encoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let result = match &target {
                        Read::Partial(target) => target.read(),
                        Read::Spectrum(target, request) => target.read(request, &worker_resources),
                    };
                    let response = match result {
                        Ok(result) => json!({"id":worker_id,"result":result}),
                        Err((code, message)) => error_response(worker_id.clone(), code, message),
                    };
                    encode_response(&response, MAX_RESPONSE_BYTES)
                }));
                let session = device_write_guard(&session_gate, epoch);
                let current = match &session {
                    Ok(_) => match &target {
                        Read::Partial(target) => target.revalidate(),
                        Read::Spectrum(target, _) => target.revalidate(&worker_resources),
                    },
                    Err(error) => Err(error.clone()),
                };
                drop(permit);
                let _ = match (current, encoded) {
                    (Ok(()), Ok(Ok(bytes))) => send_encoded_response(&worker_output, &bytes),
                    (Err((code, message)), _) => send_response(&worker_output, &error_response(worker_id, code, message)),
                    _ => send_response(&worker_output, &error_response(worker_id, "BACKEND_ERROR", failure)),
                };
            });
            if let Err(error) = worker {
                if send_response(&output, &error_response(id, "BACKEND_ERROR", format!("{failure}：{error}"))).is_err() { break; }
            }
            continue;
        }
        #[cfg(windows)]
        if matches!(method, "capture.prepare" | "capture.trigger" | "capture.stop" | "capture.status"
            | "test.start_manual" | "test.start_scan" | "test.stop_manual" | "test.capture_status" | "test.analysis_status" | "test.live_preview") {
            let result = (|| {
                let before_capture = || {
                    if matches!(method, "test.start_manual" | "test.start_scan") {
                        playback.release_dataset_for_capture(CAPTURE_RELEASE_TIMEOUT)?;
                    }
                    reports.yield_for_capture(CAPTURE_RELEASE_TIMEOUT)?;
                    deletion.yield_for_capture(CAPTURE_RELEASE_TIMEOUT)?;
                    playback.release_clip_for_capture(CAPTURE_RELEASE_TIMEOUT)?;
                    import_audio_editor.cancel_active();
                    Ok(())
                };
                if method == "test.start_scan" {
                    return recording.start_scan(&backend, &params, &resources,
                        |arm_id, config_ids| factory.check_scan_start(arm_id, config_ids, &params), before_capture);
                }
                if method == "test.start_manual" && factory.armed() {
                    factory.check_manual_start(config_check_request(&backend, &params)?, &params)?;
                }
                recording.call(method, &backend, &params, &resources, before_capture)
            })();
            if result.is_ok() && matches!(method, "test.start_manual" | "test.start_scan" | "capture.prepare") {
                if method != "capture.prepare" {
                    factory.local_started();
                }
                import_audio_editor.cancel_active();
            }
            let response = match result {
                Ok(value) => json!({"id":id,"result":value}),
                Err((code, message)) => error_response(id, code, message),
            };
            let sent = if method == "test.analysis_status" {
                encode_analysis_status(response).map_err(io::Error::other)
                    .and_then(|encoded| send_encoded_response(&output, &encoded))
            } else {
                send_response(&output, &response)
            };
            if sent.is_err() { break; }
            continue;
        }
        #[cfg(windows)]
        if matches!(method, "test.record_review_open" | "test.partial_review_open" | "test.recovered_partial_review_open") {
            let result = (|| {
                if !capture_rpc::MANUAL_CAPTURE_AVAILABLE {
                    return Err(("FEATURE_UNAVAILABLE", "当前构建未启用录音复核".into()));
                }
                if method == "test.recovered_partial_review_open" {
                    authorize_record_maintenance(&backend)?;
                } else {
                    authorize_test_configuration(&backend)?;
                }
                let epoch = device_write_epoch(&device_write_gate)?;
                let analysis_id = import_audio_rpc::identifier(&params["analysis_id"], "录音复核任务无效")?;
                match method {
                    "test.recovered_partial_review_open" => {
                        let request_id = golden_rpc::text(&params, "request_id", "早停录音请求 ID 无效")?;
                        import_audio_editor.start_recovered_partial(epoch, backend.db_path.clone(), request_id, analysis_id, &resources)
                    }
                    "test.partial_review_open" => {
                        let target = recording.partial_review_target(&params)?;
                        import_audio_editor.start_partial(epoch, backend.db_path.clone(), target, analysis_id, &resources)
                    }
                    _ => {
                        let target = recording.review_target(&params)?;
                        import_audio_editor.start_recorded(epoch, backend.db_path.clone(), target, analysis_id, &resources)
                    }
                }
            })();
            let response = match result {
                Ok(value) => json!({"id":id,"result":value}),
                Err((code, message)) => error_response(id, code, message),
            };
            if send_response(&output, &response).is_err() { break; }
            continue;
        }
        #[cfg(windows)]
        if matches!(method, "test.import_audio_play_clip" | "test.import_audio_clip_status" | "test.import_audio_stop_clip") {
            let result = (|| {
                authorize_test_configuration(&backend)?;
                let epoch = device_write_epoch(&device_write_gate)?;
                playback.call_import(method, epoch, &params, &import_audio_editor, &resources, &output)
            })();
            let response = match result {
                Ok(value) => json!({"id":id,"result":value}),
                Err((code, message)) => error_response(id, code, message),
            };
            if send_response(&output, &response).is_err() { break; }
            continue;
        }
        #[cfg(windows)]
        if develop_configuration && matches!(method, "develop.playback_start" | "develop.playback_stop" | "develop.playback_status") {
            let result = (|| {
                authorize_test_configuration(&backend)?;
                let session = session_epoch.ok_or(("UNAUTHENTICATED", "请先登录".into()))?;
                let run_db_path = develop_run_db.clone();
                playback.call_develop(method, session, &params, &run_db_path, &resources, &output)
            })();
            #[cfg(all(windows, feature = "production-audio"))]
            release_idle_monitor_on_admission(method, &result, || {
                develop_recording.release_idle_monitor_grace();
            });
            let response = match result {
                Ok(value) => json!({"id":id,"result":value}),
                Err((code, message)) => error_response(id, code, message),
            };
            if send_response(&output, &response).is_err() { break; }
            continue;
        }
        #[cfg(windows)]
        if matches!(method, "records.play" | "records.stop_playback" | "records.playback_status") {
            let result = playback.call(method, backend.user.as_ref().map(|(_, role)| role.as_str()),
                &params, &backend.db_path, &resources, &output);
            let response = match result {
                Ok(value) => json!({"id":id,"result":value}),
                Err((code, message)) => error_response(id, code, message),
            };
            if send_response(&output, &response).is_err() { break; }
            continue;
        }
        #[cfg(windows)]
        if matches!(method, "auth.login" | "auth.logout") {
            #[cfg(all(windows, feature = "production-audio"))]
            if !develop_factory.try_shutdown(&mut develop_standby, std::time::Duration::from_secs(2)) {
                if send_response(&output, &error_response(id, "FACTORY_STOPPING", "PLC 工位正在关闭，请稍后切换用户")).is_err() { break; }
                continue;
            }
            if let Err((code, message)) = recording.authorize_login_change(std::time::Duration::from_secs(2)) {
                if send_response(&output, &error_response(id, code, message)).is_err() { break; }
                continue;
            }
            dataset_eval.revoke_session();
            archive_ai.revoke_session();
            playback.revoke_session();
            #[cfg(all(windows, feature = "production-audio"))]
            develop_recording.stop_session();
            #[cfg(all(windows, feature = "production-audio"))]
            develop_analysis.stop_session();
            plc_links.end_session();
            develop_standby.end_session();
            process_plc.end_session();
            recording.end_login();
            calibration.revoke();
            deletion.revoke_session();
            reports.revoke();
        }
        #[cfg(windows)]
        if let Some(editor) = SnapshotEditor::for_method(method) {
            let admitted = (|| {
                if matches!(editor, SnapshotEditor::DevelopGlobal) && !develop_configuration {
                    return Err(("INVALID_SCHEMA", "此操作需要 develop 配置库".into()));
                }
                if matches!(editor, SnapshotEditor::ImportAudio) {
                    authorize_test_configuration(&backend)?;
                } else {
                    golden_rpc::authorize(&backend)?;
                }
                if mutates_plc_layout(method) || edits_plc_limits(method) {
                    let links = if develop_configuration { develop_standby.links_mut() } else { &mut plc_links };
                    apply_plc_changes(links, &receive_plc_change, session_epoch);
                    check_plc_limit_edit(&limit_layout, links, method, &params)?;
                }
                if matches!(editor, SnapshotEditor::PlcSettings | SnapshotEditor::CurrentMeter | SnapshotEditor::Metrics | SnapshotEditor::Scan | SnapshotEditor::DashboardLayout | SnapshotEditor::DeleteConfig) {
                    snapshot_workers.check_available()?;
                }
                let (epoch, mut ticket) = config_picker_ticket(&device_write_gate)?;
                if matches!(method, "test.import_audio_picker_ticket" | "test.import_audio_open_source") {
                    let config_id = config_check_request(&backend, &params)?;
                    if resources.capture_active() {
                        return Err(("CAPTURE_BUSY", "请在录音保存后导入音频".into()));
                    }
                    ticket.push_str(&format!(":import:{config_id}"));
                }
                if matches!(method, "config.golden_open_source" | "config.package_open_import" | "test.import_audio_open_source")
                    && params["ticket"].as_str() != Some(ticket.as_str()) {
                    return Err(("AUTH_SESSION_CHANGED", "文件选择所属的登录会话已变化".into()));
                }
                Ok((epoch, ticket))
            })();
            let (epoch, ticket) = match admitted {
                Ok(args) => args,
                Err((code, message)) => {
                    if send_response(&output, &error_response(id, code, message)).is_err() { break; }
                    continue;
                }
            };
            if matches!(method, "config.golden_picker_ticket" | "config.package_picker_ticket" | "test.import_audio_picker_ticket") {
                if send_response(&output, &json!({"id":id,"result":{"ticket":ticket}})).is_err() { break; }
                continue;
            }
            if method == "ai.package_dir_picker_scope" {
                let response = match resources.begin(Work::DatabaseRead) {
                    Ok(_lease) => json!({"id":id,"result":{"session":ticket}}),
                    Err((code,message)) => error_response(id, code, message),
                };
                if send_response(&output, &response).is_err() { break; }
                continue;
            }
            if matches!(method, "config.golden_release_source" | "config.package_release" | "test.import_audio_release") {
                let field = if matches!(editor, SnapshotEditor::Package) { "token" } else { "source_token" };
                let result = golden_rpc::text(&params, field, "文件选择无效").and_then(|token| {
                    Ok(match method {
                        "config.golden_release_source" => golden_editor.release(epoch, token),
                        "config.package_release" => package_editor.release(epoch, token),
                        _ if params.get("request_id").is_some() => {
                            if params.get("audio_data_id").is_some() {
                                return Err(("INVALID_ARGUMENT", "录音复核身份无效".into()));
                            }
                            let request_id = golden_rpc::text(&params, "request_id", "早停录音请求 ID 无效")?;
                            if params.get("recording_job_id").is_some() {
                                let job_id = golden_rpc::text(&params, "recording_job_id", "录音任务 ID 无效")?;
                                import_audio_editor.release_partial(epoch, token, job_id, request_id)
                            } else {
                                import_audio_editor.release_recovered_partial(epoch, token, request_id)
                            }
                        }
                        _ if params.get("recording_job_id").is_some() || params.get("audio_data_id").is_some() => {
                            let job_id = golden_rpc::text(&params, "recording_job_id", "录音任务 ID 无效")?;
                            let audio_id = golden_rpc::text(&params, "audio_data_id", "录音记录 ID 无效")?;
                            import_audio_editor.release_recorded(epoch, token, job_id, audio_id)
                        }
                        _ => import_audio_editor.release(epoch, token),
                    })
                });
                let response = match result {
                    Ok(data) => json!({"id":id,"result":data}),
                    Err((code, message)) => error_response(id, code, message),
                };
                if send_response(&output, &response).is_err() { break; }
                continue;
            }
            if let Err((code, message)) = snapshot_workers.check_available() {
                if send_response(&output, &error_response(id, code, message)).is_err() { break; }
                continue;
            }
            let db_path = backend.db_path.clone();
            let worker_output = Arc::clone(&output);
            let session_gate = Arc::clone(&device_write_gate);
            let worker_resources = Arc::clone(&resources);
            let golden_editor = Arc::clone(&golden_editor);
            let package_editor = Arc::clone(&package_editor);
            let import_audio_editor = Arc::clone(&import_audio_editor);
            let config_deletion = Arc::clone(&config_deletion);
            let send_plc_change = send_plc_change.clone();
            let develop_plc_changed = Arc::clone(&develop_plc_configuration_changed);
            let protocol_dir = develop_data_dir.clone();
            let edited_plc_id = if matches!(method, "plc.save_profile" | "plc.delete_profile") {
                plc_settings::id(&params["plc_id"]).ok()
            } else {
                None
            };
            let edited_limit_config = (edits_plc_limits(method) || method == "config.delete")
                .then(|| plc_limit_config_id(&params)).flatten();
            let edits_develop_binding = develop_configuration
                && (matches!(method, "plc.save_profile" | "plc.delete_profile" | "config.update_plc")
                    || (method == "config.update_develop_global" && params["plc"].is_object()));
            let mutation = mutates_plc_layout(method).then(|| limit_layout.reserve_mutation());
            let limit_prep = edits_plc_limits(method).then(|| limit_layout.reserve_prep());
            let writes = matches!(method, "config.golden_apply" | "config.package_apply" | "config.update_input" | "config.update_develop_global" | "config.update_channel_metrics"
                | "plc.save_profile" | "plc.delete_profile" | "config.update_plc" | "config.update_current_meter" | "config.update_output" | "config.update_scan" | "config.update_ai" | "config.rename"
                | "ai.save_toolchain" | "ai.delete_toolchain" | "config.update_dashboard_layout" | "config.delete");
            let worker_id = id.clone();
            let method = method.to_owned();
            let work = move |permit| {
                let prepared = std::panic::catch_unwind(|| {
                    match editor {
                        SnapshotEditor::Golden => golden_editor.prepare(epoch, &method, params, &db_path, &worker_resources).map(PreparedSnapshotEdit::Golden),
                        SnapshotEditor::Package => package_editor.prepare(epoch, &method, params, &db_path, &worker_resources).map(PreparedSnapshotEdit::Package),
                        SnapshotEditor::Input if develop_configuration => Ok(PreparedSnapshotEdit::Settings(params)),
                        SnapshotEditor::Input => config_input_rpc::prepare(&method, params, &db_path, &worker_resources).map(PreparedSnapshotEdit::Input),
                        SnapshotEditor::Output => config_output_rpc::prepare(&method, params, &db_path, &worker_resources).map(PreparedSnapshotEdit::Output),
                        SnapshotEditor::Metrics => config_channel_metrics_rpc::prepare(&method, params, &db_path, &worker_resources).map(PreparedSnapshotEdit::Metrics),
                        SnapshotEditor::ImportAudio => import_audio_editor.prepare(epoch, &method, params, &db_path, &worker_resources).map(PreparedSnapshotEdit::ImportAudio),
                        SnapshotEditor::PlcSettings | SnapshotEditor::DevelopGlobal | SnapshotEditor::CurrentMeter | SnapshotEditor::Scan | SnapshotEditor::AiBinding
                        | SnapshotEditor::AiRegistry | SnapshotEditor::DashboardLayout | SnapshotEditor::DeleteConfig => Ok(PreparedSnapshotEdit::Settings(params)),
                    }
                });
                // Decoding is complete before locking the login epoch. Keep
                // the lock through commit and reply, as for manual judgment.
                let authorization = device_write_guard(&session_gate, epoch);
                let mut plc_change = None;
                let mut package_assets = package_rpc::PackageAssets::default();
                let result = match (&authorization, prepared) {
                    (Err(error), _) => Err(error.clone()),
                    (Ok(_), Ok(Ok(pending))) => {
                        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            match pending {
                                PreparedSnapshotEdit::Golden(pending) => pending.finish(&golden_editor, epoch, &db_path, &worker_resources),
                                PreparedSnapshotEdit::Package(pending) => pending.finish(&package_editor, epoch, &db_path, &worker_resources, &mut package_assets),
                                PreparedSnapshotEdit::Input(pending) => pending.finish(&db_path, &worker_resources),
                                PreparedSnapshotEdit::Output(pending) => pending.finish(&db_path, &worker_resources),
                                PreparedSnapshotEdit::Metrics(pending) => pending.finish(&db_path, &worker_resources),
                                PreparedSnapshotEdit::ImportAudio(pending) => pending.finish(&import_audio_editor, epoch, &worker_resources),
                                PreparedSnapshotEdit::Settings(params) => {
                                    let work = if matches!(editor, SnapshotEditor::DevelopGlobal) {
                                        Work::DeviceChange
                                    } else if writes {
                                        Work::Storage
                                    } else {
                                        Work::DatabaseRead
                                    };
                                    let _lease = worker_resources.begin(work)?;
                                    if matches!(editor, SnapshotEditor::DevelopGlobal) {
                                        develop_config_global::update(&db_path, params)
                                    } else if matches!(editor, SnapshotEditor::Input) {
                                        let config_id = positive_config_id(&params["config_id"])?;
                                        let mut connection = database::open_configuration(&db_path, false)
                                            .map_err(|detail| ("CONFIG_SNAPSHOT_ERROR", detail))?;
                                        let revision = params["revision"].as_str().ok_or(("INVALID_ARGUMENT", "请重新读取录音输入配置".into()))?;
                                        let input = serde_json::from_value(params["input"].clone())
                                            .map_err(|error| ("INVALID_ARGUMENT", error.to_string()))?;
                                        serde_json::to_value(develop_config_input::update(&mut connection, config_id, revision, input)?)
                                            .map_err(|error| ("CONFIG_SNAPSHOT_ERROR", error.to_string()))
                                    } else if matches!(editor, SnapshotEditor::CurrentMeter) {
                                        config_current_meter::call(&method, &db_path, &params)
                                    } else if matches!(editor, SnapshotEditor::Scan) {
                                        if develop_configuration {
                                            config_scan::call_develop(&method, &db_path, &params)
                                        } else {
                                            config_scan::call(&method, &db_path, &params)
                                        }
                                    } else if matches!(editor, SnapshotEditor::DashboardLayout) {
                                        config_dashboard_layout::call(&method, &db_path, &params)
                                    } else if matches!(editor, SnapshotEditor::DeleteConfig) {
                                        config_deletion.call(&method, epoch, &db_path, &params)
                                    } else if matches!(editor, SnapshotEditor::AiBinding) {
                                        ai_settings::call(&method, &db_path, &params)
                                    } else if matches!(editor, SnapshotEditor::AiRegistry) {
                                        ai_registry::call(&method, &db_path, &params)
                                    } else if develop_configuration && method.starts_with("plc.") {
                                        plc_settings::call_develop(&method, &db_path, &params, Some(&protocol_dir))
                                    } else if method.starts_with("plc.") {
                                        plc_settings::call(&method, &db_path, &params).map(|reply| {
                                            plc_change = reply.link_change;
                                            reply.value
                                        })
                                    } else if method == "config.rename" {
                                        save_config_name(&db_path, &method, &params)
                                    } else if develop_configuration {
                                        config_plc::call_develop(&method, &db_path, &params)
                                    } else {
                                        config_plc::call(&method, &db_path, &params)
                                    }
                                }
                            }
                        })) {
                            Ok(result) => result,
                            Err(_) if writes => Err(("COMMIT_UNCERTAIN", "配置保存结果待核对".into())),
                            Err(_) => Err(("BACKEND_ERROR", "无法完成配置操作".into())),
                        }
                    }
                    (Ok(_), Ok(Err(error))) => Err(error),
                    (Ok(_), Err(_)) => Err(("BACKEND_ERROR", "配置编辑读取异常终止".into())),
                };
                // config.update_plc settles its layout guard before freezing
                // the committed layout, while limit_prep stays reserved.
                if let Some(mutation) = mutation {
                    mutation.settle(matches!(&result, Ok(_) | Err(("COMMIT_UNCERTAIN", _))), || {
                        let _ = send_plc_change.send((epoch, PlcChange::LimitLayoutChanged(edited_plc_id)));
                    });
                }
                if matches!(&result, Err(("COMMIT_UNCERTAIN", _))) {
                    plc_change = edited_plc_id.map(plc_settings::LinkChange::Removed);
                }
                if edits_develop_binding
                    && (result.is_ok() || matches!(&result, Err(("COMMIT_UNCERTAIN", _)))) {
                    develop_plc_changed.store(true, Ordering::Release);
                    if matches!(method.as_str(), "plc.save_profile" | "plc.delete_profile") {
                        plc_change = edited_plc_id.map(plc_settings::LinkChange::Removed);
                    }
                }
                let registry_write = matches!(method.as_str(), "ai.save_toolchain" | "ai.delete_toolchain");
                let package_write = method == "config.package_apply";
                if (registry_write && result.is_ok())
                    || (package_write && result.as_ref().is_ok_and(|value|
                        matches!(value["ai_binding_status"].as_str(), Some("installed_toolchain" | "replaced_toolchain"))))
                    || ((registry_write || package_write) && matches!(&result, Err(("COMMIT_UNCERTAIN", _))))
                {
                    worker_resources.invalidate_ai_registry();
                }
                if let Some(change) = plc_change {
                    let _ = send_plc_change.send((epoch, PlcChange::Profile(change)));
                }
                let limit_change = match &result {
                    Ok(value) if method == "config.delete" && value["deleted"] == true => {
                        plc_limit_config_id(value).map(PlcChange::LimitsRevoked)
                    }
                    Ok(value) if limit_prep.is_some() && value["changed"] == true => {
                        limit_prep.zip(plc_limit_config_id(value)).map(|(reservation, config_id)| {
                            let delivery = LimitDelivery::prepare(reservation, || {
                                prepare_plc_limits(&worker_resources, &db_path, config_id, None, &protocol_dir)
                            });
                            PlcChange::automatic_limits(&method, develop_configuration, config_id, delivery)
                        })
                    }
                    Ok(value) if method == "config.package_apply" && value["status"] == "overwritten" => {
                        plc_limit_config_id(value).map(PlcChange::LimitsRevoked)
                    }
                    Err(("COMMIT_UNCERTAIN", _)) => edited_limit_config.map(PlcChange::LimitsRevoked),
                    _ => None,
                };
                if let Some(change) = limit_change {
                    let _ = send_plc_change.send((epoch, change));
                }
                #[cfg(all(windows, feature = "production-audio"))]
                if develop_configuration
                    && result.is_ok()
                    && matches!(
                        method.as_str(),
                        "config.update_input"
                            | "config.update_develop_global"
                            | "config.update_timing"
                            | "config.package_apply"
                            | "config.delete"
                    )
                    && !worker_resources.capture_active()
                {
                    worker_resources.resident_sources().retire_unused();
                }
                let response = match result {
                    Ok(data) => json!({"id":worker_id,"result":data}),
                    Err((code, message)) => error_response(worker_id, code, message),
                };
                drop(permit);
                let _ = send_response(&worker_output, &response);
                drop(authorization);
                drop(package_assets);
            };
            let worker = if writes { snapshot_workers.submit_with_kind(BusyKind::WriteOrExport, work) }
                else { snapshot_workers.submit(work) };
            if let Err(error) = worker {
                if send_response(&output, &error_response(id, "BACKEND_ERROR", format!("无法启动配置操作：{error}"))).is_err() { break; }
            }
            continue;
        }
        #[cfg(windows)]
        if matches!(method, "test.judgment_status" | "test.judge_manual") {
            let write = method == "test.judge_manual";
            let admitted = (|| {
                let target = recording.judgment_target(&backend, &params, write)?;
                snapshot_workers.check_available()?;
                Ok((target, device_write_epoch(&device_write_gate)?))
            })();
            let (target, session) = match admitted {
                Ok(permit) => permit,
                Err((code, message)) => {
                    if send_response(&output, &error_response(id, code, message)).is_err() { break; }
                    continue;
                }
            };
            let db_path = backend.db_path.clone();
            let worker_output = Arc::clone(&output);
            let session_gate = Arc::clone(&device_write_gate);
            let worker_resources = Arc::clone(&resources);
            let worker_id = id.clone();
            let work = move |permit| {
                let authorization = if write { device_write_guard(&session_gate, session).map(Some) } else { Ok(None) };
                let result = match &authorization {
                    Ok(_) => std::panic::catch_unwind(|| {
                        let _lease = worker_resources.begin(if write { Work::Storage } else { Work::DatabaseRead })?;
                        target.execute(&db_path)
                    }),
                    Err(error) => Ok(Err(error.clone())),
                };
                let response = match result {
                    Ok(Ok(data)) => json!({"id":worker_id,"result":data}),
                    Ok(Err((code, message))) => error_response(worker_id, code, message),
                    Err(_) if write => error_response(worker_id, "JUDGMENT_OUTCOME_UNKNOWN", "人工判定操作异常，提交结果待核对"),
                    Err(_) => error_response(worker_id, "JUDGMENT_ERROR", "无法确认已保存的判定"),
                };
                if let Ok(Some(_authorization)) = authorization {
                    // Keep commit and reply in the same login epoch. A
                    // concurrent logout must not turn a committed write
                    // into what appears to be a definite rejection.
                    drop(permit);
                    let _ = send_response(&worker_output, &response);
                } else {
                    publish_snapshot_result(&worker_output, &session_gate, session, permit, response);
                }
            };
            let worker = if write { snapshot_workers.submit_with_kind(BusyKind::WriteOrExport, work) }
                else { snapshot_workers.submit(work) };
            if let Err(error) = worker {
                if send_response(&output, &error_response(id, "BACKEND_ERROR", format!("无法启动判定操作：{error}"))).is_err() { break; }
            }
            continue;
        }
        #[cfg(windows)]
        if matches!(method, "capture.prefix_export_ticket" | "capture.prefix_publish") {
            let grant_only = method == "capture.prefix_export_ticket";
            let capture_generation = resources.capture_generation();
            let admitted = (|| {
                authorize_record_maintenance(&backend)?;
                if resources.capture_active() {
                    return Err(("CAPTURE_BUSY", "请在录音保存后导出恢复副本".into()));
                }
                if !grant_only {
                    recovery_readers.check_available()?;
                }
                let (session, ticket) = config_picker_ticket(&device_write_gate)?;
                if !grant_only && params["ticket"].as_str() != Some(ticket.as_str()) {
                    return Err(("AUTH_SESSION_CHANGED", "保存会话已变化，请重新选择路径".into()));
                }
                Ok((session, ticket))
            })();
            let (session, ticket) = match admitted {
                Ok(grant) => grant,
                Err((code, message)) => {
                    if send_response(&output, &error_response(id, code, message)).is_err() { break; }
                    continue;
                }
            };
            if grant_only {
                if send_response(&output, &json!({"id":id,"result":{"ticket":ticket}})).is_err() { break; }
                continue;
            }
            let db_path = backend.db_path.clone();
            let worker_output = Arc::clone(&output);
            let session_gate = Arc::clone(&device_write_gate);
            let worker_resources = Arc::clone(&resources);
            let worker_id = id.clone();
            let worker = recovery_readers.submit(move |permit| {
                let _background = runtime_resources::BackgroundIo::enter();
                let changed = Arc::clone(&worker_resources);
                let copy_session = Arc::clone(&session_gate);
                let cancelled = move || {
                    changed.capture_generation() != capture_generation
                        || match device_write_epoch(&copy_session) {
                            Ok(epoch) => epoch != session,
                            Err(("BACKEND_BUSY", _)) => false,
                            Err(_) => true,
                        }
                };
                let staged = std::panic::catch_unwind(|| {
                    capture_rpc::stage_recovered_prefix(&db_path, &params, cancelled)
                });
                let mut authorization = None;
                let result = match staged {
                    Ok(Ok(staged)) => match device_write_guard(&session_gate, session) {
                        Ok(guard) if worker_resources.capture_generation() == capture_generation => {
                            // The export may now complete its handle rename.
                            // Capture never waits for this filesystem call.
                            authorization = Some(guard);
                            staged.publish().map(|saved| json!({
                                "cancelled":false,
                                "target_path":saved.target,
                                "durable_frames":saved.frames.to_string(),
                                "sample_rate":saved.sample_rate,
                                "sha256":capture_rpc::recovery_sha256(&saved.sha256),
                            })).map_err(capture_rpc::prefix_error)
                        }
                        Ok(guard) => {
                            drop(guard);
                            Err(("RECOVERY_CANCELLED", "新录音已接管，恢复副本导出已取消".into()))
                        }
                        Err(error) => Err(error),
                    },
                    Ok(Err(error)) => Err(error),
                    Err(_) => Err(("RECOVERY_PREFIX_ERROR", "无法准备录音恢复副本".into())),
                };
                let response = match result {
                    Ok(data) => json!({"id":worker_id,"result":data}),
                    Err((code, message)) => error_response(worker_id, code, message),
                };
                if let Some(_authorization) = authorization {
                    drop(permit);
                    let _ = send_response(&worker_output, &response);
                } else {
                    publish_snapshot_result(&worker_output, &session_gate, session, permit, response);
                }
            });
            if let Err(error) = worker {
                if send_response(&output, &error_response(id, "BACKEND_ERROR", format!("无法启动前缀导出：{error}"))).is_err() { break; }
            }
            continue;
        }
        #[cfg(windows)]
        if (method == "records.list" && database::barcode_regex_pattern(&params).is_some())
            || matches!(method, "capture.recovery_lookup" | "capture.live_recovery_lookup" | "capture.raw_recovery_lookup"
                | "capture.projected_recovery_lookup" | "capture.partial_recovery_page"
                | "capture.pending_recovery_page") {
            let exact_recovery = method == "capture.recovery_lookup";
            let live_pcm = method == "capture.live_recovery_lookup";
            let raw_pcm = method == "capture.raw_recovery_lookup";
            let projected_pcm = method == "capture.projected_recovery_lookup";
            let partial_page = method == "capture.partial_recovery_page";
            let pending_page = method == "capture.pending_recovery_page";
            let recovery = exact_recovery || live_pcm || raw_pcm || projected_pcm || partial_page || pending_page;
            let capture_generation = resources.capture_generation();
            // Reading historical receipts must leave the factory admission
            // fence and current early-stop status worker available.
            let readers = if recovery { &mut recovery_readers } else { &mut snapshot_workers };
            let admitted = (|| {
                match backend.user.as_ref().map(|(_, role)| role.as_str()) {
                    None => return Err(("UNAUTHENTICATED", "请先登录".into())),
                    Some("管理员" | "工程师") => {},
                    _ => return Err(("FORBIDDEN", "当前用户没有访问历史录音的权限".into())),
                }
                readers.check_available()?;
                device_write_epoch(&device_write_gate)
            })();
            let session = match admitted {
                Ok(permit) => permit,
                Err((code, message)) => {
                    if send_response(&output, &error_response(id, code, message)).is_err() { break; }
                    continue;
                }
            };
            let db_path = backend.db_path.clone();
            let worker_output = Arc::clone(&output);
            let session_gate = Arc::clone(&device_write_gate);
            let worker_resources = Arc::clone(&resources);
            let worker_id = id.clone();
            let worker = readers.submit(move |permit| {
                let result = std::panic::catch_unwind(|| {
                    if recovery {
                        let _background = runtime_resources::BackgroundIo::enter();
                        let recovery_session = Arc::clone(&session_gate);
                        let lookup_resources = Arc::clone(&worker_resources);
                        let cancelled = move || {
                            capture_generation & 1 == 1
                                || lookup_resources.capture_generation() != capture_generation
                                || match device_write_epoch(&recovery_session) {
                                    Ok(active) => active != session,
                                    Err(("BACKEND_BUSY", _)) => false,
                                    Err(_) => true,
                                }
                        };
                        let capture_started = || ("CAPTURE_BUSY", "请在录音保存后查询录音恢复记录".into());
                        if capture_generation & 1 == 1 || worker_resources.capture_generation() != capture_generation {
                            return Err(capture_started());
                        }
                        let found = if pending_page {
                            capture_rpc::pending_recovery_page(&db_path, &params, cancelled)
                        } else if partial_page {
                            import_audio_rpc::partial_recovery_page(&db_path, &params, &worker_resources,
                                cancelled)
                        } else if live_pcm {
                            capture_rpc::lookup_live_pcm(&db_path, &params, cancelled)
                        } else if raw_pcm {
                            capture_rpc::lookup_raw_pcm(&db_path, &params, cancelled)
                        } else if projected_pcm {
                            capture_rpc::lookup_projected_pcm(&db_path, &params, cancelled)
                        } else {
                            capture_rpc::lookup_saved(&db_path, &params, cancelled)
                        };
                        if worker_resources.capture_generation() != capture_generation { return Err(capture_started()); }
                        return found;
                    }
                    let _lease = worker_resources.begin(Work::DatabaseRead)?;
                    let db = database::open(&db_path).map_err(|error| ("DATABASE_ERROR", error))?;
                    database::records(&db, &params).map_err(|error| ("DATABASE_ERROR", error))
                });
                let response = match result {
                    Ok(Ok(data)) => json!({"id":worker_id,"result":data}),
                    Ok(Err((code, message))) => error_response(worker_id, code, message),
                    Err(_) => error_response(worker_id, "BACKEND_ERROR", "录音查询异常终止"),
                };
                publish_snapshot_result(&worker_output, &session_gate, session, permit, response);
            });
            if let Err(error) = worker {
                if send_response(&output, &error_response(id,"BACKEND_ERROR",format!("无法启动录音查询：{error}"))).is_err() { break; }
            }
            continue;
        }
        #[cfg(windows)]
        if method == "test.dashboard_layout" {
            let admitted = (|| {
                let config_id = config_check_request(&backend, &params)?;
                if !develop_configuration && resources.capture_active() {
                    return Err(("CAPTURE_BUSY", "请在录音保存后读取结果布局".into()));
                }
                layout_readers.check_available()?;
                Ok((config_id, read_session_epoch(&read_epoch)?))
            })();
            let (config_id, session) = match admitted {
                Ok(work) => work,
                Err((code, message)) => {
                    if send_response(&output, &error_response(id, code, message)).is_err() { break; }
                    continue;
                }
            };
            let db_path = backend.db_path.clone();
            let worker_output = Arc::clone(&output);
            let session_gate = Arc::clone(&device_write_gate);
            let worker_resources = Arc::clone(&resources);
            let expected_generation = params.get("config_generation").cloned();
            let yield_to_capture = !develop_configuration;
            let worker_id = id.clone();
            // Automatic presentation reads do not enter capture admission or the editor fence.
            let worker = layout_readers.submit(move |permit| {
                let result = std::panic::catch_unwind(|| {
                    let _background = runtime_resources::BackgroundIo::enter();
                    config_dashboard_layout::read_presentation(&db_path, config_id, expected_generation.as_ref(),
                        move || yield_to_capture && worker_resources.capture_active())
                });
                let response = match result {
                    Ok(Ok(data)) => json!({"id":worker_id,"result":data}),
                    Ok(Err((code, message))) => error_response(worker_id, code, message),
                    Err(_) => error_response(worker_id, "BACKEND_ERROR", "结果布局读取异常终止"),
                };
                publish_snapshot_result(&worker_output, &session_gate, session, permit, response);
            });
            if let Err(error) = worker {
                if send_response(&output, &error_response(id, "BACKEND_ERROR", format!("无法启动结果布局读取：{error}"))).is_err() { break; }
            }
            continue;
        }
        #[cfg(windows)]
        if method == "devices.bind" {
            let host = match device_request(&backend, &params) {
                Ok(host) => host,
                Err((code,message)) => { if send_response(&output, &error_response(id, code, message)).is_err() { break; } continue; }
            };
            let hardware_id = match params.get("hardware_id").and_then(Value::as_i64).filter(|n| *n > 0) {
                Some(value) => value,
                None => { if send_response(&output, &error_response(id, "INVALID_ARGUMENT", "输入硬件 ID 无效")).is_err() { break; } continue; }
            };
            let device_id = match params.get("device_id").and_then(Value::as_str).filter(|value| !value.trim().is_empty()) {
                Some(value) => value.to_owned(),
                None => { if send_response(&output, &error_response(id, "INVALID_ARGUMENT", "请选择系统输入设备")).is_err() { break; } continue; }
            };
            let revision_token = match params.get("revision").and_then(Value::as_str).filter(|value| !value.is_empty()) {
                Some(value) => value,
                None => { if send_response(&output, &error_response(id, "STALE_BINDING_CONFIRMATION", "请重新读取设备和校准状态" )).is_err() { break; } continue; }
            };
            if params.get("confirm_calibration").and_then(Value::as_bool) != Some(true) {
                if send_response(&output, &error_response(id, "CALIBRATION_CONFIRMATION_REQUIRED", "请先确认现有通道校准适用于所选设备")).is_err() { break; }
                continue;
            }
            let (expected_session, revision) = match validate_binding_revision(&device_write_gate, revision_token) {
                Ok(value) => value,
                Err((code,message)) => { if send_response(&output, &error_response(id, code, message)).is_err() { break; } continue; }
            };
            let lease = match resources.begin(Work::DeviceChange) {
                Ok(lease) => lease,
                Err((code, message)) => { if send_response(&output, &error_response(id, code, message)).is_err() { break; } continue; }
            };
            let db_path = backend.db_path.clone();
            let worker_output = Arc::clone(&output);
            let write_gate = Arc::clone(&device_write_gate);
            let worker_id = id.clone();
            match thread::Builder::new().name("device-bind".into()).spawn(move || {
                let result = std::panic::catch_unwind(|| -> Result<Value, (&'static str, String)> {
                    lease.prepare_driver()?;
                    let devices = jingchen_backend::cpal_input::enumerate(host).map_err(|e| ("DEVICE_ERROR", e))?;
                    let mut matching = devices.into_iter().filter(|device| device.id == device_id);
                    let device = matching.next().ok_or(("DEVICE_ERROR", "系统输入设备不存在或已断开".into()))?;
                    if matching.next().is_some() { return Err(("DEVICE_ERROR", "系统返回了重复的设备 ID，无法安全确定输入设备".into())); }
                    let _write_guard = device_write_guard(&write_gate, expected_session)?;
                    let mut db = database::open_writable(&db_path).map_err(|e| ("DATABASE_ERROR", e))?;
                    let saved = hardware_assets::legacy_device(&db, hardware_id)?;
                    let supported = device.formats.iter().any(|format| format.channels == saved.channels
                        && format.min_sample_rate <= saved.sample_rate && saved.sample_rate <= format.max_sample_rate
                        && matches!(format.sample_format.as_str(), "F32" | "F64" | "I8" | "I16" | "I24" | "I32" | "U8" | "U16" | "U24" | "U32"));
                    if !supported { return Err(("HARDWARE_MISMATCH", "所选设备不支持已保存的采样率和通道数".into())); }
                    let hostapi = classic_hostapi(host)?;
                    let machine_fingerprint = auth::device_binding_fingerprint().map_err(|e| ("AUTH_DEVICE_ERROR", e))?;
                    let identity = hardware_assets::InputIdentity { name:device.name, hostapi:hostapi.into(), sample_rate:saved.sample_rate, channels:saved.channels,
                        device_id:device.id, machine_fingerprint };
                    hardware_assets::bind(&mut db, hardware_id, &identity, true, &revision)
                });
                let response = match result {
                    Ok(Ok(value)) => json!({"id":worker_id,"result":value}),
                    Ok(Err((code,message))) => error_response(worker_id, code, message),
                    Err(_) => error_response(worker_id, "DEVICE_ERROR", "绑定输入设备时异常终止"),
                };
                drop(lease);
                let _ = send_response(&worker_output, &response);
            }) {
                Ok(worker) => device_workers.push(worker),
                Err(error) => { if send_response(&output, &error_response(id, "DEVICE_ERROR", format!("无法启动设备检查：{error}"))).is_err() { break; } }
            }
            continue;
        }
        #[cfg(windows)]
        if method == "devices.add" || (develop_configuration && method == "devices.register_managed_input") {
            let register_managed = method == "devices.register_managed_input";
            let request = (|| {
                if register_managed { authorize_record_maintenance(&backend)?; }
                device_add_request(&backend, &params)
            })();
            let (host, device_id, alias, rate, channels) = match request {
                Ok(request) => request,
                Err((code, message)) => { if send_response(&output, &error_response(id, code, message)).is_err() { break; } continue; }
            };
            let expected_session = match device_write_epoch(&device_write_gate) {
                Ok(value) => value,
                Err((code,message)) => { if send_response(&output, &error_response(id, code, message)).is_err() { break; } continue; }
            };
            let lease = match resources.begin(Work::DeviceChange) {
                Ok(lease) => lease,
                Err((code, message)) => { if send_response(&output, &error_response(id, code, message)).is_err() { break; } continue; }
            };
            let db_path = backend.db_path.clone();
            let worker_output = Arc::clone(&output);
            let write_gate = Arc::clone(&device_write_gate);
            let worker_id = id.clone();
            let data = develop_data_dir.clone();
            match thread::Builder::new().name("device-add".into()).spawn(move || {
                let result = std::panic::catch_unwind(|| -> Result<Value, (&'static str, String)> {
                    if host != jingchen_backend::cpal_input::HostKind::Dyblue {
                        lease.prepare_driver()?;
                    }
                    let devices = develop_native_binding::enumerate_inputs(&data, host, Some(&device_id))?;
                    if register_managed {
                        let _session = device_write_guard(&write_gate, expected_session)?;
                        let request = develop_managed_input_write::RegisterInput {
                            alias, host, device_id, sample_rate_hz: rate, input_channels: channels,
                        };
                        let asset = develop_managed_input_write::register_enriched(&db_path, &data, &request, &devices)?;
                        return Ok(json!({"managed_input":asset}));
                    }
                    let mut matching = devices.into_iter().filter(|device| device.id == device_id);
                    let device = matching.next().ok_or(("DEVICE_ERROR", "系统输入设备不存在或已断开".into()))?;
                    if matching.next().is_some() { return Err(("DEVICE_ERROR", "系统返回了重复的设备 ID，无法安全确定输入设备".into())); }
                    let supported = device.formats.iter().any(|format| format.channels == channels
                        && format.min_sample_rate <= rate && rate <= format.max_sample_rate
                        && matches!(format.sample_format.as_str(), "F32" | "F64" | "I8" | "I16" | "I24" | "I32" | "U8" | "U16" | "U24" | "U32"));
                    if !supported { return Err(("INVALID_ARGUMENT", "所选设备不支持该采样率和通道数".into())); }
                    let hostapi = classic_hostapi(host)?;
                    let machine_fingerprint = auth::device_binding_fingerprint().map_err(|e| ("AUTH_DEVICE_ERROR", e))?;
                    let identity = hardware_assets::InputIdentity { name:device.name, hostapi:hostapi.into(), sample_rate:rate, channels,
                        device_id:device.id, machine_fingerprint };
                    // Shutdown closes this gate before acknowledging exit. A
                    // scan still in progress can no longer start a write; an
                    // in-flight transaction completes before shutdown returns.
                    let _write_guard = device_write_guard(&write_gate, expected_session)?;
                    let mut db = database::open_writable(&db_path).map_err(|e| ("DATABASE_ERROR", e))?;
                    hardware_assets::add(&mut db, &alias, &identity)
                });
                let response = match result {
                    Ok(Ok(value)) => json!({"id":worker_id,"result":value}),
                    Ok(Err((code,message))) => error_response(worker_id, code, message),
                    Err(_) => error_response(worker_id, "DEVICE_ERROR", "添加输入设备时异常终止"),
                };
                drop(lease);
                let _ = send_response(&worker_output, &response);
            }) {
                Ok(worker) => device_workers.push(worker),
                Err(error) => { if send_response(&output, &error_response(id, "DEVICE_ERROR", format!("无法启动设备检查：{error}"))).is_err() { break; } }
            }
            continue;
        }
        // The ordinary devices.list response remains unchanged. An explicit
        // scan may request the read-only binding catalog off the dispatcher,
        // without issuing confirmation revisions or holding a capture lease.
        #[cfg(windows)]
        if method == "devices.list" && params["binding_catalog"].as_bool() == Some(true) {
            let capture_generation = resources.capture_generation();
            let admitted = (|| {
                let host = device_request(&backend, &params)?;
                if capture_generation & 1 == 1 || resources.capture_active() {
                    return Err(("CAPTURE_BUSY", "录音期间不能核对设备扫描结果".into()));
                }
                recovery_readers.check_available()?;
                Ok((classic_hostapi(host)?, device_write_epoch(&device_write_gate)?))
            })();
            let (hostapi, session) = match admitted {
                Ok(value) => value,
                Err((code, message)) => {
                    if send_response(&output, &error_response(id, code, message)).is_err() { break; }
                    continue;
                }
            };
            let db_path = backend.db_path.clone();
            let worker_output = Arc::clone(&output);
            let session_gate = Arc::clone(&device_write_gate);
            let worker_resources = Arc::clone(&resources);
            let worker_id = id.clone();
            let worker = recovery_readers.submit(move |permit| {
                let result = std::panic::catch_unwind(|| {
                    let _background = runtime_resources::BackgroundIo::enter();
                    let lookup_resources = Arc::clone(&worker_resources);
                    let lookup_session = Arc::clone(&session_gate);
                    let cancelled: database::QueryCancellation = Arc::new(move || {
                        capture_generation & 1 == 1
                            || lookup_resources.capture_generation() != capture_generation
                            || match device_write_epoch(&lookup_session) {
                                Ok(current) => current != session,
                                Err(("BACKEND_BUSY", _)) => false,
                                Err(_) => true,
                            }
                    });
                    let busy = || ("CAPTURE_BUSY", "录音已开始，请稍后重新扫描设备".into());
                    if cancelled() { return Err(busy()); }
                    let machine = auth::device_binding_fingerprint().map_err(|e| ("AUTH_DEVICE_ERROR", e))?;
                    if cancelled() { return Err(busy()); }
                    let db = database::open_binding_catalog(&db_path, Arc::clone(&cancelled))
                        .map_err(|e| if cancelled() { busy() } else { ("DATABASE_ERROR", e) })?;
                    let result = hardware_assets::binding_catalog(&db, &machine, hostapi, || cancelled());
                    if cancelled() { return Err(busy()); }
                    result
                });
                let response = match result {
                    Ok(Ok(data)) => json!({"id":worker_id,"result":data}),
                    Ok(Err((code, message))) => error_response(worker_id, code, message),
                    Err(_) => error_response(worker_id, "BACKEND_ERROR", "设备绑定查询异常终止"),
                };
                publish_snapshot_result(&worker_output, &session_gate, session, permit, response);
            });
            if let Err(error) = worker {
                if send_response(&output, &error_response(id, "BACKEND_ERROR", format!("无法启动设备绑定查询：{error}"))).is_err() { break; }
            }
            continue;
        }
        #[cfg(windows)]
        if matches!(method, "devices.enumerate" | "devices.enumerate_output") {
            let host = match device_request(&backend, &params) {
                Ok(host) => host,
                Err((code, message)) => { if send_response(&output, &error_response(id, code, message)).is_err() { break; } continue; }
            };
            let epoch = match device_write_epoch(&device_write_gate) {
                Ok(epoch) => epoch,
                Err((code, message)) => { if send_response(&output, &error_response(id, code, message)).is_err() { break; } continue; }
            };
            let network = host == jingchen_backend::cpal_input::HostKind::Dyblue;
            let work = if network { Work::NetworkDeviceScan } else { Work::DeviceScan };
            let lease = match resources.begin(work) {
                Ok(lease) => lease,
                Err((code, message)) => { if send_response(&output, &error_response(id, code, message)).is_err() { break; } continue; }
            };
            let worker_output = Arc::clone(&output);
            let session_gate = Arc::clone(&device_write_gate);
            let worker_id = id.clone();
            let output_devices = method == "devices.enumerate_output";
            let data = develop_data_dir.clone();
            match thread::Builder::new().name("device-scan".into()).spawn(move || {
                use jingchen_backend::{audio_output::OutputHost, cpal_input::HostKind, playback_output};
                let result = std::panic::catch_unwind(|| -> Result<Value, (&'static str, String)> {
                    if !network { lease.prepare_driver()?; }
                    if output_devices {
                        let host = match host {
                            HostKind::Wasapi => OutputHost::Wasapi,
                            HostKind::Asio => OutputHost::Asio,
                            HostKind::Dyblue => return Err(("INVALID_ARGUMENT", "输出设备仅支持 WASAPI 或 ASIO".into())),
                        };
                        playback_output::enumerate_outputs(host).map(|devices| json!(devices)).map_err(|message| ("DEVICE_ERROR", message))
                    } else {
                        develop_native_binding::enumerate_inputs(&data, host, None).map(|devices| json!(devices))
                    }
                });
                drop(lease);
                let session = device_write_guard(&session_gate, epoch);
                let response = match (session.as_ref(), result) {
                    (Err((code, message)), _) => error_response(worker_id, code, message.clone()),
                    (Ok(_), Ok(Ok(devices))) => json!({"id":worker_id,"result":devices}),
                    (Ok(_), Ok(Err((code, message)))) => error_response(worker_id, code, message),
                    (Ok(_), Err(_)) => error_response(worker_id, "DEVICE_ERROR", "设备扫描异常终止"),
                };
                let _ = send_response(&worker_output, &response);
            }) {
                Ok(worker) => device_workers.push(worker),
                Err(error) => { if send_response(&output, &error_response(id, "DEVICE_ERROR", format!("无法启动设备扫描：{error}"))).is_err() { break; } }
            }
            continue;
        }
        if method == "records.io_status" {
            let result = match backend.user.as_ref().map(|(_, role)| role.as_str()) {
                None => Err(("UNAUTHENTICATED", "请先登录")),
                Some("管理员" | "工程师") => Ok(json!({"busy":resources.storage_busy()})),
                _ => Err(("FORBIDDEN", "当前用户没有访问此页面的权限")),
            };
            let response = match result { Ok(value) => json!({"id":id,"result":value}), Err((code,message)) => error_response(id, code, message) };
            if send_response(&output, &response).is_err() { break; }
            continue;
        }
        if method == "config.export" {
            let (config_id, target, options) = match config_export_request(&backend, &params) {
                Ok(value) => value,
                Err((code, message)) => { if send_response(&output, &error_response(id, code, message)).is_err() { break; } continue; }
            };
            #[cfg(windows)]
            let work = Work::PackageIo;
            #[cfg(not(windows))]
            let work = Work::Storage;
            let io_guard = match resources.begin(work) {
                Ok(guard) => guard,
                Err((code, message)) => { if send_response(&output, &error_response(id, code, message)).is_err() { break; } continue; }
            };
            #[cfg(windows)]
            let epoch = match config_picker_ticket(&device_write_gate) {
                Ok((epoch, ticket)) if params.get("ticket").is_none_or(|value| value.as_str() == Some(&ticket)) => epoch,
                Ok(_) => {
                    if send_response(&output, &error_response(id, "AUTH_SESSION_CHANGED", "配置包保存会话已变化，请重新选择")).is_err() { break; }
                    continue;
                }
                Err((code, message)) => { if send_response(&output, &error_response(id, code, message)).is_err() { break; } continue; }
            };
            let db_path = backend.db_path.clone();
            #[cfg(windows)]
            let export_data_dir = develop_data_dir.clone();
            let worker_output = Arc::clone(&output);
            let control = Arc::new(ExportControl::new());
            let worker_control = Arc::clone(&control);
            let worker_id = id.clone();
            #[cfg(windows)]
            let (worker_resources, session_gate) = (Arc::clone(&resources), Arc::clone(&device_write_gate));
            let include_golden = options.include_golden_samples;
            let worker = thread::Builder::new().name("config-export".into()).spawn(move || {
                #[cfg(windows)]
                runtime_resources::lower_current_thread_priority();
                let result = std::panic::catch_unwind(|| {
                    #[cfg(windows)]
                    {
                        package_rpc::export(
                            &db_path,
                            Some(&export_data_dir),
                            config_id,
                            &target,
                            options,
                            &worker_control,
                            &worker_resources,
                            &session_gate,
                            epoch,
                        )
                    }
                    #[cfg(not(windows))]
                    {
                        let db = database::open(&db_path)?;
                        jingchen_backend::config_package_io::export_config_only(&db, config_id, &target, &worker_control)
                    }
                });
                let response = match result {
                    Ok(Ok(summary)) => {
                        let mut result = json!({"cancelled":false});
                        if include_golden { result["golden_samples"] = json!(summary.golden_samples); }
                        if summary.ai_toolchain {
                            result["ai_toolchain"] = json!(true);
                            result["ai_program_files"] = json!(summary.ai_program_files);
                        }
                        json!({"id":worker_id,"result":result})
                    }
                    Ok(Err(message)) => error_response(worker_id, "EXPORT_ERROR", message),
                    Err(_) => error_response(worker_id, "EXPORT_ERROR", "导出结果未确认，请检查目标目录"),
                };
                drop(io_guard);
                let _ = send_response(&worker_output, &response);
            });
            match worker {
                Ok(worker) => workers.push((worker, control)),
                Err(error) => {
                    if send_response(&output, &error_response(id, "EXPORT_ERROR", format!("无法启动导出任务：{error}"))).is_err() { break; }
                }
            }
            continue;
        }
        if method == "records.export" {
            let (ids, target) = match export_request(&backend, &params) {
                Ok(value) => value,
                Err((code, message)) => { if send_response(&output, &error_response(id, code, message)).is_err() { break; } continue; }
            };
            let io_guard = match resources.begin(Work::Storage) {
                Ok(guard) => guard,
                Err((code, message)) => { if send_response(&output, &error_response(id, code, message)).is_err() { break; } continue; }
            };
            let db_path = backend.db_path.clone();
            let worker_output = Arc::clone(&output);
            let control = Arc::new(ExportControl::new());
            let worker_control = Arc::clone(&control);
            let worker_id = id.clone();
            let worker = thread::Builder::new().name("records-export".into()).spawn(move || {
                let result = std::panic::catch_unwind(|| {
                    let db = database::open(&db_path)?;
                    jingchen_backend::export::export_records(&db, &ids, &target, &worker_control)
                });
                let response = match result {
                    Ok(Ok(summary)) => json!({"id":worker_id,"result":{"cancelled":false,"record_count":summary.record_count}}),
                    Ok(Err(message)) => error_response(worker_id, "EXPORT_ERROR", message),
                    Err(_) => error_response(worker_id, "EXPORT_ERROR", "导出任务异常终止，未确认归档已发布"),
                };
                drop(io_guard);
                let _ = send_response(&worker_output, &response);
            });
            match worker {
                Ok(worker) => workers.push((worker, control)),
                Err(error) => {
                    if send_response(&output, &error_response(id, "EXPORT_ERROR", format!("无法启动导出任务：{error}"))).is_err() { break; }
                }
            }
            continue;
        }
        #[cfg(windows)]
        if is_record_deletion_method(method) {
            let result = (|| {
                authorize_record_maintenance(&backend)?;
                let epoch = session_epoch.ok_or(("SESSION_ERROR", "无法确认当前登录会话".into()))?;
                deletion.call(method, epoch, &params, &backend.db_path, &resources, &device_write_gate)
            })();
            let response = match result {
                Ok(value) => json!({"id":id,"result":value}),
                Err((code, message)) => error_response(id, code, message),
            };
            if send_response(&output, &response).is_err() { break; }
            continue;
        }
        #[cfg(not(windows))]
        if is_record_deletion_method(method) {
            let response = match authorize_record_maintenance(&backend) {
                Ok(()) => error_response(id, "UNSUPPORTED_PLATFORM", "当前系统尚不支持删除录音"),
                Err((code, message)) => error_response(id, code, message),
            };
            if send_response(&output, &response).is_err() { break; }
            continue;
        }
        #[cfg(windows)]
        if is_historical_report_method(method) {
            let result = (|| -> Result<Option<Value>, (&'static str, String)> {
                authorize_record_maintenance(&backend)?;
                let epoch = session_epoch.ok_or(("SESSION_ERROR", "无法确认当前登录会话".into()))?;
                match method {
                    "records.report_start" => reports.start(epoch, &params, &backend.db_path, &resources).map(Some),
                    "records.report_status" | "records.report_cancel" => reports.status(epoch, &params, method == "records.report_cancel").map(Some),
                    "records.report_publish" => {
                        let report = reports.completed(epoch, &params)?;
                        if !workers.is_empty() {
                            return Err(("BACKEND_BUSY", "已有导出任务正在执行".into()));
                        }
                        if resources.capture_active() {
                            return Err(("CAPTURE_BUSY", "录音完成后可保存统计报告".into()));
                        }
                        let target = params["target_path"].as_str().map(PathBuf::from)
                            .ok_or(("INVALID_ARGUMENT", "请选择统计报告保存位置".into()))?;
                        let control = Arc::new(ExportControl::new());
                        let worker_control = Arc::clone(&control);
                        let worker_output = Arc::clone(&output);
                        let worker_resources = Arc::clone(&resources);
                        let session_gate = Arc::clone(&device_write_gate);
                        let worker_id = id.clone();
                        let worker = thread::Builder::new().name("historical-report-export".into()).spawn(move || {
                            runtime_resources::lower_current_thread_priority();
                            let result = std::panic::catch_unwind(|| report.save(&target, &worker_control, &worker_resources, &session_gate));
                            let response = match result {
                                Ok(Ok(value)) => json!({"id":worker_id,"result":value}),
                                Ok(Err((code, message))) => error_response(worker_id, code, message),
                                Err(_) => error_response(worker_id, "REPORT_EXPORT_UNCERTAIN", "统计报告保存异常终止，请核对选择的文件"),
                            };
                            let _ = send_response(&worker_output, &response);
                        }).map_err(|error| ("REPORT_EXPORT_ERROR", format!("无法启动报告保存任务：{error}")))?;
                        workers.push((worker, control));
                        Ok(None)
                    }
                    "records.report_models" | "records.report_rows" => {
                        let report = if method == "records.report_rows" { Some(reports.completed(epoch, &params)?) } else { None };
                        snapshot_workers.check_available()?;
                        let database = backend.db_path.clone();
                        let worker_output = Arc::clone(&output);
                        let worker_resources = Arc::clone(&resources);
                        let session_gate = Arc::clone(&device_write_gate);
                        let worker_id = id.clone();
                        snapshot_workers.submit(move |permit| {
                            let result = std::panic::catch_unwind(|| match report {
                                Some(report) => report.page(&params, &worker_resources),
                                None => historical_report::model_page(&database, &params, &worker_resources),
                            });
                            let response = match result {
                                Ok(Ok(value)) => json!({"id":worker_id,"result":value}),
                                Ok(Err((code, message))) => error_response(worker_id, code, message),
                                Err(_) => error_response(worker_id, "REPORT_ERROR", "读取统计报告时异常终止"),
                            };
                            publish_snapshot_result(&worker_output, &session_gate, epoch, permit, response);
                        }).map_err(|error| ("REPORT_ERROR", format!("无法启动统计报告查询：{error}")))?;
                        Ok(None)
                    }
                    _ => unreachable!("validated report method"),
                }
            })();
            let response = match result {
                Ok(Some(value)) => json!({"id":id,"result":value}),
                Ok(None) => continue,
                Err((code, message)) => error_response(id, code, message),
            };
            if send_response(&output, &response).is_err() { break; }
            continue;
        }
        if method == "system.shutdown" {
            #[cfg(all(windows, feature = "production-audio"))]
            develop_import.revoke();
            #[cfg(all(windows, feature = "production-audio"))]
            if !develop_factory.try_shutdown(&mut develop_standby, std::time::Duration::from_secs(2)) {
                if send_response(&output, &error_response(id, "FACTORY_STOPPING", "PLC 工位正在关闭，请稍后退出")).is_err() { break; }
                continue;
            }
            #[cfg(all(windows, feature = "production-audio"))]
            if let Err((code, message)) = develop_recording.try_shutdown(std::time::Duration::from_secs(2)) {
                if send_response(&output, &error_response(id, code, message)).is_err() { break; }
                continue;
            }
            #[cfg(all(windows, feature = "production-audio"))]
            if !develop_analysis.try_shutdown() {
                if send_response(&output, &error_response(id, "ANALYSIS_SHUTDOWN_PENDING", "正在结束录音分析，请稍后退出")).is_err() { break; }
                continue;
            }
            #[cfg(windows)]
            if !reports.try_shutdown() {
                if send_response(&output, &error_response(id, "REPORT_SHUTDOWN_PENDING", "正在结束历史统计，请稍后退出")).is_err() { break; }
                continue;
            }
            #[cfg(windows)]
            if deletion.busy() {
                if send_response(&output, &error_response(id, "DELETE_SHUTDOWN_PENDING", "录音删除操作仍在处理，请稍后退出")).is_err() { break; }
                continue;
            }
            #[cfg(windows)]
            process_plc.end_session();
            #[cfg(windows)]
            if !factory.try_shutdown(std::time::Duration::from_secs(4)) {
                if send_response(&output, &error_response(id, "FACTORY_SHUTDOWN_PENDING", "PLC 任务或监听线程尚未结束，请稍后退出")).is_err() { break; }
                continue;
            }
            #[cfg(windows)]
            if !calibration.try_shutdown(std::time::Duration::from_secs(2)) {
                if send_response(&output, &error_response(id, "CALIBRATION_SHUTDOWN_PENDING", "校准输入正在释放，请稍后退出")).is_err() { break; }
                continue;
            }
            #[cfg(windows)]
            if !recording.try_shutdown(std::time::Duration::from_secs(2)) {
                if send_response(&output, &error_response(id, "CAPTURE_SHUTDOWN_PENDING", "录音或恢复资料尚未完成交接，无法确认安全退出")).is_err() { break; }
                continue;
            }
            #[cfg(windows)]
            if !live_monitor_rpc::wait_for_device_close(std::time::Duration::from_secs(1)) {
                if send_response(&output, &error_response(id, "MONITOR_SHUTDOWN_PENDING", "监听输出设备仍在释放，请稍后退出")).is_err() { break; }
                continue;
            }
            #[cfg(windows)]
            if !process_plc.try_shutdown(std::time::Duration::from_secs(4)) {
                if send_response(&output, &error_response(id, "PROCESS_PLC_SHUTDOWN_PENDING", "工艺 PLC 正在断开，请稍后退出")).is_err() { break; }
                continue;
            }
            #[cfg(windows)]
            if !device_workers.is_empty() {
                if send_response(&output, &error_response(id, "DEVICE_SHUTDOWN_PENDING", "设备扫描或绑定仍在进行，无法确认安全退出")).is_err() { break; }
                continue;
            }
            #[cfg(windows)]
            if snapshot_workers.check_available().is_err() {
                if send_response(&output, &error_response(id, "QUERY_SHUTDOWN_PENDING", "录音查询或校验仍在进行，无法确认安全退出")).is_err() { break; }
                continue;
            }
            #[cfg(windows)]
            if !playback.try_shutdown(std::time::Duration::from_secs(2)) {
                if send_response(&output, &error_response(id, "PLAYBACK_SHUTDOWN_PENDING", "播放设备仍在释放，请稍后退出")).is_err() { break; }
                continue;
            }
            #[cfg(windows)]
            if let Err((code, message)) = confirm_hardware_shutdown(&device_write_gate) {
                if send_response(&output, &error_response(id, code, message)).is_err() { break; }
                continue;
            }
            // A confirmed shutdown cannot race a still-publishing export.
            #[cfg(windows)]
            plc_links.shutdown();
            for (_, control) in &workers { let _ = control.cancel(); }
            for (worker, _) in workers.drain(..) { let _ = worker.join(); }
            #[cfg(windows)]
            deletion.shutdown();
            #[cfg(windows)]
            snapshot_workers.shutdown();
            #[cfg(windows)]
            develop_history_readers.shutdown();
            #[cfg(windows)]
            config_read_pool.shutdown();
            #[cfg(windows)]
            develop_judgment_workers.shutdown();
            #[cfg(windows)]
            develop_dashboards.shutdown();
            #[cfg(all(windows, feature = "production-audio"))]
            historical_stft.shutdown();
            #[cfg(windows)]
            develop_recovery_files.shutdown();
            #[cfg(windows)]
            develop_statistics.shutdown();
            #[cfg(windows)]
            partial_status_workers.shutdown();
            #[cfg(windows)]
            recovery_readers.shutdown();
            #[cfg(windows)]
            layout_readers.shutdown();
        }
        let mut result = (|| {
            if method == "auth.change_password" {
                backend.authorize_password_change()?;
            }
            let _lease = match synchronous_work(method) {
                Some(work) if backend.user.is_some() || matches!(method, "system.status" | "auth.login") => {
                    match resources.begin(work) {
                        Ok(lease) => Some(lease),
                        Err(("CAPTURE_BUSY", _)) if method == "system.status" => {
                            let mut database = last_database_status.clone().unwrap_or_else(|| json!({"ready":false}));
                            database["cached"] = json!(true);
                            if backend.user.is_some() {
                                pin_database_status_schema(&mut database, develop_configuration);
                            }
                            return Ok(system_status(
                                database,
                                true,
                                #[cfg(all(windows, feature = "production-audio"))]
                                &develop_data_dir,
                            ));
                        }
                        Err(error) => {
                            if method == "auth.login" {
                                // A rejected login has the same session revocation
                                // semantics as any other failed login attempt.
                                #[cfg(windows)]
                                call_with_session_gate(&mut backend, &device_write_gate, "auth.logout", &Value::Null)?;
                                #[cfg(not(windows))]
                                backend.call("auth.logout", &Value::Null)?;
                            }
                            return Err(error);
                        }
                    }
                }
                _ => None,
            };
            if method == "system.status" {
                let mut database = backend.database_status();
                if backend.user.is_some() {
                    pin_database_status_schema(&mut database, develop_configuration);
                }
                return Ok(system_status(
                    database,
                    false,
                    #[cfg(all(windows, feature = "production-audio"))]
                    &develop_data_dir,
                ));
            }
            #[cfg(windows)]
            return call_with_session_gate(&mut backend, &device_write_gate, method, &params);
            #[cfg(not(windows))]
            return backend.call(method, &params);
        })();
        // The login has revoked the previous session. Choose the mode for
        // this new one after dropping its synchronous database lease.
        if method == "auth.login" && result.is_ok() {
            if let Ok(is_develop) = detect_develop_configuration(&backend.db_path) {
                if is_develop != develop_configuration {
                    develop_configuration = is_develop;
                    #[cfg(windows)]
                    { develop_initialized = false; }
                }
                #[cfg(windows)]
                if develop_configuration {
                    initialize_develop_runtime(&backend.db_path, &develop_data_dir, &develop_run_db, &resources, &mut develop_initialized);
                }
            }
        }
        #[cfg(windows)]
        if matches!(method, "auth.login" | "auth.logout") {
            #[cfg(feature = "production-audio")]
            historical_stft.revoke_session();
            golden_editor.clear();
            package_editor.clear();
            import_audio_editor.clear();
            #[cfg(all(windows, feature = "production-audio"))]
            develop_import.revoke();
            config_deletion.revoke_session();
            session_epoch = backend.user.as_ref().and_then(|_| {
                device_write_gate.lock().ok().filter(|gate| !gate.shutting_down).map(|gate| gate.session_generation)
            });
            #[cfg(all(windows, feature = "production-audio"))]
            develop_initial_analysis.set_session(session_epoch.filter(|_| {
                develop_configuration && result.is_ok() && authorize_test_configuration(&backend).is_ok()
            }));
            if !develop_configuration && method == "auth.login" && result.is_ok() && authorize_test_configuration(&backend).is_ok() {
                plc_links.start_session(plc_settings::link_catalog(&backend.db_path));
                process_plc.begin_session(process_plc_settings::inspect(&backend.db_path));
            }
            if develop_configuration && method == "auth.login" && result.is_ok() && authorize_test_configuration(&backend).is_ok() {
                develop_standby.start_session();
                process_plc.begin_session(process_plc_settings::inspect(&backend.db_path));
            }
        }
        if method == "system.status" {
            if let Ok(status) = &mut result {
                // Do not change the routing of a live session or infer mode
                // from an unavailable database or a cached status response.
                if backend.user.is_none() && status["database"]["cached"] != true && status["database"]["ready"] == true {
                    let is_develop = status["database"]["schema"] == "develop";
                    if is_develop != develop_configuration {
                        develop_configuration = is_develop;
                        #[cfg(windows)]
                        { develop_initialized = false; }
                    }
                    #[cfg(windows)]
                    if develop_configuration {
                        initialize_develop_runtime(&backend.db_path, &develop_data_dir, &develop_run_db, &resources, &mut develop_initialized);
                    }
                }
                #[cfg(windows)]
                {
                    let phase = recording.runtime_phase();
                    if status["capabilities"]["manual_capture"] == true && (phase != "idle" || capture_rpc::MANUAL_CAPTURE_AVAILABLE) {
                        status["recording"]["phase"] = json!(phase);
                    }
                }
                #[cfg(all(windows, feature = "production-audio"))]
                if develop_configuration {
                    status["recording"]["phase"] = json!(develop_recording.runtime_phase());
                }
                if status["database"]["cached"] != true { last_database_status = Some(status["database"].clone()); }
            }
        }
        let should_shutdown = method == "system.shutdown" && result.is_ok();
        let response = match result {
            Ok(value) => json!({"id":id,"result":value}),
            Err((code, message)) => error_response(id, code, message),
        };
        if send_response(&output, &response).is_err() { break; }
        if should_shutdown { break; }
    }
    // EOF, broken stdout, or any other loop exit also revoke pending device
    // writes before the process can finish. In-flight guarded writes complete
    // before this lock is acquired; later workers observe the closed gate.
    #[cfg(windows)]
    input_closed.store(true, Ordering::Release);
    #[cfg(windows)]
    dataset_eval.revoke_session();
    #[cfg(windows)]
    archive_ai.revoke_session();
    #[cfg(windows)]
    playback.revoke_session();
    #[cfg(windows)]
    recording.request_stop_on_disconnect();
    #[cfg(all(windows, feature = "production-audio"))]
    develop_recording.stop_session();
    #[cfg(all(windows, feature = "production-audio"))]
    develop_factory.shutdown(&mut develop_standby);
    #[cfg(all(windows, feature = "production-audio"))]
    develop_analysis.stop_session();
    #[cfg(windows)]
    process_plc.end_session();
    #[cfg(windows)]
    calibration.revoke();
    #[cfg(windows)]
    deletion.revoke_session();
    #[cfg(windows)]
    reports.disconnect();
    #[cfg(windows)]
    if let Ok(mut gate) = device_write_gate.lock() { gate.close(); }
    #[cfg(windows)]
    import_audio_editor.cancel_active();
    #[cfg(all(windows, feature = "production-audio"))]
    develop_import.revoke();
    #[cfg(windows)]
    factory.drain_on_disconnect();
    #[cfg(windows)]
    plc_links.shutdown();
    #[cfg(windows)]
    if !process_plc.try_shutdown(std::time::Duration::from_secs(2)) {
        eprintln!("工艺 PLC 未在退出前确认断开");
    }
    #[cfg(windows)]
    playback.shutdown();
    #[cfg(windows)]
    dataset_eval.shutdown();
    #[cfg(windows)]
    archive_ai.shutdown();
    #[cfg(windows)]
    recording.drain_on_disconnect();
    #[cfg(all(windows, feature = "production-audio"))]
    develop_recording.shutdown();
    #[cfg(all(windows, feature = "production-audio"))]
    develop_analysis.shutdown();
    #[cfg(windows)]
    develop_standby.shutdown();
    #[cfg(windows)]
    if !live_monitor_rpc::wait_for_device_close(std::time::Duration::from_secs(2)) {
        eprintln!("监听输出设备未在退出前确认释放");
    }
    #[cfg(windows)]
    calibration.drain_on_disconnect();
    #[cfg(windows)]
    for worker in device_workers { let _ = worker.join(); }
    for (_, control) in &workers { let _ = control.cancel(); }
    for (worker, _) in workers { let _ = worker.join(); }
    #[cfg(windows)]
    deletion.shutdown();
    #[cfg(windows)]
    snapshot_workers.shutdown();
    #[cfg(windows)]
    develop_history_readers.shutdown();
    #[cfg(windows)]
    config_read_pool.shutdown();
    #[cfg(windows)]
    develop_judgment_workers.shutdown();
    #[cfg(windows)]
    develop_dashboards.shutdown();
    #[cfg(all(windows, feature = "production-audio"))]
    historical_stft.shutdown();
    #[cfg(windows)]
    develop_recovery_files.shutdown();
    #[cfg(windows)]
    develop_statistics.shutdown();
    #[cfg(windows)]
    partial_status_workers.shutdown();
    #[cfg(windows)]
    recovery_readers.shutdown();
    #[cfg(windows)]
    layout_readers.shutdown();
    #[cfg(windows)]
    import_audio_editor.shutdown();
}
