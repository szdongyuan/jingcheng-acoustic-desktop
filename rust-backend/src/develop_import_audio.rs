//! Native develop offline ingress. Registration does not submit an analysis
//! attempt or interact with any capture or PLC owner.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use jingchen_backend::anchored_wav::AnchoredDirectory;
use jingchen_backend::config_id_history::ConfigIdHistory;
use jingchen_backend::develop_analysis_inputs::{managed_correction_pa_per_v, voltage_correction_pa_per_v};
use jingchen_backend::playback_wav::{Container, Encoding, WavInfo, WavStream};
use jingchen_backend::record_analysis::imported::{
    resolve_import_window, ChannelAssignment, ImportRequest, ImportedSource,
};
use jingchen_backend::wall_clock::timestamp_parts;
use jingchen_backend::wav_calibration_metadata::{
    resolve_imported_wav_calibration, WavCalibrationError, WavCalibrationMetadata,
};
use jingchen_backend::{config_read, legacy_config};
use rusqlite::{
    limits::Limit, params, Connection, OpenFlags, OptionalExtension, Transaction,
    TransactionBehavior,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use windows_sys::Win32::Storage::FileSystem::{
    FileDispositionInfo, FileIdInfo, FileRenameInfo, FileStandardInfo,
    GetFileInformationByHandleEx, SetFileInformationByHandle, DELETE, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_DISPOSITION_INFO, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    FILE_ID_INFO, FILE_READ_ATTRIBUTES, FILE_RENAME_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_STANDARD_INFO,
};

use crate::develop_channel_workbench::Sidecars;
use crate::develop_managed_inputs::{read_by_hardware_id, read_inventory};
use crate::develop_run_history::{open_read_only, schema_version};
use crate::develop_run_judgment::{develop_run_id, develop_uuid};

type Error = (&'static str, String);
type Result<T> = std::result::Result<T, Error>;
type WavCalibrationScan = std::result::Result<Option<WavCalibrationMetadata>, WavCalibrationError>;
const MAX_FROZEN_BYTES: usize = 1024 * 1024;
const MAX_WITNESS_BYTES: usize = 3 * 1024 * 1024;
const MAX_WAV_BYTES: u64 = u32::MAX as u64 + 8;
const BUFFER: usize = 64 * 1024;
const WITNESS_SCHEMA: &str = "develop-import-ingress/v1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ImportIds {
    pub(crate) run_id: String,
    pub(crate) audio_id: String,
    pub(crate) save_job_id: String,
}

impl ImportIds {
    fn validate(&self) -> Result<()> {
        let ids = [&self.run_id, &self.audio_id, &self.save_job_id];
        if develop_run_id(&self.run_id)
            && develop_uuid(&self.audio_id)
            && develop_uuid(&self.save_job_id)
            && ids.into_iter().collect::<BTreeSet<_>>().len() == 3
        {
            Ok(())
        } else {
            Err(invalid("离线导入需要三个不同的有效身份"))
        }
    }
}

#[derive(Debug)]
pub(crate) struct FrozenImport {
    config_id: i64,
    info: WavInfo,
    config: Value,
    calibration: Value,
    golden_references: Option<Value>,
    frames: [u64; 2],
    warnings: Vec<String>,
}

#[cfg(test)]
pub(crate) fn freeze(
    tx: &Transaction<'_>,
    data_dir: &Path,
    config_id: i64,
    expected_generation: Option<&str>,
    info: WavInfo,
    request: &ImportRequest,
    wav_calibration: &WavCalibrationScan,
    canceled: &impl Fn() -> bool,
) -> Result<FrozenImport> {
    freeze_with_sidecars(tx, crate::develop_channel_workbench::lock(data_dir)?, config_id,
        expected_generation, info, request, wav_calibration, canceled)
}

/// Resolve the same channel choices for preview and registration. Only a
/// missing legacy selection may inherit channel rows from normalization.
pub(crate) fn normalize_import_config(raw: &Value) -> Result<(Value, Vec<u16>)> {
    let saved = &raw["config"];
    let saved_selection = legacy_config::parse_raw_selected_channels(saved.get("selected_channels"))
        .map_err(invalid)?;
    if !saved["input_hardware_device_id"].is_null()
        && saved_selection.as_ref().is_some_and(Vec::is_empty)
    {
        return Err(invalid("已绑定输入硬件的配置必须至少选择一个通道"));
    }
    let mut config = legacy_config::normalize_config(raw, Some(0)).map_err(invalid)?;
    let selected = if let Some(selection) = saved_selection {
        config["selected_channels"] = json!(selection);
        selection
    } else {
        legacy_config::parse_raw_selected_channels(config.get("selected_channels"))
            .map_err(invalid)?
            .ok_or_else(|| invalid("离线导入缺少配置的选中通道列表"))?
    };
    if selected.len() > legacy_config::MAX_SELECTED_CHANNELS {
        return Err(invalid("请选择 1 至 6 个不重复的输入通道"));
    }
    Ok((config, selected))
}

pub(crate) fn freeze_with_sidecars(
    tx: &Transaction<'_>,
    sidecars: Sidecars<'_>,
    config_id: i64,
    expected_generation: Option<&str>,
    info: WavInfo,
    request: &ImportRequest,
    wav_calibration: &WavCalibrationScan,
    canceled: &impl Fn() -> bool,
) -> Result<FrozenImport> {
    let data_dir = sidecars.data;
    media_format(info)?;
    let generation = ConfigIdHistory::read(tx)
        .map_err(storage)?
        .generation(config_id)
        .map_err(storage)?;
    if generation.as_deref() != expected_generation {
        return Err((
            "CONFIG_SELECTION_CHANGED",
            "选中的配置代次已变化，请重新选择".into(),
        ));
    }
    let raw = config_read::get_config_in_transaction(tx, config_id).map_err(storage)?;
    let roles = legacy_config::parse_config_channel_roles(&raw["config"]).map_err(invalid)?;
    let (mut config, selected) = normalize_import_config(&raw)?;
    if config["config_id"].as_i64() != Some(config_id) {
        return Err(invalid("离线导入缺少已保存的配置身份"));
    }
    if selected.is_empty() {
        legacy_config::validate_channel_roles(
            &selected,
            &roles.vibration_channels,
            roles.primary_vibration,
            None,
        )
    } else {
        legacy_config::validate_frozen_channel_roles(&selected, &roles)
    }
    .map_err(invalid)?;
    config_read::materialize_steady_segments(&mut config).map_err(invalid)?;
    let (mapping, mapping_pairs) = import_mapping(&request.assignments, info.channels, &selected)?;
    let (range, notices) =
        resolve_import_window(info, request).map_err(|error| invalid(error.to_string()))?;
    let frames = [range.start_frame, range.end_frame];
    let [start, end] = frames.map(|frame| frame as f64 / f64::from(info.sample_rate));
    let mut warnings = notices.into_iter().map(|warning| warning.message).collect();
    let calibration = freeze_calibration(
        tx,
        &sidecars,
        config["input_hardware_device_id"].as_i64(),
        &mapping_pairs,
        wav_calibration,
        request.use_calibration,
        &mut warnings,
    )?;
    drop(sidecars);
    let ai_binding = &raw["ai_binding"];
    let params_json = match &ai_binding["params_json"] {
        Value::Null => None,
        Value::String(text) => Some(text.as_str()),
        _ => {
            return Err((
                "ANALYSIS_AI_CONFIG",
                "离线导入的 AI 绑定参数格式无效".into(),
            ))
        }
    };
    let multi = crate::ai_settings::parse_multi_ai_from_params(params_json, false)
        .map_err(|detail| ("ANALYSIS_AI_CONFIG", detail.to_owned()))?;
    let ai_enabled = if mapping_pairs.is_empty() || ai_binding.is_null() {
        false
    } else {
        match (&ai_binding["enabled"], ai_binding["enabled"].as_i64()) {
            (Value::Bool(false), _) | (_, Some(0)) => false,
            (Value::Bool(true), _) | (_, Some(1)) => true,
            _ => {
                return Err((
                    "ANALYSIS_AI_CONFIG",
                    "离线导入的 AI 绑定启用状态无效".into(),
                ))
            }
        }
    };
    let base_timeout = (2.0 * (end - start)).max(30.0);
    let multi = multi
        .filter(|_| ai_enabled)
        .map(|cfg| {
            crate::develop_capture_plan::freeze_multi_ai(
                tx,
                &cfg,
                ai_binding["binding_id"].as_i64(),
            )
            .map_err(|detail| ("ANALYSIS_AI_CONFIG", detail.to_owned()))
        })
        .transpose()?;
    let (execution_timeout_seconds, frozen_toolchain) = if ai_enabled && multi.is_none() {
        let toolchain_id = ai_binding["toolchain_id"]
            .as_str()
            .map(str::trim)
            .filter(|id| crate::ai_settings::valid_id(id))
            .ok_or(("ANALYSIS_AI_CONFIG", "已启用的 AI 绑定缺少有效工具链编号".to_owned()))?;
        let override_ms = match ai_binding.get("timeout_ms") {
            None | Some(Value::Null) => None,
            Some(value) => Some(value.as_i64().filter(|ms| *ms > 0).ok_or((
                "ANALYSIS_AI_CONFIG",
                "AI 绑定的超时设置无效".to_owned(),
            ))?),
        };
        let toolchain = crate::develop_capture_plan::freeze_toolchain(tx, toolchain_id, override_ms)
            .map_err(|detail| ("ANALYSIS_AI_CONFIG", detail.to_owned()))?;
        let mut frozen_binding = ai_binding.clone();
        if let Some(obj) = frozen_binding.as_object_mut() {
            obj.insert("state".into(), json!("metadata_frozen"));
        }
        config["ai_binding"] = frozen_binding;
        let ai_timeout = toolchain["timeout_seconds"].as_f64().unwrap_or_default();
        (base_timeout + ai_timeout, Some(toolchain))
    } else {
        (base_timeout, None)
    };
    let mapped_channels: Vec<u16> = mapping_pairs
        .iter()
        .map(|&(_, config_channel)| config_channel)
        .collect();
    let frozen_goldens = jingchen_backend::develop_goldens::DevelopGoldens::freeze_for_import(
        &data_dir.join("golden_samples"),
        &config,
        &mapped_channels,
        canceled,
    )
    .map_err(|error| invalid(error.to_string()))?;
    warnings.extend(frozen_goldens.warnings);
    let golden_references = if let Some(goldens) = frozen_goldens.goldens {
        Some(json!({"state":"frozen","evidence":goldens.import_evidence()}))
    } else if !frozen_goldens.missing_required_channels.is_empty() {
        Some(json!({
            "state": "unavailable",
            "missing_channels": frozen_goldens.missing_required_channels,
            "detail": "部分通道黄金样本不可用，本次导入不进行黄金样本对比判定",
        }))
    } else {
        None
    };
    let mut envelope = json!({
        "schema":"analysis-input/v1","config":config,
        "workorder":{"import_ingress":{"schema":crate::develop_analysis_store::IMPORTED_INGRESS_SCHEMA}},
        "channel_mapping":mapping,
        "analysis":{"window_start_seconds":start,"window_end_seconds":end,
            "algorithm_revision":"legacy-judgment/v1",
            "execution_timeout_seconds":execution_timeout_seconds,"queue_timeout_seconds":null,"toolchain":frozen_toolchain},
    });
    if let Some(multi) = multi {
        multi.apply(&mut envelope);
    }
    bounded_json(&envelope)?;
    bounded_json(&calibration)?;
    if let Some(ref goldens) = golden_references {
        bounded_json(goldens)?;
    }
    Ok(FrozenImport {
        config_id,
        info,
        config: envelope,
        calibration,
        golden_references,
        frames,
        warnings,
    })
}

fn import_mapping(
    assignments: &[ChannelAssignment],
    count: u16,
    selected: &[u16],
) -> Result<(Value, Vec<(u16, u16)>)> {
    if assignments.len() > usize::from(count) {
        return Err(invalid("导入通道映射超过原 WAV 通道数"));
    }
    let mut sources = BTreeSet::new();
    let mut by_config_channel = BTreeMap::new();
    let mut active = false;
    let mut rows = Vec::with_capacity(assignments.len());
    for &assignment in assignments {
        let column = assignment.wav_channel();
        if column >= count || !sources.insert(column) {
            return Err(invalid("原 WAV 通道映射重复或超出范围"));
        }
        let (mode, target) = match assignment {
            ChannelAssignment::Config { config_channel, .. } => {
                if !selected.contains(&config_channel)
                    || by_config_channel.insert(config_channel, column).is_some()
                {
                    return Err(invalid("目标配置通道重复或不在配置的选中通道内"));
                }
                ("config", Some(config_channel))
            }
            ChannelAssignment::Chart { .. } => ("chart", None),
            ChannelAssignment::Ignore { .. } => ("ignore", None),
        };
        active |= mode != "ignore";
        rows.push(json!({"wav_channel_index":column,"mode":mode,"channel_index":target}));
    }
    if !active {
        return Err(invalid("至少选一路用于分析或图表的 WAV 通道"));
    }
    Ok((
        json!({"schema":"audio-import-map/v2","source_channel_count":count,"assignments":rows}),
        by_config_channel
            .into_iter()
            .map(|(config_channel, wav_channel)| (wav_channel, config_channel))
            .collect(),
    ))
}

fn freeze_calibration(
    tx: &Transaction<'_>,
    files: &Sidecars<'_>,
    hardware_id: Option<i64>,
    mapping_pairs: &[(u16, u16)],
    wav_calibration: &WavCalibrationScan,
    enabled: bool,
    warnings: &mut Vec<String>,
) -> Result<Value> {
    // The resolver calls this only for missing overrides. Cache the lookup,
    // including a missing row, across all channels that need DB fallback.
    let mut asset = None;
    let mut ranges = None;
    let resolved = resolve_imported_wav_calibration(wav_calibration, mapping_pairs, enabled, |index| {
        if asset.is_none() {
            asset = Some(
                hardware_id
                    .filter(|id| *id > 0)
                    .map(|id| read_by_hardware_id(tx, id))
                    .transpose()?
                    .flatten(),
            );
        }
        let Some(asset) = asset.as_ref().and_then(Option::as_ref) else { return Ok(None); };
        let Some(db) = asset.calibration.channels.get(usize::from(index))
            .filter(|entry| entry.trusted).and_then(|entry| entry.correction_db)
        else { return Ok(None); };
        let gain = if asset.calibration.version == 1 {
            managed_correction_pa_per_v(db)
        } else {
            if ranges.is_none() {
                ranges = Some(files.reconcile(&read_inventory(tx)?)?);
            }
            match ranges.as_ref().unwrap().legacy_import_correction(asset.hardware_id, index) {
                Some(legacy_db) => managed_correction_pa_per_v(legacy_db),
                None => voltage_correction_pa_per_v(db),
            }
        };
        Ok::<_, Error>(gain.map(|gain| json!({"deviation_value":gain})))
    })?;
    warnings.extend(resolved.uncalibrated_config_channels.iter().map(|&index| {
        format!(
            "配置物理通道 {} 没有可用的冻结麦克风校准。",
            u32::from(index) + 1
        )
    }));
    Ok(resolved.calibration)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Media {
    format: String,
    sample_rate_hz: u32,
    channel_count: u16,
    frame_count: u64,
    duration_ms: u64,
    byte_size: u64,
}

impl Media {
    fn new(info: WavInfo, bytes: u64) -> Result<Self> {
        if !(44..=MAX_WAV_BYTES).contains(&bytes) {
            return Err(invalid("原 WAV 大小超出 develop RIFF 导入范围"));
        }
        Ok(Self {
            format: media_format(info)?.into(),
            sample_rate_hz: info.sample_rate,
            channel_count: info.channels,
            frame_count: info.frames,
            duration_ms: (info.frames * 1000).div_ceil(u64::from(info.sample_rate)),
            byte_size: bytes,
        })
    }
}

fn media_format(info: WavInfo) -> Result<&'static str> {
    if info.container != Container::Riff
        || info.channels == 0
        || info.sample_rate == 0
        || info.frames == 0
        || info.frames > MAX_WAV_BYTES
        || info.bits_per_sample != info.bytes_per_sample * 8
    {
        return Err(invalid("离线导入需要完整且符合原格式的未压缩 RIFF/WAV"));
    }
    match (info.encoding, info.bits_per_sample) {
        (Encoding::Pcm, 8 | 16 | 24 | 32 | 64) => Ok("WAV_PCM"),
        (Encoding::Float, 32 | 64) => Ok("WAV_IEEE_FLOAT"),
        _ => Err(invalid("原 WAV 的采样格式不受 develop 导入支持")),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileId {
    volume_serial: u64,
    identifier: [u8; 16],
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportWitness {
    schema: String,
    ids: ImportIds,
    config_id: i64,
    original_path: PathBuf,
    final_path: PathBuf,
    staged_leaf: String,
    media: Media,
    file_id: FileId,
    directory_file_id: [u8; 16],
    sha256: String,
    accepted_at: String,
    verified_at: String,
    config_json: String,
    calibration_json: String,
    #[serde(default)]
    golden_references: Option<Value>,
    frames: [u64; 2],
    warnings: Vec<String>,
}

impl ImportWitness {
    fn source_identity(&self) -> String {
        format!("sha256:{}", self.sha256)
    }

    fn hardware_json(&self) -> Result<String> {
        let mut obj = Map::new();
        obj.insert("import_artifact".into(), json!({
            "schema":WITNESS_SCHEMA,"audio_id":self.ids.audio_id,"save_job_id":self.ids.save_job_id,
            "full_wav_sha256":self.sha256,"file_id":self.file_id,"directory_file_id":self.directory_file_id,
            "analysis_frame_range":{"start_frame":self.frames[0].to_string(),"end_frame":self.frames[1].to_string()},
        }));
        if let Some(goldens) = &self.golden_references {
            obj.insert("golden_references".into(), goldens.clone());
        }
        bounded_json(&Value::Object(obj))
    }
}

pub(crate) struct PreparedImport {
    db_path: PathBuf,
    witness: ImportWitness,
    _directory: AnchoredDirectory,
    _wav: File,
    _receipt: File,
}

#[derive(Debug, Serialize)]
pub(crate) struct ImportReceipt {
    pub(crate) run_id: String,
    pub(crate) audio_id: String,
    pub(crate) save_job_id: String,
    pub(crate) final_path: PathBuf,
    pub(crate) source_identity: String,
    pub(crate) sample_rate_hz: u32,
    pub(crate) channel_count: u16,
    pub(crate) frame_count: u64,
    pub(crate) byte_size: u64,
    pub(crate) registration: &'static str,
    pub(crate) analysis_submitted: bool,
    pub(crate) warnings: Vec<String>,
}

impl PreparedImport {
    pub(crate) fn inspect(&self) -> Result<ImportReceipt> {
        let conn = open_read_only(&self.db_path)?.ok_or_else(|| invalid("没有独立运行数据库"))?;
        let tx = conn.unchecked_transaction().map_err(storage)?;
        require_format(&tx, &self.witness.media.format)?;
        let registered = registration(&tx, &self.witness)?;
        tx.commit().map_err(storage)?;
        Ok(self.receipt(if registered {
            "existing"
        } else {
            "published_unregistered"
        }))
    }

    pub(crate) fn commit<G>(
        &self,
        canceled: &impl Fn() -> bool,
        authorize: impl FnOnce() -> Result<G>,
    ) -> Result<(ImportReceipt, G)> {
        check_cancel(canceled)?;
        let witness = &self.witness;
        let mut connection = open_write(&self.db_path)?;
        require_format(&connection, &witness.media.format)?;
        let authorization = authorize()?;
        check_cancel(canceled)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage)?;
        let existing = registration(&tx, witness)?;
        if !existing {
            insert_rows(&tx, witness)?;
            if !registration(&tx, witness)? {
                return Err(conflict("无法确认导入运行与音频的同一事务登记"));
            }
        }
        tx.commit().map_err(|error| {
            (
                "IMPORT_COMMIT_UNCERTAIN",
                format!(
                    "离线导入登记结果待核对，已保留音频和凭据（{}）：{error}",
                    witness.final_path.display()
                ),
            )
        })?;
        Ok((
            self.receipt(if existing { "existing" } else { "registered" }),
            authorization,
        ))
    }

    fn receipt(&self, registration: &'static str) -> ImportReceipt {
        let witness = &self.witness;
        ImportReceipt {
            run_id: witness.ids.run_id.clone(),
            audio_id: witness.ids.audio_id.clone(),
            save_job_id: witness.ids.save_job_id.clone(),
            final_path: witness.final_path.clone(),
            source_identity: witness.source_identity(),
            sample_rate_hz: witness.media.sample_rate_hz,
            channel_count: witness.media.channel_count,
            frame_count: witness.media.frame_count,
            byte_size: witness.media.byte_size,
            registration,
            analysis_submitted: false,
            warnings: witness.warnings.clone(),
        }
    }
}

pub(crate) fn prepare(
    db_path: &Path,
    ids: ImportIds,
    original: &mut ImportedSource,
    frozen: FrozenImport,
    canceled: &impl Fn() -> bool,
) -> Result<PreparedImport> {
    ids.validate()?;
    check_cancel(canceled)?;
    if original.info() != frozen.info {
        return Err(conflict("原 WAV 与选择时的冻结格式不一致"));
    }
    let conn = open_read_only(db_path)?.ok_or_else(|| invalid("没有独立运行数据库"))?;
    require_format(&conn, media_format(frozen.info)?)?;
    let accepted = SystemTime::now();
    let (date, micros) = timestamp_parts(&conn, accepted, 0).map_err(storage)?;
    let accepted_at = format!("{date}.{micros:06}Z");
    let logical = audio_directory(db_path)?;
    let parent =
        AnchoredDirectory::open(logical.parent().expect("managed data parent")).map_err(storage)?;
    let physical = parent.resolved_guid_directory().join("run_audio");
    if !physical.exists() {
        match fs::create_dir(&physical) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(storage(error)),
        }
    }
    let directory = AnchoredDirectory::open(&logical).map_err(storage)?;
    if directory.resolved_guid_directory() != physical {
        return Err(conflict("受管目录与原来固定的运行数据目录不符"));
    }
    let root = directory.resolved_guid_directory();
    let final_path = logical.join(format!("{}.wav", ids.run_id));
    let receipt_path = root.join(witness_leaf(&ids));
    // A durable witness is the only way to reattach a published file. Never
    // adopt an unrelated file just because its name or bytes match.
    require_absent(&receipt_path)?;
    let physical_destination = root.join(final_path.file_name().expect("fixed WAV name"));
    require_absent(&physical_destination)?;
    let mut audio = StagedFile::create(root, &ids.run_id, "wav")?;
    let (original_path, media, digest) = original
        .with_original_wav(|source_path, reader| {
            let bytes = reader.seek(SeekFrom::End(0)).map_err(storage)?;
            let media = Media::new(frozen.info, bytes)?;
            reader.seek(SeekFrom::Start(0)).map_err(storage)?;
            let sha = transfer(reader, &mut audio.file, bytes, canceled)?;
            Ok::<_, Error>((source_path.to_owned(), media, sha))
        })
        .map_err(storage)??;
    audio.file.sync_all().map_err(storage)?;
    check_media(&mut audio.file, &media, &digest, canceled)?;
    let (date, micros) =
        timestamp_parts(&conn, SystemTime::now().max(accepted), 0).map_err(storage)?;
    let verified_at = format!("{date}.{micros:06}Z");
    drop(conn);
    let witness = ImportWitness {
        schema: WITNESS_SCHEMA.into(),
        ids,
        config_id: frozen.config_id,
        original_path,
        final_path,
        staged_leaf: audio.leaf.clone(),
        media,
        file_id: file_id(&audio.file)?,
        directory_file_id: *directory.identity().file_id(),
        sha256: digest,
        accepted_at,
        verified_at,
        config_json: bounded_json(&frozen.config)?,
        calibration_json: bounded_json(&frozen.calibration)?,
        golden_references: frozen.golden_references,
        frames: frozen.frames,
        warnings: frozen.warnings,
    };
    let serialized = serde_json::to_vec(&witness).map_err(storage)?;
    if serialized.len() > MAX_WITNESS_BYTES {
        return Err(invalid("导入凭据超出容量"));
    }
    let mut receipt = StagedFile::create(root, &witness.ids.run_id, "receipt")?;
    receipt.file.write_all(&serialized).map_err(storage)?;
    receipt.file.sync_all().map_err(storage)?;
    check_cancel(canceled)?;
    if let Err(error) = receipt.publish(&receipt_path) {
        audio.keep = receipt.keep;
        return Err(error);
    }
    // If publication fails with a durable receipt, retain the prepared media
    // by its named identity. It is recoverable and never a committed DB row.
    audio.keep = true;
    audio
        .publish(&physical_destination)
        .map_err(|(_, detail)| {
            (
                "IMPORT_PUBLICATION_UNCERTAIN",
                format!(
                    "已保留导入凭据和已核验的 WAV 证据（{}）：{detail}",
                    receipt_path.display()
                ),
            )
        })?;
    if file_id(&audio.file)? != witness.file_id {
        return Err(conflict("新发布的 WAV 文件标识不一致"));
    }
    Ok(PreparedImport {
        db_path: db_path.into(),
        witness,
        _directory: directory,
        _wav: audio.file.try_clone().map_err(storage)?,
        _receipt: receipt.file.try_clone().map_err(storage)?,
    })
}

/// Reattach a fully published original WAV using the exact staged receipt.
/// A still-staged recording is reported with its candidate path for explicit
/// recovery. This function never renames files or modifies SQLite.
pub(crate) fn recover_published(
    db_path: &Path,
    ids: &ImportIds,
    canceled: &impl Fn() -> bool,
) -> Result<PreparedImport> {
    ids.validate()?;
    check_cancel(canceled)?;
    let logical = audio_directory(db_path)?;
    let directory = AnchoredDirectory::open(&logical).map_err(storage)?;
    let root = directory.resolved_guid_directory();
    let mut receipt = open_read(root.join(witness_leaf(ids)))?;
    let mut bytes = Vec::new();
    (&mut receipt)
        .take(MAX_WITNESS_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(storage)?;
    if bytes.len() > MAX_WITNESS_BYTES {
        return Err(invalid("导入凭据超出容量"));
    }
    let witness: ImportWitness = serde_json::from_slice(&bytes).map_err(storage)?;
    let target = logical.join(format!("{}.wav", ids.run_id));
    if &witness.ids != ids
        || witness.schema != WITNESS_SCHEMA
        || witness.final_path != target
        || &witness.directory_file_id != directory.identity().file_id()
        || witness.file_id.volume_serial != directory.identity().volume_serial()
        || !witness.original_path.is_absolute()
        || witness.config_id <= 0
        || !hex_text(&witness.sha256, 64)
        || witness.frames[0] >= witness.frames[1]
        || witness.frames[1] > witness.media.frame_count
        || witness.verified_at < witness.accepted_at
        || !valid_stage_leaf(&witness.staged_leaf, &ids.run_id)
        || witness.config_json.len() > MAX_FROZEN_BYTES
        || witness.calibration_json.len() > MAX_FROZEN_BYTES
    {
        return Err(conflict("导入恢复凭据与原身份或受管目录不符"));
    }
    let physical_destination = root.join(target.file_name().expect("fixed WAV name"));
    let mut wav = match open_read(&physical_destination) {
        Ok(file) => file,
        Err(_)
            if fs::symlink_metadata(&physical_destination)
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound) =>
        {
            let path = root.join(&witness.staged_leaf);
            let mut staged = open_read(&path)?;
            if file_id(&staged)? != witness.file_id {
                return Err(conflict("暂存 WAV 身份不符"));
            }
            check_media(&mut staged, &witness.media, &witness.sha256, canceled)?;
            return Err((
                "IMPORT_STAGED_ONLY",
                format!("导入尚未发布，已核对完整暂存 WAV：{}", path.display()),
            ));
        }
        Err(error) => return Err(error),
    };
    if file_id(&wav)? != witness.file_id {
        return Err(conflict("原始导入 WAV 文件标识发生变化"));
    }
    check_media(&mut wav, &witness.media, &witness.sha256, canceled)?;
    Ok(PreparedImport {
        db_path: db_path.into(),
        witness,
        _directory: directory,
        _wav: wav,
        _receipt: receipt,
    })
}

fn audio_directory(db_path: &Path) -> Result<PathBuf> {
    if !db_path.is_absolute()
        || db_path.file_name().and_then(|name| name.to_str()) != Some("run_v2.db")
    {
        return Err(invalid("离线导入需要应用的独立运行库绝对路径"));
    }
    Ok(db_path
        .parent()
        .expect("an absolute database path has a parent")
        .join("run_audio"))
}

fn witness_leaf(ids: &ImportIds) -> String {
    format!(".import-{}.json", ids.run_id)
}

fn valid_stage_leaf(leaf: &str, run_id: &str) -> bool {
    leaf.strip_prefix(&format!(".import-{run_id}-"))
        .and_then(|suffix| suffix.strip_suffix(".wav.part"))
        .is_some_and(|random| hex_text(random, 32))
}

fn hex_text(bytes: &str, length: usize) -> bool {
    bytes.len() == length
        && bytes
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn require_absent(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(_) => Err(conflict("该导入身份已有音频或恢复凭据，请先核对")),
        Err(error) => Err(storage(error)),
    }
}

fn bounded_json(value: &Value) -> Result<String> {
    let text = serde_json::to_string(value).map_err(storage)?;
    if text.len() > MAX_FROZEN_BYTES || !value.is_object() {
        return Err(invalid("离线导入的冻结快照无效或超出容量"));
    }
    Ok(text)
}

fn check_media(
    file: &mut File,
    expected: &Media,
    hash: &str,
    canceled: &impl Fn() -> bool,
) -> Result<()> {
    check_cancel(canceled)?;
    let len = file.metadata().map_err(storage)?.len();
    file.seek(SeekFrom::Start(0)).map_err(storage)?;
    let actual = WavStream::open(&mut *file).map_err(storage)?.info();
    if Media::new(actual, len)? != *expected {
        return Err(conflict("原样发布的 WAV 格式或尺寸不符"));
    }
    file.seek(SeekFrom::Start(0)).map_err(storage)?;
    if transfer(file, &mut io::sink(), expected.byte_size, canceled)? != hash {
        return Err(conflict("原样发布的 WAV 整体摘要不符"));
    }
    Ok(())
}

fn transfer(
    source: &mut (impl Read + ?Sized),
    mut sink: impl Write,
    expected: u64,
    canceled: &impl Fn() -> bool,
) -> Result<String> {
    let mut digest = Sha256::new();
    let mut remaining = expected;
    let mut buffer = vec![0_u8; BUFFER];
    while remaining != 0 {
        check_cancel(canceled)?;
        let batch = remaining.min(BUFFER as u64) as usize;
        source.read_exact(&mut buffer[..batch]).map_err(storage)?;
        sink.write_all(&buffer[..batch]).map_err(storage)?;
        digest.update(&buffer[..batch]);
        remaining -= batch as u64;
    }
    if source.read(&mut [0]).map_err(storage)? != 0 {
        return Err(conflict("导入 WAV 原文件长度发生变化"));
    }
    check_cancel(canceled)?;
    Ok(format!("{:x}", digest.finalize()))
}

fn open_read(path: impl AsRef<Path>) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(storage)?;
    file_id(&file)?;
    Ok(file)
}

fn file_id(file: &File) -> Result<FileId> {
    let meta = file.metadata().map_err(storage)?;
    let mut id = FILE_ID_INFO::default();
    let mut standard = FILE_STANDARD_INFO::default();
    let read = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&mut id as *mut FILE_ID_INFO).cast(),
            std::mem::size_of_val(&id) as u32,
        ) != 0
            && GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileStandardInfo,
                (&mut standard as *mut FILE_STANDARD_INFO).cast(),
                std::mem::size_of_val(&standard) as u32,
            ) != 0
    };
    if !meta.is_file()
        || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || !read
        || standard.Directory
        || standard.DeletePending
        || standard.NumberOfLinks != 1
    {
        return Err(conflict("导入副本不是单一链接的普通文件"));
    }
    Ok(FileId {
        volume_serial: id.VolumeSerialNumber,
        identifier: id.FileId.Identifier,
    })
}

