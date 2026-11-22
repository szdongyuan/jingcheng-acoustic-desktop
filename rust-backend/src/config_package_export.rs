//! Streaming writer for the legacy, single-configuration `.dy` ZIP format.
//!
//! This module does not read the database, resolve paths, open files, arbitrate
//! with recording or publish a destination. The caller must provide a single
//! normalized `ConfigService.load_config`-compatible snapshot, the binding
//! from that same snapshot, and already-open stable golden sample sources.
//! It must write to a temporary file and publish only after this function
//! succeeds, its file handles and identities have been rechecked, and the
//! application's capture/storage arbiter permits publication. A partial ZIP
//! on error or cancellation is not a valid export.
//!
//! The configuration and AI binding are always included. Golden samples and
//! the attached AI toolchain are selected independently.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

use crate::config_package_import::{
    ai_export_names, validate_ai_metadata, AI_METADATA, AI_PACKAGE, MAX_AI_METADATA_BYTES,
};

const MAX_FILE_COUNT: usize = 50_000;
const MAX_UNCOMPRESSED_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const BUFFER_BYTES: usize = 64 * 1024;
const GOLDEN_BINDING_FIELDS: [&str; 8] = [
    "golden_sample_path",
    "golden_sample_label",
    "golden_sample_source_channel",
    "golden_sample_start_sample",
    "golden_sample_num_samples",
    "golden_sample_start_ms",
    "golden_sample_duration_ms",
    "golden_sample_sample_rate",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiBinding {
    pub enabled: bool,
    pub toolchain_id: Option<String>,
    pub timeout_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiToolchainMetadata {
    pub toolchain_id: String,
    pub display_name: String,
    pub version: String,
    pub entrypoint: String,
    pub protocol_version: i64,
    pub execution_mode: String,
    pub default_timeout_ms: u64,
    pub enabled: bool,
    pub description: String,
    pub params_json: String,
    pub source_package_dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package_archive_path: Option<String>,
}

pub struct AiExport<'a> {
    pub metadata: &'a AiToolchainMetadata,
    /// A list of regular files with slash-separated paths relative to the program root.
    pub files: &'a [(String, u64)],
    /// Open each listed file at offset zero and keep it stable while it is read.
    pub open: &'a mut dyn FnMut(&str) -> io::Result<File>,
}

/// The source is already opened by the caller, positioned at its beginning,
/// and held stable until the archive is finished. Each bound channel has one
/// source; its actual size must equal `length` exactly.
pub struct GoldenSampleSource<'a> {
    pub channel_index: u64,
    pub length: u64,
    pub reader: &'a mut dyn Read,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageSummary {
    /// The envelope version actually written, for callers to disclose
    /// compatibility with consumers that accept only one version.
    pub format_version: u32,
    pub golden_samples: usize,
    pub ai_toolchain: bool,
    pub ai_program_files: usize,
    pub uncompressed_bytes: u64,
}

#[derive(Debug)]
pub enum PackageError {
    Invalid(&'static str),
    MissingGolden(u64),
    UnexpectedGolden(u64),
    DuplicateGolden(u64),
    SourceLengthChanged(u64),
    ProgramLengthChanged,
    Cancelled,
    Io(io::Error),
    Zip(zip::result::ZipError),
    Json(serde_json::Error),
}
impl fmt::Display for PackageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) => write!(f, "invalid configuration package: {message}"),
            Self::MissingGolden(index) => write!(f, "golden sample for channel {index} is missing"),
            Self::UnexpectedGolden(index) => {
                write!(f, "golden sample for channel {index} is not bound")
            }
            Self::DuplicateGolden(index) => {
                write!(f, "golden sample for channel {index} is duplicated")
            }
            Self::SourceLengthChanged(index) => {
                write!(f, "golden sample for channel {index} changed size")
            }
            Self::ProgramLengthChanged => f.write_str("AI program file changed size"),
            Self::Cancelled => f.write_str("configuration package export was cancelled"),
            Self::Io(error) => write!(f, "configuration package I/O: {error}"),
            Self::Zip(error) => write!(f, "configuration package ZIP: {error}"),
            Self::Json(error) => write!(f, "configuration package JSON: {error}"),
        }
    }
}
impl std::error::Error for PackageError {}
impl From<io::Error> for PackageError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}
impl From<zip::result::ZipError> for PackageError {
    fn from(value: zip::result::ZipError) -> Self {
        Self::Zip(value)
    }
}

#[derive(Serialize)]
struct Payload<'a> {
    config: &'a Value,
    ai_binding: &'a AiBinding,
    golden_sample_assets: &'a BTreeMap<String, String>,
}

struct LimitedWriter<'a, W> {
    inner: W,
    remaining: u64,
    written: u64,
    cancelled: &'a dyn Fn() -> bool,
}
impl<W: Write> Write for LimitedWriter<'_, W> {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        if (self.cancelled)() {
            return Err(io::Error::other("cancelled"));
        }
        if input.len() as u64 > self.remaining {
            return Err(io::Error::other("package byte limit exceeded"));
        }
        let written = self.inner.write(input)?;
        self.remaining -= written as u64;
        self.written += written as u64;
        Ok(written)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn has_value(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(text) => !text.trim().is_empty(),
        _ => true,
    }
}

fn normalized_channels(config: &Value) -> Result<&Vec<Value>, PackageError> {
    let config = config
        .as_object()
        .ok_or(PackageError::Invalid("config must be a normalized object"))?;
    if config
        .get("config_name")
        .and_then(Value::as_str)
        .is_none_or(|name| name.trim().is_empty())
    {
        return Err(PackageError::Invalid("configuration name is missing"));
    }
    config
        .get("channels")
        .and_then(Value::as_array)
        .ok_or(PackageError::Invalid("normalized channel list is missing"))
}

