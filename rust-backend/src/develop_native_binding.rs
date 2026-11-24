//! Explicit, machine-local mapping from legacy managed hardware to CPAL.
//!
//! The managed input table remains the authority for hardware and calibration.
//! This sidecar only binds a currently enumerated native endpoint to one frozen
//! managed identity. Recording admission must also check the operating stream.

use std::{collections::BTreeSet, fs, io::ErrorKind, path::Path, time::Duration};

use jingchen_backend::cpal_input::{HostKind, InputDevice};
use rusqlite::{
    limits::Limit, params, Connection, OpenFlags, OptionalExtension, TransactionBehavior,
};
use serde::{Serialize, Serializer};
use sha2::{Digest, Sha256};

use crate::{
    auth,
    develop_managed_inputs::{read_by_hardware_id, ManagedInputAsset},
};

const APPLICATION_ID: i64 = 0x4A43_4249;
const SCHEMA_VERSION: i64 = 2;
const MAX_DEVICE_ID_BYTES: usize = 2048;
const MAX_DEVICE_NAME_BYTES: usize = 1024;
const BUSY_WINDOW: Duration = Duration::from_millis(25);

type BindingError = (&'static str, String);
type Result<T> = std::result::Result<T, BindingError>;
type Fingerprint = fn() -> std::result::Result<String, String>;

#[derive(Debug)]
pub(crate) struct BindNativeInput {
    pub hardware_id: i64,
    pub expected_hardware_revision: u64,
    pub expected_binding_revision: Option<u64>,
    pub host: HostKind,
    pub device_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct NativeBinding {
    #[serde(serialize_with = "decimal")]
    pub hardware_id: u64,
    #[serde(serialize_with = "decimal")]
    pub hardware_revision: u64,
    pub hardware_signature: String,
    #[serde(serialize_with = "decimal")]
    pub binding_revision: u64,
    pub host: HostKind,
    pub device_id: String,
    pub device_name: String,
    pub sample_rate_hz: u32,
    pub channel_count: u16,
    pub sample_formats: Vec<String>,
}

#[derive(Debug)]
pub(crate) enum PreserveBindingOutcome {
    Synced(NativeBinding),
    NoBinding,
    Diverged(String),
}

// Owning this connection keeps the IMMEDIATE transaction alive; dropping it
// before committing rolls back all changes, including a schema migration.
#[cfg(feature = "production-audio")]
pub(crate) struct NativeBindingHold(Connection);

impl NativeBinding {
    /// Pass a fresh CPAL catalog for this exact host when starting, after an
    /// explicit enumeration or a trusted native owner query.
    pub(crate) fn verify_endpoint(&self, catalog: &[InputDevice]) -> Result<()> {
        let device = exact_device(catalog, self.host, &self.device_id)?;
        let formats = matching_formats(device, self.sample_rate_hz, self.channel_count)?;
        if formats != self.sample_formats {
            return Err(stale("原输入设备的采样格式已变化，需要重新确认绑定"));
        }
        Ok(())
    }
}

pub(crate) struct NativeBindingStore<'path> {
    sidecar: &'path Path,
    fingerprint: Fingerprint,
}

enum Access {
    Read,
    Bind,
    ExistingWrite,
}

impl<'path> NativeBindingStore<'path> {
    pub(crate) fn new(sidecar: &'path Path) -> Self {
        Self {
            sidecar,
            fingerprint: auth::device_binding_fingerprint,
        }
    }

    /// Read the stored revision even if a hardware edit has invalidated the
    /// endpoint. A rebind can use the observed revision as its compare token.
    pub(crate) fn binding_revision(&self, hardware_id: i64) -> Result<Option<u64>> {
        require_hardware_id(hardware_id)?;
        let Some(conn) = self.open(Access::Read)? else {
            return Ok(None);
        };
        let machine = self.machine()?;
        Ok(read_record(&conn, &machine, hardware_id)?.map(|binding| binding.binding_revision))
    }

    /// A returned binding matches the managed hardware snapshot available to
    /// the caller's read transaction. It still requires native verification.
    pub(crate) fn current(
        &self,
        configuration: &Connection,
        hardware_id: i64,
    ) -> Result<Option<NativeBinding>> {
        let asset = managed_asset(configuration, hardware_id)?;
        let host = managed_host(&asset)?;
        let Some(conn) = self.open(Access::Read)? else {
            return Ok(None);
        };
        self.read_current(&conn, &asset, host, hardware_id)
    }

    fn read_current(
        &self,
        conn: &Connection,
        asset: &ManagedInputAsset,
        host: HostKind,
        hardware_id: i64,
    ) -> Result<Option<NativeBinding>> {
        let machine = self.machine()?;
        let Some(binding) = read_record(conn, &machine, hardware_id)? else {
            return Ok(None);
        };
        require_current_asset(asset, host, &binding)?;
        Ok(Some(binding))
    }

    /// Hold the exact local binding through the configuration commit. The
    /// returned connection owns an immediate transaction with no sidecar writes.
    #[cfg(feature = "production-audio")]
    pub(crate) fn hold_current(
        &self,
        configuration: &Connection,
        hardware_id: i64,
        expected: &NativeBinding,
    ) -> Result<NativeBindingHold> {
        let asset = managed_asset(configuration, hardware_id)?;
        let host = managed_host(&asset)?;
        let conn = self
            .open(Access::ExistingWrite)?
            .ok_or_else(|| stale("本机设备绑定已不存在，请重新确认绑定"))?;
        conn.execute_batch("BEGIN IMMEDIATE").map_err(db_error)?;
        require_schema(&conn, true)?;
        if self
            .read_current(&conn, &asset, host, hardware_id)?
            .as_ref()
            != Some(expected)
        {
            return Err(stale("本机设备绑定已变化，请重新确认绑定"));
        }
        Ok(NativeBindingHold(conn))
    }

    #[cfg(feature = "production-audio")]
    pub(crate) fn commit_held_for_calibration(
        &self,
        NativeBindingHold(held): NativeBindingHold,
        asset: &ManagedInputAsset,
        expected: &NativeBinding,
    ) -> Result<NativeBinding> {
        let machine = self.machine()?;
        let host = managed_host(asset)?;
        let hardware_signature = hardware_signature(asset)?;
        let (rate, channels) = native_geometry(asset)?;
        if host != expected.host
            || hardware_signature != expected.hardware_signature
            || rate != expected.sample_rate_hz
            || channels != expected.channel_count
        {
            return Err(stale("受管输入描述已改变，无法沿用原设备绑定"));
        }
        let binding_revision = expected
            .binding_revision
            .checked_add(1)
            .filter(|revision| *revision <= i64::MAX as u64)
            .ok_or_else(|| stale("本机设备绑定版本超出范围"))?;
        let changed = held
            .execute(
                "UPDATE main.native_input_binding
                 SET hardware_revision=?1, binding_revision=?2
                 WHERE machine_fingerprint=?3 AND hardware_id=?4 AND binding_revision=?5",
                params![
                    asset.hardware_revision as i64,
                    binding_revision as i64,
                    machine,
                    asset.hardware_id as i64,
                    expected.binding_revision as i64,
                ],
            )
            .map_err(db_error)?;
        if changed != 1 {
            return Err(stale("本机设备绑定未通过版本核对"));
        }
        #[cfg(test)]
        crate::develop_channel_workbench::run_fault(self.sidecar, "held_commit")
            .map_err(db_error)?;
        held.execute_batch("COMMIT").map_err(|error| {
            (
                "NATIVE_BINDING_COMMIT_UNCERTAIN",
                format!("本机设备绑定同步结果待核对，请刷新列表：{error}"),
            )
        })?;
        Ok(NativeBinding {
            hardware_revision: asset.hardware_revision,
            binding_revision,
            ..expected.clone()
        })
    }

    pub(crate) fn preserve_after_calibration(
        &self,
        asset: &ManagedInputAsset,
        previous_hardware_revision: u64,
    ) -> Result<PreserveBindingOutcome> {
        #[cfg(test)]
        crate::develop_channel_workbench::run_fault(self.sidecar, "binding_metadata")
            .map_err(db_error)?;
        let Some(mut conn) = self.open(Access::ExistingWrite)? else {
            return Ok(PreserveBindingOutcome::NoBinding);
        };
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let migrated = require_schema(&tx, true)?;
        let machine = self.machine()?;
        let prior = read_record(&tx, &machine, asset.hardware_id as i64)?;
        let Some(prior) = prior else {
            if migrated {
                tx.commit().map_err(db_error)?;
            }
            return Ok(PreserveBindingOutcome::NoBinding);
        };
        let (rate, channels) = native_geometry(asset)?;
        if (prior.hardware_revision != previous_hardware_revision
            && prior.hardware_revision != asset.hardware_revision)
            || Some(prior.host) != managed_host(asset).ok()
            || prior.hardware_signature != hardware_signature(asset)?
            || prior.sample_rate_hz != rate
            || prior.channel_count != channels
        {
            if migrated {
                tx.commit().map_err(db_error)?;
            }
            return Ok(PreserveBindingOutcome::Diverged(
                "受管输入描述或设备绑定版本已改变".into(),
            ));
        }
        if prior.hardware_revision == asset.hardware_revision {
            if migrated {
                tx.commit().map_err(db_error)?;
            }
            return Ok(PreserveBindingOutcome::Synced(prior));
        }
        let binding_revision = prior
            .binding_revision
            .checked_add(1)
            .filter(|revision| *revision <= i64::MAX as u64)
            .ok_or_else(|| stale("本机设备绑定版本超出范围"))?;
        let changed = tx
            .execute(
                "UPDATE main.native_input_binding
                 SET hardware_revision=?1, binding_revision=?2
                 WHERE machine_fingerprint=?3 AND hardware_id=?4 AND binding_revision=?5",
                params![
                    asset.hardware_revision as i64,
                    binding_revision as i64,
                    machine,
                    asset.hardware_id as i64,
                    prior.binding_revision as i64,
                ],
            )
            .map_err(db_error)?;
        if changed != 1 {
            return Err(stale("本机设备绑定未通过版本核对"));
        }
        tx.commit().map_err(|error| {
            (
                "NATIVE_BINDING_COMMIT_UNCERTAIN",
                format!("本机设备绑定同步结果待核对，请重新读取：{error}"),
            )
        })?;
        Ok(PreserveBindingOutcome::Synced(NativeBinding {
            hardware_revision: asset.hardware_revision,
            binding_revision,
            ..prior
        }))
    }

    pub(crate) fn bind(
        &self,
        configuration: &Connection,
        request: &BindNativeInput,
        catalog: &[InputDevice],
    ) -> Result<NativeBinding> {
        let asset = managed_asset(configuration, request.hardware_id)?;
        if asset.hardware_revision != request.expected_hardware_revision {
            return Err(stale("受管输入硬件版本已变化"));
        }
        if request.host != managed_host(&asset)? {
            return Err(invalid("请选择与受管输入驱动一致的系统设备"));
        }
        let device = exact_device(catalog, request.host, &request.device_id)?;
        let (sample_rate_hz, channel_count) = native_geometry(&asset)?;
        let sample_formats = matching_formats(device, sample_rate_hz, channel_count)?;
        let machine = self.machine()?;
        let hardware_signature = hardware_signature(&asset)?;
        if !endpoint_text(&device.name, MAX_DEVICE_NAME_BYTES) {
            return Err(invalid("输入设备描述无效"));
        }
        let mut conn = self
            .open(Access::Bind)?
            .ok_or_else(|| db_error("绑定数据库无法打开"))?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        require_schema(&tx, true)?;

        let prior = read_record(&tx, &machine, request.hardware_id)?;
        let prior_revision = prior.as_ref().map(|binding| binding.binding_revision);
        if prior_revision != request.expected_binding_revision {
            return Err(stale("本机设备绑定已变化，请重新读取当前版本"));
        }
        let binding_revision = prior_revision
            .unwrap_or(0)
            .checked_add(1)
            .filter(|revision| *revision <= i64::MAX as u64)
            .ok_or_else(|| stale("本机设备绑定版本超出范围"))?;
        let formats_json = serde_json::to_string(&sample_formats).map_err(db_error)?;
        let changed = tx.execute(
            "INSERT INTO main.native_input_binding
               (machine_fingerprint, hardware_id, hardware_revision, hardware_signature,
                binding_revision, cpal_host, cpal_device_id, cpal_device_name,
                sample_rate_hz, channel_count, sample_formats_json)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
             ON CONFLICT(machine_fingerprint,hardware_id) DO UPDATE SET
                hardware_revision=excluded.hardware_revision, hardware_signature=excluded.hardware_signature,
                binding_revision=excluded.binding_revision, cpal_host=excluded.cpal_host,
                cpal_device_id=excluded.cpal_device_id, cpal_device_name=excluded.cpal_device_name,
                sample_rate_hz=excluded.sample_rate_hz, channel_count=excluded.channel_count,
                sample_formats_json=excluded.sample_formats_json
             WHERE native_input_binding.binding_revision=?12",
            params![
                machine, request.hardware_id, asset.hardware_revision as i64, hardware_signature,
                binding_revision as i64, host_text(request.host), request.device_id, device.name,
                sample_rate_hz, channel_count, formats_json, prior_revision.map(|revision| revision as i64)
            ],
        ).map_err(db_error)?;
        if changed != 1 {
            return Err(stale("本机设备绑定未通过版本核对"));
        }
        tx.commit().map_err(|error| {
            (
                "NATIVE_BINDING_COMMIT_UNCERTAIN",
                format!("设备绑定提交结果待核对，请重新读取绑定：{error}"),
            )
        })?;

        Ok(NativeBinding {
            hardware_id: asset.hardware_id,
            hardware_revision: asset.hardware_revision,
            hardware_signature,
            binding_revision,
            host: request.host,
            device_id: request.device_id.clone(),
            device_name: device.name.clone(),
            sample_rate_hz,
            channel_count,
            sample_formats,
        })
    }

    fn open(&self, access: Access) -> Result<Option<Connection>> {
        if !self.sidecar.is_absolute() || self.sidecar.file_name().is_none() {
            return Err(invalid("设备绑定数据库需要绝对文件路径"));
        }
        match fs::symlink_metadata(self.sidecar) {
            Ok(known) if known.is_file() && !known.file_type().is_symlink() => {}
            Ok(_) => return Err(db_error("设备绑定数据库路径并非普通文件")),
            Err(error)
                if error.kind() == ErrorKind::NotFound && !matches!(access, Access::Bind) =>
            {
                return Ok(None);
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(db_error(error)),
        }
        let flags = match access {
            Access::Read => OpenFlags::SQLITE_OPEN_READ_ONLY,
            Access::Bind => OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
            Access::ExistingWrite => OpenFlags::SQLITE_OPEN_READ_WRITE,
        };
        let conn = Connection::open_with_flags(
            self.sidecar,
            flags | OpenFlags::SQLITE_OPEN_NOFOLLOW | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(db_error)?;
        conn.busy_timeout(BUSY_WINDOW).map_err(db_error)?;
        conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, 64 * 1024);
        if matches!(access, Access::Read) {
            require_schema(&conn, false)?;
        } else {
            conn.pragma_update(None, "synchronous", "FULL")
                .map_err(db_error)?;
        }
        Ok(Some(conn))
    }

    fn machine(&self) -> Result<String> {
        let machine = (self.fingerprint)().map_err(|error| ("NATIVE_BINDING_MACHINE", error))?;
        if !lowercase_hex(&machine, 40) {
            return Err(("NATIVE_BINDING_MACHINE", "无法核对本机设备绑定身份".into()));
        }
        Ok(machine)
    }
}

fn managed_asset(conn: &Connection, hardware_id: i64) -> Result<ManagedInputAsset> {
    require_hardware_id(hardware_id)?;
    read_by_hardware_id(conn, hardware_id)?.ok_or_else(|| stale("选择的 develop 受管输入已不存在"))
}

fn require_hardware_id(id: i64) -> Result<()> {
    if id <= 0 {
        return Err(invalid("设备绑定需要有效的受管输入 ID"));
    }
    Ok(())
}

fn managed_host(asset: &ManagedInputAsset) -> Result<HostKind> {
    match asset.descriptor.hostapi_name.as_str() {
        "Windows WASAPI" => Ok(HostKind::Wasapi),
        "ASIO" => Ok(HostKind::Asio),
        name if name.eq_ignore_ascii_case("dyblue") => Ok(HostKind::Dyblue),
        _ => Err(stale("该受管输入的驱动无法与 WASAPI 或 ASIO 对应")),
    }
}

fn require_current_asset(
    asset: &ManagedInputAsset,
    host: HostKind,
    binding: &NativeBinding,
) -> Result<()> {
    let (rate, channels) = native_geometry(asset)?;
    if asset.hardware_revision != binding.hardware_revision
        || host != binding.host
        || hardware_signature(asset)? != binding.hardware_signature
        || rate != binding.sample_rate_hz
        || channels != binding.channel_count
    {
        return Err(stale("输入设备配置或硬件版本已改变，请重新确认绑定"));
    }
    Ok(())
}

pub(crate) fn hardware_signature(asset: &ManagedInputAsset) -> Result<String> {
    let bytes = serde_json::to_vec(&(
        "develop-managed-input/v1",
        &asset.descriptor,
        &asset.stable_backend_uid,
    ))
    .map_err(db_error)?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn native_geometry(asset: &ManagedInputAsset) -> Result<(u32, u16)> {
    let rate = asset.descriptor.sample_rate_hz;
    if rate < 1.0 || rate > f64::from(u32::MAX) || rate.fract() != 0.0 {
        return Err(invalid("受管输入采样率无效"));
    }
    Ok((rate as u32, asset.descriptor.input_channels))
}

/// One probe supplies both the normalized inventory and duplicate detection.
pub(crate) fn enumerate_inputs(
    data: &Path,
    host: HostKind,
    requested: Option<&str>,
) -> Result<Vec<InputDevice>> {
    use jingchen_backend::{cpal_input, dyblue_protocol::*};
    if host != HostKind::Dyblue {
        return cpal_input::enumerate(host).map_err(|detail| ("DEVICE_ERROR", detail));
    }
    let endpoints = load_endpoints(data)
        .map_err(|e| ("STORAGE_ERROR", format!("无法读取网口设备配置：{e}")))?;
    let catalog = probe_endpoints_detailed(
        &endpoints.endpoints,
        std::time::Instant::now() + DYBLUE_OPEN_TIMEOUT,
    );
    if let Some(id) = requested {
        resolve_dyblue_endpoint(&catalog, id).map_err(|e| ("DEVICE_ERROR", e.to_string()))?;
    }
    Ok(catalog
        .unique
        .into_iter()
        .map(|(id, card)| InputDevice {
            host,
            id: format!("dyblue:{id}"),
            name: format!("{} ({})", card.model, card.endpoint),
            formats: vec![cpal_input::InputFormat {
                channels: card.channels,
                min_sample_rate: DYBLUE_SAMPLE_RATE_MIN,
                max_sample_rate: DYBLUE_SAMPLE_RATE_MAX,
                sample_format: "F32".into(),
            }],
        })
        .collect())
}

pub(crate) fn exact_device<'a>(
    catalog: &'a [InputDevice],
    host: HostKind,
    id: &str,
) -> Result<&'a InputDevice> {
    if !endpoint_text(id, MAX_DEVICE_ID_BYTES) {
        return Err(invalid("请指定有效的输入设备 ID"));
    }
    let mut matches = catalog
        .iter()
        .filter(|device| device.host == host && device.id == id);
    let device = matches
        .next()
        .ok_or_else(|| stale("当前系统设备列表中未找到所选输入设备"))?;
    if matches.next().is_some() {
        return Err(stale("当前系统设备列表返回重复的输入设备 ID"));
    }
    Ok(device)
}

pub(crate) fn matching_formats(
    device: &InputDevice,
    rate: u32,
    channels: u16,
) -> Result<Vec<String>> {
    let formats: BTreeSet<&str> = device
        .formats
        .iter()
        .filter(|format| {
            format.channels == channels
                && format.min_sample_rate <= rate
                && rate <= format.max_sample_rate
                && native_sample_format(&format.sample_format)
        })
        .map(|format| format.sample_format.as_str())
        .collect();
    if formats.is_empty() {
        return Err(stale("所选系统设备不支持当前采样率和物理通道数"));
    }
    Ok(formats.into_iter().map(str::to_owned).collect())
}

// Formats handled by the live CPAL input decoder. The live owner still
// chooses its own preferred format from this verified set.
fn native_sample_format(format: &str) -> bool {
    matches!(
        format,
        "F32" | "F64" | "I8" | "I16" | "I24" | "I32" | "U8" | "U16" | "U24" | "U32"
    )
}

fn read_record(db: &Connection, machine: &str, hardware_id: i64) -> Result<Option<NativeBinding>> {
    let row = db
        .query_row(
            "SELECT hardware_revision,hardware_signature,binding_revision,cpal_host,cpal_device_id,
            cpal_device_name,sample_rate_hz,channel_count,sample_formats_json
         FROM main.native_input_binding WHERE machine_fingerprint=?1 AND hardware_id=?2",
            params![machine, hardware_id],
            |row| {
                Ok((
                    row.get::<_, u64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, u64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, u32>(6)?,
                    row.get::<_, u16>(7)?,
                    row.get::<_, String>(8)?,
                ))
            },
        )
        .optional()
        .map_err(db_error)?;
    let Some((
        hardware_revision,
        hardware_signature,
        binding_revision,
        host,
        device_id,
        device_name,
        sample_rate_hz,
        channel_count,
        formats_json,
    )) = row
    else {
        return Ok(None);
    };
    let host = match host.as_str() {
        "WASAPI" => HostKind::Wasapi,
        "ASIO" => HostKind::Asio,
        "DYBLUE" => HostKind::Dyblue,
        _ => return Err(db_error("本机设备绑定记录的驱动类型无效")),
    };
    let sample_formats: Vec<String> = serde_json::from_str(&formats_json).map_err(db_error)?;
    if hardware_revision == 0
        || binding_revision == 0
        || !lowercase_hex(&hardware_signature, 64)
        || !endpoint_text(&device_id, MAX_DEVICE_ID_BYTES)
        || !endpoint_text(&device_name, MAX_DEVICE_NAME_BYTES)
        || sample_rate_hz == 0
        || channel_count == 0
        || sample_formats.is_empty()
        || !sample_formats
            .iter()
            .all(|format| native_sample_format(format))
        || sample_formats.windows(2).any(|pair| pair[0] >= pair[1])
    {
        return Err(db_error("本机设备绑定记录无效"));
    }
    Ok(Some(NativeBinding {
        hardware_id: hardware_id as u64,
        hardware_revision,
        hardware_signature,
        binding_revision,
        host,
        device_id,
        device_name,
        sample_rate_hz,
        channel_count,
        sample_formats,
    }))
}

fn require_schema(conn: &Connection, writable: bool) -> Result<bool> {
    let id: i64 = conn
        .pragma_query_value(None, "application_id", |row| row.get(0))
        .map_err(db_error)?;
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(db_error)?;
    let count: i64 = conn
        .query_row(
            "SELECT count(*) FROM main.sqlite_schema WHERE name NOT LIKE 'sqlite\\_%' ESCAPE '\\'",
            [],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    if id == APPLICATION_ID && matches!(version, 1 | SCHEMA_VERSION) && count == 1 {
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE name='native_input_binding' AND type='table')",
            [], |row| row.get(0),
        ).map_err(db_error)?;
        if exists {
            if !writable || version == SCHEMA_VERSION {
                return Ok(false);
            }
            conn.execute_batch("ALTER TABLE main.native_input_binding RENAME TO binding_v1;")
                .map_err(db_error)?;
            create_schema(conn)?;
            conn.execute_batch(
                "INSERT INTO main.native_input_binding
                SELECT machine_fingerprint,hardware_id,hardware_revision,hardware_signature,
                       binding_revision,cpal_host,cpal_device_id,cpal_device_name,
                       sample_rate_hz,channel_count,sample_formats_json FROM main.binding_v1;
                DROP TABLE main.binding_v1;",
            )
            .map_err(db_error)?;
            return Ok(true);
        }
    }
    if writable && id == 0 && version == 0 && count == 0 {
        create_schema(conn)?;
        return Ok(true);
    }
    Err((
        "NATIVE_BINDING_SCHEMA",
        "文件不是受支持的本机设备绑定数据库".into(),
    ))
}

