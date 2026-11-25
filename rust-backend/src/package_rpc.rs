//! A .dy draft belongs to one login. Validate the pinned archive and stage
//! bundled programs before the storage lease. The transaction publishes only
//! the verified local assets and their bindings.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use jingchen_backend::config_package_export::{AiExport, AiToolchainMetadata, PackageSummary};
use jingchen_backend::config_package_import::{
    read_config_package, AiProgram, PackageContents, PackageReadError,
};
use jingchen_backend::config_package_io::{
    publish_config_export, read_config_export, PackageExport,
};
use jingchen_backend::export::ExportControl;
use jingchen_backend::golden_assets::{PackagedGolden, PublishedPackagedGolden};
use jingchen_backend::record_analysis::golden_frame_options;
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{json, Value};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
};

use crate::ai_package_files::{ProgramSources, StagedPackage};
use crate::ai_registry::{self, ToolchainRecipe};
use crate::config_import_store::{self, AiAction, ConfigAction};
use crate::runtime_resources::{BackgroundIo, RuntimeResources, Work};
use crate::{database, device_write_guard, golden_rpc, ConfigExportOptions, DeviceWriteGate};

type Error = (&'static str, String);

#[derive(Default)]
pub(crate) struct PackageEditor {
    selected: Mutex<Option<Selection>>,
}

struct Selection {
    epoch: u64,
    token: String,
    package: Arc<Loaded>,
    retry_forbidden: bool,
}

pub(crate) struct Loaded {
    file_name: String,
    config: Value,
    contents: PackageContents,
    golden_samples: BTreeMap<u64, Arc<Vec<u8>>>,
    ai_binding: Value,
    bundled_ai: Option<BundledAi>,
}

struct BundledAi {
    archive: File,
    program: AiProgram,
    source_package_dir: String,
    recipe: Option<ToolchainRecipe>,
}

struct StagedAi {
    files: StagedPackage,
    recipe: ToolchainRecipe,
}

#[derive(Default)]
pub(crate) struct PackageAssets {
    golden: Vec<(u16, PublishedPackagedGolden)>,
    ai: Option<StagedAi>,
}

impl PackageAssets {
    fn retain(&mut self) {
        self.golden.clear();
        if let Some(ai) = self.ai.take() {
            ai.files.retain();
        }
    }
}

impl Drop for PackageAssets {
    fn drop(&mut self) {
        if !self.golden.is_empty() || self.ai.is_some() {
            let _priority = BackgroundIo::enter();
            for (_, file) in self.golden.drain(..) {
                if let Err(error) = file.discard_unbound() {
                    eprintln!("{error}");
                }
            }
            drop(self.ai.take());
        }
    }
}

impl PackageEditor {
    pub(crate) fn clear(&self) {
        let previous = self
            .selected
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        drop(previous);
    }

    pub(crate) fn release(&self, epoch: u64, token: &str) -> Value {
        let mut selected = self
            .selected
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let previous = if selected
            .as_ref()
            .is_some_and(|selection| selection.epoch == epoch && selection.token == token)
        {
            selected.take()
        } else {
            None
        };
        drop(selected);
        json!({"released":previous.is_some()})
    }

    fn select(&self, epoch: u64, loaded: Loaded, mut preview: Value) -> Result<Value, Error> {
        let mut bytes = [0_u8; 16];
        getrandom::fill(&mut bytes)
            .map_err(|error| ("BACKEND_ERROR", format!("无法建立配置包选择会话：{error}")))?;
        let token: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        preview["token"] = json!(token);
        let previous = self
            .selected
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .replace(Selection {
                epoch,
                token,
                package: Arc::new(loaded),
                retry_forbidden: false,
            });
        drop(previous);
        Ok(preview)
    }

    fn get(&self, epoch: u64, token: &str) -> Result<(Arc<Loaded>, bool), Error> {
        self.selected
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .filter(|selection| selection.epoch == epoch && selection.token == token)
            .map(|selection| (Arc::clone(&selection.package), selection.retry_forbidden))
            .ok_or((
                "STALE_PACKAGE_SOURCE",
                "配置包选择已失效，请重新选择".into(),
            ))
    }

    fn block_retry(&self, epoch: u64, token: &str) {
        if let Some(selection) = self
            .selected
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_mut()
            .filter(|selection| selection.epoch == epoch && selection.token == token)
        {
            selection.retry_forbidden = true;
        }
    }

    pub(crate) fn prepare(
        &self,
        epoch: u64,
        method: &str,
        params: Value,
        db_path: &Path,
        resources: &Arc<RuntimeResources>,
    ) -> Result<Pending, Error> {
        match method {
            "config.package_open_import" => {
                let path = golden_rpc::text(&params, "source_path", "配置包路径无效")?;
                let loaded = open_package(Path::new(path), &|| resources.capture_active())?;
                let preview = loaded.preview(db_path, resources)?;
                Ok(Pending::Open(loaded, preview))
            }
            "config.package_status" => {
                let token = golden_rpc::text(&params, "token", "配置包选择无效")?;
                let (package, retry_forbidden) = self.get(epoch, token)?;
                let mut preview = package.preview(db_path, resources)?;
                preview["token"] = json!(token);
                preview["retry_forbidden"] = json!(retry_forbidden);
                Ok(Pending::Read(preview))
            }
            "config.package_apply" => {
                let request: ApplyRequest =
                    serde_json::from_value(params).map_err(|_| invalid("配置包导入参数无效"))?;
                let (package, retry_forbidden) = self.get(epoch, &request.token)?;
                if retry_forbidden {
                    return Err((
                        "COMMIT_UNCERTAIN",
                        "上次导入结果待核对，请查看配置列表".into(),
                    ));
                }
                let preview = package.preview(db_path, resources)?;
                if preview["revision"].as_str() != Some(request.revision.as_str()) {
                    return Err((
                        "STALE_CONFIG",
                        "本地配置或 AI 工具链已变化，请重新核对".into(),
                    ));
                }
                let cancelled =
                    || resources.capture_active() || self.get(epoch, &request.token).is_err();
                let existing_config = preview["config_id"]
                    .as_str()
                    .and_then(|id| id.parse::<i64>().ok());
                let assets = match (request.action, existing_config) {
                    (ConfigAction::Keep, Some(_)) => PackageAssets::default(),
                    (ConfigAction::Create, None) | (ConfigAction::Overwrite, Some(_)) => package
                        .stage_assets(existing_config, request.ai_action, resources, &cancelled)?,
                    _ => return Err(invalid("所选导入方式与当前配置不符")),
                };
                Ok(Pending::Apply(Draft {
                    request,
                    package,
                    assets,
                }))
            }
            _ => Err(("METHOD_NOT_FOUND", "未知的配置包操作".into())),
        }
    }
}

fn open_package_database(db_path: &Path, read_only: bool) -> Result<Connection, String> {
    let probe = database::open_device_settings(db_path, true)?;
    if !database::uses_managed_audio_input(&probe)? {
        drop(probe);
        return if read_only {
            database::open_config_check(db_path)
        } else {
            database::open_writable(db_path)
        };
    }
    let conn = if read_only {
        probe
    } else {
        drop(probe);
        database::open_device_settings(db_path, false)?
    };
    let schema_error = |error| format!("无法读取数据库结构：{error}");
    let mut tables = conn
        .prepare("SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name=?1)")
        .map_err(schema_error)?;
    for table in [
        "test_config_table",
        "channel_config_table",
        "test_config_ai_binding_table",
        "ai_toolchain_table",
        "managed_audio_input_table",
    ] {
        let exists: bool = tables
            .query_row([table], |row| row.get(0))
            .map_err(schema_error)?;
        if !exists {
            return Err(format!("配置库结构不完整：{table}"));
        }
    }
    drop(tables);
    Ok(conn)
}

impl Loaded {
    fn preview(&self, db_path: &Path, resources: &Arc<RuntimeResources>) -> Result<Value, Error> {
        let inspected = {
            let _lease = resources.begin(Work::DatabaseRead)?;
            let db = open_package_database(db_path, true).map_err(database_error)?;
            config_import_store::inspect(&db, &self.config, &self.ai_binding)?
        };
        let mut preview = json!(inspected);
        preview["file_name"] = json!(self.file_name);
        preview["contents"] = json!(self.contents);
        let installable = self
            .bundled_ai
            .as_ref()
            .is_some_and(|bundle| bundle.recipe.is_some());
        preview["installable_ai"] = json!(installable);
        preview["ai_program_files"] = json!(self
            .bundled_ai
            .as_ref()
            .map_or(0, |bundle| bundle.program.file_count()));
        if self.bundled_ai.is_some() && !installable {
            if let Some(warnings) = preview["warnings"].as_array_mut() {
                warnings.push(json!(
                    "随包 AI 工具链的协议、启用状态或超时设置与本机配置不兼容。"
                ));
            }
        }
        Ok(preview)
    }

    fn stage_assets(
        &self,
        existing_config: Option<i64>,
        ai_action: AiAction,
        resources: &Arc<RuntimeResources>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<PackageAssets, Error> {
        let mut assets = PackageAssets::default();
        if self.golden_samples.is_empty() && ai_action != AiAction::Install {
            return Ok(assets);
        }
        let _lease = resources.begin(Work::PackageIo)?;
        let _priority = BackgroundIo::enter();
        if ai_action == AiAction::Install {
            let bundle = self
                .bundled_ai
                .as_ref()
                .ok_or_else(|| invalid("所选配置包不含 AI 程序"))?;
            assets.ai = Some(bundle.stage(cancelled)?);
        }
        for (channel, clip) in self.clips(cancelled)? {
            let file = clip
                .stage(
                    &golden_managed_root(),
                    existing_config,
                    usize::from(channel),
                    cancelled,
                )
                .map_err(|error| {
                    if error.code == "GOLDEN_STAGE_CANCELLED" && error.possible_path.is_none() {
                        capture_busy()
                    } else {
                        ("GOLDEN_WAV_ERROR", error.to_string())
                    }
                })?;
            assets.golden.push((channel, file));
        }
        Ok(assets)
    }

    fn clips(&self, cancelled: &dyn Fn() -> bool) -> Result<Vec<(u16, PackagedGolden)>, Error> {
        if self.golden_samples.is_empty() {
            return Ok(Vec::new());
        }
        let config = &self.config;
        let rate = config["input_device_samplerate"]
            .as_f64()
            .filter(|rate| rate.fract() == 0.0 && (1.0..=f64::from(u32::MAX)).contains(rate))
            .ok_or_else(|| invalid("含黄金样本的配置包需要有效的采样率"))?
            as u32;
        let lengths =
            golden_frame_options(config, rate).map_err(|error| invalid(error.to_string()))?;
        let channels = config["channels"]
            .as_array()
            .ok_or_else(|| invalid("配置包缺少黄金样本通道"))?
            .iter()
            .filter_map(|row| Some((row["channel_index"].as_u64()?, row)))
            .collect::<BTreeMap<_, _>>();
        self.golden_samples
            .iter()
            .map(|(&index, bytes)| {
                if cancelled() {
                    return Err(capture_busy());
                }
                let channel = u16::try_from(index).map_err(|_| invalid("黄金样本通道无效"))?;
                let metadata = channels
                    .get(&index)
                    .ok_or_else(|| invalid("配置包引用了未定义的黄金样本通道"))?;
                let frames = metadata["golden_sample_num_samples"]
                    .as_u64()
                    .filter(|&frames| lengths.accepts(frames))
                    .ok_or_else(|| {
                        invalid(format!("物理通道 {index} 的黄金样本帧数与分析时长不符"))
                    })?;
                let clip =
                    PackagedGolden::new(Arc::clone(bytes), metadata, rate, frames, cancelled)
                        .map_err(|error| match error.code {
                            "GOLDEN_DECODE_CANCELLED" => capture_busy(),
                            _ => ("GOLDEN_WAV_ERROR", error.to_string()),
                        })?;
                Ok((channel, clip))
            })
            .collect()
    }
}

impl BundledAi {
    fn stage(&self, cancelled: &dyn Fn() -> bool) -> Result<StagedAi, Error> {
        let mut recipe = self
            .recipe
            .clone()
            .ok_or_else(|| invalid("所选配置包的 AI 工具链无法安装"))?;
        if cancelled() {
            return Err(capture_busy());
        }
        let error = |error| ("AI_PACKAGE_ERROR", format!("无法安装随包 AI 程序：{error}"));
        let files = StagedPackage::create(&ai_managed_root()).map_err(error)?;
        self.program
            .extract(&self.archive, |name| files.create_file(name), cancelled)
            .map_err(package_read_error)?;
        recipe.entrypoint = files
            .relocate_entrypoint(&recipe.entrypoint, &self.source_package_dir)
            .map_err(error)?;
        recipe.package_dir = files
            .path()
            .to_str()
            .ok_or_else(|| invalid("AI 程序安装目录无法表示为文本"))?
            .to_owned();
        ai_registry::validate_recipe(&recipe)?;
        Ok(StagedAi { files, recipe })
    }
}

#[derive(Deserialize)]
struct ApplyRequest {
    token: String,
    revision: String,
    action: ConfigAction,
    ai_action: AiAction,
}

pub(crate) enum Pending {
    Open(Loaded, Value),
    Read(Value),
    Apply(Draft),
}

impl Pending {
    pub(crate) fn finish(
        self,
        editor: &PackageEditor,
        epoch: u64,
        db_path: &Path,
        resources: &Arc<RuntimeResources>,
        discard: &mut PackageAssets,
    ) -> Result<Value, Error> {
        match self {
            Self::Open(loaded, preview) => editor.select(epoch, loaded, preview),
            Self::Read(reply) => Ok(reply),
            Self::Apply(draft) => draft.save(editor, epoch, db_path, resources, discard),
        }
    }
}

pub(crate) struct Draft {
    request: ApplyRequest,
    package: Arc<Loaded>,
    assets: PackageAssets,
}

impl Draft {
    fn save(
        self,
        editor: &PackageEditor,
        epoch: u64,
        db_path: &Path,
        resources: &Arc<RuntimeResources>,
        discard: &mut PackageAssets,
    ) -> Result<Value, Error> {
        let Self {
            request,
            package,
            assets,
        } = self;
        // On a definite failure the caller discards these handles after
        // releasing both the storage lease and the session gate.
        *discard = assets;
        if editor.get(epoch, &request.token)?.1 {
            return Err((
                "COMMIT_UNCERTAIN",
                "上次导入结果待核对，请查看配置列表".into(),
            ));
        }
        let _lease = resources.begin(Work::Storage)?;
        let mut db = open_package_database(db_path, false).map_err(database_error)?;
        let attempted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            config_import_store::apply(
                &mut db,
                &package.config,
                &package.ai_binding,
                &request.revision,
                request.action,
                request.ai_action,
                discard.ai.as_ref().map(|ai| &ai.recipe),
                |_| {
                    let mut bindings = BTreeMap::new();
                    for (channel, file) in &discard.golden {
                        file.verify_location()
                            .map_err(|error| ("GOLDEN_WAV_ERROR", error.to_string()))?;
                        bindings.insert(*channel, file.binding().clone());
                    }
                    Ok((bindings, ()))
                },
            )
        }));
        let result = match attempted {
            Ok(result) if db.is_autocommit() => result,
            _ => Err(("COMMIT_UNCERTAIN", "配置包导入结果待核对".into())),
        };
        match &result {
            Ok(_) => {
                discard.retain();
                let _ = editor.release(epoch, &request.token);
            }
            Err(("COMMIT_UNCERTAIN", _)) => {
                discard.retain();
                editor.block_retry(epoch, &request.token);
            }
            _ => {}
        }
        result.map(|value| json!(value))
    }
}

