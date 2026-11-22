//! Read v1 and develop v2 packages from a caller-owned, stable source.

mod directory;

use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io::{self, BufReader, Cursor, Read, Seek, Write};
use std::ops::Bound::{Included, Unbounded};

use serde::de::{Error as _, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use zip::{
    read::{ArchiveOffset, Config},
    result::ZipError,
    CompressionMethod, ZipArchive,
};

use crate::config_package_export::{AiBinding, AiToolchainMetadata};
use crate::playback_wav::WavStream;

const FORMAT: &str = "jingcheng-config-package";
const MANIFEST: &str = "manifest.json";
const CONFIG: &str = "config/config.json";
pub(crate) const AI_METADATA: &str = "ai/toolchain.json";
pub(crate) const AI_PACKAGE: &str = "ai/package";
const MAX_ENTRIES: usize = 50_000;
const MAX_EXPANDED_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_PATH_UNITS: usize = 240;
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_CONFIG_BYTES: u64 = 16 * 1024 * 1024;
pub(crate) const MAX_AI_METADATA_BYTES: u64 = 4 * 1024 * 1024;
pub(crate) const MAX_GOLDEN_ASSET_BYTES: u64 = 32 * 1024 * 1024;
// A preview reads these assets into owned buffers before any storage change.
pub(crate) const MAX_GOLDEN_BYTES: u64 = 128 * 1024 * 1024;
const BUFFER_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageContents {
    pub config: bool,
    #[serde(default)]
    pub golden_samples: bool,
    #[serde(default)]
    pub ai_toolchain: bool,
    #[serde(default)]
    pub ai_package: bool,
}

#[derive(Debug)]
pub struct ImportedConfigPackage {
    pub config: Value,
    pub ai_binding: AiBinding,
    pub ai_toolchain_metadata: Option<AiToolchainMetadata>,
    pub ai_program: Option<AiProgram>,
    pub contents: PackageContents,
    pub golden_samples: BTreeMap<u64, Vec<u8>>,
}

#[derive(Debug)]
pub enum PackageReadError {
    Cancelled,
    Invalid(String),
    Io(io::Error),
    Zip(ZipError),
}

impl fmt::Display for PackageReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => formatter.write_str("已取消配置包读取"),
            Self::Invalid(message) => formatter.write_str(message),
            Self::Io(error) => write!(formatter, "无法读取配置包：{error}"),
            Self::Zip(error) => write!(formatter, "ZIP 格式无效：{error}"),
        }
    }
}

impl std::error::Error for PackageReadError {}

impl From<io::Error> for PackageReadError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<ZipError> for PackageReadError {
    fn from(value: ZipError) -> Self {
        Self::Zip(value)
    }
}

type Result<T> = std::result::Result<T, PackageReadError>;

fn invalid(message: impl Into<String>) -> PackageReadError {
    PackageReadError::Invalid(message.into())
}

fn normalize_package_fault_fields(config: &mut Value, version: u32) -> Result<()> {
    let config = config
        .as_object_mut()
        .ok_or_else(|| invalid("配置包的 config 必须是对象"))?;
    if let Some(raw) = config.get("fault_types") {
        let names = crate::fault_type_codec::normalize_json_fault_types(raw).map_err(invalid)?;
        config.insert("fault_types".into(), serde_json::json!(names));
    } else if version == 2 {
        return Err(invalid("v2 配置包缺少 fault_types"));
    }
    match config.get("manual_judgment_buttons_visible") {
        Some(Value::Bool(_)) => {}
        Some(_) => return Err(invalid("人工判定按钮显示状态必须是布尔值")),
        None if version == 2 => {
            config.insert("manual_judgment_buttons_visible".into(), Value::Bool(false));
        }
        None => {}
    }
    if version == 2 {
        let default = Value::Null;
        let raw = config.get("result_dashboard_layout").unwrap_or(&default);
        let layout = crate::dashboard_layout::normalize_layout_for_version(raw, None, 2)
            .map_err(invalid)?;
        config.insert("result_dashboard_layout".into(), layout);
    } else {
        let extended = config.contains_key("fault_types")
            || config.contains_key("manual_judgment_buttons_visible");
        let blank = config.get("result_dashboard_layout").is_none_or(|layout| {
            layout.is_null()
                || layout.as_str().is_some_and(|text| crate::legacy_channel::python_strip(text).is_empty())
        });
        if let Some(layout) = config.get("result_dashboard_layout") {
            crate::dashboard_layout::normalize_layout_for_version(layout, None, 1)
                .map_err(invalid)?;
        }
        // A third-party v1 package can carry newer fault fields. Pin its
        // missing layout to v1 before passing those fields to the importer,
        // which otherwise sees only the normalized configuration object.
        if extended && blank {
            config.insert("result_dashboard_layout".into(), crate::dashboard_layout::default_layout());
        }
    }
    Ok(())
}

