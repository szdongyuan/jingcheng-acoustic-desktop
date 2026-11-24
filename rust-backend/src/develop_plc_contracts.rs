//! Operator-provided local develop PLC protocol declarations.
//!
//! This is not attestation of the PLC program, the site document, trigger
//! timing, or operator identity. A protected, monotonic authority would be
//! needed to detect a valid declaration replaced before this open or rolled
//! back across restarts. The file and all directory ancestors stay pinned
//! while this object lives; callers must retain it through factory admission
//! and the armed session, and separately verify live PLC/recording evidence.
//! Commissioning writes only local declarations and the initial intent ledger.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    num::NonZeroU64,
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::Path,
};

use jingchen_backend::{anchored_wav::AnchoredDirectory, config_id_history::is_generation};
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use windows_sys::Win32::Storage::FileSystem::{
    FileRenameInfo, FileStandardInfo, GetFileInformationByHandleEx, SetFileInformationByHandle,
    DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ,
    FILE_GENERIC_WRITE, FILE_RENAME_INFO, FILE_SHARE_READ, FILE_STANDARD_INFO,
};

use crate::{
    develop_plc_effects::PlcEffectJournal,
    develop_plc_output_plan::{DeclaredOutputContract, ErrorEncoding},
    develop_station_plan::{
        StationPlanSet, StationSelection, VersionedOutputContract, MAX_STATIONS,
    },
};

type Result<T> = std::result::Result<T, (&'static str, String)>;
const FILE_NAME: &str = "develop_plc_protocols.json";

pub(crate) fn site_protocol_present(data: &std::path::Path) -> bool {
    data.join(FILE_NAME).is_file()
}
const MAX_BYTES: u64 = 128 * 1024;
const MAX_ENTRIES: usize = 256;
const MAX_REFERENCE_BYTES: usize = 512;

/// Config IDs and the row incarnation expected by the selecting session.
/// `None` explicitly expects a row with no generation; it does not skip the
/// generation check. A caller must recheck the login/selection before arming.
#[derive(Clone, Debug)]
pub(crate) struct RequestedStation {
    pub(crate) config_id: i64,
    pub(crate) config_generation: Option<String>,
}

#[derive(Debug)]
pub(crate) struct ExpectedStation {
    config_id: i64,
    generation: Option<String>,
    plc_id: i64,
    contract: VersionedOutputContract,
    layout_sha256: [u8; 32],
    protocol_reference: String,
}

impl ExpectedStation {
    pub(crate) fn config_id(&self) -> i64 {
        self.config_id
    }
    pub(crate) fn config_generation(&self) -> Option<&str> {
        self.generation.as_deref()
    }
    pub(crate) fn plc_id(&self) -> i64 {
        self.plc_id
    }
    pub(crate) fn revision(&self) -> NonZeroU64 {
        self.contract.revision
    }
    pub(crate) fn layout_sha256(&self) -> [u8; 32] {
        self.layout_sha256
    }
    pub(crate) fn protocol_reference(&self) -> &str {
        &self.protocol_reference
    }
}

/// Keep this object alive until disarm. No mutable reference to the pinned
/// file is exposed; Windows share mode denies writes, deletion and replacement.
pub(crate) struct ProtocolRegistry {
    _directory: AnchoredDirectory,
    file: File,
    file_bytes: u64,
    content_sha256: [u8; 32],
    selections: Vec<StationSelection>,
    expected: Vec<ExpectedStation>,
}

impl ProtocolRegistry {
    /// `data_dir` must be an existing absolute, local, non-reparse directory
    /// chain. Missing declarations are unavailable, never implicit defaults.
    /// Call on a background admission worker, before opening PLC or CPAL.
    pub(crate) fn load(data_dir: &Path, requested: &[RequestedStation]) -> Result<Self> {
        if !data_dir.is_absolute() {
            return Err(invalid("PLC 协议目录必须是本机绝对路径"));
        }
        let directory =
            AnchoredDirectory::open(data_dir).map_err(|error| unavailable(error.to_string()))?;
        let mut file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(directory.resolved_guid_directory().join(FILE_NAME))
            .map_err(|error| unavailable(format!("无法读取现场 PLC 协议声明：{error}")))?;
        let bytes = read_document(&mut file)?;
        let file_bytes = bytes.len() as u64;
        let content_sha256 = Sha256::digest(&bytes).into();
        let (selections, expected) = parse_declarations(&bytes, requested)?;
        Ok(Self {
            _directory: directory,
            file,
            file_bytes,
            content_sha256,
            selections,
            expected,
        })
    }

    pub(crate) fn selections(&self) -> &[StationSelection] {
        &self.selections
    }
    pub(crate) fn expected_stations(&self) -> &[ExpectedStation] {
        &self.expected
    }
    /// Identity of the pinned declaration bytes, not proof of authorship.
    pub(crate) fn content_sha256(&self) -> [u8; 32] {
        self.content_sha256
    }

    /// Must precede opening any native source or station connection. The
    /// pinned declaration remains a guard only while `self` is retained.
    pub(crate) fn compare_plan(&self, plan: &StationPlanSet) -> Result<()> {
        if inspect_file(&self.file)? != self.file_bytes {
            return Err(changed());
        }
        compare_frozen(&self.expected, plan)
    }
}

/// Read back the local declaration without opening a PLC, input or journal.
pub(crate) fn installed_status(data: &Path) -> Result<Value> {
    match std::fs::symlink_metadata(data) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(json!({"installed":false}))
        }
        Err(error) => return Err(unavailable(error.to_string())),
    }
    let directory =
        AnchoredDirectory::open(data).map_err(|error| unavailable(error.to_string()))?;
    let mut file = match OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(directory.resolved_guid_directory().join(FILE_NAME))
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(json!({"installed":false}))
        }
        Err(error) => return Err(unavailable(error.to_string())),
    };
    let bytes = read_document(&mut file)?;
    let document: Value =
        serde_json::from_slice(&bytes).map_err(|error| invalid(error.to_string()))?;
    parse_declarations(&bytes, &requested_document(&document)?)?;
    Ok(json!({
        "installed":true, "path":data.join(FILE_NAME),
        "sha256":hex_sha256(Sha256::digest(&bytes).into()), "document":document,
    }))
}