fn open_package(path: &Path, cancelled: &dyn Fn() -> bool) -> Result<Loaded, Error> {
    if cancelled() {
        return Err(capture_busy());
    }
    if !path.is_absolute()
        || !path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("dy"))
    {
        return Err(invalid("请选择 .dy 配置包"));
    }
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|error| ("PACKAGE_READ_ERROR", format!("无法读取配置包：{error}")))?;
    let metadata = file
        .metadata()
        .map_err(|error| ("PACKAGE_READ_ERROR", format!("无法核对配置包：{error}")))?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(invalid("配置包必须是普通文件"));
    }
    let imported = read_config_package(&file, cancelled).map_err(package_read_error)?;
    if imported
        .ai_toolchain_metadata
        .as_ref()
        .is_some_and(|metadata| {
            imported.ai_binding.toolchain_id.as_deref() != Some(metadata.toolchain_id.as_str())
        })
    {
        return Err(invalid("配置包中的 AI 绑定与工具链编号不匹配"));
    }
    let bundled_ai =
        imported
            .ai_toolchain_metadata
            .zip(imported.ai_program)
            .map(|(metadata, program)| {
                let timeout_valid = imported
                    .ai_binding
                    .timeout_ms
                    .is_none_or(|timeout| (1..=i64::from(i32::MAX)).contains(&timeout));
                let recipe = (!imported.ai_binding.enabled || (metadata.enabled && timeout_valid))
                    .then(|| bundled_recipe(&metadata))
                    .flatten();
                BundledAi {
                    archive: file,
                    program,
                    source_package_dir: metadata.source_package_dir,
                    recipe,
                }
            });
    let ai_binding = json!(&imported.ai_binding);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("配置包文件名无效"))?
        .to_owned();
    Ok(Loaded {
        file_name,
        config: imported.config,
        contents: imported.contents,
        golden_samples: imported
            .golden_samples
            .into_iter()
            .map(|(index, bytes)| (index, Arc::new(bytes)))
            .collect(),
        ai_binding,
        bundled_ai,
    })
}