fn check_cancelled(cancelled: &dyn Fn() -> bool) -> Result<()> {
    if cancelled() {
        return Err(PackageReadError::Cancelled);
    }
    Ok(())
}

#[derive(Deserialize)]
struct Manifest {
    format: String,
    format_version: u32,
    app: String,
    exported_at: String,
    contents: PackageContents,
}

#[derive(Deserialize)]
struct ConfigPayload {
    config: Value,
    ai_binding: Option<AiBinding>,
    golden_sample_assets: Option<GoldenAssets>,
}

#[derive(Default)]
struct GoldenAssets(BTreeMap<u64, String>);

impl<'de> Deserialize<'de> for GoldenAssets {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct AssetsVisitor;
        impl<'de> Visitor<'de> for AssetsVisitor {
            type Value = GoldenAssets;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("an object mapping physical channel indices to WAV entries")
            }

            fn visit_map<A: MapAccess<'de>>(
                self,
                mut input: A,
            ) -> std::result::Result<GoldenAssets, A::Error> {
                let mut assets = BTreeMap::new();
                while let Some((key, name)) = input.next_entry::<String, String>()? {
                    let index: u16 = key
                        .parse()
                        .map_err(|_| A::Error::custom("invalid golden channel index"))?;
                    if key != index.to_string() || assets.insert(u64::from(index), name).is_some() {
                        return Err(A::Error::custom(
                            "invalid or duplicate golden channel index",
                        ));
                    }
                }
                Ok(GoldenAssets(assets))
            }
        }
        deserializer.deserialize_map(AssetsVisitor)
    }
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    index: usize,
    size: u64,
    directory: bool,
}

type Entries = BTreeMap<String, Entry>;

#[derive(Debug)]
pub struct AiProgram {
    prefix: String,
    files: Vec<(String, Entry)>,
}

impl AiProgram {
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// Extract into a caller-owned staging directory. `source` must be the
    /// same pinned file used for inspection. Every member is read to EOF to
    /// check the ZIP checksum before its output can be published.
    pub fn extract<R: Read + Seek>(
        &self,
        source: R,
        mut create: impl FnMut(&str) -> io::Result<File>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<()> {
        let indexing = Cell::new(true);
        let (mut zip, _) = open_archive(source, &indexing, cancelled)?;
        for (relative, entry) in &self.files {
            check_cancelled(cancelled)?;
            let mut member = zip.by_index(entry.index)?;
            if member.is_dir()
                || member.size() != entry.size
                || normalize_path(member.name(), false)? != format!("{}{}", self.prefix, relative)
            {
                return Err(invalid("随包 AI 文件与预览不一致"));
            }
            let mut file = create(relative)?;
            copy_entry(&mut member, &mut file, entry.size, cancelled)?;
            check_cancelled(cancelled)?;
            file.sync_all()?;
        }
        check_cancelled(cancelled)
    }
}

fn open_archive<'a, R: Read + Seek>(
    source: R,
    indexing: &'a Cell<bool>,
    cancelled: &'a dyn Fn() -> bool,
) -> Result<(ZipArchive<directory::CheckedReader<'a, BufReader<R>>>, u64)> {
    check_cancelled(cancelled)?;
    let mut source = BufReader::new(source);
    let directory = directory::inspect(&mut source, cancelled)?;
    let checked = directory.check_index(source, indexing, cancelled);
    let zip = ZipArchive::with_config(
        Config {
            archive_offset: ArchiveOffset::Known(0),
        },
        checked,
    );
    check_cancelled(cancelled)?;
    indexing.set(false);
    let zip = zip?;
    if zip.len() != directory.count
        || zip.central_directory_start() != directory.start
        || zip.offset() != 0
    {
        return Err(invalid("ZIP 中央目录重复或位置无效"));
    }
    Ok((zip, directory.start))
}

