//! Shared develop protocol declarations and S7 address bounds (no device IO).

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, OpenOptions},
    io::{self, Read},
    num::NonZeroU64,
    ops::Range,
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::Path,
};

use jingchen_backend::{
    anchored_wav::AnchoredDirectory,
    config_id_history::{is_generation, ConfigIdHistory},
};
use rusqlite::Connection;
use serde::{Deserialize, Deserializer};
use windows_sys::Win32::Storage::FileSystem::{
    FileStandardInfo, GetFileInformationByHandleEx, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_STANDARD_INFO,
};

pub(crate) const FILE_NAME: &str = "develop_plc_protocols.json";
pub(crate) const MAX_BYTES: u64 = 128 * 1024;
pub(crate) const MAX_ENTRIES: usize = 256;
const MAX_REFERENCE_BYTES: usize = 512;
pub(crate) const MAX_DB_BYTE: u32 = 0x1f_ffff;
pub(crate) const MAX_STRING_CAPACITY: u8 = 254;
pub(crate) const INPUT_SN_READ_BYTES: u8 = 15;
pub(crate) const INPUT_MODEL_READ_BYTES: u8 = 36;
pub(crate) const OUTPUT_SN_NEEDS_INPUT: &str = "已配置 PLC 返回 SN，必须同时配置输入 SN 地址";
pub(crate) const OUTPUT_SN_INVALID: &str = "PLC OutputSn STRING 声明容量无效";
pub(crate) const TORQUE_FIELD: &str = "torque_offset";
const CHANGED: &str = "现场 PLC 协议声明与冻结工位不一致，请重新核对";

type Result<T> = std::result::Result<T, (&'static str, String)>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ErrorEncoding {
    Int16,
    S7String { capacity: u8 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DeclaredOutputContract {
    pub(crate) error_encoding: ErrorEncoding,
    pub(crate) input_sn_capacity: Option<u8>,
    pub(crate) input_model_capacity: Option<u8>,
    pub(crate) output_sn_capacity: Option<u8>,
    pub(crate) output_model_capacity: Option<u8>,
}

impl DeclaredOutputContract {
    pub(crate) fn sn_warning(self) -> Option<&'static str> {
        let size = self.output_sn_capacity?;
        if self.input_sn_capacity.is_none() {
            Some(OUTPUT_SN_NEEDS_INPUT)
        } else if !valid_capacity(Some(size), INPUT_SN_READ_BYTES) {
            Some(OUTPUT_SN_INVALID)
        } else {
            None
        }
    }

    pub(crate) fn capacity(self, name: &str) -> Option<u8> {
        match name {
            "sn_code_offset" => self.input_sn_capacity,
            "product_model_offset" => self.input_model_capacity,
            "res_sn_code_offset" => self.output_sn_capacity,
            "res_product_model_offset" => self.output_model_capacity,
            _ => unreachable!("not an optional STRING field"),
        }
    }
}

pub(crate) fn minimum_string_capacity(name: &str) -> u8 {
    match name {
        "sn_code_offset" | "res_sn_code_offset" => INPUT_SN_READ_BYTES,
        "product_model_offset" => INPUT_MODEL_READ_BYTES,
        _ => 0,
    }
}

pub(crate) fn start_bit_range(byte: u32, bit: u8, width: u64) -> Range<u64> {
    let first = u64::from(byte) * 8 + u64::from(bit);
    first..first + width
}

pub(crate) fn overlaps(left: &Range<u64>, right: &Range<u64>) -> bool {
    left.start < right.end && right.start < left.end
}

pub(crate) fn fits_db(range: &Range<u64>) -> bool {
    range.end <= (u64::from(MAX_DB_BYTE) + 1) * 8
}

pub(crate) fn torque_range(byte: u32) -> Option<Range<u64>> {
    let range = start_bit_range(byte, 0, 32);
    fits_db(&range).then_some(range)
}

pub(crate) fn check_torque_overlap(
    byte: u32,
    fields: impl IntoIterator<Item = (impl std::fmt::Display, Range<u64>)>,
) -> std::result::Result<(), String> {
    let torque = torque_range(byte).ok_or("扭矩 REAL 地址超出 S7 DB 范围")?;
    for (field, range) in fields {
        if overlaps(&torque, &range) {
            return Err(format!("扭矩偏移地址与 PLC 字段 {field} 重叠"));
        }
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) struct DeclaredStation {
    pub(crate) config_id: i64,
    pub(crate) generation: Option<String>,
    pub(crate) plc_id: i64,
    pub(crate) declared: DeclaredOutputContract,
    #[cfg(feature = "production-audio")]
    pub(crate) commissioning: CommissioningIdentity,
}

#[cfg(feature = "production-audio")]
#[derive(Debug)]
pub(crate) struct CommissioningIdentity {
    pub(crate) revision: NonZeroU64,
    pub(crate) layout_sha256: [u8; 32],
    pub(crate) protocol_reference: String,
}

pub(crate) type Declarations = BTreeMap<i64, DeclaredStation>;

pub(crate) fn installed_declarations(
    dir: Option<&Path>,
) -> std::result::Result<Declarations, String> {
    let result = (|| {
        let Some(dir) = dir else {
            return Ok(Declarations::new());
        };
        match std::fs::symlink_metadata(dir) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Declarations::new()),
            Err(error) => return Err(unavailable(error.to_string())),
        }
        let directory =
            AnchoredDirectory::open(dir).map_err(|error| unavailable(error.to_string()))?;
        let Some(mut file) = open_installed(&directory)? else {
            return Ok(Declarations::new());
        };
        parse_document(&read_document(&mut file)?, true)
    })();
    result.map_err(|(_, detail)| detail)
}