struct StagedFile {
    file: File,
    leaf: String,
    keep: bool,
}

impl StagedFile {
    fn create(root: &Path, run_id: &str, purpose: &str) -> Result<Self> {
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(storage)?;
        let random: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let leaf = format!(".import-{run_id}-{random}.{purpose}.part");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .access_mode(FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(root.join(&leaf))
            .map_err(storage)?;
        file_id(&file)?;
        Ok(Self {
            file,
            leaf,
            keep: false,
        })
    }

    fn publish(&mut self, target: &Path) -> Result<()> {
        let identity = file_id(&self.file)?;
        let name: Vec<_> = target.as_os_str().encode_wide().collect();
        let size = std::mem::size_of::<FILE_RENAME_INFO>() + name.len() * 2;
        let mut bytes = vec![0_u64; size.div_ceil(8)];
        let rename = bytes.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        // Use the held file and a destination in the pinned physical
        // directory. The file is never linked or opened by a temporary alias.
        let moved = unsafe {
            (*rename).Anonymous.ReplaceIfExists = false;
            (*rename).FileNameLength = (name.len() * 2) as u32;
            std::ptr::copy_nonoverlapping(
                name.as_ptr(),
                std::ptr::addr_of_mut!((*rename).FileName).cast::<u16>(),
                name.len(),
            );
            SetFileInformationByHandle(
                self.file.as_raw_handle(),
                FileRenameInfo,
                rename.cast(),
                size as u32,
            )
        };
        if moved == 0 {
            return Err(storage(io::Error::last_os_error()));
        }
        self.keep = true;
        let probe = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(target)
            .map_err(storage)?;
        if file_id(&probe)? != identity || file_id(&self.file)? != identity {
            return Err(conflict("发布的文件身份与核验文件不符"));
        }
        self.file.sync_all().map_err(storage)
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if !self.keep {
            let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
            unsafe {
                SetFileInformationByHandle(
                    self.file.as_raw_handle(),
                    FileDispositionInfo,
                    (&disposition as *const FILE_DISPOSITION_INFO).cast(),
                    std::mem::size_of_val(&disposition) as u32,
                );
            }
        }
    }
}

fn open_write(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NOFOLLOW
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(storage)?;
    conn.busy_timeout(Duration::from_millis(25))
        .map_err(storage)?;
    conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, 4 * MAX_FROZEN_BYTES as i32);
    conn.pragma_update(None, "foreign_keys", true)
        .map_err(storage)?;
    conn.pragma_update(None, "synchronous", "FULL")
        .map_err(storage)?;
    let mode: String = conn
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .map_err(storage)?;
    if !matches!(mode.as_str(), "delete" | "truncate" | "persist" | "wal") {
        return Err(invalid("运行数据库未启用可恢复的 SQLite 日志"));
    }
    Ok(conn)
}