/// Validate the package envelope and copy packaged mono WAVs into memory.
/// The AI file table can be extracted later from the original stable source.
pub fn read_config_package<R: Read + Seek>(
    source: R,
    cancelled: &dyn Fn() -> bool,
) -> Result<ImportedConfigPackage> {
    let indexing = Cell::new(true);
    let (mut zip, central_start) = open_archive(source, &indexing, cancelled)?;
    let entries = scan_entries(&mut zip, central_start, cancelled)?;
    let manifest: Manifest =
        json_entry(&mut zip, &entries, MANIFEST, MAX_MANIFEST_BYTES, cancelled)?;
    let contents = manifest.contents;
    if manifest.format != FORMAT
        || !matches!(manifest.format_version, 1 | 2)
        || manifest.app.trim().is_empty()
        || manifest.exported_at.trim().is_empty()
        || !contents.config
    {
        return Err(invalid("不支持的配置包清单"));
    }
    if (contents.ai_package && !contents.ai_toolchain)
        || contents.ai_toolchain
            != entries
                .get(AI_METADATA)
                .is_some_and(|entry| !entry.directory)
    {
        return Err(invalid("配置包清单与 AI 内容不一致"));
    }
    let mut payload: ConfigPayload =
        json_entry(&mut zip, &entries, CONFIG, MAX_CONFIG_BYTES, cancelled)?;
    normalize_package_fault_fields(&mut payload.config, manifest.format_version)?;
    let channels = config_channels(&payload.config)?;
    let GoldenAssets(assets) = payload.golden_sample_assets.unwrap_or_default();
    if contents.golden_samples == assets.is_empty() {
        return Err(invalid("配置包清单与黄金样本不一致"));
    }
    let golden_entries = golden_entries(&entries, &channels, &assets)?;
    let ai = if contents.ai_toolchain {
        let mut metadata: AiToolchainMetadata = json_entry(
            &mut zip,
            &entries,
            AI_METADATA,
            MAX_AI_METADATA_BYTES,
            cancelled,
        )?;
        normalize_ai_metadata(&mut metadata, contents.ai_package)?;
        Some(metadata)
    } else {
        None
    };
    let ai_prefix = ai
        .as_ref()
        .and_then(|metadata| metadata.package_archive_path.as_deref());
    check_layout(&entries, &golden_entries, ai_prefix)?;

    let mut golden_samples = BTreeMap::new();
    for (channel, entry) in golden_entries.into_values() {
        let bytes = entry_bytes(&mut zip, entry, MAX_GOLDEN_ASSET_BYTES, cancelled)?;
        validate_golden_wav(Cursor::new(&bytes), channels[&channel], channel).map_err(invalid)?;
        golden_samples.insert(channel, bytes);
    }
    let ai_program = ai_prefix.map(|prefix| {
        let prefix = format!("{prefix}/");
        let files = entries
            .range::<str, _>((Included(prefix.as_str()), Unbounded))
            .take_while(|(name, _)| name.starts_with(&prefix))
            .filter(|(_, entry)| !entry.directory)
            .map(|(name, &entry)| (name[prefix.len()..].to_owned(), entry))
            .collect();
        AiProgram { prefix, files }
    });
    check_cancelled(cancelled)?;
    Ok(ImportedConfigPackage {
        config: payload.config,
        ai_binding: payload.ai_binding.unwrap_or(AiBinding {
            enabled: false,
            toolchain_id: None,
            timeout_ms: None,
        }),
        ai_toolchain_metadata: ai,
        ai_program,
        contents,
        golden_samples,
    })
}

fn scan_entries<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    central_start: u64,
    cancelled: &dyn Fn() -> bool,
) -> Result<Entries> {
    let mut entries = BTreeMap::new();
    let mut expanded = 0u64;
    let mut ranges = Vec::with_capacity(zip.len());
    for index in 0..zip.len() {
        check_cancelled(cancelled)?;
        let file = zip.by_index_raw(index)?;
        let directory = file.is_dir();
        let size = file.size();
        let compressed = file.compressed_size();
        let kind = file.unix_mode().unwrap_or_default() & 0o170000;
        let expected_kind = if directory { 0o040000 } else { 0o100000 };
        if (kind != 0 && kind != expected_kind) || (directory && size != 0) {
            return Err(invalid("ZIP 包含链接、特殊文件或无效目录"));
        }
        if file.encrypted()
            || !matches!(
                file.compression(),
                CompressionMethod::Stored | CompressionMethod::Deflated
            )
            || (file.compression() == CompressionMethod::Stored && size != compressed)
        {
            return Err(invalid("ZIP 包含加密或不受支持的条目"));
        }
        let end = file
            .data_start()
            .checked_add(compressed)
            .filter(|&end| end <= central_start)
            .ok_or_else(|| invalid("ZIP 条目超出数据范围"))?;
        ranges.push((file.header_start(), end));
        let name = normalize_path(file.name(), directory)?;
        if entries
            .insert(
                name,
                Entry {
                    index,
                    size,
                    directory,
                },
            )
            .is_some()
        {
            return Err(invalid("ZIP 包含重复路径"));
        }
        expanded = expanded
            .checked_add(size)
            .filter(|&total| total <= MAX_EXPANDED_BYTES)
            .ok_or_else(|| invalid("ZIP 解压后大小超出限制"))?;
    }
    ranges.sort_unstable();
    if ranges.windows(2).any(|pair| pair[0].1 > pair[1].0) {
        return Err(invalid("ZIP 条目数据范围重叠"));
    }
    check_windows_collisions(
        entries
            .iter()
            .map(|(name, entry)| (name.as_str(), entry.directory)),
    )?;
    Ok(entries)
}