fn bundled_recipe(metadata: &AiToolchainMetadata) -> Option<ToolchainRecipe> {
    let recipe = ToolchainRecipe {
        toolchain_id: metadata.toolchain_id.clone(),
        display_name: metadata.display_name.clone(),
        version: metadata.version.clone(),
        entrypoint: metadata.entrypoint.clone(),
        package_dir: ai_managed_root().to_str()?.to_owned(),
        protocol_version: metadata.protocol_version,
        execution_mode: metadata.execution_mode.clone(),
        default_timeout_ms: i64::try_from(metadata.default_timeout_ms).ok()?,
        params_json: metadata.params_json.clone(),
        enabled: metadata.enabled,
        description: metadata.description.clone(),
    };
    ai_registry::validate_recipe(&recipe).ok().map(|()| recipe)
}

fn ai_managed_root() -> PathBuf {
    database::configured_base_directory()
        .join("data")
        .join("ai_toolchains")
}

fn golden_managed_root() -> PathBuf {
    database::configured_base_directory()
        .join("data")
        .join("golden_samples")
}

pub(crate) fn export(
    db_path: &Path,
    develop_data_dir: Option<&Path>,
    config_id: i64,
    target: &Path,
    options: ConfigExportOptions,
    control: &ExportControl,
    resources: &Arc<RuntimeResources>,
    gate: &Mutex<DeviceWriteGate>,
    epoch: u64,
) -> Result<PackageSummary, String> {
    let stopped = || {
        resources.capture_active()
            || match gate.try_lock() {
                Ok(gate) => gate.shutting_down || gate.session_generation != epoch,
                Err(std::sync::TryLockError::WouldBlock) => false,
                Err(std::sync::TryLockError::Poisoned(_)) => true,
            }
    };
    let cancelled = || stopped() || control.is_cancelled();
    if cancelled() {
        return Err("导出已取消".into());
    }
    let (conn, snapshot, recipe) = {
        let _lease = resources
            .begin(Work::DatabaseRead)
            .map_err(|(_, detail)| detail)?;
        let conn = open_package_database(db_path, true)?;
        let (snapshot, recipe) = read_config_export(&conn, config_id, |conn, binding| {
            if !options.include_ai_toolchain {
                return Ok(None);
            }
            let id = binding
                .toolchain_id
                .as_deref()
                .filter(|_| binding.enabled)
                .ok_or("导出 AI 工具链需要启用该配置的 AI 绑定")?;
            let recipe = ai_registry::read_recipe(conn, id)
                .map_err(|(_, detail)| detail)?
                .ok_or("配置绑定的本机 AI 工具链不存在")?;
            Ok(Some(recipe))
        })?;
        (conn, snapshot, recipe)
    };
    let sources = match recipe.as_ref().filter(|_| options.include_ai_package) {
        Some(recipe) => Some(
            ProgramSources::collect(Path::new(&recipe.package_dir), target, &cancelled)
                .map_err(|error| format!("无法打包 AI 程序：{error}"))?,
        ),
        None => None,
    };
    let metadata = recipe
        .map(|recipe| export_metadata(recipe, sources.as_ref()))
        .transpose()?;
    let mut open = |relative: &str| {
        sources
            .as_ref()
            .ok_or_else(|| std::io::Error::other("AI 程序源不可用"))?
            .open(relative)
    };
    let ai = metadata.as_ref().map(|metadata| AiExport {
        metadata,
        files: sources.as_ref().map_or(&[], ProgramSources::files),
        open: &mut open,
    });
    let golden_root = golden_managed_root();
    let export = PackageExport {
        target,
        develop_data_dir,
        snapshot: &snapshot,
        golden_root: options
            .include_golden_samples
            .then_some(golden_root.as_path()),
        ai,
    };
    publish_config_export(&conn, export, control, &stopped, || {
        let session = device_write_guard(gate, epoch).map_err(|(_, detail)| detail)?;
        let lease = resources
            .begin(Work::Storage)
            .map_err(|(_, detail)| detail)?;
        Ok((lease, session))
    })
}