fn create_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
            "CREATE TABLE main.native_input_binding (
                machine_fingerprint TEXT NOT NULL, hardware_id INTEGER NOT NULL CHECK(hardware_id>0),
                hardware_revision INTEGER NOT NULL CHECK(hardware_revision>0), hardware_signature TEXT NOT NULL,
                binding_revision INTEGER NOT NULL CHECK(binding_revision>0),
                cpal_host TEXT NOT NULL CHECK(cpal_host IN ('WASAPI','ASIO','DYBLUE')),
                cpal_device_id TEXT NOT NULL, cpal_device_name TEXT NOT NULL,
                sample_rate_hz INTEGER NOT NULL CHECK(sample_rate_hz>0),
                channel_count INTEGER NOT NULL CHECK(channel_count>0), sample_formats_json TEXT NOT NULL,
                PRIMARY KEY(machine_fingerprint, hardware_id)
            ) STRICT, WITHOUT ROWID;"
        ).map_err(db_error)?;
    conn.pragma_update(None, "application_id", APPLICATION_ID)
        .map_err(db_error)?;
    conn.pragma_update(None, "user_version", SCHEMA_VERSION)
        .map_err(db_error)
}

fn host_text(host: HostKind) -> &'static str {
    match host {
        HostKind::Wasapi => "WASAPI",
        HostKind::Asio => "ASIO",
        HostKind::Dyblue => "DYBLUE",
    }
}