fn normalize_path(raw: &str, directory: bool) -> Result<String> {
    let name = raw.replace('\\', "/");
    let name = if directory {
        name.strip_suffix('/').unwrap_or(&name)
    } else {
        &name
    };
    if name.encode_utf16().count() > MAX_PATH_UNITS || name.split('/').any(invalid_component) {
        return Err(invalid("ZIP 包含不安全的 Windows 路径"));
    }
    Ok(name.to_owned())
}

fn invalid_component(part: &str) -> bool {
    if part.is_empty()
        || part.ends_with(['.', ' '])
        || part.chars().any(|char| {
            char.is_control() || matches!(char, '<' | '>' | ':' | '"' | '|' | '?' | '*')
        })
    {
        return true;
    }
    let stem = part
        .split('.')
        .next()
        .unwrap_or(part)
        .trim_end()
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|number| {
            matches!(
                number,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

#[cfg(windows)]
fn windows_segment_order(left: &[u16], right: &[u16]) -> Ordering {
    use windows_sys::Win32::Globalization::{
        CompareStringOrdinal, CSTR_EQUAL, CSTR_GREATER_THAN, CSTR_LESS_THAN,
    };

    // Both slices contain valid UTF-16 and are at most MAX_PATH_UNITS long.
    match unsafe {
        CompareStringOrdinal(
            left.as_ptr(),
            left.len() as i32,
            right.as_ptr(),
            right.len() as i32,
            1,
        )
    } {
        CSTR_LESS_THAN => Ordering::Less,
        CSTR_EQUAL => Ordering::Equal,
        CSTR_GREATER_THAN => Ordering::Greater,
        _ => left.cmp(right),
    }
}

#[cfg(not(windows))]
fn windows_segment_order(left: &[u16], right: &[u16]) -> Ordering {
    String::from_utf16_lossy(left)
        .to_uppercase()
        .cmp(&String::from_utf16_lossy(right).to_uppercase())
}

fn check_windows_collisions<'a>(entries: impl Iterator<Item = (&'a str, bool)>) -> Result<()> {
    // Sorting by components puts a parent immediately before its descendants
    // and keeps alternate spellings of any implicit directory together.
    let mut paths: Vec<_> = entries
        .map(|(name, directory)| (name.encode_utf16().collect::<Vec<_>>(), directory))
        .collect();
    let separator = |&unit: &u16| unit == u16::from(b'/');
    paths.sort_unstable_by(|(left, _), (right, _)| {
        let mut left = left.split(separator);
        let mut right = right.split(separator);
        loop {
            match (left.next(), right.next()) {
                (Some(a), Some(b)) => {
                    let order = windows_segment_order(a, b);
                    if order != Ordering::Equal {
                        return order;
                    }
                }
                (None, None) => return Ordering::Equal,
                (None, Some(_)) => return Ordering::Less,
                (Some(_), None) => return Ordering::Greater,
            }
        }
    });
    for pair in paths.windows(2) {
        let ((left, directory), (right, _)) = (&pair[0], &pair[1]);
        let mut left = left.split(separator);
        let mut right = right.split(separator);
        loop {
            match (left.next(), right.next()) {
                (Some(a), Some(b)) if windows_segment_order(a, b) == Ordering::Equal => {
                    if a != b {
                        return Err(invalid("ZIP 包含 Windows 大小写冲突路径"));
                    }
                }
                (None, None) => return Err(invalid("ZIP 包含重复路径")),
                (None, Some(_)) if !directory => return Err(invalid("ZIP 文件和目录路径冲突")),
                _ => break,
            }
        }
    }
    Ok(())
}

fn config_channels(config: &Value) -> Result<BTreeMap<u64, &Value>> {
    let channels = config
        .get("channels")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("配置包缺少通道列表"))?;
    let mut result = BTreeMap::new();
    for channel in channels {
        let index = channel["channel_index"]
            .as_u64()
            .filter(|&index| index <= u64::from(u16::MAX))
            .ok_or_else(|| invalid("配置包包含无效的物理通道编号"))?;
        if result.insert(index, channel).is_some() {
            return Err(invalid("配置包包含重复的物理通道编号"));
        }
    }
    Ok(result)
}

