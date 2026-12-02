//! Local develop PLC protocol declarations, commissioned or derived from saved configuration.
//!
//! This is not attestation of the PLC program, the site document, trigger
//! timing, or operator identity. A protected, monotonic authority would be
//! needed to detect a valid declaration replaced before this open or rolled
//! back across restarts. The file and all directory ancestors stay pinned
//! while this object lives; callers must retain it through factory admission
//! and the armed session, and separately verify live PLC/recording evidence.
//! Commissioning writes only local declarations and the initial intent ledger.

use std::{
    collections::BTreeSet,
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    num::NonZeroU64,
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
};

use jingchen_backend::{
    anchored_wav::AnchoredDirectory,
    config_id_history::{is_generation, ConfigIdHistory},
};
use serde_json::{json, Value};
use rusqlite::{Connection, Transaction};
use sha2::{Digest, Sha256};
use windows_sys::Win32::Storage::FileSystem::{
    FileRenameInfo, SetFileInformationByHandle, DELETE, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_RENAME_INFO, FILE_SHARE_READ,
};

use crate::{
    develop_plc_effects::PlcEffectJournal,
    develop_plc_layout::{
        changed, inspect_file, invalid, open_installed, parse_document, positive_i64,
        read_document, unavailable, Declarations, DeclaredOutputContract, ErrorEncoding, FILE_NAME,
        INPUT_MODEL_READ_BYTES, INPUT_SN_READ_BYTES, MAX_BYTES, MAX_ENTRIES,
    },
    develop_plc_trigger_input::FrozenPlcInput,
    develop_station_plan::{
        StationPlanSet, StationSelection, VersionedOutputContract, MAX_STATIONS,
    },
};

type Result<T> = std::result::Result<T, (&'static str, String)>;

// (PLC offset column, declaration field, default capacity).
const STRING_FIELDS: [(&str, &str, u8); 4] = [
    ("sn_code_offset", "input_sn", INPUT_SN_READ_BYTES),
    ("product_model_offset", "input_model", INPUT_MODEL_READ_BYTES),
    ("res_sn_code_offset", "output_sn", INPUT_SN_READ_BYTES),
    ("res_product_model_offset", "output_model", INPUT_MODEL_READ_BYTES),
];

pub(crate) fn site_protocol_present(data: &std::path::Path) -> bool {
    data.join(FILE_NAME).is_file()
}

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
        let mut file = open_installed(&directory)?
            .ok_or_else(|| unavailable("无法读取现场 PLC 协议声明：文件不存在"))?;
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

    #[cfg(test)]
    pub(crate) fn load_or_auto_sync(
        configuration: &Path,
        data: &Path,
        requested: &[RequestedStation],
    ) -> Result<Self> {
        Self::load_or_auto_sync_with_status(configuration, data, requested, &mut false)
    }

    /// Reuse a valid declaration, or commission a local default from the saved layout.
    /// Publication is reported even if a later reload or durability check fails.
    pub(crate) fn load_or_auto_sync_with_status(
        configuration: &Path,
        data: &Path,
        requested: &[RequestedStation],
        published: &mut bool,
    ) -> Result<Self> {
        match std::fs::symlink_metadata(data.join(FILE_NAME)) {
            Ok(_) => Self::load(data, requested).or_else(|_| {
                Self::refresh_for_requested_with_status(configuration, data, requested, published)
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Some(journal) = PlcEffectJournal::open_if_present(data)
                    .map_err(|error| unavailable(error.to_string()))?
                {
                    if journal.has_any_unresolved().map_err(|error| unavailable(error.to_string()))? {
                        return Err(("PLC_RECEIPT_PENDING", "尚有未核对的 PLC 写入凭据，请先核对后再连接".into()));
                    }
                }
                let conn = protocol_configuration(configuration)?;
                let document = derive_requested(&conn, requested, &Declarations::new(), 1)?;
                let document = draft_in_groups(&conn, data, document, MAX_STATIONS)?;
                record_publication(install_first(&conn, data, &document), published)?;
                Self::load(data, requested)
            }
            Err(error) => Err(unavailable(error.to_string())),
        }
    }

    #[cfg(test)]
    pub(crate) fn refresh_for_requested(
        configuration: &Path,
        data: &Path,
        requested: &[RequestedStation],
    ) -> Result<Self> {
        Self::refresh_for_requested_with_status(configuration, data, requested, &mut false)
    }

    pub(crate) fn refresh_for_requested_with_status(
        configuration: &Path,
        data: &Path,
        requested: &[RequestedStation],
        published: &mut bool,
    ) -> Result<Self> {
        let conn = protocol_configuration(configuration)?;
        let journal = PlcEffectJournal::open(data).map_err(|error| unavailable(error.to_string()))?;
        if journal.has_any_unresolved().map_err(|error| unavailable(error.to_string()))? {
            return Err(refresh_receipt_pending());
        }
        drop(journal);

        let bytes = {
            let directory =
                AnchoredDirectory::open(data).map_err(|error| unavailable(error.to_string()))?;
            let mut file = open_installed(&directory)?
                .ok_or(("PLC_PROTOCOL_MISSING", "尚未登记现场 PLC 协议声明".into()))?;
            read_document(&mut file)?
        };
        let existing = parse_document(&bytes, false)?;
        // Do not turn an ambiguous commissioned contract into an apparently
        // safe one by pruning a conflicting entry during automatic refresh.
        let plc_ids: BTreeSet<_> = existing.values().map(|station| station.plc_id).collect();
        for plc_id in plc_ids {
            commissioned_wire(&existing, plc_id)?;
        }
        let revision = existing.values()
            .map(|station| station.commissioning.revision.get())
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| invalid("PLC 协议版本已达上限"))?;
        let installed: Value =
            serde_json::from_slice(&bytes).map_err(|error| invalid(error.to_string()))?;
        let previous = requested_document(&installed)?;
        let current = derive_requested(&conn, requested, &existing, revision)?;
        let mut drafted = draft_in_groups(&conn, data, current, MAX_STATIONS)?;
        let stations = drafted["stations"].as_array_mut().expect("drafted station list");
        let binding_path = data.join("develop_cpal_bindings.db");
        for (index, old) in previous.iter().enumerate() {
            if requested.iter().any(|station| station.config_id == old.config_id) {
                continue;
            }
            // Stored stations need to validate on their own, not as part of
            // the group currently arming. Preserve the original digest and revision.
            let unchanged = load_protocol_group(&conn, &binding_path, &existing, std::slice::from_ref(old))
                .and_then(|(plans, expected)| compare_frozen(&expected, &plans));
            let entry = if unchanged.is_ok() {
                installed["stations"][index].clone()
            } else {
                // Drop only deleted configurations. A stale layout or generation
                // must not erase the commissioned contract of a saved station.
                let Some(saved) = current_saved_station(&conn, old.config_id)? else {
                    continue;
                };
                let document = derive_requested(&conn, &[saved], &existing, revision)?;
                let mut updated = draft(&conn, data, document)?;
                updated["stations"][0].take()
            };
            if stations.len() == MAX_ENTRIES {
                return Err(invalid(format!("PLC 协议最多可登记 {MAX_ENTRIES} 个工位，请先核对已登记的工位")));
            }
            stations.push(entry);
        }
        record_publication(replace_installed(&conn, data, &drafted), published).map_err(|error| match error {
            ("PLC_RECEIPT_PENDING", _) => refresh_receipt_pending(),
            error => error,
        })?;
        Self::load(data, requested)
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

fn record_publication(result: Result<Value>, published: &mut bool) -> Result<()> {
    // INSTALL_UNCERTAIN is returned after the declaration was renamed but
    // flushing it failed. Never reset a change from an earlier sync attempt.
    *published |= matches!(&result, Ok(_) | Err(("PLC_PROTOCOL_INSTALL_UNCERTAIN", _)));
    result.map(|_| ())
}

fn refresh_receipt_pending() -> (&'static str, String) {
    ("PLC_RECEIPT_PENDING", "尚有 PLC 写入结果待核对，请先核对后再更新协议".into())
}

fn protocol_configuration(configuration: &Path) -> Result<Connection> {
    let conn = crate::database::open_configuration(configuration, true)
        .map_err(|detail| ("CONFIG_SNAPSHOT_ERROR", detail))?;
    let table_exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name='plc_field_offset_table' COLLATE NOCASE)",
        [], |row| row.get(0),
    ).map_err(|error| unavailable(error.to_string()))?;
    if !table_exists {
        return Err(unavailable("配置库缺少 PLC 地址映射表"));
    }
    Ok(conn)
}