fn bound_channels(config: &Value) -> Result<BTreeSet<u64>, PackageError> {
    let channels = normalized_channels(config)?;
    if channels.len() > MAX_FILE_COUNT - 2 {
        return Err(PackageError::Invalid("too many channels"));
    }
    let mut all = BTreeSet::new();
    let mut bound = BTreeSet::new();
    for channel in channels {
        let object = channel
            .as_object()
            .ok_or(PackageError::Invalid("channel must be an object"))?;
        let index =
            object
                .get("channel_index")
                .and_then(Value::as_u64)
                .ok_or(PackageError::Invalid(
                    "channel index must be a nonnegative integer",
                ))?;
        if !all.insert(index) {
            return Err(PackageError::DuplicateGolden(index));
        }
        let path = object.get("golden_sample_path");
        let has_binding = GOLDEN_BINDING_FIELDS
            .iter()
            .any(|field| object.get(*field).is_some_and(has_value));
        let uses_golden = ["fft_golden_mode", "oct_golden_mode"].iter().any(|field| {
            object
                .get(*field)
                .and_then(Value::as_str)
                .is_some_and(|mode| mode != "off")
        }) || ["fft_show_golden_overlay", "oct_show_golden_overlay"]
            .iter()
            .any(|field| object.get(*field).and_then(Value::as_bool) == Some(true));
        if has_binding || uses_golden {
            if path
                .and_then(Value::as_str)
                .is_none_or(|path| path.trim().is_empty())
            {
                return Err(PackageError::MissingGolden(index));
            }
            bound.insert(index);
        }
    }
    Ok(bound)
}

fn count_json(value: &impl Serialize, cancelled: &dyn Fn() -> bool) -> Result<u64, PackageError> {
    let mut output = LimitedWriter {
        inner: io::sink(),
        remaining: MAX_UNCOMPRESSED_BYTES,
        written: 0,
        cancelled,
    };
    if let Err(error) = serde_json::to_writer(&mut output, value) {
        return if cancelled() {
            Err(PackageError::Cancelled)
        } else {
            Err(PackageError::Json(error))
        };
    }
    Ok(output.written)
}