fn require_format(conn: &Connection, format: &str) -> Result<()> {
    let schema = schema_version(conn)?;
    if format == "WAV_PCM" || schema == 3 && format == "WAV_IEEE_FLOAT" {
        Ok(())
    } else {
        Err((
            "IMPORT_FORMAT_UNSUPPORTED",
            "此版本的运行库无法登记原浮点 WAV，请先升级运行库。".into(),
        ))
    }
}

fn registration(tx: &Transaction<'_>, w: &ImportWitness) -> Result<bool> {
    let hardware = w.hardware_json()?;
    let run = tx.query_row(
        "SELECT ingress_kind='IMPORTED' AND trigger_source='IMPORT' AND config_id=?2 AND hardware_id IS NULL
            AND imported_source_identity=?3 COLLATE BINARY AND imported_source_path=?4 COLLATE BINARY
            AND imported_expected_frame_count=?5 AND config_snapshot_json=?6 COLLATE BINARY
            AND hardware_snapshot_json=?7 COLLATE BINARY AND calibration_snapshot_json=?8 COLLATE BINARY
            AND accepted_at=?9 COLLATE BINARY
         FROM main.run WHERE run_id=?1 COLLATE BINARY",
        params![w.ids.run_id,w.config_id,w.source_identity(),path_text(&w.original_path)?,w.media.frame_count,
            w.config_json,hardware,w.calibration_json,w.accepted_at], |row| row.get::<_,bool>(0),
    ).optional().map_err(storage)?;
    let mut q = tx.prepare(
        "SELECT audio_id=?1 COLLATE BINARY AND save_job_id=?2 COLLATE BINARY AND run_id=?3 COLLATE BINARY
            AND source_kind='IMPORTED_SOURCE' AND source_identity=?4 COLLATE BINARY AND content_revision=1
            AND final_path=?5 COLLATE BINARY AND container_format=?6 AND sample_rate_hz=?7
            AND channel_count=?8 AND frame_count=?9 AND duration_ms=?10 AND byte_size=?11
            AND closed_verified_at=?12 COLLATE BINARY AND created_at=?12 COLLATE BINARY
         FROM main.audio WHERE audio_id=?1 OR save_job_id=?2 OR run_id=?3 OR final_path=?5 COLLATE NOCASE LIMIT 2",
    ).map_err(storage)?;
    let mut rows = q
        .query(params![
            w.ids.audio_id,
            w.ids.save_job_id,
            w.ids.run_id,
            w.source_identity(),
            path_text(&w.final_path)?,
            w.media.format,
            w.media.sample_rate_hz,
            w.media.channel_count,
            w.media.frame_count,
            w.media.duration_ms,
            w.media.byte_size,
            w.verified_at
        ])
        .map_err(storage)?;
    let audio = rows
        .next()
        .map_err(storage)?
        .map(|row| row.get::<_, bool>(0))
        .transpose()
        .map_err(storage)?;
    if rows.next().map_err(storage)?.is_some() {
        return Err(conflict("音频身份或导入目标路径已有冲突"));
    }
    match (run, audio) {
        (None, None) => Ok(false),
        (Some(true), Some(true)) => Ok(true),
        _ => Err(conflict("独立运行库已有与导入凭据不符的记录，保留原始音频")),
    }
}