fn export_metadata(
    recipe: ToolchainRecipe,
    sources: Option<&ProgramSources>,
) -> Result<AiToolchainMetadata, String> {
    let source_package_dir = if let Some(sources) = sources {
        sources
            .path()
            .to_str()
            .ok_or("AI 程序目录无法表示为文本")?
            .to_owned()
    } else {
        recipe.package_dir
    };
    Ok(AiToolchainMetadata {
        toolchain_id: recipe.toolchain_id,
        display_name: recipe.display_name,
        version: recipe.version,
        entrypoint: recipe.entrypoint,
        protocol_version: recipe.protocol_version,
        execution_mode: recipe.execution_mode,
        default_timeout_ms: u64::try_from(recipe.default_timeout_ms)
            .map_err(|_| "AI 默认超时无效")?,
        enabled: recipe.enabled,
        description: recipe.description,
        params_json: recipe.params_json,
        source_package_dir,
        package_archive_path: sources.map(|_| "ai/package".into()),
    })
}

fn package_read_error(error: PackageReadError) -> Error {
    match error {
        PackageReadError::Cancelled => capture_busy(),
        error => ("PACKAGE_READ_ERROR", format!("无法读取配置包：{error}")),
    }
}

fn invalid(message: impl Into<String>) -> Error {
    ("INVALID_ARGUMENT", message.into())
}