pub(crate) fn validate_config_binding(
    conn: &Connection,
    declarations: &Declarations,
    config_id: i64,
    plc_id: Option<i64>,
) -> std::result::Result<(), String> {
    if let Some(station) = declarations.get(&config_id) {
        if plc_id != Some(station.plc_id)
            || ConfigIdHistory::read(conn)?.generation(config_id)? != station.generation
        {
            return Err(CHANGED.into());
        }
    }
    Ok(())
}

/// Resolve by physical PLC and also check declarations for configs now bound
/// to it, so rebinding cannot silently turn a stale declaration into a default.
pub(crate) fn contract_for_plc(
    conn: &Connection,
    plc_id: i64,
    declarations: &Declarations,
) -> std::result::Result<Option<DeclaredOutputContract>, String> {
    if declarations.is_empty() {
        return Ok(None);
    }
    let db_error = |error: rusqlite::Error| format!("无法读取 PLC 协议配置绑定：{error}");
    let mut stmt = conn
        .prepare_cached("SELECT config_id FROM main.test_config_table WHERE plc_id=?1")
        .map_err(db_error)?;
    let ids = stmt
        .query_map([plc_id], |row| row.get::<_, i64>(0))
        .map_err(db_error)?
        .collect::<rusqlite::Result<BTreeSet<_>>>()
        .map_err(db_error)?;
    let history = ConfigIdHistory::read(conn)?;
    let mut contract = None;
    for station in declarations.values() {
        let bound = ids.contains(&station.config_id);
        if !bound && station.plc_id != plc_id {
            continue;
        }
        if !bound
            || station.plc_id != plc_id
            || history.generation(station.config_id)? != station.generation
        {
            return Err(CHANGED.into());
        }
        let declared = station.declared;
        if contract.is_some_and(|prior| prior != declared) {
            return Err(CHANGED.into());
        }
        contract = Some(declared);
    }
    Ok(contract)
}

pub(crate) fn open_installed(directory: &AnchoredDirectory) -> Result<Option<File>> {
    match OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(directory.resolved_guid_directory().join(FILE_NAME))
    {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(unavailable(format!("无法读取现场 PLC 协议声明：{error}"))),
    }
}