/// Build a v1 or develop v2 package in a caller-owned temporary destination.
/// This does not close/sync/publish the destination or prove source identity.
/// `exported_at` is a caller-provided UTC timestamp string.
pub fn write_config_package<W: Write + Seek>(
    output: &mut W,
    normalized_config: &Value,
    ai_binding: &AiBinding,
    assets: &mut [GoldenSampleSource<'_>],
    exported_at: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<PackageSummary, PackageError> {
    write_package_impl(
        output,
        normalized_config,
        ai_binding,
        assets,
        true,
        None,
        exported_at,
        cancelled,
    )
}

/// Build the legacy default package: config and binding JSON only, with no
/// golden samples or AI assets. The original config and binding values are
/// serialized unchanged, including any original golden paths. When this
/// package is imported by the old application, its absent golden assets cause
/// golden bindings and modes to be cleared; absent AI metadata clears the AI
/// binding. The caller must explain those effects to the user.
///
/// Like `write_config_package`, this only writes an empty temporary output;
/// it does not sync, publish, resolve a destination, or coordinate recording.
pub fn write_config_only_package<W: Write + Seek>(
    output: &mut W,
    normalized_config: &Value,
    ai_binding: &AiBinding,
    exported_at: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<PackageSummary, PackageError> {
    write_package_impl(
        output,
        normalized_config,
        ai_binding,
        &mut [],
        false,
        None,
        exported_at,
        cancelled,
    )
}

pub fn write_package_with_ai<W: Write + Seek>(
    output: &mut W,
    normalized_config: &Value,
    ai_binding: &AiBinding,
    assets: Option<&mut [GoldenSampleSource<'_>]>,
    ai: AiExport<'_>,
    exported_at: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<PackageSummary, PackageError> {
    let include_assets = assets.is_some();
    write_package_impl(
        output,
        normalized_config,
        ai_binding,
        assets.unwrap_or(&mut []),
        include_assets,
        Some(ai),
        exported_at,
        cancelled,
    )
}

fn write_package_impl<W: Write + Seek>(
    output: &mut W,
    normalized_config: &Value,
    ai_binding: &AiBinding,
    assets: &mut [GoldenSampleSource<'_>],
    include_assets: bool,
    ai: Option<AiExport<'_>>,
    exported_at: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<PackageSummary, PackageError> {
    if cancelled() {
        return Err(PackageError::Cancelled);
    }
    if exported_at.trim().is_empty()
        || exported_at.len() > 128
        || exported_at.chars().any(char::is_control)
    {
        return Err(PackageError::Invalid("invalid export timestamp"));
    }
    let source = normalized_config
        .as_object()
        .ok_or(PackageError::Invalid("config must be a normalized object"))?;
    if source.contains_key("fault_types_json") {
        return Err(PackageError::Invalid("config contains a database-only fault field"));
    }
    let fault_fields = source.contains_key("fault_types")
        || source.contains_key("manual_judgment_buttons_visible");
    let empty = Value::Null;
    let raw_layout = source.get("result_dashboard_layout").unwrap_or(&empty);
    let blank_layout = raw_layout.is_null()
        || raw_layout.as_str().is_some_and(|text| crate::legacy_channel::python_strip(text).is_empty());
    let explicit_layout = if blank_layout {
        None
    } else {
        Some(crate::dashboard_layout::normalize_layout(raw_layout, None)
            .map_err(|_| PackageError::Invalid("invalid dashboard layout"))?)
    };
    // An existing v1 summary layout cannot be converted to develop v2
    // without changing the saved design. Keep its version and carry any
    // normalized fault settings as lossless optional v1 extensions.
    let version = explicit_layout.as_ref()
        .and_then(|layout| layout["version"].as_i64())
        .unwrap_or(if fault_fields { 2 } else { 1 });
    let v2 = version == 2;
    let portable;
    let normalized_config = if v2 || fault_fields {
        let mut fields = source.clone();
        let names = match fields.get("fault_types") {
            Some(value) => crate::fault_type_codec::normalize_json_fault_types(value)
                .map_err(|_| PackageError::Invalid("invalid fault types"))?,
            None => Vec::new(),
        };
        let visible = match fields.get("manual_judgment_buttons_visible") {
            None => false,
            Some(Value::Bool(value)) => *value,
            _ => return Err(PackageError::Invalid("invalid manual judgment visibility")),
        };
        fields.insert("fault_types".into(), json!(names));
        fields.insert("manual_judgment_buttons_visible".into(), json!(visible));
        let layout = explicit_layout.unwrap_or_else(|| {
            if v2 { crate::dashboard_layout::default_develop_layout() }
            else { crate::dashboard_layout::default_layout() }
        });
        fields.insert("result_dashboard_layout".into(), layout);
        portable = Value::Object(fields);
        &portable
    } else {
        normalized_config
    };
    let bound = if include_assets {
        bound_channels(normalized_config)?
    } else {
        // Omitting assets is an explicit legacy choice; do not require paths,
        // validate per-channel golden metadata, or clear any stored fields.
        normalized_channels(normalized_config)?;
        BTreeSet::new()
    };
    let ai_count = ai.as_ref().map_or(0, |ai| ai.files.len());
    let asset_limit = MAX_FILE_COUNT - 2 - usize::from(ai.is_some());
    if assets.len() > asset_limit || ai_count > asset_limit - assets.len() {
        return Err(PackageError::Invalid("too many package files"));
    }
    let mut archive_assets = BTreeMap::new();
    let mut provided = BTreeSet::new();
    let mut total = 0_u64;
    for asset in assets.iter() {
        if !provided.insert(asset.channel_index) {
            return Err(PackageError::DuplicateGolden(asset.channel_index));
        }
        if !bound.contains(&asset.channel_index) {
            return Err(PackageError::UnexpectedGolden(asset.channel_index));
        }
        if asset.length == 0 {
            return Err(PackageError::SourceLengthChanged(asset.channel_index));
        }
        total = total
            .checked_add(asset.length)
            .filter(|value| *value <= MAX_UNCOMPRESSED_BYTES)
            .ok_or(PackageError::Invalid("package exceeds legacy size limit"))?;
        archive_assets.insert(
            asset.channel_index.to_string(),
            format!("golden_samples/channel_{}.wav", asset.channel_index),
        );
    }
    if let Some(index) = bound.difference(&provided).next() {
        return Err(PackageError::MissingGolden(*index));
    }
    let mut program_names = Vec::new();
    if let Some(ai) = &ai {
        if !ai_binding.enabled
            || ai_binding.toolchain_id.as_deref() != Some(ai.metadata.toolchain_id.as_str())
            || (!ai.files.is_empty()
                && ai.metadata.package_archive_path.as_deref() != Some(AI_PACKAGE))
        {
            return Err(PackageError::Invalid(
                "AI metadata must describe the bound toolchain",
            ));
        }
        validate_ai_metadata(ai.metadata, !ai.files.is_empty())
            .map_err(|_| PackageError::Invalid("AI toolchain metadata is invalid"))?;
        program_names = ai_export_names(ai.files.iter().map(|(name, _)| name.as_str()))
            .map_err(|_| PackageError::Invalid("AI program paths are invalid or conflict"))?;
        for (_, size) in ai.files {
            total = total
                .checked_add(*size)
                .filter(|&value| value <= MAX_UNCOMPRESSED_BYTES)
                .ok_or(PackageError::Invalid("package exceeds legacy size limit"))?;
        }
    }
    let manifest = json!({ "format":"jingcheng-config-package", "format_version":if v2 {2} else {1},
        "app":"JingChengMechanical", "exported_at":exported_at,
        "contents":{"config":true,"golden_samples":!assets.is_empty(),"ai_toolchain":ai.is_some(),"ai_package":ai_count != 0} });
    let payload = Payload {
        config: normalized_config,
        ai_binding,
        golden_sample_assets: &archive_assets,
    };
    let manifest_size = count_json(&manifest, cancelled)?;
    let payload_size = count_json(&payload, cancelled)?;
    let mut envelope: Vec<(&str, &dyn erased_serialize::Erased, u64)> = vec![
        ("manifest.json", &manifest, manifest_size),
        ("config/config.json", &payload, payload_size),
    ];
    if let Some(ai) = &ai {
        let size = count_json(ai.metadata, cancelled)?;
        if size > MAX_AI_METADATA_BYTES {
            return Err(PackageError::Invalid(
                "AI toolchain metadata exceeds package limit",
            ));
        }
        envelope.push((AI_METADATA, ai.metadata, size));
    }
    let json_size: u64 = envelope.iter().map(|&(_, _, size)| size).sum();
    total = total
        .checked_add(json_size)
        .filter(|value| *value <= MAX_UNCOMPRESSED_BYTES)
        .ok_or(PackageError::Invalid("package exceeds legacy size limit"))?;
    // A caller must never accidentally append a ZIP over an existing file.
    // The caller still owns exclusive creation and atomic publication.
    if output.seek(SeekFrom::End(0))? != 0 {
        return Err(PackageError::Invalid("destination is not empty"));
    }
    output.seek(SeekFrom::Start(0))?;
    let mut zip = ZipWriter::new(output);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for (name, value, count) in envelope {
        if cancelled() {
            return Err(PackageError::Cancelled);
        }
        zip.start_file(name, options.large_file(count >= u64::from(u32::MAX)))?;
        let mut target = LimitedWriter {
            inner: &mut zip,
            remaining: count,
            written: 0,
            cancelled,
        };
        if let Err(error) = value.serialize_into(&mut target) {
            return if cancelled() {
                Err(PackageError::Cancelled)
            } else {
                Err(PackageError::Json(error))
            };
        }
        if target.written != count {
            return Err(PackageError::Invalid("configuration changed during export"));
        }
    }
    for asset in assets.iter_mut() {
        if cancelled() {
            return Err(PackageError::Cancelled);
        }
        let name = archive_assets
            .get(&asset.channel_index.to_string())
            .expect("asset map validated");
        zip.start_file(
            name,
            options.large_file(asset.length >= u64::from(u32::MAX)),
        )?;
        copy_source(asset.reader, &mut zip, asset.length, cancelled, || {
            PackageError::SourceLengthChanged(asset.channel_index)
        })?;
    }
    let ai_toolchain = ai.is_some();
    if let Some(ai) = ai {
        for (name, (relative, length)) in program_names.into_iter().zip(ai.files) {
            if cancelled() {
                return Err(PackageError::Cancelled);
            }
            let mut source = (ai.open)(relative)?;
            zip.start_file(name, options.large_file(*length >= u64::from(u32::MAX)))?;
            copy_source(&mut source, &mut zip, *length, cancelled, || {
                PackageError::ProgramLengthChanged
            })?;
        }
    }
    if cancelled() {
        return Err(PackageError::Cancelled);
    }
    zip.finish()?;
    if cancelled() {
        return Err(PackageError::Cancelled);
    }
    Ok(PackageSummary {
        format_version: if v2 { 2 } else { 1 },
        golden_samples: assets.len(),
        ai_toolchain,
        ai_program_files: ai_count,
        uncompressed_bytes: total,
    })
}

fn copy_source(
    source: &mut dyn Read,
    output: &mut impl Write,
    mut remaining: u64,
    cancelled: &dyn Fn() -> bool,
    changed: impl Fn() -> PackageError,
) -> Result<(), PackageError> {
    let mut buffer = [0_u8; BUFFER_BYTES];
    loop {
        if cancelled() {
            return Err(PackageError::Cancelled);
        }
        let amount = remaining.clamp(1, BUFFER_BYTES as u64) as usize;
        let read = match source.read(&mut buffer[..amount]) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if read == 0 {
            return if remaining == 0 {
                Ok(())
            } else {
                Err(changed())
            };
        }
        remaining = remaining.checked_sub(read as u64).ok_or_else(&changed)?;
        output.write_all(&buffer[..read])?;
    }
}

// serde::Serialize is not object safe; this tiny private adapter keeps the two
// heterogeneous JSON entries on the same bounded output path without copying.
mod erased_serialize {
    pub trait Erased {
        fn serialize_into(&self, output: &mut dyn std::io::Write) -> Result<(), serde_json::Error>;
    }
    impl<T: serde::Serialize> Erased for T {
        fn serialize_into(&self, output: &mut dyn std::io::Write) -> Result<(), serde_json::Error> {
            serde_json::to_writer(output, self)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File, OpenOptions};
    use std::io::{Cursor, Read};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn config() -> Value {
        json!({"config_name":"试验配置", "record_duration":5.0, "analysis_duration":3.0,
        "selected_channels":[0,1], "channels":[
            {"channel_index":0,"golden_sample_path":"C:/golden.wav","golden_sample_num_samples":4},
            {"channel_index":1,"golden_sample_path":null}
        ]})
    }
    fn binding() -> AiBinding {
        AiBinding {
            enabled: true,
            toolchain_id: Some("motor-ai".into()),
            timeout_ms: Some(1200),
        }
    }

    #[test]
    fn develop_v2_config_only_roundtrips_faults_and_manual_visibility() {
        let mut source = config();
        source["fault_types"] = json!([" 振动频率异常 ", "转子碰擦"]);
        source["manual_judgment_buttons_visible"] = json!(true);
        let mut output = Cursor::new(Vec::new());
        let summary = write_config_only_package(
            &mut output, &source, &binding(), "2026-11-20T00:00:00Z", &|| false,
        ).unwrap();
        assert_eq!(summary.format_version, 2);
        let bytes = output.into_inner();
        let mut zip = zip::ZipArchive::new(Cursor::new(&bytes)).unwrap();
        let manifest: Value = serde_json::from_reader(zip.by_name("manifest.json").unwrap()).unwrap();
        assert_eq!(manifest["format_version"], 2);
        let payload: Value = serde_json::from_reader(zip.by_name("config/config.json").unwrap()).unwrap();
        assert_eq!(payload["config"]["fault_types"], json!(["振动频率异常", "转子碰擦"]));
        assert_eq!(payload["config"]["manual_judgment_buttons_visible"], true);
        drop(zip);
        let imported = crate::config_package_import::read_config_package(
            Cursor::new(bytes), &|| false,
        ).unwrap();
        assert_eq!(imported.config, payload["config"]);
    }

    #[test]
    fn develop_v2_export_defaults_visibility_and_rejects_invalid_fields() {
        let mut source = config();
        source["fault_types"] = json!(["异响"]);
        let mut output = Cursor::new(Vec::new());
        write_config_only_package(
            &mut output, &source, &binding(), "2026-11-20T00:00:00Z", &|| false,
        ).unwrap();
        let imported = crate::config_package_import::read_config_package(
            Cursor::new(output.into_inner()), &|| false,
        ).unwrap();
        assert_eq!(imported.config["manual_judgment_buttons_visible"], false);
        for bad in [json!(0), json!("true"), Value::Null] {
            let mut invalid = source.clone();
            invalid["manual_judgment_buttons_visible"] = bad;
            let mut output = Cursor::new(Vec::new());
            assert!(write_config_only_package(
                &mut output, &invalid, &binding(), "2026-11-20T00:00:00Z", &|| false,
            ).is_err());
            assert!(output.into_inner().is_empty());
        }
    }

    #[test]
    fn imported_v1_layout_with_fault_extensions_exports_as_v1_without_data_loss() {
        let mut source = config();
        source["fault_types"] = json!(["异响", "转子碰擦"]);
        source["manual_judgment_buttons_visible"] = json!(true);
        let mut layout = crate::dashboard_layout::default_layout();
        layout["panels"][0]["id"] = json!("保留原结果摘要");
        source["result_dashboard_layout"] = layout.clone();
        let mut output = Cursor::new(Vec::new());
        let summary = write_config_only_package(
            &mut output, &source, &binding(), "2026-11-20T00:00:00Z", &|| false,
        ).unwrap();
        assert_eq!(summary.format_version, 1);
        let bytes = output.into_inner();
        let mut zip = zip::ZipArchive::new(Cursor::new(&bytes)).unwrap();
        let manifest: Value = serde_json::from_reader(zip.by_name("manifest.json").unwrap()).unwrap();
        assert_eq!(manifest["format_version"], 1);
        let payload: Value = serde_json::from_reader(zip.by_name("config/config.json").unwrap()).unwrap();
        assert_eq!(payload["config"]["result_dashboard_layout"], layout);
        assert_eq!(payload["config"]["fault_types"], json!(["异响", "转子碰擦"]));
        assert_eq!(payload["config"]["manual_judgment_buttons_visible"], true);
        drop(zip);
        let imported = crate::config_package_import::read_config_package(Cursor::new(bytes), &|| false).unwrap();
        assert_eq!(imported.config, payload["config"]);
    }

    #[test]
    fn explicit_develop_layout_emits_v2_and_required_empty_fault_defaults() {
        let mut source = config();
        source["result_dashboard_layout"] = crate::dashboard_layout::default_develop_layout();
        let mut output = Cursor::new(Vec::new());
        let summary = write_config_only_package(
            &mut output, &source, &binding(), "2026-11-20T00:00:00Z", &|| false,
        ).unwrap();
        assert_eq!(summary.format_version, 2);
        let imported = crate::config_package_import::read_config_package(
            Cursor::new(output.into_inner()), &|| false,
        ).unwrap();
        assert_eq!(imported.config["fault_types"], json!([]));
        assert_eq!(imported.config["manual_judgment_buttons_visible"], false);
        assert_eq!(imported.config["result_dashboard_layout"], source["result_dashboard_layout"]);
    }

    #[test]
    fn v1_archive_preserves_payload_binding_and_all_golden_bytes() {
        let mut data = Cursor::new(b"known WAV data".to_vec());
        let mut samples = [GoldenSampleSource {
            channel_index: 0,
            length: 14,
            reader: &mut data,
        }];
        let mut output = Cursor::new(Vec::new());
        let summary = write_config_package(
            &mut output,
            &config(),
            &binding(),
            &mut samples,
            "2026-11-17T00:00:00Z",
            &|| false,
        )
        .unwrap();
        assert_eq!(summary.golden_samples, 1);
        let mut archive = zip::ZipArchive::new(Cursor::new(output.into_inner())).unwrap();
        let manifest: Value =
            serde_json::from_reader(archive.by_name("manifest.json").unwrap()).unwrap();
        assert_eq!(manifest["format"], "jingcheng-config-package");
        assert_eq!(manifest["format_version"], 1);
        assert_eq!(
            manifest["contents"],
            json!({"config":true,"golden_samples":true,"ai_toolchain":false,"ai_package":false})
        );
        let payload: Value =
            serde_json::from_reader(archive.by_name("config/config.json").unwrap()).unwrap();
        assert_eq!(payload["config"], config());
        assert_eq!(
            payload["ai_binding"],
            json!({"enabled":true,"toolchain_id":"motor-ai","timeout_ms":1200})
        );
        assert_eq!(
            payload["golden_sample_assets"]["0"],
            "golden_samples/channel_0.wav"
        );
        let mut actual = Vec::new();
        archive
            .by_name("golden_samples/channel_0.wav")
            .unwrap()
            .read_to_end(&mut actual)
            .unwrap();
        assert_eq!(actual, b"known WAV data");
    }

    #[test]
    fn missing_or_unexpected_bound_samples_are_rejected_before_writing() {
        let mut output = Cursor::new(Vec::new());
        assert!(matches!(
            write_config_package(
                &mut output,
                &config(),
                &binding(),
                &mut [],
                "2026-11-17T00:00:00Z",
                &|| false
            ),
            Err(PackageError::MissingGolden(0))
        ));
        assert!(output.get_ref().is_empty());
        let mut data = Cursor::new(vec![1]);
        let mut samples = [GoldenSampleSource {
            channel_index: 1,
            length: 1,
            reader: &mut data,
        }];
        assert!(matches!(
            write_config_package(
                &mut output,
                &config(),
                &binding(),
                &mut samples,
                "2026-11-17T00:00:00Z",
                &|| false
            ),
            Err(PackageError::UnexpectedGolden(1))
        ));
        assert!(output.get_ref().is_empty());
    }

    #[test]
    fn nonempty_destination_is_never_modified() {
        let mut reader = Cursor::new(vec![1]);
        let mut samples = [GoldenSampleSource {
            channel_index: 0,
            length: 1,
            reader: &mut reader,
        }];
        let mut output = Cursor::new(b"existing".to_vec());
        assert!(matches!(
            write_config_package(
                &mut output,
                &config(),
                &binding(),
                &mut samples,
                "2026-11-17T00:00:00Z",
                &|| false
            ),
            Err(PackageError::Invalid("destination is not empty"))
        ));
        assert_eq!(output.get_ref(), b"existing");
        assert_eq!(reader.position(), 0);
    }

    #[test]
    fn shorter_or_longer_source_never_reports_success() {
        for length in [3, 5] {
            let mut data = Cursor::new(vec![1, 2, 3, 4]);
            let mut samples = [GoldenSampleSource {
                channel_index: 0,
                length,
                reader: &mut data,
            }];
            let mut output = Cursor::new(Vec::new());
            assert!(matches!(
                write_config_package(
                    &mut output,
                    &config(),
                    &binding(),
                    &mut samples,
                    "2026-11-17T00:00:00Z",
                    &|| false
                ),
                Err(PackageError::SourceLengthChanged(0))
            ));
        }
    }

    #[test]
    fn interrupted_reads_retry_but_source_errors_never_report_success() {
        struct Reader {
            inner: Cursor<Vec<u8>>,
            interrupt: bool,
            fail: bool,
        }
        impl Read for Reader {
            fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
                if self.interrupt {
                    self.interrupt = false;
                    return Err(io::ErrorKind::Interrupted.into());
                }
                if self.fail {
                    return Err(io::Error::other("injected source failure"));
                }
                self.inner.read(output)
            }
        }
        for fail in [false, true] {
            let mut reader = Reader {
                inner: Cursor::new(vec![1, 2, 3, 4]),
                interrupt: true,
                fail,
            };
            let mut samples = [GoldenSampleSource {
                channel_index: 0,
                length: 4,
                reader: &mut reader,
            }];
            let mut output = Cursor::new(Vec::new());
            let result = write_config_package(
                &mut output,
                &config(),
                &binding(),
                &mut samples,
                "2026-11-17T00:00:00Z",
                &|| false,
            );
            if fail {
                assert!(matches!(result, Err(PackageError::Io(_))));
            } else {
                assert!(result.is_ok());
            }
        }
    }

    #[test]
    fn metadata_only_configuration_has_no_spurious_golden_entries() {
        let config = json!({"config_name":"无样本", "channels":[{"channel_index":0,"golden_sample_path":null}]});
        let mut output = Cursor::new(Vec::new());
        let summary = write_config_package(
            &mut output,
            &config,
            &binding(),
            &mut [],
            "2026-11-17T00:00:00Z",
            &|| false,
        )
        .unwrap();
        assert_eq!(summary.golden_samples, 0);
        let mut archive = zip::ZipArchive::new(Cursor::new(output.into_inner())).unwrap();
        assert_eq!(archive.len(), 2);
        let manifest: Value =
            serde_json::from_reader(archive.by_name("manifest.json").unwrap()).unwrap();
        assert_eq!(manifest["contents"]["golden_samples"], false);
        let payload: Value =
            serde_json::from_reader(archive.by_name("config/config.json").unwrap()).unwrap();
        assert_eq!(payload["golden_sample_assets"], json!({}));
    }

    #[test]
    fn config_only_keeps_original_bindings_without_adding_or_requiring_assets() {
        let mut config = config();
        config["channels"][0]["fft_golden_mode"] = json!("absolute");
        // Legacy default export does not look up or validate omitted files;
        // even a channel with incomplete binding is serialized unchanged.
        config["channels"][1]["golden_sample_label"] = json!("unavailable on this machine");
        config["channels"][1]["oct_golden_mode"] = json!("relative");
        let original = config.clone();
        let ai = binding();
        let mut output = Cursor::new(Vec::new());
        let summary =
            write_config_only_package(&mut output, &config, &ai, "2026-11-17T00:00:00Z", &|| false)
                .unwrap();
        assert_eq!(summary.golden_samples, 0);
        assert_eq!(config, original);
        let mut archive = zip::ZipArchive::new(Cursor::new(output.into_inner())).unwrap();
        assert_eq!(archive.len(), 2);
        let manifest: Value =
            serde_json::from_reader(archive.by_name("manifest.json").unwrap()).unwrap();
        assert_eq!(
            manifest["contents"],
            json!({"config":true,"golden_samples":false,"ai_toolchain":false,"ai_package":false})
        );
        let payload: Value =
            serde_json::from_reader(archive.by_name("config/config.json").unwrap()).unwrap();
        assert_eq!(payload["config"], original);
        assert_eq!(
            payload["ai_binding"],
            json!({"enabled":true,"toolchain_id":"motor-ai","timeout_ms":1200})
        );
        assert_eq!(payload["golden_sample_assets"], json!({}));
    }

    #[test]
    fn config_only_respects_empty_output_and_cancellation() {
        let mut occupied = Cursor::new(b"already there".to_vec());
        assert!(matches!(
            write_config_only_package(
                &mut occupied,
                &config(),
                &binding(),
                "2026-11-17T00:00:00Z",
                &|| false,
            ),
            Err(PackageError::Invalid("destination is not empty"))
        ));
        assert_eq!(occupied.into_inner(), b"already there");
        let mut empty = Cursor::new(Vec::new());
        assert!(matches!(
            write_config_only_package(
                &mut empty,
                &config(),
                &binding(),
                "2026-11-17T00:00:00Z",
                &|| true,
            ),
            Err(PackageError::Cancelled)
        ));
        assert!(empty.into_inner().is_empty());
    }

    #[test]
    fn oversized_declared_source_is_rejected_before_reading_or_writing() {
        let mut reader = Cursor::new(vec![1]);
        let mut samples = [GoldenSampleSource {
            channel_index: 0,
            length: MAX_UNCOMPRESSED_BYTES + 1,
            reader: &mut reader,
        }];
        let mut output = Cursor::new(Vec::new());
        assert!(matches!(
            write_config_package(
                &mut output,
                &config(),
                &binding(),
                &mut samples,
                "2026-11-17T00:00:00Z",
                &|| false
            ),
            Err(PackageError::Invalid("package exceeds legacy size limit"))
        ));
        assert!(output.get_ref().is_empty());
        assert_eq!(reader.position(), 0);
    }

    #[test]
    fn cancellation_while_copying_never_reports_success() {
        struct CancellingReader<'a>(&'a AtomicBool);
        impl Read for CancellingReader<'_> {
            fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
                output[0] = 1;
                self.0.store(true, Ordering::Release);
                Ok(1)
            }
        }
        let cancel = AtomicBool::new(false);
        let mut reader = CancellingReader(&cancel);
        let mut samples = [GoldenSampleSource {
            channel_index: 0,
            length: 4,
            reader: &mut reader,
        }];
        let mut output = Cursor::new(Vec::new());
        assert!(matches!(
            write_config_package(
                &mut output,
                &config(),
                &binding(),
                &mut samples,
                "2026-11-17T00:00:00Z",
                &|| cancel.load(Ordering::Acquire)
            ),
            Err(PackageError::Cancelled)
        ));
    }

    #[test]
    #[ignore = "requires legacy Python with PyQt6, Peewee, NumPy and SciPy"]
    fn real_python_package_and_rust_package_import_each_others_content() {
        let project = std::env::var_os("JINGCHEN_TEST_PROJECT_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .to_owned()
            });
        let script = project.join("rust-backend/tests/config_package_legacy_fixture.py");
        let temp = tempfile::tempdir().unwrap();
        let run = |phase: &str| {
            let result = Command::new("python")
                .current_dir(&project)
                .env("QT_QPA_PLATFORM", "offscreen")
                .env("OPENBLAS_NUM_THREADS", "1")
                .env("OMP_NUM_THREADS", "1")
                .env("MKL_NUM_THREADS", "1")
                .arg(&script)
                .arg(phase)
                .arg(temp.path())
                .output()
                .expect("Python is required");
            assert!(
                result.status.success(),
                "legacy {phase} failed: {}",
                String::from_utf8_lossy(&result.stderr)
            );
        };
        run("generate");
        let fixture: Value =
            serde_json::from_slice(&fs::read(temp.path().join("normalized.json")).unwrap())
                .unwrap();
        let binding: AiBinding = serde_json::from_value(fixture["ai_binding"].clone()).unwrap();
        let paths = fixture["sources"].as_array().unwrap();
        assert_eq!(paths.len(), 2);
        let mut sources: Vec<File> = paths
            .iter()
            .map(|path| File::open(path.as_str().unwrap()).unwrap())
            .collect();
        let (first, second) = sources.split_at_mut(1);
        let first_len = first[0].metadata().unwrap().len();
        let second_len = second[0].metadata().unwrap().len();
        let mut assets = [
            GoldenSampleSource {
                channel_index: 0,
                length: first_len,
                reader: &mut first[0],
            },
            GoldenSampleSource {
                channel_index: 1,
                length: second_len,
                reader: &mut second[0],
            },
        ];
        let mut output = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(temp.path().join("rust.dy"))
            .unwrap();
        let summary = write_config_package(
            &mut output,
            &fixture["config"],
            &binding,
            &mut assets,
            "2026-11-17T00:00:00Z",
            &|| false,
        )
        .unwrap();
        assert_eq!(summary.golden_samples, 2);
        output.sync_all().unwrap();
        drop(output);

        let mut default_output = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(temp.path().join("rust-default.dy"))
            .unwrap();
        let default_summary = write_config_only_package(
            &mut default_output,
            &fixture["config"],
            &binding,
            "2026-11-17T00:00:00Z",
            &|| false,
        )
        .unwrap();
        assert_eq!(default_summary.golden_samples, 0);
        default_output.sync_all().unwrap();
        drop(default_output);

        // The old exporter uses DEFLATE. This read exercises the same Rust
        // zip dependency required for eventual import, rather than just
        // checking that Python can open the new Stored archive.
        let mut old =
            zip::ZipArchive::new(File::open(temp.path().join("python.dy")).unwrap()).unwrap();
        let old_payload: Value =
            serde_json::from_reader(old.by_name("config/config.json").unwrap()).unwrap();
        assert_eq!(old_payload["config"], fixture["config"]);
        assert_eq!(old_payload["ai_binding"], fixture["ai_binding"]);
        for index in 0..2 {
            let mut bytes = Vec::new();
            old.by_name(&format!("golden_samples/channel_{index}.wav"))
                .unwrap()
                .read_to_end(&mut bytes)
                .unwrap();
            assert_eq!(bytes, fs::read(paths[index].as_str().unwrap()).unwrap());
        }
        drop(old);
        // Rust also reads the old application's default configuration-only
        // archive, and confirms the original bindings were not altered.
        let mut old_default =
            zip::ZipArchive::new(File::open(temp.path().join("python-default.dy")).unwrap())
                .unwrap();
        assert_eq!(old_default.len(), 2);
        let old_manifest: Value =
            serde_json::from_reader(old_default.by_name("manifest.json").unwrap()).unwrap();
        assert_eq!(old_manifest["contents"]["golden_samples"], false);
        let old_payload: Value =
            serde_json::from_reader(old_default.by_name("config/config.json").unwrap()).unwrap();
        assert_eq!(old_payload["config"], fixture["config"]);
        assert_eq!(old_payload["ai_binding"], fixture["ai_binding"]);
        assert_eq!(old_payload["golden_sample_assets"], json!({}));
        drop(old_default);
        run("verify");
    }

    fn ai_metadata(include_program: bool) -> AiToolchainMetadata {
        AiToolchainMetadata {
            toolchain_id: "motor-ai".into(),
            display_name: "合成判定".into(),
            version: "1.2.3".into(),
            entrypoint: r#"python -u "bin/check result.py""#.into(),
            protocol_version: 1,
            execution_mode: "resident_process".into(),
            default_timeout_ms: 1_450,
            enabled: true,
            description: "only fixture data".into(),
            params_json: r#"{"阈值":0.75}"#.into(),
            source_package_dir: "D:/Source Programs/试验工具".into(),
            package_archive_path: include_program.then(|| "ai/package".into()),
        }
    }

    fn create_fixture_member(root: &Path, relative: &str) -> io::Result<File> {
        let target = root.join(relative);
        fs::create_dir_all(target.parent().unwrap())?;
        File::create(target)
    }

    fn write_ai_fixture(files: &[(&str, &[u8])]) -> (Vec<u8>, PackageSummary) {
        let source = tempfile::tempdir().unwrap();
        let mut catalog = Vec::new();
        for &(relative, bytes) in files {
            create_fixture_member(source.path(), relative)
                .unwrap()
                .write_all(bytes)
                .unwrap();
            catalog.push((relative.to_owned(), bytes.len() as u64));
        }
        let mut opened = Vec::new();
        let mut output = Cursor::new(Vec::new());
        let summary = write_package_with_ai(
            &mut output,
            &config(),
            &binding(),
            None,
            AiExport {
                metadata: &ai_metadata(!files.is_empty()),
                files: &catalog,
                open: &mut |relative| {
                    opened.push(relative.to_owned());
                    File::open(source.path().join(relative))
                },
            },
            "2026-11-21T00:00:00Z",
            &|| false,
        )
        .unwrap();
        assert_eq!(
            opened,
            catalog
                .iter()
                .map(|(path, _)| path.clone())
                .collect::<Vec<_>>()
        );
        (output.into_inner(), summary)
    }

    #[test]
    fn ai_package_round_trip_preserves_exact_program_bytes_and_optional_metadata() {
        use crate::config_package_import::read_config_package;

        let fixture: [(&str, &[u8]); 3] = [
            ("bin/check result.py", b"fixture code, never executed\r\n"),
            ("weights/模型.bin", b"\0\x80\xfe\xff\0"),
            ("weights/empty.ini", b""),
        ];
        for files in [&fixture[..], &[][..]] {
            let (bytes, summary) = write_ai_fixture(files);
            assert!(summary.ai_toolchain);
            assert_eq!(summary.ai_program_files, files.len());
            let mut source = Cursor::new(bytes);
            let loaded = read_config_package(&mut source, &|| false).unwrap();
            assert!(loaded.contents.ai_toolchain);
            assert_eq!(loaded.contents.ai_package, !files.is_empty());
            assert!(!loaded.contents.golden_samples);
            assert_eq!(loaded.ai_binding, binding());
            assert_eq!(loaded.config, config());
            assert_eq!(
                serde_json::to_value(loaded.ai_toolchain_metadata.unwrap()).unwrap(),
                serde_json::to_value(ai_metadata(!files.is_empty())).unwrap()
            );
            if files.is_empty() {
                assert!(loaded.ai_program.is_none());
                continue;
            }
            let stage = tempfile::tempdir().unwrap();
            let program = loaded.ai_program.unwrap();
            assert_eq!(program.file_count(), files.len());
            program
                .extract(
                    &mut source,
                    |name| create_fixture_member(stage.path(), name),
                    &|| false,
                )
                .unwrap();
            for &(name, expected) in files {
                assert_eq!(fs::read(stage.path().join(name)).unwrap(), expected);
            }
        }
    }

    #[test]
    fn ai_extraction_rejects_a_bad_crc_and_stops_after_mid_file_cancellation() {
        use crate::config_package_import::{read_config_package, PackageReadError};
        use std::cell::Cell;

        const FIRST: &str = "bin/check result.py";
        const SECOND: &str = "weights/模型.bin";
        let large_member = vec![0xa9; 160 * 1024];
        let (bytes, _) = write_ai_fixture(&[(FIRST, &large_member), (SECOND, b"second")]);
        let first_data_offset = {
            let mut archive = zip::ZipArchive::new(Cursor::new(&bytes)).unwrap();
            let offset = archive
                .by_name(&format!("ai/package/{FIRST}"))
                .unwrap()
                .data_start();
            offset as usize
        };

        let mut damaged = bytes.clone();
        damaged[first_data_offset] ^= 1;
        let stage = tempfile::tempdir().unwrap();
        let mut source = Cursor::new(damaged);
        let program = read_config_package(&mut source, &|| false)
            .unwrap()
            .ai_program
            .unwrap();
        assert!(matches!(
            program.extract(
                &mut source,
                |name| create_fixture_member(stage.path(), name),
                &|| false,
            ),
            Err(PackageReadError::Io(_))
        ));
        assert!(!stage.path().join(SECOND).exists());

        let stage = tempfile::tempdir().unwrap();
        let mut source = Cursor::new(bytes);
        let program = read_config_package(&mut source, &|| false)
            .unwrap()
            .ai_program
            .unwrap();
        let polls_after_create = Cell::new(None);
        let result = program.extract(
            &mut source,
            |name| {
                polls_after_create.set(Some(1));
                create_fixture_member(stage.path(), name)
            },
            &|| match polls_after_create.get() {
                None => false,
                Some(0) => true,
                Some(remaining) => {
                    polls_after_create.set(Some(remaining - 1));
                    false
                }
            },
        );
        assert!(matches!(result, Err(PackageReadError::Cancelled)));
        let bytes_written = fs::metadata(stage.path().join(FIRST)).unwrap().len();
        assert!(bytes_written > 0 && bytes_written < large_member.len() as u64);
        assert!(!stage.path().join(SECOND).exists());
    }

    #[test]
    fn ai_export_rejects_unsafe_or_conflicting_member_paths_before_writing() {
        for paths in [
            vec!["bin/../escape.py"],
            vec!["model.bin:alternate"],
            vec!["weights/AUX.txt"],
            vec!["bin\\engine.py"],
            vec!["weights/model.dat", "WEIGHTS/MODEL.dat"],
            vec!["bin", "BIN/engine.py"],
        ] {
            let files: Vec<_> = paths.iter().map(|path| ((*path).to_owned(), 1)).collect();
            let mut output = Cursor::new(Vec::new());
            assert!(
                matches!(
                    write_package_with_ai(
                        &mut output,
                        &config(),
                        &binding(),
                        None,
                        AiExport {
                            metadata: &ai_metadata(true),
                            files: &files,
                            open: &mut |name| panic!(
                                "unsafe path opened before validation: {name}"
                            ),
                        },
                        "2026-11-21T00:00:00Z",
                        &|| false,
                    ),
                    Err(PackageError::Invalid(_))
                ),
                "{paths:?}"
            );
            assert!(output.into_inner().is_empty());
        }
    }
}