fn current_saved_station(conn: &Connection, config_id: i64) -> Result<Option<RequestedStation>> {
    let tx = conn.unchecked_transaction().map_err(|error| unavailable(error.to_string()))?;
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.test_config_table WHERE config_id=?1)",
        [config_id],
        |row| row.get(0),
    ).map_err(|error| unavailable(error.to_string()))?;
    let station = if exists {
        let config_generation = ConfigIdHistory::read(&tx)
            .and_then(|history| history.generation(config_id))
            .map_err(|detail| ("PLC_CONFIG_INVALID", detail))?;
        Some(RequestedStation { config_id, config_generation })
    } else {
        None
    };
    tx.commit().map_err(|error| unavailable(error.to_string()))?;
    Ok(station)
}

fn derive_requested(
    conn: &Connection,
    requested: &[RequestedStation],
    previous: &Declarations,
    revision: u64,
) -> Result<Value> {
    if !(1..=MAX_STATIONS).contains(&requested.len()) {
        return Err(invalid("请选择一至六个工位"));
    }
    let tx = conn.unchecked_transaction().map_err(|error| unavailable(error.to_string()))?;
    let stations = requested.iter()
        .map(|station| derive_station(&tx, station, previous, revision))
        .collect::<Result<Vec<_>>>()?;
    tx.commit().map_err(|error| unavailable(error.to_string()))?;
    Ok(json!({"schema":"develop-plc-protocols/v1", "stations":stations}))
}

fn derive_station(
    tx: &Transaction<'_>,
    requested: &RequestedStation,
    previous: &Declarations,
    revision: u64,
) -> Result<Value> {
    let input = FrozenPlcInput::load_in_transaction(tx, requested.config_id, None)
        .map_err(|detail| ("PLC_CONFIG_INVALID", detail))?;
    if input.config_generation != requested.config_generation {
        return Err(changed());
    }
    let (sn, model, _) = input.workorder_offsets();
    let (out_sn, out_model): (bool, bool) = tx.query_row(
        "SELECT coalesce(res_sn_code_offset <> '', 0), coalesce(res_product_model_offset <> '', 0)
         FROM main.plc_field_offset_table WHERE plc_id=?1",
        [input.plc_id], |row| Ok((row.get(0)?, row.get(1)?)),
    ).map_err(|error| unavailable(error.to_string()))?;
    let plc_id = input.plc_id;
    let exact = previous.get(&input.config_id).filter(|station| station.plc_id == plc_id);
    // Wire settings belong to the PLC, even when an exact config is present.
    let (encoding, commissioned) = commissioned_wire(previous, plc_id)?;
    let error_encoding = match encoding {
        ErrorEncoding::Int16 => json!({"kind":"int16"}),
        ErrorEncoding::S7String { capacity } => json!({"kind":"s7_string", "capacity":capacity}),
    };

    let capacities: serde_json::Map<_, _> = STRING_FIELDS.into_iter()
        .zip(commissioned)
        .zip([sn.is_some(), model.is_some(), out_sn, out_model])
        .map(|(((_, key, default), capacity), configured)| {
            (key.to_owned(), json!(configured.then(|| capacity.unwrap_or(default))))
        })
        .collect();
    let protocol_reference = exact.map_or("自动推导现场 PLC 配置", |station| station.commissioning.protocol_reference.as_str());
    Ok(json!({
        "config_id":input.config_id.to_string(), "config_generation":input.config_generation, "plc_id":plc_id.to_string(),
        "revision":revision.to_string(), "protocol_reference":protocol_reference,
        "handshake":"held_request_until_reset_and_finish", "timing_authority":"host_observed_cursor",
        "error_encoding":error_encoding, "capacities":capacities,
    }))
}