fn golden_entries(
    entries: &Entries,
    channels: &BTreeMap<u64, &Value>,
    assets: &BTreeMap<u64, String>,
) -> Result<BTreeMap<String, (u64, Entry)>> {
    let mut golden = BTreeMap::new();
    let mut bytes = 0u64;
    for (&index, raw_name) in assets {
        let name = normalize_path(raw_name, false)?;
        if !channels.contains_key(&index) || name != format!("golden_samples/channel_{index}.wav") {
            return Err(invalid(format!("黄金样本和物理通道 {index} 的关联无效")));
        }
        let entry = *entries
            .get(&name)
            .filter(|entry| !entry.directory)
            .ok_or_else(|| invalid(format!("配置包缺少物理通道 {index} 的黄金样本")))?;
        if entry.size > MAX_GOLDEN_ASSET_BYTES {
            return Err(invalid(format!("物理通道 {index} 的黄金样本超出大小限制")));
        }
        bytes += entry.size;
        if bytes > MAX_GOLDEN_BYTES {
            return Err(invalid("配置包内黄金样本的总大小超出限制"));
        }
        golden.insert(name, (index, entry));
    }
    Ok(golden)
}

fn normalize_ai_metadata(metadata: &mut AiToolchainMetadata, includes_payload: bool) -> Result<()> {
    validate_ai_metadata(metadata, includes_payload)?;
    if let Some(prefix) = &mut metadata.package_archive_path {
        *prefix = normalize_path(prefix, false)?;
    }
    if metadata.params_json.trim().is_empty() {
        metadata.params_json = "{}".into();
    }
    Ok(())
}

pub(crate) fn validate_ai_metadata(
    metadata: &AiToolchainMetadata,
    includes_payload: bool,
) -> Result<()> {
    if metadata.toolchain_id.trim().is_empty()
        || metadata.display_name.trim().is_empty()
        || metadata.entrypoint.trim().is_empty()
        || metadata.default_timeout_ms == 0
    {
        return Err(invalid("配置包 AI 工具链元数据无效"));
    }
    let params = metadata.params_json.trim();
    if !params.is_empty() {
        let params: Value =
            serde_json::from_str(params).map_err(|_| invalid("配置包 AI 工具链参数无效"))?;
        if !params.is_object() {
            return Err(invalid("配置包 AI 工具链参数无效"));
        }
    }
    match (&metadata.package_archive_path, includes_payload) {
        (Some(prefix), true) => {
            let prefix = normalize_path(prefix, false)?;
            if prefix != AI_PACKAGE && !prefix.starts_with("ai/package/") {
                return Err(invalid("配置包 AI 文件目录无效"));
            }
        }
        (None, false) => {}
        _ => return Err(invalid("配置包清单与 AI 文件目录不一致")),
    }
    Ok(())
}

pub(crate) fn ai_export_names<'a>(paths: impl Iterator<Item = &'a str>) -> Result<Vec<String>> {
    let names = paths
        .map(|relative| {
            let name = format!("{AI_PACKAGE}/{relative}");
            if normalize_path(&name, false)? != name {
                return Err(invalid("AI 文件名必须使用归档路径格式"));
            }
            Ok(name)
        })
        .collect::<Result<Vec<_>>>()?;
    check_windows_collisions(names.iter().map(|name| (name.as_str(), false)))?;
    Ok(names)
}

fn check_layout(
    entries: &Entries,
    golden: &BTreeMap<String, (u64, Entry)>,
    ai_prefix: Option<&str>,
) -> Result<()> {
    let ai_children = ai_prefix.map(|prefix| format!("{prefix}/"));
    let mut has_ai_files = false;
    for (name, entry) in entries {
        if entry.directory {
            let prefix = format!("{name}/");
            let next = entries
                .range::<str, _>((Included(prefix.as_str()), Unbounded))
                .next();
            if next.is_none_or(|(child, _)| !child.starts_with(&prefix)) {
                return Err(invalid("配置包含有未声明的 ZIP 目录"));
            }
        } else if ai_children
            .as_ref()
            .is_some_and(|prefix| name.starts_with(prefix))
        {
            has_ai_files = true;
        } else if !matches!(name.as_str(), MANIFEST | CONFIG | AI_METADATA)
            && !golden.contains_key(name)
        {
            return Err(invalid(format!("配置包含有未声明的 ZIP 文件：{name}")));
        }
    }
    if ai_prefix.is_some() != has_ai_files {
        return Err(invalid("配置包缺少清单声明的 AI 文件"));
    }
    Ok(())
}

fn json_entry<R: Read + Seek, T: for<'de> Deserialize<'de>>(
    zip: &mut ZipArchive<R>,
    entries: &Entries,
    name: &str,
    limit: u64,
    cancelled: &dyn Fn() -> bool,
) -> Result<T> {
    let entry = *entries
        .get(name)
        .filter(|entry| !entry.directory)
        .ok_or_else(|| invalid(format!("配置包缺少 {name}")))?;
    let bytes = entry_bytes(zip, entry, limit, cancelled)?;
    serde_json::from_slice(&bytes)
        .map_err(|error| invalid(format!("配置包的 {name} 无效：{error}")))
}