fn read_document(file: &mut File) -> Result<Vec<u8>> {
    let file_bytes = inspect_file(file)?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| unavailable(format!("读取 PLC 协议声明失败：{error}")))?;
    if bytes.len() as u64 != file_bytes {
        return Err(invalid("PLC 协议声明大小超限或在读取时变化"));
    }
    Ok(bytes)
}

fn compare_frozen(expected: &[ExpectedStation], plan: &StationPlanSet) -> Result<()> {
    if plan.stations().len() != expected.len() {
        return Err(changed());
    }
    for (station, expected) in plan.stations().iter().zip(expected) {
        let output = station.output().ok_or_else(changed)?;
        if output.plan().station() != station.plc()
            || !matches_expected(
                expected,
                station.plc().config_id,
                station.plc().config_generation.as_deref(),
                station.plc().plc_id,
                output.revision(),
                output.plan().contract(),
                output.layout_fingerprint(),
            )
            || output.plan().layout_fingerprint() != output.layout_fingerprint()
        {
            return Err(changed());
        }
    }
    Ok(())
}

/// Calculate the exact current address-layout digest for an operator-authored
/// draft. All wire declarations are supplied by the operator. No device is opened.
pub(crate) fn draft(
    configuration: &rusqlite::Connection,
    data: &Path,
    mut document: Value,
) -> Result<Value> {
    let requested = requested_document(&document)?;
    let stations = document["stations"]
        .as_array_mut()
        .ok_or_else(|| invalid("PLC 工位列表无效"))?;
    let placeholder = "0".repeat(64);
    for station in stations {
        let fields = station
            .as_object_mut()
            .ok_or_else(|| invalid("PLC 工位声明无效"))?;
        if fields
            .insert("layout_sha256".into(), json!(placeholder))
            .is_some()
        {
            return Err(invalid("草稿需由当前冻结配置生成布局摘要"));
        }
    }
    let encoded = serde_json::to_vec(&document).map_err(|error| invalid(error.to_string()))?;
    let (selection, mut expected) = parse_declarations(&encoded, &requested)?;
    let plans = StationPlanSet::load(
        configuration,
        &data.join("develop_cpal_bindings.db"),
        &selection,
    )?;
    for (station, expected) in plans.stations().iter().zip(&mut expected) {
        expected.layout_sha256 = station.output().ok_or_else(changed)?.layout_fingerprint();
    }
    compare_frozen(&expected, &plans)?;
    for (declared, expected) in document["stations"]
        .as_array_mut()
        .ok_or_else(changed)?
        .iter_mut()
        .zip(&expected)
    {
        declared["layout_sha256"] = json!(hex_sha256(expected.layout_sha256));
    }
    Ok(document)
}