fn commissioned_wire(
    declarations: &Declarations,
    plc_id: i64,
) -> Result<(ErrorEncoding, [Option<u8>; STRING_FIELDS.len()])> {
    let mut encoding = None;
    let mut capacities = [None; STRING_FIELDS.len()];
    for station in declarations.values().filter(|station| station.plc_id == plc_id) {
        let declared = station.declared;
        if encoding.replace(declared.error_encoding).is_some_and(|old| old != declared.error_encoding) {
            return Err(invalid(format!("PLC {plc_id} 的错误码编码冲突，请重新登记现场 PLC 协议")));
        }
        for ((column, key, _), capacity) in STRING_FIELDS.into_iter().zip(&mut capacities) {
            // A missing declaration contributes no capacity. Overlapping
            // declarations must agree on the capacity they commission.
            if let Some(value) = declared.capacity(column) {
                if capacity.replace(value).is_some_and(|old| old != value) {
                    return Err(invalid(format!("PLC {plc_id} 的 {key} STRING 容量冲突，请重新登记现场 PLC 协议")));
                }
            }
        }
    }
    Ok((encoding.unwrap_or(ErrorEncoding::Int16), capacities))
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
    let Some(mut file) = open_installed(&directory)? else {
        return Ok(json!({"installed":false}));
    };
    let bytes = read_document(&mut file)?;
    let document: Value =
        serde_json::from_slice(&bytes).map_err(|error| invalid(error.to_string()))?;
    let declarations = parse_document(&bytes, false)?;
    if declarations.is_empty() {
        return Err(invalid("PLC 工位列表无效"));
    }
    let sn_warning = declarations.values().any(|station| station.declared.sn_warning().is_some());
    Ok(json!({
        "installed":true, "path":data.join(FILE_NAME), "sn_warning":sn_warning,
        "sha256":hex_sha256(Sha256::digest(&bytes).into()), "document":document,
    }))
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
pub(crate) fn draft(configuration: &Connection, data: &Path, document: Value) -> Result<Value> {
    // Commissioning a registry does not arm its entries together.
    draft_in_groups(configuration, data, document, 1)
}

fn draft_in_groups(
    configuration: &Connection,
    data: &Path,
    mut document: Value,
    group_size: usize,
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
    let declarations = parse_document(&encoded, true)?;
    let binding_path = data.join("develop_cpal_bindings.db");
    let stations = document["stations"].as_array_mut().ok_or_else(changed)?;
    for (group, entries) in requested.chunks(group_size).zip(stations.chunks_mut(group_size)) {
        let (plans, mut expected) = load_protocol_group(configuration, &binding_path, &declarations, group)?;
        for (station, expected) in plans.stations().iter().zip(&mut expected) {
            expected.layout_sha256 = station.output().ok_or_else(changed)?.layout_fingerprint();
        }
        compare_frozen(&expected, &plans)?;
        for (entry, expected) in entries.iter_mut().zip(expected) {
            entry["layout_sha256"] = json!(hex_sha256(expected.layout_sha256));
        }
    }
    Ok(document)
}

fn validate_declaration(
    configuration: &rusqlite::Connection,
    data: &Path,
    document: &Value,
) -> Result<(AnchoredDirectory, std::path::PathBuf, Vec<u8>, usize)> {
    let requested = requested_document(document)?;
    let mut bytes = serde_json::to_vec_pretty(document).map_err(|error| invalid(error.to_string()))?;
    if bytes.len() as u64 > MAX_BYTES {
        // Keep the existing on-disk byte bound without letting indentation
        // alone prevent installation of a large registry.
        bytes = serde_json::to_vec(document).map_err(|error| invalid(error.to_string()))?;
    }
    let declarations = parse_document(&bytes, true)?;
    let binding_path = data.join("develop_cpal_bindings.db");
    for station in &requested {
        let (plans, expected) = load_protocol_group(
            configuration, &binding_path, &declarations, std::slice::from_ref(station),
        )?;
        compare_frozen(&expected, &plans)?;
    }
    let directory =
        AnchoredDirectory::open(data).map_err(|error| unavailable(error.to_string()))?;
    let path = directory.resolved_guid_directory().join(FILE_NAME);
    Ok((directory, path, bytes, requested.len()))
}

fn load_protocol_group(
    configuration: &Connection,
    binding_path: &Path,
    declarations: &Declarations,
    requested: &[RequestedStation],
) -> Result<(StationPlanSet, Vec<ExpectedStation>)> {
    let (selection, expected) = select_declarations(declarations, requested)?;
    let plans = StationPlanSet::load(configuration, binding_path, &selection)?;
    Ok((plans, expected))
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
        .filter(|stations| (1..=MAX_ENTRIES).contains(&stations.len()))
        .ok_or_else(|| invalid(format!("PLC 协议须登记 1 至 {MAX_ENTRIES} 个工位")))?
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

fn parse_declarations(
    bytes: &[u8],
    requested: &[RequestedStation],
) -> Result<(Vec<StationSelection>, Vec<ExpectedStation>)> {
    select_declarations(&parse_document(bytes, true)?, requested)
}

fn select_declarations(
    declarations: &Declarations,
    requested: &[RequestedStation],
) -> Result<(Vec<StationSelection>, Vec<ExpectedStation>)> {
    if requested.is_empty() || requested.len() > MAX_STATIONS {
        return Err(invalid("PLC 协议声明或所选工位数量无效"));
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
        let station = declarations.get(&selection.config_id).ok_or_else(|| {
            unavailable(format!(
                "配置 {} 缺少现场 PLC 协议声明",
                selection.config_id
            ))
        })?;
        commissioned_wire(declarations, station.plc_id)?;
        if selection.config_generation != station.generation || !plc_ids.insert(station.plc_id) {
            return Err(changed());
        }
        let contract = VersionedOutputContract {
            revision: station.commissioning.revision,
            declared: station.declared,
        };
        selections.push(StationSelection {
            config_id: selection.config_id,
            expected_generation: Some(selection.config_generation.clone()),
            output_contract: Some(contract),
        });
        expected.push(ExpectedStation {
            config_id: station.config_id,
            generation: station.generation.clone(),
            plc_id: station.plc_id,
            contract,
            layout_sha256: station.commissioning.layout_sha256,
            protocol_reference: station.commissioning.protocol_reference.clone(),
        });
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

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::develop_plc_layout::{ErrorEncoding, MAX_BYTES};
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
    fn uncertain_protocol_publish_still_requires_layout_invalidation() {
        let mut published = false;
        let refused = ("PLC_RECEIPT_PENDING", "unsettled receipt".into());
        assert_eq!(record_publication(Err(refused.clone()), &mut published), Err(refused.clone()));
        assert!(!published);

        let uncertain = ("PLC_PROTOCOL_INSTALL_UNCERTAIN", "flush failed after rename".into());
        assert_eq!(record_publication(Err(uncertain.clone()), &mut published), Err(uncertain));
        assert!(published);
        assert_eq!(record_publication(Err(refused.clone()), &mut published), Err(refused));
        assert!(published, "a later failure must not erase an earlier change");
    }

    #[test]
    fn unsafe_result_sn_is_inspectable_but_cannot_be_armed() {
        let tmp = tempfile::tempdir().unwrap();
        for (input, output, message) in [
            (None, 16, "已配置 PLC 返回 SN，必须同时配置输入 SN 地址"),
            (Some(15), 10, "PLC OutputSn STRING 声明容量无效"),
        ] {
            let mut station = declaration("7", "11");
            station["capacities"]["input_sn"] = json!(input);
            station["capacities"]["output_sn"] = json!(output);
            std::fs::write(tmp.path().join(FILE_NAME), bytes(vec![station.clone()])).unwrap();
            let Err(error) = ProtocolRegistry::load(tmp.path(), &request(&[7])) else {
                panic!("unsafe result SN was admitted");
            };
            assert_eq!(error, ("PLC_PROTOCOL_INVALID", message.into()));
            let status = installed_status(tmp.path()).unwrap();
            assert_eq!(status["sn_warning"], true);
            assert_eq!(status["document"]["stations"][0], station);
        }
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

    pub(crate) fn protocol_fixture(data: &Path, stations: &[(i64, i64, u16)]) -> rusqlite::Connection {
        use crate::develop_native_binding::{BindNativeInput, NativeBindingStore};
        use jingchen_backend::cpal_input::{HostKind, InputDevice, InputFormat};
        use rusqlite::{params, Connection};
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
                 res_vibrate_limit_up_offset TEXT, res_vibrate_limit_down_offset TEXT, res_ai_score_limit_down_offset TEXT);",
        )
        .unwrap();
        for &(config_id, plc_id, db) in stations {
            conn.execute(
                "INSERT INTO test_config_table VALUES (?1, '工位', ?2, 31, 48000, '[0,1]', 1.0, 1.0, 0, '[]', 1)",
                params![config_id, plc_id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO channel_config_table VALUES (?1 * 2 - 1, ?1, 0), (?1 * 2, ?1, 1)",
                [config_id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO plc_table VALUES (?1, 'PLC', '127.0.0.1:1102', 0, 1, ?2, 50, 3000)",
                params![plc_id, db],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO plc_field_offset_table(plc_id, start_signal_offset, sn_code_offset, product_model_offset, rotation_speed_offset,
                     res_testing_signal_offset, res_finish_signal_offset, res_error_code_offset, res_sn_code_offset, res_result_offset, res_score_offset)
                     VALUES (?1, '0.2', '8.0', '40.0', '90.0', '0.3', '0.4', '104.0', '112.0', '0.5', '132.0')",
                [plc_id],
            )
            .unwrap();
        }
        let cal = r#"{"version":2,"channels":[{"channel_index":0,"trusted":true,"channel_calibration_revision":1,"correction_db":0.0},{"channel_index":1,"trusted":true,"channel_calibration_revision":1,"correction_db":0.0}]}"#;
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
        conn
    }

    fn save_configuration(conn: &rusqlite::Connection, data: &Path) -> std::path::PathBuf {
        let path = data.join("configuration.sqlite");
        conn.execute_batch("CREATE TABLE users_table(user_name TEXT, access_level TEXT, password TEXT)").unwrap();
        conn.execute("VACUUM INTO ?1", [path.to_str().unwrap()]).unwrap();
        path
    }

    #[test]
    fn missing_declarations_are_derived_installed_and_load_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let conn = protocol_fixture(data, &[(1, 11, 7), (2, 12, 8)]);
        conn.execute_batch("UPDATE plc_field_offset_table SET res_product_model_offset='160.0' WHERE plc_id=11;
            UPDATE plc_field_offset_table SET sn_code_offset=NULL, product_model_offset='', res_sn_code_offset=NULL WHERE plc_id=12;").unwrap();
        let configuration = save_configuration(&conn, data);
        let requested = request(&[2, 1]);
        assert!(!data.join(FILE_NAME).exists());
        assert!(!data.join("develop_plc_effects.db").exists());
        let registry = ProtocolRegistry::load_or_auto_sync(&configuration, data, &requested).unwrap();
        let [second, first] = registry.expected_stations() else { panic!("expected both stations") };
        assert_eq!((first.config_id(), first.plc_id()), (1, 11));
        assert_eq!(first.revision().get(), 1);
        assert_eq!(first.protocol_reference(), "自动推导现场 PLC 配置");
        assert_eq!(first.contract.declared, DeclaredOutputContract {
            error_encoding: ErrorEncoding::Int16, input_sn_capacity: Some(15),
            input_model_capacity: Some(36), output_sn_capacity: Some(15), output_model_capacity: Some(36),
        });
        assert_eq!(second.contract.declared, DeclaredOutputContract {
            error_encoding: ErrorEncoding::Int16, input_sn_capacity: None,
            input_model_capacity: None, output_sn_capacity: None, output_model_capacity: None,
        });
        let loaded = ProtocolRegistry::load(data, &requested).unwrap();
        assert_eq!(registry.content_sha256(), loaded.content_sha256());
        assert!(!PlcEffectJournal::open(data).unwrap().has_any_unresolved().unwrap());
        let plans = StationPlanSet::load(&conn, &data.join("develop_cpal_bindings.db"), registry.selections()).unwrap();
        registry.compare_plan(&plans).unwrap();
        let reused = ProtocolRegistry::load_or_auto_sync(&configuration, data, &requested).unwrap();
        assert_eq!(registry.content_sha256(), reused.content_sha256());
    }

    #[test]
    fn first_auto_install_refuses_an_unresolved_receipt_on_another_route() {
        use crate::develop_plc_effects::{tests::intent, ClaimResult, EffectKind};

        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let conn = protocol_fixture(data, &[(1, 11, 7)]);
        let configuration = save_configuration(&conn, data);
        let mut journal = PlcEffectJournal::initialize(data).unwrap();
        let ClaimResult::New(claim) = journal.claim(intent(EffectKind::Reset)).unwrap() else {
            panic!("expected a new unresolved claim on the old route");
        };
        drop(claim);
        drop(journal);

        let Err(error) = ProtocolRegistry::load_or_auto_sync(&configuration, data, &request(&[1])) else {
            panic!("must not publish an automatic declaration while any route is unresolved");
        };
        assert_eq!(error, ("PLC_RECEIPT_PENDING", "尚有未核对的 PLC 写入凭据，请先核对后再连接".into()));
        assert!(!data.join(FILE_NAME).exists());
        assert!(PlcEffectJournal::open(data).unwrap().has_any_unresolved().unwrap());
    }

    #[test]
    fn auto_refresh_inherits_the_commissioned_wire_contract_for_the_same_plc() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let conn = protocol_fixture(data, &[(1, 11, 7), (2, 12, 8)]);
        conn.execute_batch(
            "UPDATE test_config_table SET plc_id=11 WHERE config_id=2;
             UPDATE plc_field_offset_table SET res_error_code_offset='100.0' WHERE plc_id=11;",
        ).unwrap();
        let mut first = declaration("1", "11");
        first.as_object_mut().unwrap().remove("layout_sha256");
        first["error_encoding"] = json!({"kind":"s7_string", "capacity":8});
        first["capacities"] = json!({"input_sn":16, "input_model":40, "output_sn":16, "output_model":null});
        let installed = draft(&conn, data, json!({"schema":"develop-plc-protocols/v1", "stations":[first]})).unwrap();
        install_first(&conn, data, &installed).unwrap();

        // Output model is new, while the other STRING fields were commissioned for this PLC.
        conn.execute("UPDATE plc_field_offset_table SET res_product_model_offset='160.0' WHERE plc_id=11", []).unwrap();
        let configuration = save_configuration(&conn, data);
        let registry = ProtocolRegistry::load_or_auto_sync(&configuration, data, &request(&[2])).unwrap();
        let station = &registry.expected_stations()[0];
        assert_eq!((station.config_id(), station.plc_id()), (2, 11));
        assert_eq!(station.contract.declared, DeclaredOutputContract {
            error_encoding: ErrorEncoding::S7String { capacity: 8 },
            input_sn_capacity: Some(16), input_model_capacity: Some(40),
            output_sn_capacity: Some(16), output_model_capacity: Some(36),
        });
        let plans = StationPlanSet::load(&conn, &data.join("develop_cpal_bindings.db"), registry.selections()).unwrap();
        registry.compare_plan(&plans).unwrap();
    }

    fn conflicting_commissioned_documents() -> [Vec<u8>; 2] {
        let mut first = declaration("1", "11");
        first["error_encoding"] = json!({"kind":"s7_string", "capacity":8});
        [
            ("error_encoding", json!({"kind":"int16"})),
            ("capacities", json!({"input_sn":15, "input_model":36, "output_sn":16, "output_model":null})),
        ].map(|(field, conflict)| {
            let mut second = first.clone();
            second["config_id"] = json!("2");
            second[field] = conflict;
            bytes(vec![first.clone(), second])
        })
    }

    #[test]
    fn refresh_refuses_conflicting_commissioned_settings_for_the_same_plc() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let conn = protocol_fixture(data, &[(1, 11, 7), (3, 13, 9)]);
        conn.execute_batch("UPDATE test_config_table SET plc_id=11 WHERE config_id=3;
            UPDATE plc_field_offset_table SET res_error_code_offset='100.0' WHERE plc_id=11;").unwrap();
        let configuration = save_configuration(&conn, data);
        drop(PlcEffectJournal::initialize(data).unwrap());
        let path = data.join(FILE_NAME);
        for original in conflicting_commissioned_documents() {
            std::fs::write(&path, &original).unwrap();
            for config in [3, 1] {
                let Err((code, detail)) = ProtocolRegistry::refresh_for_requested(&configuration, data, &request(&[config])) else {
                    panic!("must not replace conflicting declarations when refreshing config {config}")
                };
                assert_eq!(code, "PLC_PROTOCOL_INVALID");
                assert!(detail.contains("PLC 11") && detail.contains("重新登记"), "{detail}");
                assert_eq!(std::fs::read(&path).unwrap(), original);
            }
        }
    }

    #[test]
    fn exact_load_refuses_conflicting_commissioned_settings_for_the_same_plc() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let path = data.join(FILE_NAME);
        for original in conflicting_commissioned_documents() {
            std::fs::write(&path, &original).unwrap();
            for config in [1, 2] {
                let Err((code, detail)) = ProtocolRegistry::load(data, &request(&[config])) else {
                    panic!("must not load a conflicting declaration for config {config}")
                };
                assert_eq!(code, "PLC_PROTOCOL_INVALID");
                assert!(detail.contains("PLC 11") && detail.contains("重新登记"), "{detail}");
                assert_eq!(std::fs::read(&path).unwrap(), original);
            }
        }
    }

    #[test]
    fn refreshing_six_stations_keeps_the_seventh_plc_commissioned() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let rows: Vec<_> = (1..=8).map(|id| (id, id + 10, id as u16)).collect();
        let conn = protocol_fixture(data, &rows);
        conn.execute_batch("UPDATE test_config_table SET plc_id=17 WHERE config_id=8;
            UPDATE plc_field_offset_table SET res_error_code_offset='100.0' WHERE plc_id=17;").unwrap();
        let mut stations: Vec<_> = (1..=7).map(|id| {
            let mut station = declaration(&id.to_string(), &(id + 10).to_string());
            station.as_object_mut().unwrap().remove("layout_sha256");
            station
        }).collect();
        stations[6]["error_encoding"] = json!({"kind":"s7_string", "capacity":8});
        let commissioned = draft(&conn, data, json!({"schema":"develop-plc-protocols/v1", "stations":stations})).unwrap();
        assert_eq!(install_first(&conn, data, &commissioned).unwrap()["stations"], 7);
        let Err((code, _)) = ProtocolRegistry::load(data, &request(&[1, 2, 3, 4, 5, 6, 7])) else {
            panic!("seven stored stations must not allow a seven-station arm");
        };
        assert_eq!(code, "PLC_PROTOCOL_INVALID");

        let configuration = save_configuration(&conn, data);
        drop(ProtocolRegistry::refresh_for_requested(&configuration, data, &request(&[1, 2, 3, 4, 5, 6])).unwrap());
        let refreshed = installed_status(data).unwrap();
        let stored = refreshed["document"]["stations"].as_array().unwrap();
        assert_eq!(stored.len(), 7);
        assert!(stored.contains(&commissioned["stations"][6]));

        let db = Connection::open(&configuration).unwrap();
        db.execute("UPDATE plc_field_offset_table SET res_score_offset='144.0' WHERE plc_id=17", []).unwrap();
        drop(ProtocolRegistry::refresh_for_requested(&configuration, data, &request(&[1, 2, 3, 4, 5, 6])).unwrap());
        let status = installed_status(data).unwrap();
        let stored = status["document"]["stations"].as_array().unwrap();
        assert_eq!(stored.len(), 7, "an unselected station with a changed layout is not deleted");
        let updated = stored.iter().find(|entry| entry["config_id"] == "7").unwrap();
        assert_eq!(updated["error_encoding"], commissioned["stations"][6]["error_encoding"]);
        assert_ne!(updated["layout_sha256"], commissioned["stations"][6]["layout_sha256"]);
        assert_eq!(updated["revision"], "9");
        let seventh = ProtocolRegistry::load(data, &request(&[7])).unwrap();
        let plans = StationPlanSet::load(&db, &data.join("develop_cpal_bindings.db"), seventh.selections()).unwrap();
        seventh.compare_plan(&plans).unwrap();
        drop(seventh);

        let switched = ProtocolRegistry::load_or_auto_sync(&configuration, data, &request(&[8])).unwrap();
        let station = &switched.expected_stations()[0];
        assert_eq!((station.config_id(), station.plc_id()), (8, 17));
        assert_eq!(station.contract.declared.error_encoding, ErrorEncoding::S7String { capacity: 8 });
        drop(switched);
        let status = installed_status(data).unwrap();
        let stored = status["document"]["stations"].as_array().unwrap();
        assert_eq!(stored.len(), 8);
        assert!(stored.contains(updated));
        assert!(ProtocolRegistry::load(data, &request(&[7, 8])).is_err(), "one PLC cannot arm twice");
    }

    #[test]
    fn refreshing_another_station_preserves_the_registry_when_redraft_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let conn = protocol_fixture(data, &[(1, 11, 7), (2, 12, 8)]);
        let configuration = save_configuration(&conn, data);
        drop(ProtocolRegistry::load_or_auto_sync(&configuration, data, &request(&[1, 2])).unwrap());
        let original = std::fs::read(data.join(FILE_NAME)).unwrap();
        let db = Connection::open(&configuration).unwrap();
        db.execute("UPDATE plc_field_offset_table SET res_score_offset='104.0' WHERE plc_id=12", []).unwrap();

        let Err((code, _)) = ProtocolRegistry::refresh_for_requested(&configuration, data, &request(&[1])) else {
            panic!("must not drop an existing station with an invalid edited layout")
        };
        assert_eq!(code, "PLC_OUTPUT_INVALID");
        assert_eq!(std::fs::read(data.join(FILE_NAME)).unwrap(), original);
    }

    #[test]
    fn refreshing_another_station_rederives_the_current_saved_generation() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let conn = protocol_fixture(data, &[(1, 11, 7), (2, 12, 8)]);
        let configuration = save_configuration(&conn, data);
        drop(ProtocolRegistry::load_or_auto_sync(&configuration, data, &request(&[1, 2])).unwrap());
        let db = Connection::open(&configuration).unwrap();
        let generation = "a".repeat(32);
        db.execute_batch("CREATE TABLE jingchen_config_id_history_v1(config_id INTEGER PRIMARY KEY, generation TEXT NOT NULL)").unwrap();
        db.execute("INSERT INTO jingchen_config_id_history_v1 VALUES(2,?1)", [&generation]).unwrap();

        drop(ProtocolRegistry::refresh_for_requested(&configuration, data, &request(&[1])).unwrap());
        let current = RequestedStation { config_id: 2, config_generation: Some(generation) };
        let second = ProtocolRegistry::load(data, &[current]).unwrap();
        let plans = StationPlanSet::load(&db, &data.join("develop_cpal_bindings.db"), second.selections()).unwrap();
        second.compare_plan(&plans).unwrap();
        assert!(ProtocolRegistry::load(data, &request(&[2])).is_err());
    }

    #[test]
    fn full_protocol_registry_refuses_to_evict_a_valid_station_during_refresh() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let rows: Vec<_> = (1..=257).map(|id| (id, id, id as u16)).collect();
        let conn = protocol_fixture(data, &rows);
        conn.execute_batch(
            "CREATE TABLE jingchen_config_id_history_v1(config_id INTEGER PRIMARY KEY, generation TEXT NOT NULL);
             INSERT INTO jingchen_config_id_history_v1 SELECT config_id,printf('%032x',config_id) FROM test_config_table WHERE config_id<=256;
             UPDATE plc_field_offset_table SET res_error_code_offset='100.0';",
        ).unwrap();
        let stations: Vec<_> = (1..=256).map(|id| {
            let mut station = declaration(&id.to_string(), &id.to_string());
            station.as_object_mut().unwrap().remove("layout_sha256");
            station["config_generation"] = json!(format!("{id:032x}"));
            station["protocol_reference"] = json!("Site protocol ".repeat(6) + "v5 rev");
            station["error_encoding"] = json!({"kind":"s7_string", "capacity":8});
            station
        }).collect();
        let commissioned = draft(&conn, data, json!({"schema":"develop-plc-protocols/v1", "stations":stations})).unwrap();
        let compact = serde_json::to_vec(&commissioned).unwrap();
        let pretty = serde_json::to_vec_pretty(&commissioned).unwrap();
        assert!(compact.len() > 128 * 1024 && pretty.len() > compact.len());
        assert_eq!(parse_document(&compact, true).unwrap().len(), 256);
        assert_eq!(parse_document(&pretty, true).unwrap().len(), 256);
        let mut over_limit = compact;
        over_limit.resize(512 * 1024 + 1, b' ');
        assert_eq!(parse_document(&over_limit, true).unwrap_err().0, "PLC_PROTOCOL_INVALID");
        assert_eq!(install_first(&conn, data, &commissioned).unwrap()["stations"], 256);
        let original = std::fs::read(data.join(FILE_NAME)).unwrap();
        assert_eq!(original, pretty);
        let configuration = save_configuration(&conn, data);

        let Err((code, _)) = ProtocolRegistry::load_or_auto_sync(&configuration, data, &request(&[257])) else {
            panic!("must not evict a valid declaration to make room")
        };
        assert_eq!(code, "PLC_PROTOCOL_INVALID");
        assert_eq!(std::fs::read(data.join(FILE_NAME)).unwrap(), original);
        let last = RequestedStation { config_id: 256, config_generation: Some(format!("{:032x}", 256)) };
        assert!(ProtocolRegistry::load(data, &[last]).is_ok());
    }

    #[test]
    fn refresh_updates_changed_layout_preserves_custom_fields_and_refuses_pending_receipts() {
        use crate::develop_plc_effects::{tests::intent, ClaimResult, EffectKind};

        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let conn = protocol_fixture(data, &[(1, 11, 7), (2, 12, 8), (3, 13, 9), (4, 14, 10)]);
        conn.execute("UPDATE plc_field_offset_table SET res_product_model_offset='160.0' WHERE plc_id=11", []).unwrap();
        let configuration = save_configuration(&conn, data);
        let mut stations = [declaration("1", "11"), declaration("2", "12"), declaration("3", "13")];
        for station in &mut stations {
            station.as_object_mut().unwrap().remove("layout_sha256");
        }
        stations[0]["error_encoding"] = json!({"kind":"s7_string","capacity":6});
        stations[0]["capacities"]["output_sn"] = json!(16);
        stations[0]["capacities"]["output_model"] = json!(40);
        stations[1]["revision"] = json!("8");
        let document = draft(&conn, data, json!({"schema":"develop-plc-protocols/v1","stations":stations})).unwrap();
        install_first(&conn, data, &document).unwrap();
        let before = ProtocolRegistry::load(data, &request(&[1])).unwrap();
        let old_hash = before.expected_stations()[0].layout_sha256();
        let db = rusqlite::Connection::open(&configuration).unwrap();
        db.execute_batch("UPDATE plc_field_offset_table SET res_score_offset='144.0' WHERE plc_id=11;
            DELETE FROM test_config_table WHERE config_id=2;").unwrap();
        let plans = StationPlanSet::load(&db, &data.join("develop_cpal_bindings.db"), before.selections()).unwrap();
        assert_eq!(before.compare_plan(&plans).unwrap_err().0, "PLC_PROTOCOL_CHANGED");
        drop(before);

        // A missing selection triggers the same refresh path automatically.
        let refreshed = ProtocolRegistry::load_or_auto_sync(&configuration, data, &request(&[1, 4])).unwrap();
        let first = &refreshed.expected_stations()[0];
        assert_eq!(first.revision().get(), 9);
        assert_eq!(first.contract.declared.error_encoding, ErrorEncoding::S7String { capacity: 6 });
        assert_eq!(first.contract.declared.output_sn_capacity, Some(16));
        assert_eq!(first.contract.declared.output_model_capacity, Some(40));
        assert_ne!(first.layout_sha256(), old_hash);
        let plans = StationPlanSet::load(&db, &data.join("develop_cpal_bindings.db"), refreshed.selections()).unwrap();
        refreshed.compare_plan(&plans).unwrap();
        drop(refreshed);
        let installed = installed_status(data).unwrap();
        let installed = installed["document"]["stations"].as_array().unwrap();
        assert_eq!(installed.len(), 3);
        assert!(installed.contains(&document["stations"][2]));

        db.execute("UPDATE plc_field_offset_table SET res_score_offset='148.0' WHERE plc_id=11", []).unwrap();
        let refreshed = ProtocolRegistry::refresh_for_requested(&configuration, data, &request(&[1])).unwrap();
        assert_eq!(refreshed.expected_stations()[0].revision().get(), 10);
        let plans = StationPlanSet::load(&db, &data.join("develop_cpal_bindings.db"), refreshed.selections()).unwrap();
        refreshed.compare_plan(&plans).unwrap();
        drop(refreshed);

        let on_disk = std::fs::read(data.join(FILE_NAME)).unwrap();
        let mut journal = PlcEffectJournal::open(data).unwrap();
        let ClaimResult::New(claim) = journal.claim(intent(EffectKind::Reset)).unwrap() else { panic!("expected a new unresolved claim") };
        drop(claim);
        db.execute("UPDATE plc_field_offset_table SET res_score_offset='152.0' WHERE plc_id=11", []).unwrap();
        let Err((code, _)) = ProtocolRegistry::refresh_for_requested(&configuration, data, &request(&[1])) else { panic!("refresh must not bypass pending receipts") };
        assert_eq!(code, "PLC_RECEIPT_PENDING");
        assert_eq!(std::fs::read(data.join(FILE_NAME)).unwrap(), on_disk);
    }

    #[test]
    fn shared_plc_endpoint_preserves_distinct_db_contracts_through_install_and_load() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let conn = protocol_fixture(data, &[(1, 1, 1002), (2, 2, 1003)]);
        let mut stations = [declaration("1", "1"), declaration("2", "2")];
        for station in &mut stations {
            station.as_object_mut().unwrap().remove("layout_sha256");
        }
        stations[1]["revision"] = json!("8");
        stations[1]["error_encoding"] = json!({"kind":"s7_string","capacity":6});
        let document = draft(
            &conn,
            data,
            json!({"schema":"develop-plc-protocols/v1","stations":stations}),
        )
        .expect("draft must accept separate DB blocks at the same endpoint");
        assert_eq!(install_first(&conn, data, &document).unwrap()["stations"], 2);
        let registry = ProtocolRegistry::load(data, &request(&[1, 2])).unwrap();
        let [first, second] = registry.expected_stations() else {
            panic!("expected both installed stations");
        };
        assert_eq!((first.config_id(), first.plc_id()), (1, 1));
        assert_eq!((second.config_id(), second.plc_id()), (2, 2));
        let declared = DeclaredOutputContract {
            error_encoding: ErrorEncoding::Int16,
            input_sn_capacity: Some(15),
            input_model_capacity: Some(36),
            output_sn_capacity: Some(15),
            output_model_capacity: None,
        };
        assert_eq!(first.contract.declared, declared);
        assert_eq!(first.revision().get(), 7);
        assert_eq!(
            second.contract.declared,
            DeclaredOutputContract {
                error_encoding: ErrorEncoding::S7String { capacity: 6 },
                ..declared
            }
        );
        assert_eq!(second.revision().get(), 8);
        assert_ne!(first.layout_sha256(), second.layout_sha256());
        for (index, station) in registry.expected_stations().iter().enumerate() {
            assert_eq!(
                document["stations"][index]["layout_sha256"],
                hex_sha256(station.layout_sha256())
            );
        }
        let plans = StationPlanSet::load(
            &conn,
            &data.join("develop_cpal_bindings.db"),
            registry.selections(),
        )
        .unwrap();
        assert_eq!(plans.stations()[0].plc().db, 1002);
        assert_eq!(plans.stations()[1].plc().db, 1003);
        registry.compare_plan(&plans).unwrap();
    }

    #[test]
    fn replace_installed_requires_existing_protocol_and_clean_effect_journal() {
        use crate::develop_plc_effects::{
            feedback_request_sha256, ClaimResult, EffectKind, PlcEffectIntent, PlcEndpoint,
        };
        use jingchen_backend::plc_trigger::{DetectedTrigger, TriggerId};
        use jingchen_backend::qpc_alignment::TriggerQpc;

        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        let conn = protocol_fixture(data, &[(1, 11, 7)]);
        let make_doc = |rev: &str, reference: &str| {
            let mut s = declaration("1", "11");
            s["revision"] = json!(rev);
            s["protocol_reference"] = json!(reference);
            s.as_object_mut().unwrap().remove("layout_sha256");
            draft(
                &conn,
                data,
                json!({"schema":"develop-plc-protocols/v1","stations":[s]}),
            )
            .unwrap()
        };
        let doc1 = make_doc("1", "现场协议 v1");
        let doc2 = make_doc("2", "现场协议 v2");

        // Replace before first install must fail with PLC_PROTOCOL_MISSING.
        assert_eq!(
            replace_installed(&conn, data, &doc1).unwrap_err().0,
            "PLC_PROTOCOL_MISSING"
        );

        let mut legacy = doc1.clone();
        legacy["stations"][0]["capacities"]["output_sn"] = json!(10);
        let mut unsafe_draft = legacy.clone();
        unsafe_draft["stations"][0]
            .as_object_mut()
            .unwrap()
            .remove("layout_sha256");
        let invalid = (
            "PLC_PROTOCOL_INVALID",
            "PLC OutputSn STRING 声明容量无效".into(),
        );
        assert_eq!(draft(&conn, data, unsafe_draft).unwrap_err(), invalid);
        assert_eq!(install_first(&conn, data, &legacy).unwrap_err(), invalid);
        install_first(&conn, data, &doc1).unwrap();
        assert_eq!(
            replace_installed(&conn, data, &legacy).unwrap_err(),
            invalid
        );
        std::fs::write(data.join(FILE_NAME), serde_json::to_vec(&legacy).unwrap()).unwrap();
        assert_eq!(installed_status(data).unwrap()["sn_warning"], true);
        let replaced = replace_installed(&conn, data, &doc2).unwrap();
        assert_eq!(installed_status(data).unwrap()["sn_warning"], false);
        assert_eq!(replaced["replaced"], true);
        let on_disk = std::fs::read_to_string(data.join(FILE_NAME)).unwrap();
        assert!(on_disk.contains("现场协议 v2"));

        // Claiming a reset without recording its receipt blocks replacement.
        let mut journal = PlcEffectJournal::open(data).unwrap();
        let request_payload = br#"["fixture",1]"#.to_vec();
        let intent = PlcEffectIntent {
            endpoint: PlcEndpoint {
                plc_id: 11,
                endpoint: "127.0.0.1:1102".parse().unwrap(),
                rack: 0,
                slot: 1,
                db: 7,
            },
            kind: EffectKind::Reset,
            run_id: "b319cbd8-29a0-485b-a184-8d1831eab308".into(),
            trigger: DetectedTrigger {
                id: TriggerId {
                    generation: 1,
                    sequence: 1,
                },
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
        assert_eq!(
            replace_installed(&conn, data, &doc1).unwrap_err().0,
            "PLC_RECEIPT_PENDING"
        );
        assert!(std::fs::read_to_string(data.join(FILE_NAME))
            .unwrap()
            .contains("现场协议 v2"));
    }
}