fn insert_rows(tx: &Transaction<'_>, w: &ImportWitness) -> Result<()> {
    let before = tx.total_changes();
    let run = tx
        .execute(
            "INSERT OR ABORT INTO main.run(run_id,ingress_kind,trigger_source,config_id,
          imported_source_identity,imported_source_path,imported_expected_frame_count,
          causal_revision,config_snapshot_json,hardware_snapshot_json,calibration_snapshot_json,
          state,judgment_source,accepted_at,updated_at)
          VALUES(?1,'IMPORTED','IMPORT',?2,?3,?4,?5,0,?6,?7,?8,'ACTIVE','NONE',?9,?9)",
            params![
                w.ids.run_id,
                w.config_id,
                w.source_identity(),
                path_text(&w.original_path)?,
                w.media.frame_count,
                w.config_json,
                w.hardware_json()?,
                w.calibration_json,
                w.accepted_at
            ],
        )
        .map_err(storage)?;
    let audio = tx.execute(
        "INSERT OR ABORT INTO main.audio(audio_id,save_job_id,run_id,source_kind,source_identity,content_revision,
           final_path,container_format,sample_rate_hz,channel_count,frame_count,duration_ms,byte_size,closed_verified_at,created_at)
         VALUES(?1,?2,?3,'IMPORTED_SOURCE',?4,1,?5,?6,?7,?8,?9,?10,?11,?12,?12)",
        params![w.ids.audio_id,w.ids.save_job_id,w.ids.run_id,w.source_identity(),path_text(&w.final_path)?,
            w.media.format,w.media.sample_rate_hz,w.media.channel_count,w.media.frame_count,
            w.media.duration_ms,w.media.byte_size,w.verified_at],
    ).map_err(storage)?;
    if run != 1 || audio != 1 || tx.total_changes().checked_sub(before) != Some(2) {
        return Err(conflict("离线导入触发意外数据库修改"));
    }
    Ok(())
}