pub(crate) fn inspect_file(file: &File) -> Result<u64> {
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

pub(crate) fn read_document(file: &mut File) -> Result<Vec<u8>> {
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
    #[serde(rename = "handshake")]
    _handshake: Handshake,
    #[serde(rename = "timing_authority")]
    _timing_authority: TimingAuthority,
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

pub(crate) fn parse_document(bytes: &[u8], strict_sn: bool) -> Result<Declarations> {
    if bytes.is_empty() || bytes.len() as u64 > MAX_BYTES {
        return Err(invalid("PLC 协议声明或所选工位数量无效"));
    }
    let wire: RegistryWire =
        serde_json::from_slice(bytes).map_err(|_| invalid("PLC 协议声明格式无效"))?;
    if wire.schema != "develop-plc-protocols/v1" || wire.stations.len() > MAX_ENTRIES {
        return Err(invalid("PLC 协议声明版本或条目数量不受支持"));
    }
    let mut declarations = Declarations::new();
    for station in wire.stations {
        let config_id =
            positive_i64(&station.config_id).ok_or_else(|| invalid("PLC 协议配置 ID 无效"))?;
        let plc_id =
            positive_i64(&station.plc_id).ok_or_else(|| invalid("PLC 协议设备 ID 无效"))?;
        let _revision = positive_u64(&station.revision)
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
        let _layout_sha256 =
            parse_sha256(&station.layout_sha256).ok_or_else(|| invalid("PLC 协议布局摘要无效"))?;
        let capacities = station.capacities;
        if !valid_capacity(capacities.input_sn, INPUT_SN_READ_BYTES)
            || !valid_capacity(capacities.input_model, INPUT_MODEL_READ_BYTES)
            || !valid_capacity(capacities.output_sn, 1)
            || !valid_capacity(capacities.output_model, 1)
        {
            return Err(invalid("PLC STRING 声明容量无效"));
        }
        let error_encoding = match station.error_encoding {
            EncodingWire::Int16 => ErrorEncoding::Int16,
            EncodingWire::S7String { capacity } if valid_capacity(Some(capacity), 1) => {
                ErrorEncoding::S7String { capacity }
            }
            _ => return Err(invalid("PLC 错误码 STRING 容量无效")),
        };
        let declared = DeclaredOutputContract {
            error_encoding,
            input_sn_capacity: capacities.input_sn,
            input_model_capacity: capacities.input_model,
            output_sn_capacity: capacities.output_sn,
            output_model_capacity: capacities.output_model,
        };
        if strict_sn {
            if let Some(message) = declared.sn_warning() {
                return Err(invalid(message));
            }
        }
        let station = DeclaredStation {
            config_id,
            generation: station.config_generation,
            plc_id,
            declared,
            #[cfg(feature = "production-audio")]
            commissioning: CommissioningIdentity {
                revision: _revision,
                layout_sha256: _layout_sha256,
                protocol_reference: station.protocol_reference,
            },
        };
        if declarations.insert(config_id, station).is_some() {
            return Err(invalid("同一配置有重复 PLC 协议声明"));
        }
    }
    Ok(declarations)
}

pub(crate) fn positive_i64(text: &str) -> Option<i64> {
    let value = text.parse::<i64>().ok()?;
    (value > 0 && value.to_string() == text).then_some(value)
}

fn positive_u64(text: &str) -> Option<NonZeroU64> {
    let value = text.parse::<u64>().ok().and_then(NonZeroU64::new)?;
    (value.to_string() == text).then_some(value)
}

pub(crate) fn valid_capacity(value: Option<u8>, min: u8) -> bool {
    value.is_none_or(|value| (min..=MAX_STRING_CAPACITY).contains(&value))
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

pub(crate) fn invalid(message: impl Into<String>) -> (&'static str, String) {
    ("PLC_PROTOCOL_INVALID", message.into())
}

pub(crate) fn unavailable(message: impl Into<String>) -> (&'static str, String) {
    ("PLC_PROTOCOL_UNAVAILABLE", message.into())
}

#[cfg(feature = "production-audio")]
pub(crate) fn changed() -> (&'static str, String) {
    ("PLC_PROTOCOL_CHANGED", CHANGED.into())
}