fn validate_declaration(
    configuration: &rusqlite::Connection,
    data: &Path,
    document: &Value,
) -> Result<(AnchoredDirectory, std::path::PathBuf, Vec<u8>, usize)> {
    let bytes = serde_json::to_vec_pretty(document).map_err(|error| invalid(error.to_string()))?;
    let requested = requested_document(document)?;
    let (selection, expected) = parse_declarations(&bytes, &requested)?;
    let plans = StationPlanSet::load(
        configuration,
        &data.join("develop_cpal_bindings.db"),
        &selection,
    )?;
    compare_frozen(&expected, &plans)?;
    let directory =
        AnchoredDirectory::open(data).map_err(|error| unavailable(error.to_string()))?;
    let path = directory.resolved_guid_directory().join(FILE_NAME);
    Ok((directory, path, bytes, expected.len()))
}

fn write_and_verify(file: &mut File, bytes: &[u8]) -> Result<()> {
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|error| unavailable(error.to_string()))?;
    if inspect_file(file)? != bytes.len() as u64 {
        return Err(changed());
    }
    let mut readback = vec![0; bytes.len()];
    file.seek(SeekFrom::Start(0))
        .and_then(|_| file.read_exact(&mut readback))
        .map_err(|error| unavailable(error.to_string()))?;
    if readback != bytes {
        return Err(changed());
    }
    Ok(())
}

/// Install an explicitly supplied first declaration after exact comparison
/// with local configuration. The existing declaration and effect history
/// have no replacement path here.
pub(crate) fn install_first(
    configuration: &rusqlite::Connection,
    data: &Path,
    document: &Value,
) -> Result<Value> {
    let (directory, path, bytes, stations) = validate_declaration(configuration, data, document)?;
    if path
        .try_exists()
        .map_err(|error| unavailable(error.to_string()))?
    {
        return Err(("PLC_PROTOCOL_EXISTS", "已存在现场 PLC 协议声明".into()));
    }
    let journal_exists = data
        .join("develop_plc_effects.db")
        .try_exists()
        .map_err(|error| unavailable(error.to_string()))?;
    let has_armed = data
        .join("develop_station_generations.db")
        .try_exists()
        .map_err(|error| unavailable(error.to_string()))?;
    if journal_exists {
        PlcEffectJournal::open(data).map_err(|error| unavailable(error.to_string()))?;
    } else if has_armed {
        return Err((
            "PLC_EFFECT_STORAGE",
            "工位曾经准备运行，需恢复原 PLC 写入凭据库".into(),
        ));
    } else {
        PlcEffectJournal::initialize(data).map_err(|error| unavailable(error.to_string()))?;
    }
    let mut staged = tempfile::Builder::new()
        .prefix(".develop-plc-")
        .suffix(".part")
        .tempfile_in(directory.resolved_guid_directory())
        .map_err(|error| unavailable(error.to_string()))?;
    write_and_verify(staged.as_file_mut(), &bytes)?;
    let installed = staged
        .persist_noclobber(&path)
        .map_err(|error| match error.error.kind() {
            std::io::ErrorKind::AlreadyExists => {
                ("PLC_PROTOCOL_EXISTS", "已存在现场 PLC 协议声明".into())
            }
            _ => unavailable(error.error.to_string()),
        })?;
    installed
        .sync_all()
        .map_err(|error| ("PLC_PROTOCOL_INSTALL_UNCERTAIN", error.to_string()))?;
    Ok(
        json!({"path": data.join(FILE_NAME), "sha256":hex_sha256(Sha256::digest(&bytes).into()), "stations":stations}),
    )
}