fn path_text(path: &Path) -> Result<&str> {
    path.to_str()
        .filter(|text| path.is_absolute() && !text.contains('\0'))
        .ok_or_else(|| invalid("离线导入的文件路径需要绝对 Unicode 路径"))
}

fn check_cancel(cancelled: &impl Fn() -> bool) -> Result<()> {
    if cancelled() {
        Err(("IMPORT_CANCELED", "离线导入已取消".into()))
    } else {
        Ok(())
    }
}

fn invalid(detail: impl Into<String>) -> (&'static str, String) {
    ("IMPORT_INVALID", detail.into())
}
fn conflict(detail: impl Into<String>) -> (&'static str, String) {
    ("IMPORT_IDENTITY_CONFLICT", detail.into())
}
fn storage(error: impl std::fmt::Display) -> (&'static str, String) {
    ("IMPORT_STORAGE", error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use jingchen_backend::record_analysis::imported::ImportFrameRange;

    fn ids() -> ImportIds {
        ImportIds {
            run_id: "00000000-0000-4000-8000-000000002001".into(),
            audio_id: "00000000-0000-4000-8000-000000002002".into(),
            save_job_id: "00000000-0000-4000-8000-000000002003".into(),
        }
    }

    fn databases(root: &Path, version: i64) -> (Connection, PathBuf) {
        let config = Connection::open(root.join("settings.db")).unwrap();
        config.execute_batch(
            "CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, config_name TEXT, selected_channels TEXT,
               input_hardware_device_id INTEGER, analysis_duration REAL, analysis_window_offset_ms INTEGER,
               record_duration REAL, fault_types_json TEXT, manual_judgment_buttons_visible INTEGER);
             INSERT INTO test_config_table VALUES(1,'test import','[7]',NULL,0.003,0,1.0,'[]',0);
             CREATE TABLE channel_config_table(channel_config_id INTEGER PRIMARY KEY,config_id INTEGER,channel_index INTEGER);
             INSERT INTO channel_config_table VALUES(1,1,7);
             CREATE TABLE test_config_ai_binding_table(binding_id INTEGER PRIMARY KEY,config_id INTEGER,enabled INTEGER);"
        ).unwrap();
        let db = root.join("run_v2.db");
        let storage = Connection::open(&db).unwrap();
        storage.execute_batch(
            "PRAGMA application_id=1245924688;
             CREATE TABLE run(run_id TEXT PRIMARY KEY, ingress_kind TEXT NOT NULL, trigger_source TEXT NOT NULL,
                config_id INTEGER NOT NULL, hardware_id INTEGER, imported_source_identity TEXT, imported_source_path TEXT,
                imported_expected_frame_count INTEGER, causal_revision INTEGER NOT NULL, config_snapshot_json TEXT NOT NULL,
                hardware_snapshot_json TEXT NOT NULL, calibration_snapshot_json TEXT NOT NULL, state TEXT NOT NULL,
                judgment_source TEXT NOT NULL, accepted_at TEXT NOT NULL, updated_at TEXT NOT NULL,
                CHECK(ingress_kind='IMPORTED' AND trigger_source='IMPORT' AND imported_expected_frame_count>0));
             CREATE TABLE audio(audio_id TEXT PRIMARY KEY, save_job_id TEXT UNIQUE, run_id TEXT UNIQUE REFERENCES run(run_id),
                source_kind TEXT, source_identity TEXT, content_revision INTEGER, final_path TEXT COLLATE NOCASE UNIQUE,
                container_format TEXT, sample_rate_hz INTEGER, channel_count INTEGER, frame_count INTEGER, duration_ms INTEGER,
                byte_size INTEGER, closed_verified_at TEXT, created_at TEXT,
                CHECK(source_kind='IMPORTED_SOURCE' AND content_revision=1));
             CREATE TABLE analysis_attempt(attempt_id TEXT PRIMARY KEY);"
        ).unwrap();
        storage
            .pragma_update(None, "user_version", version)
            .unwrap();
        (config, db)
    }

    #[test]
    fn untagged_fallback_is_bit_identical_after_migration_and_range_edit() {
        use crate::{develop_channel_workbench, develop_managed_input_write::{self, SaveCalibration}};
        let dir = tempfile::tempdir().unwrap();
        let (conn, _) = databases(dir.path(), 2);
        let path = dir.path().join("settings.db");
        conn.execute_batch("CREATE TABLE managed_audio_input_table(hardware_id, alias, hardware_revision,
            stable_backend_uid, descriptor_device_name, descriptor_hostapi_name, descriptor_sample_rate_hz,
            descriptor_input_channels, calibration_revision, calibration_json, updated_time);").unwrap();
        let legacy = r#"{"version":1,"channels":[{"channel_index":0,"trusted":true,"channel_calibration_revision":3,"correction_db":87.9588,"standard_spl":94.0}]}"#;
        conn.execute("INSERT INTO managed_audio_input_table VALUES(1,'USB',4,NULL,'USB','ASIO',48000,1,3,?1,NULL)", [legacy]).unwrap();
        let freeze = || {
            let files = develop_channel_workbench::lock(dir.path()).unwrap();
            let tx = conn.unchecked_transaction().unwrap();
            freeze_calibration(&tx, &files, Some(1), &[(0, 0)], &Ok(None), true, &mut Vec::new())
                .unwrap()["In1"]["deviation_value"].as_f64().unwrap().to_bits()
        };
        let before = freeze();
        {
            let files = develop_channel_workbench::lock(dir.path()).unwrap();
            files.save_workbench(&conn, &json!({"version":1,"known_hardware_ids":[],"rows":[{
                "hardware_id":"1","physical_channel":1,"full_scale_v_peak":0.5
            }]})).unwrap();
            files.ensure_v2_migrated(&path).unwrap();
        }
        assert_eq!(freeze(), before);
        let mut edit = SaveCalibration { hardware_id: 1, expected_hardware_revision: 4,
            expected_calibration_revision: 3, channel_index: 0, trusted: false, correction_db: None,
            standard_spl: None, dyblue_full_scale_v_peak: None, full_scale_v_peak: Some(2.5),
            range_only: true, dyblue_input_type: None };
        develop_managed_input_write::save_manual_calibration(&path, dir.path(), &edit).unwrap();
        assert_eq!(freeze(), before);
        edit.range_only = false;
        edit.trusted = true;
        edit.correction_db = Some(120.0);
        edit.full_scale_v_peak = None;
        develop_managed_input_write::save_manual_calibration(&path, dir.path(), &edit).unwrap();
        assert_eq!(freeze(), voltage_correction_pa_per_v(120.0).unwrap().to_bits());
    }

    fn make_wav(path: &Path, float: bool) -> Vec<u8> {
        let (tag, bits, samples) = if float {
            (3u16, 32u16, vec![0_u8; 48])
        } else {
            (1, 24, (0..36).collect())
        };
        let block = 3 * (bits / 8);
        let mut wave = b"RIFF".to_vec();
        wave.extend(((36 + samples.len()) as u32).to_le_bytes());
        wave.extend(b"WAVEfmt ");
        wave.extend(16_u32.to_le_bytes());
        wave.extend(tag.to_le_bytes());
        wave.extend(3_u16.to_le_bytes());
        wave.extend(48_000_u32.to_le_bytes());
        wave.extend((48_000_u32 * u32::from(block)).to_le_bytes());
        wave.extend(block.to_le_bytes());
        wave.extend(bits.to_le_bytes());
        wave.extend(b"data");
        wave.extend((samples.len() as u32).to_le_bytes());
        wave.extend(samples);
        fs::write(path, &wave).unwrap();
        wave
    }

    fn request() -> ImportRequest {
        ImportRequest {
            start_seconds: 0.0,
            duration_seconds: 1.0,
            frame_range: Some(ImportFrameRange {
                start_frame: 1,
                end_frame: 4,
            }),
            use_calibration: false,
            assignments: vec![
                ChannelAssignment::Config {
                    wav_channel: 2,
                    config_channel: 7,
                },
                ChannelAssignment::Chart { wav_channel: 0 },
                ChannelAssignment::Ignore { wav_channel: 1 },
            ],
        }
    }

    #[test]
    fn multi_ai_import_preserves_late_dashboard_slots_when_earlier_channels_are_unmapped() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let (config, _) = databases(&root, 3);
        crate::develop_capture_plan::tests::install_multi(&config);
        config.execute_batch("ALTER TABLE test_config_table ADD result_dashboard_layout TEXT;
            ALTER TABLE test_config_table ADD vibration_channel_indices TEXT;
            ALTER TABLE test_config_table ADD vibration_view_channel_index INTEGER;
            INSERT INTO channel_config_table VALUES(2,1,3),(3,1,2),(4,1,6),(5,1,1),(6,1,0);").unwrap();
        let path = root.join("original.wav");
        make_wav(&path, false);
        let original = ImportedSource::open(&path).unwrap();
        let mut layout = jingchen_backend::dashboard_layout::default_develop_layout();
        for count in 3..=6 {
            // request() maps physical CH8 to WAV column 2, regardless of its dashboard slot.
            let mut order = vec![3, 2, 6, 1, 0];
            order.truncate(count - 1);
            order.push(7);
            layout["panels"][0]["channel"] = json!(format!("selected_{count}"));
            config.execute("UPDATE test_config_table SET selected_channels=?1, result_dashboard_layout=?2,
                vibration_channel_indices='[3,2]', vibration_view_channel_index=2",
                params![json!(order).to_string(), layout.to_string()]).unwrap();
            let tx = config.unchecked_transaction().unwrap();
            let frozen = freeze(&tx, &root, 1, None, original.info(), &request(), &Ok(None), &|| false).unwrap();
            assert_eq!(frozen.config["config"]["selected_channels"], json!(order));
            assert_eq!(frozen.config["config"]["result_dashboard_layout"], layout);
            assert_eq!(frozen.config["analysis"]["ai_strategy"]["strategy"], "at_least_n");
            assert_eq!(frozen.config["analysis"]["ai_models"][1]["toolchain_id"], "main");
            assert!(crate::develop_analysis_store::check_initial_analysis_input(&frozen.config).unwrap());
        }
    }

    #[test]
    fn multi_ai_import_freezes_all_enabled_models_or_rejects_the_binding() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let (config, _) = databases(&root, 3);
        crate::develop_capture_plan::tests::install_multi(&config);
        let path = root.join("original.wav");
        make_wav(&path, false);
        let original = ImportedSource::open(&path).unwrap();
        let load = || {
            let tx = config.unchecked_transaction().unwrap();
            freeze(
                &tx,
                &root,
                1,
                None,
                original.info(),
                &request(),
                &Ok(None),
                &|| false,
            )
        };
        let frozen = load().unwrap();
        let analysis = &frozen.config["analysis"];
        assert_eq!(analysis["execution_timeout_seconds"], 55.0);
        assert_eq!(analysis["ai_models"].as_array().unwrap().len(), 2);
        assert_eq!(
            analysis["ai_models"][0]["recipe"]["params"]["decision_threshold"],
            0.6
        );
        assert_eq!(analysis["toolchain"], analysis["ai_models"][1]["recipe"]);
        assert_eq!(analysis["ai_strategy"]["min_pass_count"], 1);
        assert!(
            crate::develop_analysis_store::check_initial_analysis_input(&frozen.config).unwrap()
        );
        for sql in [
            "UPDATE test_config_ai_binding_table SET params_json=json_set(params_json,'$.multi_ai_v1.min_pass_count',2)",
            "UPDATE test_config_ai_binding_table SET params_json='{\"multi_ai_v1\":null}'",
            "UPDATE test_config_ai_binding_table SET params_json='{\"multi_ai_v1\":{}}'",
        ] {
            config.execute_batch(sql).unwrap();
            assert_eq!(load().unwrap_err().0, "ANALYSIS_AI_CONFIG");
        }
        config
            .execute_batch("UPDATE test_config_ai_binding_table SET params_json='{}'")
            .unwrap();
        let legacy = load().unwrap();
        assert_eq!(legacy.config["analysis"].as_object().unwrap().len(), 6);
        assert_eq!(legacy.config["analysis"]["execution_timeout_seconds"], 45.0);
    }

    #[test]
    fn steady_segment_import_freezes_missing_channel_rows_and_rejects_sql_text_null() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let (config, _) = databases(&root, 3);
        let path = root.join("original.wav");
        make_wav(&path, false);
        let original = ImportedSource::open(&path).unwrap();
        config.execute_batch("DELETE FROM channel_config_table; ALTER TABLE channel_config_table ADD COLUMN steady_segment_config_json TEXT;").unwrap();
        let freeze_config = || {
            let tx = config.unchecked_transaction().unwrap();
            freeze(
                &tx,
                &root,
                1,
                None,
                original.info(),
                &request(),
                &Ok(None),
                &|| false,
            )
        };
        let frozen = freeze_config().unwrap();
        assert_eq!(frozen.config["config"]["channels"][0]["channel_index"], 7);
        assert_eq!(
            frozen.config["config"]["channels"][0]["steady_segment_config"]["enabled"],
            true
        );
        config
            .execute("INSERT INTO channel_config_table VALUES(1,1,7,'null')", [])
            .unwrap();
        assert!(freeze_config().is_err());
    }

    #[test]
    fn task4_import_eight_wav_columns_round_trip_to_six_configured_slots() {
        use jingchen_backend::wav_store::{FinishMode, WavSpec, WavStore};
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let (config, db) = databases(&root, 3);
        config.execute_batch("ALTER TABLE test_config_table ADD COLUMN vibration_channel_indices TEXT;
            ALTER TABLE test_config_table ADD COLUMN vibration_view_channel_index INTEGER;
            UPDATE test_config_table SET selected_channels='[7,3,6,2,1,0]',
                vibration_channel_indices='[6,2]',vibration_view_channel_index=2;
            INSERT INTO channel_config_table VALUES(2,1,3),(3,1,6),(4,1,2),(5,1,1),(6,1,0);").unwrap();
        let path = root.join("original.wav");
        let spec = WavSpec { channels:8, sample_rate:8000, expected_frames:2000 };
        let mut wav = WavStore::create_new(&path, spec).unwrap();
        let samples = [0.1,0.2,0.3,0.4,0.5,0.6,0.7,0.8].repeat(spec.expected_frames as usize);
        wav.append(&samples).unwrap();
        assert_eq!(wav.finish(FinishMode::Complete).durable_frames, spec.expected_frames);
        drop(wav);
        let mut original = ImportedSource::open(&path).unwrap();
        let mut request = request();
        request.frame_range = Some(ImportFrameRange { start_frame:0, end_frame:spec.expected_frames });
        request.assignments = vec![
            ChannelAssignment::Config { wav_channel:7, config_channel:0 },
            ChannelAssignment::Config { wav_channel:4, config_channel:2 },
            ChannelAssignment::Config { wav_channel:3, config_channel:1 },
            ChannelAssignment::Config { wav_channel:1, config_channel:6 },
            ChannelAssignment::Config { wav_channel:0, config_channel:3 },
            ChannelAssignment::Chart { wav_channel:6 },
            ChannelAssignment::Ignore { wav_channel:5 },
        ];
        let tx = config.unchecked_transaction().unwrap();
        let frozen = freeze(&tx, &root, 1, None, original.info(), &request, &Ok(None), &|| false).unwrap();
        assert_eq!(frozen.config["config"]["selected_channels"], json!([7,3,6,2,1,0]));
        tx.commit().unwrap();
        let ids = ids();
        let prepared = prepare(&db, ids.clone(), &mut original, frozen, &|| false).unwrap();
        let (receipt, _) = prepared.commit(&|| false, || Ok(())).unwrap();
        assert_eq!(receipt.channel_count, 8);
        assert_eq!(fs::read(receipt.final_path).unwrap(), fs::read(path).unwrap());
        drop(prepared);
        let mut input = crate::develop_import_analysis::open(&db, &ids.run_id, &ids.audio_id, &|| false).unwrap();
        let result = serde_json::to_value(input.analyze(&|| false).unwrap().analysis).unwrap();
        let slots = result["dashboard_channels"].as_array().unwrap();
        assert_eq!(slots.iter().map(|slot| slot["chart_channel"].clone()).collect::<Vec<_>>(),
            [json!(null),json!(0),json!(1),json!(4),json!(3),json!(7)]);
        assert!(result["assignments"].as_array().unwrap().contains(&json!({"kind":"chart","wav_channel":6})));
        assert!(result["channels"].as_array().unwrap().iter().any(|lane| lane["source_channel"] == 6));
        assert_eq!(slots[2]["kind"], "vibration");
        assert_eq!(slots[2]["primary_vibration"], false);
        assert_eq!(slots[3]["primary_vibration"], true);
    }

    #[test]
    fn review_round1_invalid_roles_abort_import_before_staging_or_registration() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let (config, db) = databases(&root, 3);
        config.execute_batch("ALTER TABLE test_config_table ADD COLUMN vibration_channel_indices TEXT;
            ALTER TABLE test_config_table ADD COLUMN vibration_view_channel_index INTEGER;
            INSERT INTO channel_config_table VALUES(2,1,0),(3,1,1);").unwrap();
        let path = root.join("original.wav");
        let bytes = make_wav(&path, false);
        let mut source = ImportedSource::open(&path).unwrap();
        let mut request = request();
        request.assignments[0] = ChannelAssignment::Config { wav_channel: 2, config_channel: 0 };
        let storage = Connection::open(&db).unwrap();
        for (selection, vibration, primary, reason) in [
            ("[0,1]", "[7]", 7, "振动通道必须是不重复的已选输入通道"),
            ("[0,0,1]", "[1]", 1, "请选择 1 至 6 个不重复的输入通道"),
            ("[0,1,2,3,4,5,6]", "[1]", 1, "请选择 1 至 6 个不重复的输入通道"),
            ("[0,1]", "[0,1]", 1, "至少保留 1 路声学通道"),
            ("[]", "[7]", 7, "振动通道必须是不重复的已选输入通道"),
        ] {
            config.execute("UPDATE test_config_table SET selected_channels=?1,
                vibration_channel_indices=?2, vibration_view_channel_index=?3", (selection, vibration, primary)).unwrap();
            let result = (|| -> Result<()> {
                let tx = config.unchecked_transaction().unwrap();
                let frozen = freeze(&tx, &root, 1, None, source.info(), &request, &Ok(None), &|| false)?;
                tx.commit().unwrap();
                prepare(&db, ids(), &mut source, frozen, &|| false)?.commit(&|| false, || Ok(()))?;
                Ok(())
            })();
            let counts: (u64, u64) = storage.query_row(
                "SELECT (SELECT count(*) FROM run), (SELECT count(*) FROM audio)",
                [], |row| Ok((row.get(0)?, row.get(1)?)),
            ).unwrap();
            assert_eq!(counts, (0, 0), "invalid role configuration registered an import: {selection}, {vibration}");
            assert_eq!(result, Err(("IMPORT_INVALID", reason.into())));
            assert!(!root.join("run_audio").exists());
        }
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn review_round2_bound_empty_selection_cannot_stage_an_import_using_dormant_rows() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let (config, db) = databases(&root, 3);
        config.execute_batch("UPDATE test_config_table SET selected_channels='[]', input_hardware_device_id=1;").unwrap();
        let path = root.join("original.wav");
        make_wav(&path, false);
        let mut source = ImportedSource::open(&path).unwrap();
        let result = (|| -> Result<()> {
            let tx = config.unchecked_transaction().unwrap();
            let frozen = freeze(&tx, &root, 1, None, source.info(), &request(), &Ok(None), &|| false)?;
            tx.commit().unwrap();
            prepare(&db, ids(), &mut source, frozen, &|| false)?.commit(&|| false, || Ok(()))?;
            Ok(())
        })();
        let storage = Connection::open(&db).unwrap();
        let counts: (i64, i64) = storage.query_row(
            "SELECT (SELECT count(*) FROM run), (SELECT count(*) FROM audio)", [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert_eq!(counts, (0, 0));
        assert_eq!(result, Err(("IMPORT_INVALID", "已绑定输入硬件的配置必须至少选择一个通道".into())));
        assert!(!root.join("run_audio").exists());
    }

    #[test]
    fn review_round1_import_preserves_legacy_mono_vibration() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let (config, db) = databases(&root, 3);
        config.execute_batch("ALTER TABLE test_config_table ADD COLUMN vibration_view_channel_index INTEGER;
            UPDATE test_config_table SET vibration_view_channel_index=7;").unwrap();
        let path = root.join("original.wav");
        make_wav(&path, false);
        let mut source = ImportedSource::open(&path).unwrap();
        let tx = config.unchecked_transaction().unwrap();
        let frozen = freeze(&tx, &root, 1, None, source.info(), &request(), &Ok(None), &|| false).unwrap();
        assert!(frozen.config["config"].get("vibration_channel_indices").is_none());
        tx.commit().unwrap();
        let ids = ids();
        prepare(&db, ids.clone(), &mut source, frozen, &|| false).unwrap()
            .commit(&|| false, || Ok(())).unwrap();
        let mut input = crate::develop_import_analysis::open(&db, &ids.run_id, &ids.audio_id, &|| false).unwrap();
        let measured = input.analyze(&|| false).unwrap().analysis;
        assert_eq!(measured.channels[1].role, jingchen_backend::record_analysis::ChannelRole::Vibration);
    }

    #[test]
    fn complete_pcm_registration_is_atomic_and_restart_recovers_exact_published_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let (config, db) = databases(&root, 3);
        let path = root.join("original.wav");
        let bytes = make_wav(&path, false);
        let mut original = ImportedSource::open(&path).unwrap();
        let tx = config.unchecked_transaction().unwrap();
        let frozen = freeze(&tx, &root, 1, None, original.info(), &request(), &Ok(None), &|| false)
            .unwrap();
        assert_eq!(frozen.frames, [1, 4]);
        assert_eq!(
            frozen.config["channel_mapping"]["assignments"][0],
            json!({"wav_channel_index":2,"mode":"config","channel_index":7})
        );
        assert_eq!(frozen.calibration, json!({}));
        tx.commit().unwrap();

        let ids = ids();
        let prepared = prepare(&db, ids.clone(), &mut original, frozen, &|| false).unwrap();
        let storage = Connection::open(&db).unwrap();
        storage.execute_batch("CREATE TRIGGER fail_audio BEFORE INSERT ON audio BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();
        assert!(prepared.commit(&|| false, || Ok(())).is_err());
        assert_eq!(
            storage
                .query_row("SELECT count(*) FROM run", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(fs::read(&prepared.witness.final_path).unwrap(), bytes);
        drop(prepared);
        let published = recover_published(&db, &ids, &|| false).unwrap();
        assert_eq!(
            published.inspect().unwrap().registration,
            "published_unregistered"
        );
        storage.execute_batch("DROP TRIGGER fail_audio").unwrap();
        let (receipt, _) = published.commit(&|| false, || Ok(())).unwrap();
        assert_eq!(
            receipt.source_identity,
            format!("sha256:{:x}", Sha256::digest(&bytes))
        );
        assert_eq!(receipt.frame_count, 4);
        assert_eq!(receipt.channel_count, 3);
        assert!(!receipt.analysis_submitted);
        assert_eq!(receipt.registration, "registered");
        let (existing, _) = published.commit(&|| false, || Ok(())).unwrap();
        assert_eq!(existing.registration, "existing");
        assert_eq!(published.inspect().unwrap().registration, "existing");
        drop(published);
        assert_eq!(fs::read(receipt.final_path).unwrap(), bytes);
        assert_eq!(
            storage
                .query_row("SELECT count(*) FROM audio", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            storage
                .query_row("SELECT count(*) FROM analysis_attempt", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn validates_mapping_and_rejects_float_for_original_v2_schema_before_writing() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let (config, db) = databases(&root, 2);
        let path = root.join("float.wav");
        make_wav(&path, true);
        let mut original = ImportedSource::open(&path).unwrap();
        let tx = config.unchecked_transaction().unwrap();
        let mut wrong = request();
        wrong
            .assignments
            .push(ChannelAssignment::Chart { wav_channel: 2 });
        assert!(freeze(&tx, &root, 1, None, original.info(), &wrong, &Ok(None), &|| false).is_err());
        let frozen = freeze(&tx, &root, 1, None, original.info(), &request(), &Ok(None), &|| false)
            .unwrap();
        tx.commit().unwrap();
        let result = prepare(&db, ids(), &mut original, frozen, &|| false);
        assert!(matches!(result, Err(("IMPORT_FORMAT_UNSUPPORTED", _))));
        assert!(!root.join("run_audio").exists());
        let storage = Connection::open(&db).unwrap();
        storage.pragma_update(None, "user_version", 3).unwrap();
        let tx = config.unchecked_transaction().unwrap();
        let frozen = freeze(&tx, &root, 1, None, original.info(), &request(), &Ok(None), &|| false)
            .unwrap();
        tx.commit().unwrap();
        let prepared = prepare(&db, ids(), &mut original, frozen, &|| false).unwrap();
        let (receipt, _) = prepared.commit(&|| false, || Ok(())).unwrap();
        assert_eq!(
            storage
                .query_row("SELECT container_format FROM audio", [], |row| row
                    .get::<_, String>(0))
                .unwrap(),
            "WAV_IEEE_FLOAT"
        );
        assert_eq!(
            fs::read(receipt.final_path).unwrap(),
            fs::read(path).unwrap()
        );
    }
}