fn database_error(message: String) -> Error {
    ("DATABASE_ERROR", message)
}

fn capture_busy() -> Error {
    (
        "CAPTURE_BUSY",
        "录音正在占用设备和存储，请在录音保存后重试".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn develop_database(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(include_str!("../tests/fixtures/develop_package_config.sql"))
            .unwrap();
        conn
    }

    #[test]
    fn develop_package_export_protects_split_directory_artifacts() {
        use std::fs;

        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("cfg");
        let data = dir.path().join("plant").join("data");
        fs::create_dir(&cfg).unwrap();
        fs::create_dir_all(&data).unwrap();
        let db_path = cfg.join("settings.db");
        let golden = data.join("golden_samples").join("sample.wav");
        fs::create_dir(golden.parent().unwrap()).unwrap();
        fs::write(&golden, b"golden sample").unwrap();
        let conn = develop_database(&db_path);
        conn.execute(
            "UPDATE channel_config_table SET golden_sample_path=?1",
            [golden.to_str().unwrap()],
        )
        .unwrap();
        drop(conn);

        let mut protected = vec![(db_path.clone(), "数据库"), (golden, "黄金样本")];
        for root in [&data, &cfg] {
            let audio = root.join("run_audio");
            fs::create_dir(&audio).unwrap();
            let wav = audio.join("recording.WAV");
            let journal = wav.with_extension("JCR");
            fs::write(&wav, b"registered recording").unwrap();
            fs::write(&journal, b"recovery journal").unwrap();
            let runs = root.join("run_v2.db");
            let run_db = Connection::open(&runs).unwrap();
            run_db
                .execute_batch("CREATE TABLE audio (final_path TEXT NOT NULL);")
                .unwrap();
            run_db
                .execute("INSERT INTO audio VALUES (?1)", [wav.to_str().unwrap()])
                .unwrap();
            drop(run_db);

            let sidecar = root.join("develop_cpal_bindings.db-wal");
            fs::write(&sidecar, b"bindings WAL").unwrap();
            protected.extend([
                (wav, "音频文件"),
                (journal, "音频文件"),
                (runs, "数据库"),
                (sidecar, "数据库"),
            ]);
        }

        let resources = Arc::new(RuntimeResources::default());
        let gate = Mutex::new(DeviceWriteGate::new().unwrap());
        let export_to = |target: &Path| {
            export(
                &db_path,
                Some(&data),
                1,
                target,
                ConfigExportOptions::default(),
                &ExportControl::new(),
                &resources,
                &gate,
                0,
            )
        };
        let target = dir.path().join("config.dy");
        fs::write(&target, b"old package").unwrap();
        export_to(&target).unwrap();
        assert!(fs::read(&target).unwrap().starts_with(b"PK"));
        fs::remove_file(&target).unwrap();

        for (path, message) in protected {
            let original = fs::read(&path).unwrap();
            fs::hard_link(&path, &target).unwrap();
            let Err(error) = export_to(&target) else {
                panic!("export replaced a hard link to {}", path.display());
            };
            assert!(error.contains(message), "{}: {error}", path.display());
            assert_eq!(fs::read(&target).unwrap(), original);
            assert_eq!(fs::read(&path).unwrap(), original);
            fs::remove_file(&target).unwrap();
        }
    }

    #[test]
    fn develop_package_export_preview_and_apply_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let source_dir = dir.path().join("source");
        std::fs::create_dir(&source_dir).unwrap();
        let source = source_dir.join("jingchen.db");
        drop(develop_database(&source));
        let destination = dir.path().join("jingchen.db");
        let dest = develop_database(&destination);
        dest.execute("UPDATE test_config_table SET config_name='Local config'", [])
            .unwrap();

        let package = dir.path().join("config.dy");
        let resources = Arc::new(RuntimeResources::default());
        let gate = Mutex::new(DeviceWriteGate::new().unwrap());
        export(
            &source,
            None,
            1,
            &package,
            ConfigExportOptions::default(),
            &ExportControl::new(),
            &resources,
            &gate,
            0,
        )
        .unwrap();

        let editor = PackageEditor::default();
        let mut discard = PackageAssets::default();
        let open = json!({"source_path":package});
        let preview = editor
            .prepare(0, "config.package_open_import", open.clone(), &destination, &resources)
            .unwrap()
            .finish(&editor, 0, &destination, &resources, &mut discard)
            .unwrap();
        assert_eq!(preview["config_name"], "Develop package");
        assert_eq!(preview["config_id"], Value::Null);
        let apply = json!({
            "token": preview["token"],
            "revision": preview["revision"],
            "action": "create",
            "ai_action": "clear",
        });
        let applied = editor
            .prepare(0, "config.package_apply", apply, &destination, &resources)
            .unwrap()
            .finish(&editor, 0, &destination, &resources, &mut discard)
            .unwrap();
        assert_eq!(applied["status"], "created");
        let id = applied["config_id"].as_str().unwrap().parse().unwrap();
        let imported = jingchen_backend::config_read::get_config(&dest, id).unwrap();
        assert_eq!(imported["config"]["config_name"], "Develop package");
        assert_eq!(imported["config"]["selected_channels"], "[2]");
        assert_eq!(imported["config"]["input_hardware_device_id"], Value::Null);
        assert_eq!(imported["channels"][0]["channel_index"], 2);
        assert_eq!(imported["channels"][0]["spl_weighting"], "C");
        assert_eq!(imported["ai_binding"]["enabled"], 0);

        // The registry is required even when this particular package has no AI data.
        dest.execute("DROP TABLE ai_toolchain_table", []).unwrap();
        let Err((code, error)) =
            editor.prepare(0, "config.package_open_import", open, &destination, &resources)
        else {
            panic!("preview accepted a develop database without the AI registry");
        };
        assert_eq!(code, "DATABASE_ERROR");
        assert!(error.contains("ai_toolchain_table"), "{error}");
    }
}