/// Replace an already installed declaration once the effect journal has no
/// unresolved PLC write attempts.
pub(crate) fn replace_installed(
    configuration: &rusqlite::Connection,
    data: &Path,
    document: &Value,
) -> Result<Value> {
    let (directory, path, bytes, stations) = validate_declaration(configuration, data, document)?;
    if !path
        .try_exists()
        .map_err(|error| unavailable(error.to_string()))?
    {
        return Err(("PLC_PROTOCOL_MISSING", "尚未登记现场 PLC 协议声明".into()));
    }
    let journal = PlcEffectJournal::open(data).map_err(|error| unavailable(error.to_string()))?;
    if journal
        .has_any_unresolved()
        .map_err(|error| unavailable(error.to_string()))?
    {
        return Err((
            "PLC_RECEIPT_PENDING",
            "尚有未核对的 PLC 写入凭据，请先核对后再更新协议".into(),
        ));
    }
    drop(journal);
    let mut token = [0u8; 8];
    getrandom::fill(&mut token).map_err(|error| unavailable(error.to_string()))?;
    let hex: String = token.iter().map(|byte| format!("{byte:02x}")).collect();
    let stage_path = directory
        .resolved_guid_directory()
        .join(format!(".develop-plc-{hex}.part"));
    struct StagedReplace {
        file: File,
        path: std::path::PathBuf,
        published: bool,
    }
    impl Drop for StagedReplace {
        fn drop(&mut self) {
            if !self.published {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .access_mode(FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&stage_path)
        .map_err(|error| unavailable(error.to_string()))?;
    let mut staged = StagedReplace {
        file,
        path: stage_path,
        published: false,
    };
    write_and_verify(&mut staged.file, &bytes)?;
    let target_wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    let info_bytes = std::mem::size_of::<FILE_RENAME_INFO>() + target_wide.len() * 2;
    let mut storage = vec![0u64; info_bytes.div_ceil(8)];
    let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    let renamed = unsafe {
        (*info).Anonymous.ReplaceIfExists = true;
        (*info).FileNameLength = (target_wide.len() * 2) as u32;
        std::ptr::copy_nonoverlapping(
            target_wide.as_ptr(),
            std::ptr::addr_of_mut!((*info).FileName).cast::<u16>(),
            target_wide.len(),
        );
        SetFileInformationByHandle(
            staged.file.as_raw_handle(),
            FileRenameInfo,
            info.cast(),
            info_bytes as u32,
        )
    };
    if renamed == 0 {
        return Err(unavailable(std::io::Error::last_os_error().to_string()));
    }
    staged.published = true;
    staged
        .file
        .sync_all()
        .map_err(|error| ("PLC_PROTOCOL_INSTALL_UNCERTAIN", error.to_string()))?;
    Ok(json!({
        "path": data.join(FILE_NAME),
        "sha256": hex_sha256(Sha256::digest(&bytes).into()),
        "stations": stations,
        "replaced": true,
    }))
}

fn requested_document(document: &Value) -> Result<Vec<RequestedStation>> {
    document["stations"]
        .as_array()
        .filter(|stations| (1..=MAX_STATIONS).contains(&stations.len()))
        .ok_or_else(|| invalid("请选择一至六个工位"))?
        .iter()
        .map(|station| {
            let config_id = station["config_id"]
                .as_str()
                .and_then(positive_i64)
                .ok_or_else(|| invalid("PLC 协议配置 ID 无效"))?;
            let config_generation = match station.get("config_generation") {
                Some(Value::Null) => None,
                Some(Value::String(value)) if is_generation(value) => Some(value.clone()),
                _ => return Err(invalid("需明确指定配置代数")),
            };
            Ok(RequestedStation {
                config_id,
                config_generation,
            })
        })
        .collect()
}

fn hex_sha256(hash: [u8; 32]) -> String {
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn inspect_file(file: &File) -> Result<u64> {
    let metadata = file
        .metadata()
        .map_err(|error| unavailable(error.to_string()))?;
    if !metadata.is_file()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || !(1..=MAX_BYTES).contains(&metadata.len())
    {
        return Err(invalid("PLC 协议声明必须是有界的普通本地文件"));
    }
    let mut info = FILE_STANDARD_INFO::default();
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileStandardInfo,
            (&mut info as *mut FILE_STANDARD_INFO).cast(),
            std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
        )
    };
    if ok == 0 || info.NumberOfLinks != 1 || info.DeletePending || info.Directory {
        return Err(invalid("无法确认 PLC 协议文件的唯一链接及持有状态"));
    }
    Ok(metadata.len())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RegistryWire {
    schema: String,
    stations: Vec<StationWire>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StationWire {
    config_id: String,
    #[serde(deserialize_with = "present_option")]
    config_generation: Option<String>,
    plc_id: String,
    revision: String,
    layout_sha256: String,
    protocol_reference: String,
    handshake: Handshake,
    timing_authority: TimingAuthority,
    error_encoding: EncodingWire,
    capacities: CapacitiesWire,
}

#[derive(Deserialize)]
enum Handshake {
    #[serde(rename = "held_request_until_reset_and_finish")]
    HeldRequest,
}

#[derive(Deserialize)]
enum TimingAuthority {
    #[serde(rename = "host_observed_cursor")]
    HostObservedCursor,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum EncodingWire {
    Int16,
    S7String { capacity: u8 },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CapacitiesWire {
    #[serde(deserialize_with = "present_option")]
    input_sn: Option<u8>,
    #[serde(deserialize_with = "present_option")]
    input_model: Option<u8>,
    #[serde(deserialize_with = "present_option")]
    output_sn: Option<u8>,
    #[serde(deserialize_with = "present_option")]
    output_model: Option<u8>,
}

fn present_option<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error> {
    Option::<T>::deserialize(deserializer)
}

fn parse_declarations(
    bytes: &[u8],
    requested: &[RequestedStation],
) -> Result<(Vec<StationSelection>, Vec<ExpectedStation>)> {
    if bytes.is_empty()
        || bytes.len() as u64 > MAX_BYTES
        || requested.is_empty()
        || requested.len() > MAX_STATIONS
    {
        return Err(invalid("PLC 协议声明或所选工位数量无效"));
    }
    let wire: RegistryWire =
        serde_json::from_slice(bytes).map_err(|_| invalid("PLC 协议声明格式无效"))?;
    if wire.schema != "develop-plc-protocols/v1" || wire.stations.len() > MAX_ENTRIES {
        return Err(invalid("PLC 协议声明版本或条目数量不受支持"));
    }
    let mut declarations = BTreeMap::new();
    for station in wire.stations {
        let config_id =
            positive_i64(&station.config_id).ok_or_else(|| invalid("PLC 协议配置 ID 无效"))?;
        let plc_id =
            positive_i64(&station.plc_id).ok_or_else(|| invalid("PLC 协议设备 ID 无效"))?;
        let revision = positive_u64(&station.revision)
            .ok_or_else(|| invalid("PLC 协议版本必须是非零十进制字符串"))?;
        if station
            .config_generation
            .as_deref()
            .is_some_and(|generation| !is_generation(generation))
            || station.protocol_reference.is_empty()
            || station.protocol_reference.len() > MAX_REFERENCE_BYTES
            || station.protocol_reference.trim() != station.protocol_reference
            || station.protocol_reference.chars().any(char::is_control)
        {
            return Err(invalid("PLC 协议配置代数或现场文档引用无效"));
        }
        let layout_sha256 =
            parse_sha256(&station.layout_sha256).ok_or_else(|| invalid("PLC 协议布局摘要无效"))?;
        let capacities = station.capacities;
        if !valid_capacity(capacities.input_sn, 15)
            || !valid_capacity(capacities.input_model, 36)
            || !valid_capacity(capacities.output_sn, 1)
            || !valid_capacity(capacities.output_model, 1)
        {
            return Err(invalid("PLC STRING 声明容量无效"));
        }
        let encoding = match station.error_encoding {
            EncodingWire::Int16 => ErrorEncoding::Int16,
            EncodingWire::S7String { capacity } if (1..=254).contains(&capacity) => {
                ErrorEncoding::S7String { capacity }
            }
            _ => return Err(invalid("PLC 错误码 STRING 容量无效")),
        };
        let _declared_policy = (station.handshake, station.timing_authority);
        let expected = ExpectedStation {
            config_id,
            generation: station.config_generation,
            plc_id,
            contract: VersionedOutputContract {
                revision,
                declared: DeclaredOutputContract {
                    error_encoding: encoding,
                    input_sn_capacity: capacities.input_sn,
                    input_model_capacity: capacities.input_model,
                    output_sn_capacity: capacities.output_sn,
                    output_model_capacity: capacities.output_model,
                },
            },
            layout_sha256,
            protocol_reference: station.protocol_reference,
        };
        if declarations.insert(config_id, expected).is_some() {
            return Err(invalid("同一配置有重复 PLC 协议声明"));
        }
    }
    let mut selections = Vec::with_capacity(requested.len());
    let mut expected = Vec::with_capacity(requested.len());
    let mut config_ids = BTreeSet::new();
    let mut plc_ids = BTreeSet::new();
    for selection in requested {
        if selection.config_id <= 0
            || !config_ids.insert(selection.config_id)
            || selection
                .config_generation
                .as_deref()
                .is_some_and(|generation| !is_generation(generation))
        {
            return Err(invalid("所选配置或代数无效、重复"));
        }
        let contract = declarations.remove(&selection.config_id).ok_or_else(|| {
            unavailable(format!(
                "配置 {} 缺少现场 PLC 协议声明",
                selection.config_id
            ))
        })?;
        if selection.config_generation != contract.generation || !plc_ids.insert(contract.plc_id) {
            return Err(changed());
        }
        selections.push(StationSelection {
            config_id: selection.config_id,
            expected_generation: Some(selection.config_generation.clone()),
            output_contract: Some(contract.contract),
        });
        expected.push(contract);
    }
    Ok((selections, expected))
}

fn matches_expected(
    expected: &ExpectedStation,
    config_id: i64,
    generation: Option<&str>,
    plc_id: i64,
    revision: NonZeroU64,
    declared: DeclaredOutputContract,
    layout: [u8; 32],
) -> bool {
    expected.config_id == config_id
        && expected.generation.as_deref() == generation
        && expected.plc_id == plc_id
        && expected.contract.revision == revision
        && expected.contract.declared == declared
        && expected.layout_sha256 == layout
}

fn positive_i64(text: &str) -> Option<i64> {
    let value = text.parse::<i64>().ok()?;
    (value > 0 && value.to_string() == text).then_some(value)
}
fn positive_u64(text: &str) -> Option<NonZeroU64> {
    let value = text.parse::<u64>().ok().and_then(NonZeroU64::new)?;
    (value.to_string() == text).then_some(value)
}
fn valid_capacity(value: Option<u8>, min: u8) -> bool {
    value.is_none_or(|value| (min..=254).contains(&value))
}
fn parse_sha256(text: &str) -> Option<[u8; 32]> {
    let bytes = text.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let hex = |byte| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    };
    let mut result = [0; 32];
    for (index, pair) in bytes.chunks_exact(2).enumerate() {
        result[index] = hex(pair[0])? * 16 + hex(pair[1])?;
    }
    Some(result)
}
fn invalid(message: impl Into<String>) -> (&'static str, String) {
    ("PLC_PROTOCOL_INVALID", message.into())
}
fn unavailable(message: impl Into<String>) -> (&'static str, String) {
    ("PLC_PROTOCOL_UNAVAILABLE", message.into())
}
fn changed() -> (&'static str, String) {
    (
        "PLC_PROTOCOL_CHANGED",
        "现场 PLC 协议声明与冻结工位不一致，请重新核对".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn declaration(config_id: &str, plc_id: &str) -> Value {
        json!({
            "config_id":config_id,"config_generation":null,"plc_id":plc_id,"revision":"7",
            "layout_sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "protocol_reference":"现场测试协议 2026-11",
            "handshake":"held_request_until_reset_and_finish", "timing_authority":"host_observed_cursor",
            "error_encoding":{"kind":"int16"},
            "capacities":{"input_sn":15,"input_model":36,"output_sn":15,"output_model":null}
        })
    }

    fn bytes(stations: Vec<Value>) -> Vec<u8> {
        serde_json::to_vec(&json!({"schema":"develop-plc-protocols/v1","stations":stations}))
            .unwrap()
    }

    fn request(ids: &[i64]) -> Vec<RequestedStation> {
        ids.iter()
            .map(|&config_id| RequestedStation {
                config_id,
                config_generation: None,
            })
            .collect()
    }

    #[test]
    fn two_exact_selections_preserve_order_and_explicit_revision() {
        let (selections, expected) = parse_declarations(
            &bytes(vec![declaration("7", "11"), declaration("9", "12")]),
            &request(&[9, 7]),
        )
        .unwrap();
        assert_eq!(
            selections.iter().map(|s| s.config_id).collect::<Vec<_>>(),
            [9, 7]
        );
        assert!(selections
            .iter()
            .all(|s| s.expected_generation == Some(None)));
        assert_eq!(expected[0].plc_id(), 12);
        assert_eq!(expected[0].revision().get(), 7);
        assert!(matches_expected(
            &expected[0],
            9,
            None,
            12,
            expected[0].contract.revision,
            expected[0].contract.declared,
            expected[0].layout_sha256
        ));
        assert!(!matches_expected(
            &expected[0],
            9,
            None,
            11,
            expected[0].contract.revision,
            expected[0].contract.declared,
            expected[0].layout_sha256
        ));
        assert!(!matches_expected(
            &expected[0],
            9,
            None,
            12,
            expected[0].contract.revision,
            expected[0].contract.declared,
            [0; 32]
        ));
        assert!(!matches_expected(
            &expected[0],
            9,
            Some("different"),
            12,
            expected[0].contract.revision,
            expected[0].contract.declared,
            expected[0].layout_sha256
        ));
    }

    #[test]
    fn refuses_missing_fields_defaults_duplicate_ids_and_unapproved_policy() {
        let mut missing_generation = declaration("7", "11");
        missing_generation
            .as_object_mut()
            .unwrap()
            .remove("config_generation");
        assert!(parse_declarations(&bytes(vec![missing_generation]), &request(&[7])).is_err());
        let mut missing_capacity = declaration("7", "11");
        missing_capacity["capacities"]
            .as_object_mut()
            .unwrap()
            .remove("output_model");
        assert!(parse_declarations(&bytes(vec![missing_capacity]), &request(&[7])).is_err());
        for (field, value) in [
            ("revision", json!("0")),
            ("layout_sha256", json!("BAD")),
            ("handshake", json!("edge_only")),
            ("timing_authority", json!("physical_adc")),
            ("protocol_reference", json!("")),
            ("config_id", json!("07")),
        ] {
            let mut bad = declaration("7", "11");
            bad[field] = value;
            assert!(
                parse_declarations(&bytes(vec![bad]), &request(&[7])).is_err(),
                "{field}"
            );
        }
        assert!(parse_declarations(
            &bytes(vec![declaration("7", "11"), declaration("7", "12")]),
            &request(&[7])
        )
        .is_err());
        assert!(parse_declarations(
            &bytes(vec![declaration("7", "11"), declaration("9", "11")]),
            &request(&[7, 9])
        )
        .is_err());
        assert!(
            parse_declarations(&bytes(vec![declaration("7", "11")]), &request(&[7, 9])).is_err()
        );
        assert!(
            parse_declarations(&bytes(vec![declaration("7", "11")]), &request(&[7, 7])).is_err()
        );
    }

    #[test]
    fn generation_encoding_and_capacity_are_exact_and_bounded() {
        let mut station = declaration("7", "11");
        station["config_generation"] = json!("0123456789abcdef0123456789abcdef");
        station["error_encoding"] = json!({"kind":"s7_string","capacity":8});
        let selected = [RequestedStation {
            config_id: 7,
            config_generation: Some("0123456789abcdef0123456789abcdef".into()),
        }];
        let (_, expected) = parse_declarations(&bytes(vec![station.clone()]), &selected).unwrap();
        assert!(matches!(
            expected[0].contract.declared.error_encoding,
            ErrorEncoding::S7String { capacity: 8 }
        ));
        assert!(parse_declarations(&bytes(vec![station.clone()]), &request(&[7])).is_err());
        station["capacities"]["input_sn"] = json!(14);
        assert!(parse_declarations(&bytes(vec![station]), &selected).is_err());
        assert!(parse_declarations(&vec![b' '; MAX_BYTES as usize + 1], &request(&[7])).is_err());
    }

    #[test]
    fn opened_declaration_blocks_replacement_until_guard_is_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(FILE_NAME);
        std::fs::write(&path, bytes(vec![declaration("7", "11")])).unwrap();
        let registry = ProtocolRegistry::load(tmp.path(), &request(&[7])).unwrap();
        assert_eq!(registry.selections()[0].config_id, 7);
        assert!(OpenOptions::new().write(true).open(&path).is_err());
        assert!(std::fs::remove_file(&path).is_err());
        drop(registry);
        std::fs::write(&path, b"changed").unwrap();
    }

    #[test]
    fn replace_installed_requires_existing_protocol_and_clean_effect_journal() {
        use crate::develop_native_binding::{BindNativeInput, NativeBindingStore};
        use crate::develop_plc_effects::{
            feedback_request_sha256, ClaimResult, EffectKind, PlcEffectIntent, PlcEndpoint,
        };
        use jingchen_backend::cpal_input::{HostKind, InputDevice, InputFormat};
        use jingchen_backend::plc_trigger::{DetectedTrigger, TriggerId};
        use jingchen_backend::qpc_alignment::TriggerQpc;
        use rusqlite::{params, Connection};

        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE test_config_table(config_id INTEGER, config_name TEXT, plc_id INTEGER,
                 input_hardware_device_id INTEGER, input_device_samplerate REAL, selected_channels TEXT,
                 record_duration REAL, analysis_duration REAL, analysis_window_offset_ms INTEGER,
                 fault_types_json TEXT, manual_judgment_buttons_visible INTEGER);
             CREATE TABLE channel_config_table(channel_config_id INTEGER, config_id INTEGER, channel_index INTEGER);
             CREATE TABLE test_config_ai_binding_table(binding_id INTEGER, config_id INTEGER);
             CREATE TABLE managed_audio_input_table(hardware_id INTEGER, alias TEXT, hardware_revision INTEGER,
                 stable_backend_uid TEXT, descriptor_device_name TEXT, descriptor_hostapi_name TEXT,
                 descriptor_sample_rate_hz REAL, descriptor_input_channels INTEGER, calibration_revision INTEGER,
                 calibration_json TEXT, created_time TEXT, updated_time TEXT);
             CREATE TABLE plc_table(id INTEGER, plc_name TEXT, plc_ip TEXT, plc_rack INTEGER, plc_slot INTEGER,
                 plc_db_number INTEGER, plc_poll_interval_ms INTEGER, plc_reconnect_interval_ms INTEGER);
             CREATE TABLE plc_field_offset_table(plc_id INTEGER, start_signal_offset TEXT, sn_code_offset TEXT,
                 product_model_offset TEXT, rotation_speed_offset TEXT, current_value_offset TEXT,
                 res_testing_signal_offset TEXT, res_finish_signal_offset TEXT, res_error_code_offset TEXT,
                 res_sn_code_offset TEXT, res_result_offset TEXT, res_score_offset TEXT, res_spl_offset TEXT,
                 res_loudness_offset TEXT, res_vibrate_data_offset TEXT, res_ai_score_offset TEXT,
                 res_product_model_offset TEXT, res_spl_limit_up_offset TEXT, res_spl_limit_down_offset TEXT,
                 res_loudness_limit_up_offset TEXT, res_loudness_limit_down_offset TEXT,
                 res_vibrate_limit_up_offset TEXT, res_vibrate_limit_down_offset TEXT, res_ai_score_limit_down_offset TEXT);
             INSERT INTO test_config_table VALUES (1, '工位 A', 11, 31, 48000, '[0,1]', 1.0, 1.0, 0, '[]', 1);
             INSERT INTO channel_config_table VALUES (1,1,0),(2,1,1);
             INSERT INTO plc_table VALUES (11, 'PLC A', '127.0.0.1:1102', 0, 1, 7, 50, 3000);
             INSERT INTO plc_field_offset_table(plc_id, start_signal_offset, sn_code_offset, product_model_offset, rotation_speed_offset,
                 res_testing_signal_offset, res_finish_signal_offset, res_error_code_offset, res_sn_code_offset, res_result_offset, res_score_offset)
                 VALUES (11, '0.2', '8.0', '40.0', '90.0', '0.3', '0.4', '104.0', '112.0', '0.5', '132.0');",
        )
        .unwrap();
        let cal = r#"{"version":1,"channels":[{"channel_index":0,"trusted":true,"channel_calibration_revision":1,"correction_db":0.0},{"channel_index":1,"trusted":true,"channel_calibration_revision":1,"correction_db":0.0}]}"#;
        conn.execute(
            "INSERT INTO managed_audio_input_table VALUES (31, '输入', 2, NULL, '合成输入', 'Windows WASAPI', 48000, 2, 3, ?1, '2026', '2026')",
            params![cal],
        )
        .unwrap();
        let binding_path = data.join("develop_cpal_bindings.db");
        let catalog = [InputDevice {
            host: HostKind::Wasapi,
            id: "dev-a".into(),
            name: "合成输入".into(),
            formats: vec![InputFormat {
                channels: 2,
                min_sample_rate: 44_100,
                max_sample_rate: 48_000,
                sample_format: "F32".into(),
            }],
        }];
        NativeBindingStore::new(&binding_path)
            .bind(
                &conn,
                &BindNativeInput {
                    hardware_id: 31,
                    expected_hardware_revision: 2,
                    expected_binding_revision: None,
                    host: HostKind::Wasapi,
                    device_id: "dev-a".into(),
                },
                &catalog,
            )
            .unwrap();

        let make_doc = |rev: &str, reference: &str| {
            let mut s = declaration("1", "11");
            s["revision"] = json!(rev);
            s["protocol_reference"] = json!(reference);
            s.as_object_mut().unwrap().remove("layout_sha256");
            draft(&conn, data, json!({"schema":"develop-plc-protocols/v1","stations":[s]})).unwrap()
        };
        let doc1 = make_doc("1", "现场协议 v1");
        let doc2 = make_doc("2", "现场协议 v2");

        // Replace before first install must fail with PLC_PROTOCOL_MISSING.
        assert_eq!(replace_installed(&conn, data, &doc1).unwrap_err().0, "PLC_PROTOCOL_MISSING");

        install_first(&conn, data, &doc1).unwrap();
        let replaced = replace_installed(&conn, data, &doc2).unwrap();
        assert_eq!(replaced["replaced"], true);
        let on_disk = std::fs::read_to_string(data.join(FILE_NAME)).unwrap();
        assert!(on_disk.contains("现场协议 v2"));

        // Claiming a reset without recording its receipt blocks replacement.
        let mut journal = PlcEffectJournal::open(data).unwrap();
        let request_payload = br#"["fixture",1]"#.to_vec();
        let intent = PlcEffectIntent {
            endpoint: PlcEndpoint { plc_id: 11, endpoint: "127.0.0.1:1102".parse().unwrap(), rack: 0, slot: 1, db: 7 },
            kind: EffectKind::Reset,
            run_id: "b319cbd8-29a0-485b-a184-8d1831eab308".into(),
            trigger: DetectedTrigger {
                id: TriggerId { generation: 1, sequence: 1 },
                observed: TriggerQpc::new(1, 10_000_000).unwrap(),
                audio_generation: Some(NonZeroU64::new(1).unwrap()),
            },
            protocol_revision: NonZeroU64::new(1).unwrap(),
            source_evidence_sha256: [2u8; 32],
            request_sha256: feedback_request_sha256(&request_payload),
            request_payload,
            expected_readback_sha256: [3u8; 32],
        };
        let claim = match journal.claim(intent).unwrap() {
            ClaimResult::New(c) => c,
            ClaimResult::Existing(_) => panic!("expected fresh claim"),
        };
        std::mem::forget(claim);
        assert_eq!(replace_installed(&conn, data, &doc1).unwrap_err().0, "PLC_RECEIPT_PENDING");
        assert!(std::fs::read_to_string(data.join(FILE_NAME)).unwrap().contains("现场协议 v2"));
    }
}