fn endpoint_text(value: &str, limit: usize) -> bool {
    !value.trim().is_empty() && value.len() <= limit && !value.chars().any(char::is_control)
}

fn lowercase_hex(value: &str, count: usize) -> bool {
    value.len() == count
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn decimal<S: Serializer>(value: &u64, serializer: S) -> std::result::Result<S::Ok, S::Error> {
    serializer.serialize_str(&value.to_string())
}

fn invalid(message: &str) -> BindingError {
    ("NATIVE_BINDING_ARGUMENT", message.into())
}

fn stale(message: &str) -> BindingError {
    ("NATIVE_BINDING_STALE", message.into())
}

fn db_error(error: impl std::fmt::Display) -> BindingError {
    (
        "NATIVE_BINDING_DATABASE",
        format!("无法访问本机设备绑定：{error}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use jingchen_backend::cpal_input::InputFormat;

    const HARDWARE: i64 = 9_007_199_254_740_993;
    const HARDWARE_REVISION: u64 = 9_007_199_254_740_995;

    fn machine_a() -> std::result::Result<String, String> {
        Ok("a".repeat(40))
    }
    fn machine_b() -> std::result::Result<String, String> {
        Ok("b".repeat(40))
    }

    fn install_managed_schema() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE managed_audio_input_table(
                hardware_id INTEGER PRIMARY KEY AUTOINCREMENT,alias TEXT NOT NULL UNIQUE,
                hardware_revision INTEGER NOT NULL CHECK(hardware_revision >= 1),stable_backend_uid TEXT UNIQUE,
                descriptor_device_name TEXT NOT NULL,descriptor_hostapi_name TEXT NOT NULL,
                descriptor_sample_rate_hz REAL NOT NULL CHECK(descriptor_sample_rate_hz > 0),
                descriptor_input_channels INTEGER NOT NULL CHECK(descriptor_input_channels BETWEEN 1 AND 508),
                calibration_revision INTEGER NOT NULL CHECK(calibration_revision >= 0),calibration_json TEXT NOT NULL,
                created_time TEXT NOT NULL,updated_time TEXT NOT NULL
             );"
        ).unwrap();
        conn.execute(
            "INSERT INTO managed_audio_input_table
             VALUES (?1,'阵列',?2,'旧 PortAudio ID','相同显示名称','Windows WASAPI',
                48000,2,0,?3,'2026-01-01 00:00:00','2026-01-01 00:00:00')",
            params![HARDWARE, HARDWARE_REVISION as i64, concat!(
                r#"{"version":1,"channels":[{"channel_index":0,"trusted":false,"#,
                r#""channel_calibration_revision":0,"correction_db":null},{"channel_index":1,"trusted":false,"#,
                r#""channel_calibration_revision":0,"correction_db":null}]}"#,
            )],
        ).unwrap();
        conn
    }

    fn endpoint(host: HostKind, id: &str, format: &str) -> InputDevice {
        InputDevice {
            host,
            id: id.into(),
            name: "相同显示名称".into(),
            formats: vec![InputFormat {
                channels: 2,
                min_sample_rate: 44_100,
                max_sample_rate: 48_000,
                sample_format: format.into(),
            }],
        }
    }

    #[cfg(feature = "production-audio")]
    #[test]
    fn measured_calibration_holds_the_exact_binding_until_configuration_commit() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("develop_cpal_bindings.db");
        let store = NativeBindingStore {
            sidecar: &path,
            fingerprint: machine_a,
        };
        let config = install_managed_schema();
        let mut request = BindNativeInput {
            hardware_id: HARDWARE,
            expected_hardware_revision: HARDWARE_REVISION,
            expected_binding_revision: None,
            host: HostKind::Wasapi,
            device_id: "endpoint-a".into(),
        };
        let device = endpoint(HostKind::Wasapi, "endpoint-a", "I16");
        let catalog = std::slice::from_ref(&device);
        let original = store.bind(&config, &request, catalog).unwrap();
        request.expected_binding_revision = Some(original.binding_revision);
        let hold = store.hold_current(&config, HARDWARE, &original).unwrap();
        assert!(!hold.0.is_autocommit());
        assert_eq!(
            store.bind(&config, &request, catalog).unwrap_err().0,
            "NATIVE_BINDING_DATABASE"
        );
        drop(hold);
        let updated = store.bind(&config, &request, catalog).unwrap();
        assert_eq!(updated.binding_revision, original.binding_revision + 1);
        assert_eq!(
            store
                .hold_current(&config, HARDWARE, &original)
                .err()
                .unwrap()
                .0,
            "NATIVE_BINDING_STALE",
        );
        let different_endpoint = NativeBinding {
            device_id: "endpoint-b".into(),
            ..updated.clone()
        };
        assert_eq!(
            store
                .hold_current(&config, HARDWARE, &different_endpoint)
                .err()
                .unwrap()
                .0,
            "NATIVE_BINDING_STALE",
        );
        assert!(store.hold_current(&config, HARDWARE, &updated).is_ok());
    }

    #[test]
    fn exact_host_id_and_geometry_are_required_for_explicit_native_binding() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("develop_cpal_bindings.db");
        let store = NativeBindingStore {
            sidecar: &path,
            fingerprint: machine_a,
        };
        let config = install_managed_schema();
        config.pragma_update(None, "query_only", true).unwrap();
        let mut request = BindNativeInput {
            hardware_id: HARDWARE,
            expected_hardware_revision: HARDWARE_REVISION,
            expected_binding_revision: None,
            host: HostKind::Wasapi,
            device_id: "endpoint-a".into(),
        };
        let selected = endpoint(HostKind::Wasapi, "endpoint-a", "F32");
        let same_name = endpoint(HostKind::Wasapi, "endpoint-b", "I16");
        let wrong_host = endpoint(HostKind::Asio, "endpoint-a", "F32");
        request.host = HostKind::Asio;
        assert_eq!(
            store
                .bind(&config, &request, std::slice::from_ref(&wrong_host))
                .unwrap_err()
                .0,
            "NATIVE_BINDING_ARGUMENT"
        );
        request.host = HostKind::Wasapi;
        assert!(store.current(&config, HARDWARE).unwrap().is_none());
        assert!(!path.exists());
        assert_eq!(
            store
                .bind(&config, &request, &[wrong_host.clone(), same_name.clone()])
                .unwrap_err()
                .0,
            "NATIVE_BINDING_STALE"
        );
        assert!(!path.exists());
        let mut unsupported = selected.clone();
        unsupported.formats[0].channels = 1;
        assert_eq!(
            store.bind(&config, &request, &[unsupported]).unwrap_err().0,
            "NATIVE_BINDING_STALE"
        );
        assert_eq!(
            store
                .bind(&config, &request, &[selected.clone(), selected.clone()])
                .unwrap_err()
                .0,
            "NATIVE_BINDING_STALE"
        );
        let bound = store
            .bind(
                &config,
                &request,
                &[wrong_host, same_name, selected.clone()],
            )
            .unwrap();
        assert_eq!(bound.device_id, "endpoint-a");
        assert_eq!(bound.sample_formats, ["F32"]);
        assert_eq!(bound.sample_rate_hz, 48_000);
        assert_eq!(bound.channel_count, 2);
        let serialized = serde_json::to_value(&bound).unwrap();
        assert_eq!(serialized["hardware_id"], HARDWARE.to_string());
        assert_eq!(
            serialized["hardware_revision"],
            HARDWARE_REVISION.to_string()
        );
        assert_eq!(serialized["binding_revision"], "1");

        let loaded = store.current(&config, HARDWARE).unwrap().unwrap();
        loaded.verify_endpoint(&[selected]).unwrap();
        assert_eq!(
            loaded
                .verify_endpoint(&[endpoint(HostKind::Wasapi, "endpoint-a", "I16")])
                .unwrap_err()
                .0,
            "NATIVE_BINDING_STALE"
        );
        request.device_id = "相同显示名称".into();
        assert!(store
            .bind(
                &config,
                &request,
                &[endpoint(HostKind::Wasapi, "endpoint-a", "F32")]
            )
            .is_err());
        assert_eq!(store.binding_revision(HARDWARE).unwrap(), Some(1));
        let sidecar = Connection::open(&path).unwrap();
        sidecar
            .execute("UPDATE native_input_binding SET cpal_host='ASIO'", [])
            .unwrap();
        assert_eq!(
            store.current(&config, HARDWARE).unwrap_err().0,
            "NATIVE_BINDING_STALE"
        );

        config.pragma_update(None, "query_only", false).unwrap();
        config
            .execute(
                "UPDATE managed_audio_input_table SET descriptor_hostapi_name='MME'",
                [],
            )
            .unwrap();
        assert!(store
            .current(&config, HARDWARE)
            .unwrap_err()
            .1
            .contains("WASAPI 或 ASIO"));
    }

    #[test]
    fn revisions_and_managed_signature_survive_refresh_with_machine_isolation() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("develop_cpal_bindings.db");
        let store = NativeBindingStore {
            sidecar: &path,
            fingerprint: machine_a,
        };
        let other = NativeBindingStore {
            sidecar: &path,
            fingerprint: machine_b,
        };
        let config = install_managed_schema();
        let mut request = BindNativeInput {
            hardware_id: HARDWARE,
            expected_hardware_revision: HARDWARE_REVISION,
            expected_binding_revision: None,
            host: HostKind::Wasapi,
            device_id: "endpoint-a".into(),
        };
        let catalog = [endpoint(HostKind::Wasapi, "endpoint-a", "I16")];
        let first = store.bind(&config, &request, &catalog).unwrap();
        assert!(other.current(&config, HARDWARE).unwrap().is_none());
        assert_eq!(
            other
                .bind(&config, &request, &catalog)
                .unwrap()
                .binding_revision,
            1
        );
        assert_eq!(
            store.bind(&config, &request, &catalog).unwrap_err().0,
            "NATIVE_BINDING_STALE"
        );
        request.expected_binding_revision = Some(first.binding_revision);
        let refreshed = store.bind(&config, &request, &catalog).unwrap();
        assert_eq!(refreshed.binding_revision, 2);
        assert_eq!(first.hardware_signature, refreshed.hardware_signature);

        // Even an out-of-band edit that forgot to increment the old
        // hardware revision must invalidate the previously calibrated map.
        config
            .execute(
                "UPDATE managed_audio_input_table SET descriptor_device_name='已更换端点'",
                [],
            )
            .unwrap();
        assert_eq!(
            store.current(&config, HARDWARE).unwrap_err().0,
            "NATIVE_BINDING_STALE"
        );
        assert_eq!(store.binding_revision(HARDWARE).unwrap(), Some(2));
        config
            .execute(
                "UPDATE managed_audio_input_table SET hardware_revision=hardware_revision+1",
                [],
            )
            .unwrap();
        assert_eq!(
            store.bind(&config, &request, &catalog).unwrap_err().0,
            "NATIVE_BINDING_STALE"
        );
        request.expected_hardware_revision += 1;
        request.expected_binding_revision = Some(2);
        let new = store.bind(&config, &request, &catalog).unwrap();
        assert_eq!(new.binding_revision, 3);
        assert_ne!(first.hardware_signature, new.hardware_signature);
        assert_eq!(other.binding_revision(HARDWARE).unwrap(), Some(1));
    }

    // Hard-code the v1 CHECK constraint and version: neither can be derived
    // from the implementation's latest schema in a migration test.
    fn v1_sidecar(path: &Path) -> Connection {
        let db = Connection::open(path).unwrap();
        db.execute_batch("PRAGMA application_id=0x4A434249; PRAGMA user_version=1;
            CREATE TABLE native_input_binding (
                machine_fingerprint TEXT NOT NULL, hardware_id INTEGER NOT NULL CHECK(hardware_id>0),
                hardware_revision INTEGER NOT NULL CHECK(hardware_revision>0), hardware_signature TEXT NOT NULL,
                binding_revision INTEGER NOT NULL CHECK(binding_revision>0),
                cpal_host TEXT NOT NULL CHECK(cpal_host IN ('WASAPI','ASIO')),
                cpal_device_id TEXT NOT NULL, cpal_device_name TEXT NOT NULL,
                sample_rate_hz INTEGER NOT NULL CHECK(sample_rate_hz>0),
                channel_count INTEGER NOT NULL CHECK(channel_count>0), sample_formats_json TEXT NOT NULL,
                PRIMARY KEY(machine_fingerprint,hardware_id)
            ) STRICT, WITHOUT ROWID;").unwrap();
        db
    }

    #[test]
    fn dyblue_v1_reads_do_not_migrate_but_early_calibration_exits_do() {
        for diverged in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("bindings.db");
            let db = v1_sidecar(&path);
            let store = NativeBindingStore {
                sidecar: &path,
                fingerprint: machine_a,
            };
            let config = install_managed_schema();
            let asset = managed_asset(&config, HARDWARE).unwrap();
            for (machine, host) in [("a", "WASAPI"), ("b", "ASIO")] {
                db.execute("INSERT INTO native_input_binding VALUES (?1,?2,1,?3,4,?4,'endpoint','card',48000,1,'[\"I16\"]')",
                    params![machine.repeat(40), if diverged { HARDWARE } else { HARDWARE + 1 }, "e".repeat(64), host]).unwrap();
            }
            let version = || {
                db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                    .unwrap()
            };
            assert_eq!(
                store.binding_revision(HARDWARE).unwrap(),
                diverged.then_some(4)
            );
            assert_eq!(version(), 1);
            store
                .preserve_after_calibration(&asset, asset.hardware_revision - 1)
                .unwrap();
            assert_eq!(version(), 2);
            assert_eq!(db.query_row("SELECT group_concat(cpal_host || ':' || binding_revision, ',') FROM native_input_binding", [], |r| r.get::<_, String>(0)).unwrap(), "WASAPI:4,ASIO:4");
        }
    }

    #[cfg(feature = "production-audio")]
    #[test]
    fn dyblue_v1_current_then_measured_hold_migrates_only_on_commit() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bindings.db");
        let db = v1_sidecar(&path);
        let store = NativeBindingStore {
            sidecar: &path,
            fingerprint: machine_a,
        };
        let config = install_managed_schema();
        let asset = managed_asset(&config, HARDWARE).unwrap();
        db.execute("INSERT INTO native_input_binding VALUES (?1,?2,?3,?4,4,'WASAPI','endpoint','card',48000,2,'[\"I16\"]')",
            params![machine_a().unwrap(), HARDWARE, asset.hardware_revision, hardware_signature(&asset).unwrap()]).unwrap();
        let version = || {
            db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
                .unwrap()
        };
        let binding = store.current(&config, HARDWARE).unwrap().unwrap();
        assert_eq!(version(), 1);
        let hold = store.hold_current(&config, HARDWARE, &binding).unwrap();
        assert_eq!(version(), 1);
        drop(hold);
        assert_eq!(version(), 1);
        let hold = store.hold_current(&config, HARDWARE, &binding).unwrap();
        config
            .execute(
                "UPDATE managed_audio_input_table SET hardware_revision=hardware_revision+1",
                [],
            )
            .unwrap();
        let updated = managed_asset(&config, HARDWARE).unwrap();
        let saved = store
            .commit_held_for_calibration(hold, &updated, &binding)
            .unwrap();
        assert_eq!(version(), 2);
        assert_eq!(store.current(&config, HARDWARE).unwrap(), Some(saved));
    }

    #[test]
    fn dyblue_v1_bind_migrates_to_store_network_protocol() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bindings.db");
        let db = v1_sidecar(&path);
        let store = NativeBindingStore {
            sidecar: &path,
            fingerprint: machine_a,
        };
        let config = install_managed_schema();
        config
            .execute(
                "UPDATE managed_audio_input_table SET descriptor_hostapi_name='Dyblue'",
                [],
            )
            .unwrap();
        let request = BindNativeInput {
            hardware_id: HARDWARE,
            expected_hardware_revision: HARDWARE_REVISION,
            expected_binding_revision: None,
            host: HostKind::Dyblue,
            device_id: "dyblue:card".into(),
        };
        let binding = store
            .bind(
                &config,
                &request,
                &[endpoint(HostKind::Dyblue, "dyblue:card", "F32")],
            )
            .unwrap();
        assert_eq!(store.current(&config, HARDWARE).unwrap(), Some(binding));
        assert_eq!(
            db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            db.query_row("SELECT cpal_host FROM native_input_binding", [], |r| r
                .get::<_, String>(
                0
            ))
            .unwrap(),
            "DYBLUE"
        );
    }

    #[test]
    fn dyblue_preserve_rejects_non_file_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let store = NativeBindingStore {
            sidecar: temp.path(),
            fingerprint: machine_a,
        };
        let asset = managed_asset(&install_managed_schema(), HARDWARE).unwrap();
        assert_eq!(
            store.preserve_after_calibration(&asset, 1).unwrap_err().0,
            "NATIVE_BINDING_DATABASE"
        );
    }

    #[test]
    fn calibration_revision_advance_preserves_matching_native_binding() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("develop_cpal_bindings.db");
        let store = NativeBindingStore {
            sidecar: &path,
            fingerprint: machine_a,
        };
        let config = install_managed_schema();
        let request = BindNativeInput {
            hardware_id: HARDWARE,
            expected_hardware_revision: HARDWARE_REVISION,
            expected_binding_revision: None,
            host: HostKind::Wasapi,
            device_id: "endpoint-a".into(),
        };
        let catalog = [endpoint(HostKind::Wasapi, "endpoint-a", "I16")];
        let original = store.bind(&config, &request, &catalog).unwrap();

        config
            .execute(
                "UPDATE managed_audio_input_table SET hardware_revision = hardware_revision + 1",
                [],
            )
            .unwrap();
        let updated_asset = crate::develop_managed_inputs::read_by_hardware_id(&config, HARDWARE)
            .unwrap()
            .unwrap();
        let PreserveBindingOutcome::Synced(preserved) = store
            .preserve_after_calibration(&updated_asset, HARDWARE_REVISION)
            .unwrap()
        else {
            panic!("calibration revision bump should preserve existing native binding")
        };
        assert_eq!(preserved.hardware_revision, HARDWARE_REVISION + 1);
        assert_eq!(preserved.binding_revision, original.binding_revision + 1);
        assert_eq!(
            store.current(&config, HARDWARE).unwrap().unwrap(),
            preserved
        );

        #[cfg(feature = "production-audio")]
        {
            let hold = store.hold_current(&config, HARDWARE, &preserved).unwrap();
            config
                .execute(
                    "UPDATE managed_audio_input_table SET hardware_revision = hardware_revision + 1",
                    [],
                )
                .unwrap();
            let next_asset = crate::develop_managed_inputs::read_by_hardware_id(&config, HARDWARE)
                .unwrap()
                .unwrap();
            let committed = store
                .commit_held_for_calibration(hold, &next_asset, &preserved)
                .unwrap();
            assert_eq!(committed.hardware_revision, HARDWARE_REVISION + 2);
            assert_eq!(committed.binding_revision, preserved.binding_revision + 1);
            assert_eq!(
                store.current(&config, HARDWARE).unwrap().unwrap(),
                committed
            );
        }

        // An unexpected descriptor change must still fail validation.
        config
            .execute(
                "UPDATE managed_audio_input_table SET descriptor_device_name='更换声卡', hardware_revision=hardware_revision+1",
                [],
            )
            .unwrap();
        let mismatched = crate::develop_managed_inputs::read_by_hardware_id(&config, HARDWARE)
            .unwrap()
            .unwrap();
        assert!(matches!(
            store
                .preserve_after_calibration(&mismatched, HARDWARE_REVISION + 2)
                .unwrap(),
            PreserveBindingOutcome::Diverged(_)
        ));
        assert_eq!(
            store.current(&config, HARDWARE).unwrap_err().0,
            "NATIVE_BINDING_STALE"
        );
    }
}