fn entry_bytes<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    entry: Entry,
    limit: u64,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<u8>> {
    if entry.size > limit {
        return Err(invalid("配置包条目超出大小限制"));
    }
    let mut output = Vec::new();
    output
        .try_reserve_exact(entry.size as usize)
        .map_err(|_| invalid("配置包条目无法分配内存"))?;
    let mut file = zip.by_index(entry.index)?;
    copy_entry(&mut file, &mut output, entry.size, cancelled)?;
    Ok(output)
}

fn copy_entry(
    file: &mut impl Read,
    output: &mut impl Write,
    mut remaining: u64,
    cancelled: &dyn Fn() -> bool,
) -> Result<()> {
    let mut buffer = [0u8; BUFFER_BYTES];
    loop {
        check_cancelled(cancelled)?;
        let read = match file.read(&mut buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if read == 0 {
            break;
        }
        remaining = remaining
            .checked_sub(read as u64)
            .ok_or_else(|| invalid("ZIP 条目解压后超过声明大小"))?;
        output.write_all(&buffer[..read])?;
    }
    if remaining != 0 {
        return Err(invalid("ZIP 条目解压后不完整"));
    }
    Ok(())
}

pub(crate) fn validate_golden_wav<R: Read + Seek>(
    source: R,
    channel: &Value,
    index: u64,
) -> std::result::Result<(), String> {
    let info = WavStream::open(source)
        .map_err(|error| format!("物理通道 {index} 的黄金样本 WAV 无效：{error}"))?
        .info();
    if info.channels != 1
        || info.frames == 0
        || channel["golden_sample_num_samples"].as_u64() != Some(info.frames)
        || channel["golden_sample_sample_rate"].as_f64() != Some(f64::from(info.sample_rate))
    {
        return Err(format!(
            "物理通道 {index} 的黄金 WAV 必须为单声道，采样率和帧数须与配置一致"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;
    use zip::{write::SimpleFileOptions, ZipWriter};

    fn manifest(golden: bool) -> Value {
        json!({
            "format":FORMAT,"format_version":1,"app":"JingChengMechanical","exported_at":"2026-11-20T00:00:00Z",
            "contents":{"config":true,"golden_samples":golden}
        })
    }

    fn payload() -> Value {
        json!({"config":{"config_name":"示例","selected_channels":[7],"channels":[{
            "channel_index":7,"golden_sample_num_samples":2,"golden_sample_sample_rate":48_000.0,
        }]},"golden_sample_assets":{"7":"golden_samples/channel_7.wav"}})
    }

    fn zip_fixture(manifest: &Value, payload: &str, extra: &[(&str, &[u8])]) -> Vec<u8> {
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, bytes) in [
            (MANIFEST, manifest.to_string().as_bytes()),
            (CONFIG, payload.as_bytes()),
        ]
        .into_iter()
        .chain(extra.iter().copied())
        {
            zip.start_file(
                name,
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
            )
            .unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    fn wave() -> Vec<u8> {
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&40u32.to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        for number in [16u32, 65_537, 48_000, 96_000, 1_048_578] {
            bytes.extend_from_slice(&number.to_le_bytes());
        }
        bytes.extend_from_slice(b"data\x04\0\0\0\x01\x02\x03\x04");
        bytes
    }

    fn read(bytes: Vec<u8>) -> Result<ImportedConfigPackage> {
        read_config_package(Cursor::new(bytes), &|| false)
    }

    #[test]
    fn develop_v2_requires_fault_types_and_defaults_only_missing_visibility() {
        let mut version = manifest(false);
        version["format_version"] = json!(2);
        let payload = |config: Value| json!({
            "config": config, "golden_sample_assets": {}
        }).to_string();
        let valid = json!({"config_name":"示例","channels":[],
            "fault_types":[" 异响 ","漏装"],"manual_judgment_buttons_visible":true});
        let loaded = read(zip_fixture(&version, &payload(valid.clone()), &[])).unwrap();
        assert_eq!(loaded.config["fault_types"], json!(["异响", "漏装"]));
        assert_eq!(loaded.config["manual_judgment_buttons_visible"], true);
        assert_eq!(loaded.config["result_dashboard_layout"], crate::dashboard_layout::default_develop_layout());
        let mut missing_visibility = valid.clone();
        missing_visibility.as_object_mut().unwrap().remove("manual_judgment_buttons_visible");
        let loaded = read(zip_fixture(&version, &payload(missing_visibility), &[])).unwrap();
        assert_eq!(loaded.config["manual_judgment_buttons_visible"], false);

        let mut invalid = valid.clone();
        invalid.as_object_mut().unwrap().remove("fault_types");
        assert!(read(zip_fixture(&version, &payload(invalid), &[])).is_err());
        for bad in [
            json!(null), json!("异响"), json!(["异常"," 异常 "]),
            json!(["坏,件"]), json!([true]), json!(vec!["x".repeat(129)]),
            json!((0..33).map(|i| format!("故障{i}")).collect::<Vec<_>>()),
        ] {
            let mut invalid = valid.clone();
            invalid["fault_types"] = bad;
            assert!(read(zip_fixture(&version, &payload(invalid), &[])).is_err());
        }
        for bad in [json!(null), json!(0), json!(1), json!("true")] {
            let mut invalid = valid.clone();
            invalid["manual_judgment_buttons_visible"] = bad;
            assert!(read(zip_fixture(&version, &payload(invalid), &[])).is_err());
        }
        let mut wrong_layout = valid.clone();
        wrong_layout["result_dashboard_layout"] = crate::dashboard_layout::default_layout();
        assert!(read(zip_fixture(&version, &payload(wrong_layout), &[])).is_err());
        version["format_version"] = json!(3);
        assert!(read(zip_fixture(&version, &payload(valid), &[])).is_err());
    }

    #[test]
    fn legacy_v1_without_develop_fields_remains_readable() {
        let payload = json!({"config":{"config_name":"旧配置","channels":[]},
            "golden_sample_assets":{}}).to_string();
        let loaded = read(zip_fixture(&manifest(false), &payload, &[])).unwrap();
        assert!(loaded.config.get("fault_types").is_none());
        assert!(loaded.config.get("manual_judgment_buttons_visible").is_none());
        let wrong_layout = json!({"config":{"config_name":"旧配置","channels":[],
            "result_dashboard_layout":crate::dashboard_layout::default_develop_layout()},
            "golden_sample_assets":{}}).to_string();
        assert!(read(zip_fixture(&manifest(false), &wrong_layout, &[])).is_err());
    }

    #[test]
    fn legacy_v1_with_fault_extensions_keeps_faults_and_its_default_layout() {
        for original in [None, Some(Value::Null), Some(json!("  \n\t"))] {
            let mut config = json!({"config_name":"旧配置","channels":[],
                "fault_types":[" 异响 ","转子碰擦"],"manual_judgment_buttons_visible":true});
            if let Some(layout) = original {
                config["result_dashboard_layout"] = layout;
            }
            let payload = json!({"config":config,"golden_sample_assets":{}}).to_string();
            let loaded = read(zip_fixture(&manifest(false), &payload, &[])).unwrap();
            assert_eq!(loaded.config["fault_types"], json!(["异响","转子碰擦"]));
            assert_eq!(loaded.config["manual_judgment_buttons_visible"], true);
            assert_eq!(loaded.config["result_dashboard_layout"], crate::dashboard_layout::default_layout());
        }
    }

    #[test]
    fn golden_asset_is_keyed_by_physical_channel_and_preserved_byte_for_byte() {
        let wav = wave();
        let path = "golden_samples/channel_7.wav";
        let loaded = read(zip_fixture(
            &manifest(true),
            &payload().to_string(),
            &[(path, &wav)],
        ))
        .unwrap();
        assert_eq!(loaded.golden_samples, BTreeMap::from([(7, wav)]));
        assert_eq!(loaded.config["selected_channels"], json!([7]));
        assert!(!loaded.ai_binding.enabled);
    }

    #[test]
    fn rejects_missing_wrong_or_duplicate_physical_associations() {
        let wav = wave();
        let path = "golden_samples/channel_7.wav";
        let mut wrong = payload();
        wrong["golden_sample_assets"] = json!({"7":"golden_samples/channel_9.wav"});
        assert!(read(zip_fixture(
            &manifest(true),
            &wrong.to_string(),
            &[("golden_samples/channel_9.wav", &wav)]
        ))
        .is_err());
        wrong["golden_sample_assets"] = json!({"8":path});
        assert!(read(zip_fixture(
            &manifest(true),
            &wrong.to_string(),
            &[(path, &wav)]
        ))
        .is_err());
        assert!(read(zip_fixture(&manifest(true), &payload().to_string(), &[])).is_err());
        let duplicate = payload().to_string().replace(
            &format!("\"7\":\"{path}\""),
            &format!("\"7\":\"{path}\",\"7\":\"{path}\""),
        );
        assert!(read(zip_fixture(&manifest(true), &duplicate, &[(path, &wav)])).is_err());
    }

    #[test]
    fn rejects_incomplete_mismatched_or_corrupted_wav() {
        let wav = wave();
        let path = "golden_samples/channel_7.wav";
        let payload_text = payload().to_string();
        assert!(read(zip_fixture(
            &manifest(true),
            &payload_text,
            &[(path, &wav[..wav.len() - 1])]
        ))
        .is_err());
        let mut mismatch = payload();
        mismatch["config"]["channels"][0]["golden_sample_sample_rate"] = json!(44_100);
        assert!(read(zip_fixture(
            &manifest(true),
            &mismatch.to_string(),
            &[(path, &wav)]
        ))
        .is_err());
        let mut corrupt = zip_fixture(&manifest(true), &payload_text, &[(path, &wav)]);
        let mut archive = ZipArchive::new(Cursor::new(&corrupt)).unwrap();
        let start = archive.by_name(path).unwrap().data_start() as usize;
        corrupt[start + wav.len() - 1] ^= 0xff;
        assert!(matches!(read(corrupt), Err(PackageReadError::Io(_))));
    }

    #[test]
    fn rejects_windows_path_collisions_undeclared_entries_and_symlinks() {
        let config = r#"{"config":{"channels":[]}}"#;
        let manifest = manifest(false);
        for name in [
            "../extra.json",
            "C:extra.json",
            "config/../../extra.json",
            "/extra.json",
            "CON.txt",
            "extra.json:metadata",
            "extra.json.",
            "CONFIG/config.json",
            "config\\config.json",
            "manifest.json/extra",
            "extra.json",
        ] {
            assert!(
                read(zip_fixture(&manifest, config, &[(name, b"{}")])).is_err(),
                "{name}"
            );
        }
        let bytes = zip_fixture(&manifest, config, &[("xanifest.json", b"{}")]);
        let mut bytes = bytes;
        for start in 0..bytes.len() - MANIFEST.len() {
            if &bytes[start..start + MANIFEST.len()] == b"xanifest.json" {
                bytes[start] = b'm';
            }
        }
        let error = read(bytes).unwrap_err().to_string();
        assert!(error.contains("重复"), "{error}");

        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        zip.add_symlink(MANIFEST, "somewhere", SimpleFileOptions::default())
            .unwrap();
        let error = read(zip.finish().unwrap().into_inner())
            .unwrap_err()
            .to_string();
        assert!(error.contains("特殊文件"), "{error}");
    }

    #[test]
    fn bounds_indexes_before_zip_allocation_and_checks_cancellation() {
        let mut bytes = zip_fixture(&manifest(false), r#"{"config":{"channels":[]}}"#, &[]);
        let end = bytes.len() - 22;
        let excessive = (MAX_ENTRIES as u16 + 1).to_le_bytes();
        bytes[end + 8..end + 10].copy_from_slice(&excessive);
        bytes[end + 10..end + 12].copy_from_slice(&excessive);
        assert!(read(bytes.clone())
            .unwrap_err()
            .to_string()
            .contains("超出限制"));
        assert!(matches!(
            read_config_package(Cursor::new(bytes), &|| true),
            Err(PackageReadError::Cancelled)
        ));
    }

    #[test]
    fn reads_single_volume_zip64_directory_and_rejects_ambiguous_footer() {
        let bytes = zip_fixture(&manifest(false), r#"{"config":{"channels":[]}}"#, &[]);
        let end = bytes.len() - 22;
        let footer = &bytes[end..];
        let size = u32::from_le_bytes(footer[12..16].try_into().unwrap());
        let start = u32::from_le_bytes(footer[16..20].try_into().unwrap());
        let mut zip64 = bytes[..end].to_vec();
        zip64.extend_from_slice(b"PK\x06\x06");
        zip64.extend_from_slice(&44u64.to_le_bytes());
        zip64.extend_from_slice(&[45, 0, 45, 0]);
        zip64.extend_from_slice(&[0u8; 8]);
        for value in [2u64, 2, u64::from(size), u64::from(start)] {
            zip64.extend_from_slice(&value.to_le_bytes());
        }
        zip64.extend_from_slice(b"PK\x06\x07\0\0\0\0");
        zip64.extend_from_slice(&(end as u64).to_le_bytes());
        zip64.extend_from_slice(&1u32.to_le_bytes());
        let mut classic = footer.to_vec();
        classic[8..20].fill(0xff);
        zip64.extend_from_slice(&classic);
        assert!(read(zip64).unwrap().contents.config);

        let mut ambiguous = bytes.clone();
        ambiguous[end + 20..end + 22].copy_from_slice(&23u16.to_le_bytes());
        ambiguous.extend_from_slice(footer);
        ambiguous.push(0);
        assert!(read(ambiguous).is_err());
    }
}
