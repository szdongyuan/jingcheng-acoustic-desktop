//! Managed input-device records compatible with the legacy SQLite schema.
//! Actual device discovery/format checks are performed by the CPAL caller.

use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::{json, Map, Value};

type Error = (&'static str, String);
type Result<T> = std::result::Result<T, Error>;
const MAX_CALIBRATION_BYTES: i64 = 2 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct InputIdentity {
    pub name: String,
    /// Legacy database strings: "Windows WASAPI" or "ASIO".
    pub hostapi: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub device_id: String,
    /// A conservative machine-change guard, not an authentication credential.
    pub machine_fingerprint: String,
}

// Kept separate from the legacy table so older versions can still open the DB.
// Triggers also protect against old clients that leave foreign_keys disabled.
const IDENTITY_TABLES: &str = r#"
    CREATE TABLE IF NOT EXISTS input_hardware_cpal_identity (
      hardware_id INTEGER PRIMARY KEY REFERENCES input_hardware_table(hardware_id) ON DELETE CASCADE,
      device_id TEXT NOT NULL, machine_fingerprint TEXT NOT NULL,
      device_name TEXT NOT NULL, hostapi TEXT NOT NULL, samplerate REAL NOT NULL,
      channel_count INTEGER NOT NULL, created_time TEXT NOT NULL, version INTEGER NOT NULL CHECK(version=1),
      valid INTEGER NOT NULL DEFAULT 1 CHECK(valid IN (0,1))
    );
    -- No FK: deleted/reused IDs must not reuse a previous confirmation.
    CREATE TABLE IF NOT EXISTS input_hardware_binding_revision (
      hardware_id INTEGER PRIMARY KEY, revision TEXT NOT NULL
    );
"#;

const GUARD_COUNT: &str = "SELECT count(*) FROM sqlite_master WHERE type='trigger' AND tbl_name='input_hardware_table' AND name IN ('input_hardware_cpal_identity_after_insert','input_hardware_cpal_identity_after_update_v2','input_hardware_cpal_identity_after_delete','input_hardware_binding_revision_insert','input_hardware_binding_revision_update','input_hardware_binding_revision_delete')";

const IDENTITY_TRIGGERS: &str = r#"
    CREATE TRIGGER IF NOT EXISTS input_hardware_cpal_identity_after_delete
    AFTER DELETE ON input_hardware_table BEGIN
      DELETE FROM input_hardware_cpal_identity WHERE hardware_id=OLD.hardware_id;
    END;
    CREATE TRIGGER IF NOT EXISTS input_hardware_cpal_identity_after_update_v2
    AFTER UPDATE OF hardware_id,device_name,hostapi,samplerate,channel_count,created_time ON input_hardware_table
    WHEN OLD.hardware_id IS NOT NEW.hardware_id OR OLD.device_name IS NOT NEW.device_name OR OLD.hostapi IS NOT NEW.hostapi
      OR OLD.samplerate IS NOT NEW.samplerate OR OLD.channel_count IS NOT NEW.channel_count
      OR OLD.created_time IS NOT NEW.created_time BEGIN
      UPDATE input_hardware_cpal_identity SET valid=0 WHERE hardware_id IN (OLD.hardware_id,NEW.hardware_id);
    END;
    CREATE TRIGGER IF NOT EXISTS input_hardware_cpal_identity_after_insert
    AFTER INSERT ON input_hardware_table BEGIN
      UPDATE input_hardware_cpal_identity SET valid=0 WHERE hardware_id=NEW.hardware_id;
    END;
    CREATE TRIGGER IF NOT EXISTS input_hardware_binding_revision_insert
    AFTER INSERT ON input_hardware_table BEGIN
      INSERT INTO input_hardware_binding_revision(hardware_id,revision) VALUES (NEW.hardware_id,lower(hex(randomblob(16))))
      ON CONFLICT(hardware_id) DO UPDATE SET revision=excluded.revision;
    END;
    CREATE TRIGGER IF NOT EXISTS input_hardware_binding_revision_update
    AFTER UPDATE ON input_hardware_table BEGIN
      INSERT INTO input_hardware_binding_revision(hardware_id,revision) VALUES (OLD.hardware_id,lower(hex(randomblob(16))))
      ON CONFLICT(hardware_id) DO UPDATE SET revision=excluded.revision;
      INSERT INTO input_hardware_binding_revision(hardware_id,revision) VALUES (NEW.hardware_id,lower(hex(randomblob(16))))
      ON CONFLICT(hardware_id) DO UPDATE SET revision=excluded.revision;
    END;
    CREATE TRIGGER IF NOT EXISTS input_hardware_binding_revision_delete
    AFTER DELETE ON input_hardware_table BEGIN
      INSERT INTO input_hardware_binding_revision(hardware_id,revision) VALUES (OLD.hardware_id,lower(hex(randomblob(16))))
      ON CONFLICT(hardware_id) DO UPDATE SET revision=excluded.revision;
    END;
"#;

fn database_error(error: impl std::fmt::Display) -> Error {
    ("DATABASE_ERROR", format!("输入硬件操作失败：{error}"))
}

/// A permissive legacy SQLite row can contain a value of the wrong type.
/// Keep these conversion failures separate from query preparation and I/O.
pub(crate) fn invalid_row_value(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::InvalidColumnType(..)
            | rusqlite::Error::IntegralValueOutOfRange(..)
            | rusqlite::Error::FromSqlConversionFailure(..)
    )
}

/// Call inside the caller's IMMEDIATE transaction. Checking every guard before
/// recreating any of them prevents an older client from silently changing or
/// replacing a bound row while one trigger was missing.
fn ensure_identity_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(IDENTITY_TABLES).map_err(database_error)?;
    let guards: i64 = conn.query_row(GUARD_COUNT,[],|row|row.get(0)).map_err(database_error)?;
    if guards != 6 {
        conn.execute("UPDATE input_hardware_cpal_identity SET valid=0",[]).map_err(database_error)?;
        conn.execute("UPDATE input_hardware_binding_revision SET revision=lower(hex(randomblob(16)))",[]).map_err(database_error)?;
    }
    conn.execute_batch(IDENTITY_TRIGGERS).map_err(database_error)?;
    Ok(())
}

fn normalized_alias(alias: &str) -> Result<&str> {
    let alias = alias.trim();
    if alias.is_empty() { return Err(("INVALID_ARGUMENT", "设备别名不能为空".into())); }
    Ok(alias)
}

fn validate_identity(device: &InputIdentity) -> Result<()> {
    if device.name.trim().is_empty() || !matches!(device.hostapi.as_str(), "Windows WASAPI" | "ASIO")
        || device.sample_rate == 0 || device.channels == 0 || device.device_id.trim().is_empty()
        || device.device_id.len() > 4096 || device.machine_fingerprint.is_empty() {
        return Err(("INVALID_ARGUMENT", "输入设备参数无效".into()));
    }
    Ok(())
}

fn parse_calibration(raw: &str) -> Result<Value> {
    let calibration: Value = serde_json::from_str(raw)
        .map_err(|_| ("INVALID_CALIBRATION", "设备校准数据损坏，请先检查原始数据".into()))?;
    if !calibration.is_object() { return Err(("INVALID_CALIBRATION", "设备校准数据格式无效".into())); }
    Ok(calibration)
}

/// SQLite returns NULL instead of allocating a huge untrusted text value.
fn read_calibration(conn: &Connection, hardware_id: i64) -> Result<String> {
    let raw: Option<Option<String>> = conn.query_row(
        "SELECT CASE WHEN length(CAST(mic_cal AS BLOB)) <= ?1 THEN mic_cal ELSE NULL END FROM input_hardware_table WHERE hardware_id=?2",
        params![MAX_CALIBRATION_BYTES, hardware_id], |row| row.get(0),
    ).optional().map_err(database_error)?;
    match raw {
        None => Err(("NOT_FOUND", "输入设备不存在".into())),
        Some(None) => Err(("INVALID_CALIBRATION", "设备校准数据为空或超过大小限制".into())),
        Some(Some(raw)) => Ok(raw),
    }
}

fn calibration_error(calibration: &Value, channels: u16) -> Option<String> {
    let mut used = std::collections::HashSet::new();
    for index in 0..usize::from(channels) {
        let key = format!("In{}", index + 1);
        let Some(entry) = calibration.get(&key).and_then(Value::as_object) else {
            return Some(format!("设备校准数据缺少通道 {key}"));
        };
        let Some(binding) = entry.get("binding_index").and_then(Value::as_u64) else {
            return Some(format!("通道 {key} 缺少有效物理索引"));
        };
        if binding >= u64::from(channels) || !used.insert(binding) {
            return Some(format!("通道 {key} 的物理索引重复或越界"));
        }
        let valid_enabled = match entry.get("is_selected") {
            Some(Value::Bool(_)) => true,
            Some(Value::Number(number)) => matches!(number.as_i64(), Some(0 | 1)),
            _ => false,
        };
        if !valid_enabled { return Some(format!("通道 {key} 的启用状态无效")); }
        let sensitivity = match entry.get("deviation_value") {
            Some(Value::String(value)) => value.clone(),
            Some(Value::Number(value)) => value.to_string(),
            _ => return Some(format!("通道 {key} 缺少校准值")),
        };
        if calibration_value(&sensitivity).is_err() { return Some(format!("通道 {key} 的校准值无效")); }
    }
    None
}

#[derive(Debug)]
pub struct LegacyDevice {
    pub name: String,
    pub hostapi: String,
    pub sample_rate: u32,
    pub channels: u16,
}

pub fn legacy_device(conn: &Connection, hardware_id: i64) -> Result<LegacyDevice> {
    if hardware_id <= 0 { return Err(("INVALID_ARGUMENT", "输入硬件 ID 无效".into())); }
    let row: Option<(String, String, f64, i64)> = conn.query_row(
        "SELECT device_name,hostapi,samplerate,channel_count FROM input_hardware_table WHERE hardware_id=?1",[hardware_id],
        |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)),
    ).optional().map_err(database_error)?;
    let (name, hostapi, rate, channels) = row.ok_or(("NOT_FOUND", "输入设备不存在".into()))?;
    if !rate.is_finite() || rate < 1.0 || rate > u32::MAX as f64 || rate.fract() != 0.0 || !(1..=u16::MAX as i64).contains(&channels) {
        return Err(("INVALID_ARGUMENT", "已保存设备的采样率或通道数无效".into()));
    }
    Ok(LegacyDevice { name, hostapi, sample_rate:rate as u32, channels:channels as u16 })
}

pub fn add(conn: &mut Connection, alias: &str, device: &InputIdentity) -> Result<Value> {
    let alias = normalized_alias(alias)?;
    validate_identity(device)?;
    let mut calibration = Map::new();
    for channel in 0..usize::from(device.channels) {
        calibration.insert(format!("In{}", channel + 1), json!({
            "deviation_value":"0", "binding_index":channel, "is_selected":1
        }));
    }
    let mic_cal = Value::Object(calibration);
    let encoded_calibration = mic_cal.to_string();
    if encoded_calibration.len() > MAX_CALIBRATION_BYTES as usize {
        return Err(("INVALID_CALIBRATION", "设备校准数据超过大小限制".into()));
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(database_error)?;
    ensure_identity_schema(&tx)?;
    let alias_exists: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM input_hardware_table WHERE alias=?1)", [alias], |r| r.get(0)).map_err(database_error)?;
    if alias_exists { return Err(("DUPLICATE_ALIAS", format!("设备别名“{alias}”已存在"))); }
    let device_exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM input_hardware_table WHERE device_name=?1 AND hostapi=?2 AND samplerate=?3 AND channel_count=?4)",
        params![device.name, device.hostapi, device.sample_rate, device.channels], |r| r.get(0)
    ).map_err(database_error)?;
    if device_exists { return Err(("DUPLICATE_DEVICE", "该输入设备已经添加到硬件管理".into())); }
    tx.execute("INSERT INTO input_hardware_table(alias,device_name,hostapi,samplerate,channel_count,mic_cal,created_time,updated_time) VALUES (?1,?2,?3,?4,?5,?6,datetime('now','+8 hours'),datetime('now','+8 hours'))",
        params![alias,device.name,device.hostapi,device.sample_rate,device.channels,encoded_calibration]).map_err(database_error)?;
    let hardware_id = tx.last_insert_rowid();
    tx.execute("INSERT INTO input_hardware_cpal_identity(hardware_id,device_id,machine_fingerprint,device_name,hostapi,samplerate,channel_count,created_time,version) SELECT hardware_id,?1,?2,device_name,hostapi,samplerate,channel_count,created_time,1 FROM input_hardware_table WHERE hardware_id=?3",
        params![device.device_id,device.machine_fingerprint,hardware_id]).map_err(database_error)?;
    tx.commit().map_err(database_error)?;
    Ok(json!({"hardware_id":hardware_id,"alias":alias,"name":device.name,"hostapi":device.hostapi,
        "samplerate":device.sample_rate,"channel_count":device.channels,"mic_cal":mic_cal}))
}

/// Explicitly bind an existing row without changing the hardware ID or its
/// calibration. The caller must confirm that the calibration belongs to the
/// selected physical device and verify its currently supported input format.
pub fn bind(conn: &mut Connection, hardware_id: i64, device: &InputIdentity, confirmed_calibration: bool, revision: &str) -> Result<Value> {
    validate_identity(device)?;
    if !confirmed_calibration {
        return Err(("CALIBRATION_CONFIRMATION_REQUIRED", "请先确认现有通道校准适用于所选设备".into()));
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(database_error)?;
    ensure_identity_schema(&tx)?;
    let stored_revision: Option<String> = tx.query_row("SELECT revision FROM input_hardware_binding_revision WHERE hardware_id=?1",
        [hardware_id], |row| row.get(0)).optional().map_err(database_error)?;
    if revision.is_empty() || stored_revision.as_deref() != Some(revision) {
        return Err(("STALE_BINDING_CONFIRMATION", "设备或校准已变化，请重新检查并确认".into()));
    }
    let existing = legacy_device(&tx, hardware_id)?;
    if existing.name != device.name || existing.hostapi != device.hostapi
        || existing.sample_rate != device.sample_rate || existing.channels != device.channels {
        return Err(("HARDWARE_MISMATCH", "所选设备与已保存名称、驱动或输入格式不一致".into()));
    }
    let raw = read_calibration(&tx, hardware_id)?;
    let calibration = parse_calibration(&raw)?;
    if let Some(reason) = calibration_error(&calibration, existing.channels) {
        return Err(("INVALID_CALIBRATION", reason));
    }
    tx.execute("INSERT INTO input_hardware_cpal_identity(hardware_id,device_id,machine_fingerprint,device_name,hostapi,samplerate,channel_count,created_time,version,valid) SELECT hardware_id,?1,?2,device_name,hostapi,samplerate,channel_count,created_time,1,1 FROM input_hardware_table WHERE hardware_id=?3 ON CONFLICT(hardware_id) DO UPDATE SET device_id=excluded.device_id,machine_fingerprint=excluded.machine_fingerprint,device_name=excluded.device_name,hostapi=excluded.hostapi,samplerate=excluded.samplerate,channel_count=excluded.channel_count,created_time=excluded.created_time,version=1,valid=1",
        params![device.device_id,device.machine_fingerprint,hardware_id]).map_err(database_error)?;
    tx.execute("UPDATE input_hardware_binding_revision SET revision=lower(hex(randomblob(16))) WHERE hardware_id=?1", [hardware_id]).map_err(database_error)?;
    tx.commit().map_err(database_error)?;
    Ok(json!({"hardware_id":hardware_id,"bound":true}))
}

/// Atomically snapshot the row and issue a revision for one explicit
/// calibration confirmation. Any old/new client UPDATE/DELETE/INSERT rotates it.
pub fn binding_snapshot(conn: &mut Connection, hardware_id: i64, machine_fingerprint: &str) -> Result<Value> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(database_error)?;
    ensure_identity_schema(&tx)?;
    let existing = legacy_device(&tx, hardware_id)?;
    let raw = read_calibration(&tx, hardware_id)?;
    let calibration = parse_calibration(&raw)?;
    let calibration_error = calibration_error(&calibration, existing.channels);
    tx.execute("INSERT INTO input_hardware_binding_revision(hardware_id,revision) VALUES (?1,lower(hex(randomblob(16)))) ON CONFLICT(hardware_id) DO NOTHING", [hardware_id]).map_err(database_error)?;
    let revision: String = tx.query_row("SELECT revision FROM input_hardware_binding_revision WHERE hardware_id=?1", [hardware_id], |row| row.get(0)).map_err(database_error)?;
    let status = match bound_device_id(&tx, hardware_id, machine_fingerprint) {
        Ok(device_id) => json!({"bound":true,"device_id":device_id}),
        Err(("HARDWARE_REBIND_REQUIRED", reason)) => json!({"bound":false,"reason":reason}),
        Err(error) => return Err(error),
    };
    tx.commit().map_err(database_error)?;
    Ok(json!({"bound":status["bound"],"device_id":status.get("device_id"),"reason":status.get("reason"),
        "hardware_id":hardware_id,"name":existing.name,"hostapi":existing.hostapi,
        "sample_rate":existing.sample_rate,"channels":existing.channels,"mic_cal":calibration,"revision":revision,
        "calibration_valid":calibration_error.is_none(),"calibration_error":calibration_error}))
}

/// Return a persisted CPAL ID only when its machine guard and all immutable
/// legacy identity fields still match. Unbound legacy rows and mismatches both
/// require an explicit rebind; never fall back to a same-named device.
pub fn bound_device_id(conn: &Connection, hardware_id: i64, machine_fingerprint: &str) -> Result<String> {
    if hardware_id <= 0 || machine_fingerprint.is_empty() {
        return Err(("INVALID_ARGUMENT", "输入硬件或本机标识无效".into()));
    }
    if conn.is_autocommit() {
        // Guard definitions and bound identity must come from one snapshot;
        // otherwise another connection could change them between queries.
        let tx = conn.unchecked_transaction().map_err(database_error)?;
        let result = bound_device_id_in_snapshot(&tx, hardware_id, machine_fingerprint);
        tx.commit().map_err(database_error)?;
        return result;
    }
    bound_device_id_in_snapshot(conn, hardware_id, machine_fingerprint)
}

/// A read-only snapshot for matching one explicit device scan. Unlike
/// `binding_snapshot`, this does not create schema or issue a confirmation
/// revision, and it must never be used to authorize opening a device.
pub fn binding_catalog(
    conn: &Connection,
    machine_fingerprint: &str,
    hostapi: &str,
    cancelled: impl Fn() -> bool,
) -> Result<Value> {
    const MAX_ROWS: usize = 1024;
    const MAX_BYTES: usize = 1024 * 1024;
    const MAX_TEXT: usize = 16 * 1024;
    if machine_fingerprint.is_empty() || !matches!(hostapi, "Windows WASAPI" | "ASIO") {
        return Err(("INVALID_ARGUMENT", "设备绑定查询参数无效".into()));
    }
    let interrupted = || ("CAPTURE_BUSY", "录音已开始，请稍后重新扫描设备".into());
    if cancelled() { return Err(interrupted()); }
    let tx = conn.unchecked_transaction().map_err(database_error)?;
    let items = {
        let mut statement = tx.prepare(
            "SELECT hardware_id,device_name,hostapi,samplerate,channel_count \
             FROM input_hardware_table WHERE hostapi=?1 ORDER BY hardware_id LIMIT 1025",
        ).map_err(database_error)?;
        let mut rows = statement.query([hostapi]).map_err(database_error)?;
        let mut items = Vec::new();
        let mut bytes = 0usize;
        while let Some(row) = rows.next().map_err(database_error)? {
            if cancelled() { return Err(interrupted()); }
            if items.len() == MAX_ROWS {
                return Err(("CATALOG_TOO_LARGE", "受管设备过多，无法安全核对扫描结果".into()));
            }
            let id: i64 = row.get(0).map_err(database_error)?;
            let name: String = row.get(1).map_err(database_error)?;
            let saved_host: String = row.get(2).map_err(database_error)?;
            let rate: f64 = row.get(3).map_err(database_error)?;
            let channels: i64 = row.get(4).map_err(database_error)?;
            if id <= 0 || name.len() > MAX_TEXT || saved_host.len() > MAX_TEXT {
                return Err(("INVALID_DEVICE", "受管设备身份无效，请检查硬件资料".into()));
            }
            let (bound, device_id, reason) = match bound_device_id(&tx, id, machine_fingerprint) {
                Ok(value) if value.len() <= MAX_TEXT => (true, Some(value), None),
                Ok(_) => return Err(("INVALID_DEVICE", "受管设备标识超过长度限制".into())),
                Err(("HARDWARE_REBIND_REQUIRED", reason)) => (false, None, Some(reason)),
                Err(error) => return Err(error),
            };
            bytes = bytes.checked_add(name.len())
                .and_then(|n| n.checked_add(saved_host.len()))
                .and_then(|n| n.checked_add(device_id.as_ref().map_or(0, String::len)))
                .and_then(|n| n.checked_add(reason.as_ref().map_or(0, String::len)))
                .and_then(|n| n.checked_add(256))
                .ok_or(("CATALOG_TOO_LARGE", "受管设备目录超过读取容量".into()))?;
            if bytes > MAX_BYTES {
                return Err(("CATALOG_TOO_LARGE", "受管设备目录超过读取容量".into()));
            }
            items.push(json!({"hardware_id":id.to_string(), "name":name, "hostapi":saved_host,
                "samplerate":rate, "channel_count":channels, "bound":bound,
                "device_id":device_id, "reason":reason}));
        }
        items
    };
    if cancelled() { return Err(interrupted()); }
    tx.commit().map_err(database_error)?;
    if cancelled() { return Err(interrupted()); }
    Ok(json!({"items":items}))
}

fn bound_device_id_in_snapshot(conn: &Connection, hardware_id: i64, machine_fingerprint: &str) -> Result<String> {
    let present: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='input_hardware_cpal_identity')",[],|row|row.get(0)).map_err(database_error)?;
    if !present { return Err(("HARDWARE_REBIND_REQUIRED", "设备尚未绑定到本机，请重新选择设备并确认校准".into())); }
    let guards: i64 = conn.query_row(GUARD_COUNT,[],|row|row.get(0)).map_err(database_error)?;
    if guards != 6 { return Err(("HARDWARE_REBIND_REQUIRED", "设备绑定保护需要更新，请重新选择设备并确认校准".into())); }
    let entry: Option<(String, String, bool)> = conn.query_row(
        "SELECT b.device_id,b.machine_fingerprint, (b.valid=1 AND b.version=1 AND b.device_name=h.device_name AND b.hostapi=h.hostapi AND b.samplerate=h.samplerate AND b.channel_count=h.channel_count AND b.created_time=h.created_time) FROM input_hardware_cpal_identity b LEFT JOIN input_hardware_table h ON h.hardware_id=b.hardware_id WHERE b.hardware_id=?1",
        [hardware_id], |row| Ok((row.get(0)?,row.get(1)?,row.get::<_, Option<bool>>(2)?.unwrap_or(false))),
    ).optional().map_err(|error| {
        if invalid_row_value(&error) {
            ("HARDWARE_REBIND_REQUIRED", "设备绑定数据无法读取，请重新选择设备并确认校准".into())
        } else {
            database_error(error)
        }
    })?;
    match entry {
        None => Err(("HARDWARE_REBIND_REQUIRED", "设备尚未绑定到本机，请重新选择设备并确认校准".into())),
        Some((id, machine, matches)) if matches && machine == machine_fingerprint && !id.is_empty() => Ok(id),
        Some(_) => Err(("HARDWARE_REBIND_REQUIRED", "设备绑定与本机或旧设备记录不一致，请重新选择设备并确认校准".into())),
    }
}

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct CalibrationTarget {
    pub(crate) hardware_id: i64,
    pub(crate) channel_index: u16,
    pub(crate) physical_index: u16,
    pub(crate) hostapi: String,
    pub(crate) device_id: String,
    pub(crate) sample_rate: u32,
    pub(crate) channels: u16,
    device_name: String,
    revision: String,
}

/// Freeze the specific bound input and legacy InN entry without changing the database.
pub(crate) fn calibration_target(
    conn: &mut Connection,
    hardware_id: i64,
    channel_index: u16,
    machine_fingerprint: &str,
) -> Result<CalibrationTarget> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred).map_err(database_error)?;
    let (target, _) = read_calibration_target(&tx, hardware_id, channel_index, machine_fingerprint, None)?;
    tx.commit().map_err(database_error)?;
    Ok(target)
}

fn read_calibration_target(
    tx: &Transaction<'_>,
    hardware_id: i64,
    channel_index: u16,
    machine_fingerprint: &str,
    expected_revision: Option<&str>,
) -> Result<(CalibrationTarget, Value)> {
    let device_id = bound_device_id(tx, hardware_id, machine_fingerprint)?;
    let revision: Option<String> = tx
        .query_row(
            "SELECT revision FROM input_hardware_binding_revision WHERE hardware_id=?1",
            [hardware_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(database_error)?;
    if expected_revision.is_some_and(|expected| revision.as_deref() != Some(expected)) {
        return Err(stale_calibration_target());
    }
    let revision = revision
        .filter(|value| {
            value.len() == 32
                && value.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
        .ok_or(("HARDWARE_REBIND_REQUIRED", "设备缺少有效绑定版本，请重新绑定".into()))?;
    let device = legacy_device(tx, hardware_id)?;
    let identity = InputIdentity {
        name: device.name,
        hostapi: device.hostapi,
        sample_rate: device.sample_rate,
        channels: device.channels,
        device_id,
        machine_fingerprint: machine_fingerprint.to_owned(),
    };
    validate_identity(&identity)?;
    if channel_index >= identity.channels {
        return Err(("INVALID_ARGUMENT", "输入通道超出设备范围".into()));
    }
    let calibration = parse_calibration(&read_calibration(tx, hardware_id)?)?;
    let physical_index = measured_physical_index(&calibration, channel_index, identity.channels)?;
    Ok((
        CalibrationTarget {
            hardware_id,
            channel_index,
            physical_index,
            hostapi: identity.hostapi,
            device_id: identity.device_id,
            sample_rate: identity.sample_rate,
            channels: identity.channels,
            device_name: identity.name,
            revision,
        },
        calibration,
    ))
}

fn measured_physical_index(calibration: &Value, channel_index: u16, channels: u16) -> Result<u16> {
    let key_for = |index| format!("In{}", u32::from(index) + 1);
    let index_from = |key: &str| calibration.get(key)?.get("binding_index")?.as_u64();
    let key = key_for(channel_index);
    let mapped = index_from(&key)
        .filter(|&binding| binding < u64::from(channels))
        .ok_or_else(|| invalid_calibration_mapping(format!("通道 {key} 缺少有效物理索引")))?;
    // Production uses In{physical+1}. A legacy permutation of this entry
    // would make a recorded coefficient apply to a different input.
    if mapped != u64::from(channel_index) {
        return Err(invalid_calibration_mapping(format!(
            "通道 {key} 的旧绑定指向物理通道 {}，与录音校准索引不一致", mapped + 1,
        )));
    }
    if let Some(alias) = (0..channels)
        .filter(|&index| index != channel_index)
        .map(key_for)
        .find(|other| index_from(other) == Some(mapped))
    {
        return Err(invalid_calibration_mapping(format!("通道 {key} 与 {alias} 绑定同一物理通道")));
    }
    Ok(channel_index)
}

fn invalid_calibration_mapping(message: String) -> Error {
    ("INVALID_CALIBRATION_MAPPING", message)
}

fn stale_calibration_target() -> Error {
    ("STALE_CALIBRATION_TARGET", "输入设备或通道校准已变化，请重新录音测量".into())
}

/// Update one coefficient only if the measured input still matches its snapshot.
pub(crate) fn save_measured_calibration(
    conn: &mut Connection,
    target: &CalibrationTarget,
    machine_fingerprint: &str,
    value: &str,
) -> Result<Value> {
    let value = calibration_value(value)?;
    if !value.parse::<f64>().is_ok_and(|value| value > 0.0) {
        return Err(("INVALID_ARGUMENT", "实测校准值必须大于零".into()));
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(database_error)?;
    let (current, calibration) = read_calibration_target(
        &tx, target.hardware_id, target.channel_index, machine_fingerprint, Some(&target.revision),
    )?;
    if &current != target {
        return Err(stale_calibration_target());
    }
    let calibration = write_channel(
        &tx,
        target.hardware_id,
        u64::from(target.channel_index),
        calibration,
        ChannelChange::Calibration(value),
    )?;
    tx.commit().map_err(|error| (
        "COMMIT_UNCERTAIN",
        format!("校准值保存结果待核对：{error}"),
    ))?;
    Ok(json!({
        "hardware_id": target.hardware_id,
        "hardware_id_exact": target.hardware_id.to_string(),
        "mic_cal": calibration,
    }))
}

pub fn rename(conn: &mut Connection, hardware_id: i64, alias: &str) -> Result<Value> {
    let alias = normalized_alias(alias)?;
    if hardware_id <= 0 { return Err(("INVALID_ARGUMENT", "输入硬件 ID 无效".into())); }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(database_error)?;
    let duplicate: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM input_hardware_table WHERE alias=?1 AND hardware_id<>?2)", params![alias,hardware_id], |r| r.get(0)).map_err(database_error)?;
    if duplicate { return Err(("DUPLICATE_ALIAS", format!("设备别名“{alias}”已存在"))); }
    let changed = tx.execute("UPDATE input_hardware_table SET alias=?1,updated_time=datetime('now','+8 hours') WHERE hardware_id=?2", params![alias,hardware_id]).map_err(database_error)?;
    if changed != 1 { return Err(("NOT_FOUND", "输入设备不存在".into())); }
    tx.commit().map_err(database_error)?;
    Ok(json!({"hardware_id":hardware_id,"alias":alias}))
}

pub fn delete(conn: &mut Connection, hardware_id: i64) -> Result<Value> {
    if hardware_id <= 0 { return Err(("INVALID_ARGUMENT", "输入硬件 ID 无效".into())); }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(database_error)?;
    let used: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM test_config_table WHERE input_hardware_device_id=?1)", [hardware_id], |r| r.get(0)).map_err(database_error)?;
    if used { return Err(("HARDWARE_IN_USE", "该输入设备仍被测试配置使用，请先修改相关配置".into())); }
    let deleted = tx.execute("DELETE FROM input_hardware_table WHERE hardware_id=?1", [hardware_id]).map_err(database_error)?;
    if deleted != 1 { return Err(("NOT_FOUND", "输入设备不存在".into())); }
    tx.commit().map_err(database_error)?;
    Ok(json!({"deleted":true}))
}

enum ChannelChange<'a> {
    Enabled(bool),
    Calibration(&'a str),
}

/// Preserve the legacy signed-decimal representation and reject non-finite
/// values before they can reach signal processing.
fn calibration_value(value: &str) -> Result<&str> {
    let value = value.trim();
    if value.len() > 128 { return Err(("INVALID_ARGUMENT", "校准值过长".into())); }
    let value = value.strip_suffix("Pa/V").unwrap_or(value).trim();
    let body = value.strip_prefix(['+', '-']).unwrap_or(value);
    let mut dot = false;
    let mut digit = false;
    for ch in body.chars() {
        match ch {
            '0'..='9' => digit = true,
            '.' if !dot => dot = true,
            _ => return Err(("INVALID_ARGUMENT", "校准值只能是有限的十进制数".into())),
        }
    }
    if !digit || !value.parse::<f64>().is_ok_and(f64::is_finite) {
        return Err(("INVALID_ARGUMENT", "校准值只能是有限的十进制数".into()));
    }
    Ok(value)
}

fn update_channel(conn: &mut Connection, hardware_id: i64, index: u64, change: ChannelChange<'_>) -> Result<Value> {
    if hardware_id <= 0 { return Err(("INVALID_ARGUMENT", "输入硬件 ID 无效".into())); }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(database_error)?;
    let saved = tx.query_row("SELECT channel_count,CASE WHEN length(CAST(mic_cal AS BLOB)) <= ?1 THEN mic_cal ELSE NULL END FROM input_hardware_table WHERE hardware_id=?2", params![MAX_CALIBRATION_BYTES, hardware_id], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
    }).optional().map_err(database_error)?
        .ok_or(("NOT_FOUND", "输入设备不存在".into()))?;
    let (count, raw) = saved;
    let raw = raw.ok_or(("INVALID_CALIBRATION", "设备校准数据为空或超过大小限制".into()))?;
    if count <= 0 || index >= count as u64 {
        return Err(("INVALID_ARGUMENT", "输入通道超出设备范围".into()));
    }
    let calibration: Value = serde_json::from_str(&raw)
        .map_err(|_| ("INVALID_CALIBRATION", "设备校准数据损坏，请先检查原始数据".into()))?;
    let calibration = write_channel(&tx, hardware_id, index, calibration, change)?;
    tx.commit().map_err(database_error)?;
    Ok(json!({"hardware_id":hardware_id,"mic_cal":calibration}))
}

fn write_channel(
    tx: &Transaction<'_>,
    hardware_id: i64,
    index: u64,
    mut calibration: Value,
    change: ChannelChange<'_>,
) -> Result<Value> {
    let key = format!("In{}", index + 1);
    let entry = calibration.as_object_mut().and_then(|map| map.get_mut(&key)).and_then(Value::as_object_mut)
        .ok_or(("INVALID_CALIBRATION", format!("设备校准数据缺少通道 {key}")))?;
    match change {
        ChannelChange::Enabled(enabled) => { entry.insert("is_selected".into(), json!(if enabled { 1 } else { 0 })); }
        ChannelChange::Calibration(value) => { entry.insert("deviation_value".into(), json!(calibration_value(value)?)); }
    }
    let serialized = calibration.to_string();
    if serialized.len() > MAX_CALIBRATION_BYTES as usize { return Err(("INVALID_CALIBRATION", "设备校准数据超过大小限制".into())); }
    let updated = tx.execute("UPDATE input_hardware_table SET mic_cal=?1,updated_time=datetime('now','+8 hours') WHERE hardware_id=?2",
        params![serialized, hardware_id]).map_err(database_error)?;
    if updated != 1 {
        return Err(("NOT_FOUND", "输入设备未更新".into()));
    }
    Ok(calibration)
}

pub fn set_channel_enabled(conn: &mut Connection, hardware_id: i64, index: u64, enabled: bool) -> Result<Value> {
    update_channel(conn, hardware_id, index, ChannelChange::Enabled(enabled))
}

pub fn set_calibration(conn: &mut Connection, hardware_id: i64, index: u64, value: &str) -> Result<Value> {
    update_channel(conn, hardware_id, index, ChannelChange::Calibration(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        create_fixture(&db);
        db
    }

    fn create_fixture(db: &Connection) {
        db.execute_batch("CREATE TABLE input_hardware_table(hardware_id INTEGER PRIMARY KEY,alias TEXT UNIQUE NOT NULL,device_name TEXT NOT NULL,hostapi TEXT NOT NULL,samplerate REAL NOT NULL,channel_count INTEGER NOT NULL,mic_cal TEXT NOT NULL,created_time TEXT NOT NULL,updated_time TEXT NOT NULL,UNIQUE(device_name,hostapi,samplerate,channel_count)); CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY,input_hardware_device_id INTEGER);").unwrap();
    }
    fn device(name: &str) -> InputIdentity {
        InputIdentity { name:name.into(), hostapi:"Windows WASAPI".into(), sample_rate:48000, channels:4,
            device_id:format!("wasapi:{name}"), machine_fingerprint:"test-machine".into() }
    }

    #[test]
    fn scan_binding_catalog_is_read_only_scoped_and_never_falls_back_to_names() {
        let mut db = fixture();
        let id = add(&mut db, "Bound", &device("One")).unwrap()["hardware_id"].as_i64().unwrap();
        db.execute("INSERT INTO input_hardware_table(hardware_id,alias,device_name,hostapi,samplerate,channel_count,mic_cal,created_time,updated_time) VALUES (42,'Legacy','One','Windows WASAPI',44100,4,'{}','old','old')", []).unwrap();
        let revision_rows: i64 = db.query_row("SELECT count(*) FROM input_hardware_binding_revision", [], |row| row.get(0)).unwrap();
        db.execute_batch("PRAGMA query_only=ON").unwrap();
        let changes = db.total_changes();
        let catalog = binding_catalog(&db, "test-machine", "Windows WASAPI", || false).unwrap();
        let items = catalog["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["hardware_id"], id.to_string());
        assert_eq!(items[0]["bound"], true);
        assert_eq!(items[0]["device_id"], "wasapi:One");
        assert_eq!(items[1]["hardware_id"], "42");
        assert_eq!(items[1]["bound"], false);
        assert!(items[1]["device_id"].is_null());
        assert_eq!(binding_catalog(&db, "other-machine", "Windows WASAPI", || false).unwrap()["items"][0]["bound"], false);
        assert!(binding_catalog(&db, "test-machine", "ASIO", || false).unwrap()["items"].as_array().unwrap().is_empty());
        assert_eq!(binding_catalog(&db, "test-machine", "Windows WASAPI", || true).unwrap_err().0, "CAPTURE_BUSY");
        let polls = std::cell::Cell::new(0);
        assert_eq!(binding_catalog(&db, "test-machine", "Windows WASAPI", || {
            polls.set(polls.get() + 1);
            polls.get() >= 2
        }).unwrap_err().0, "CAPTURE_BUSY");
        assert!(db.is_autocommit());
        assert_eq!(db.total_changes(), changes);
        assert_eq!(db.query_row("SELECT count(*) FROM input_hardware_binding_revision", [], |row| row.get::<_, i64>(0)).unwrap(), revision_rows);
    }

    #[test]
    fn scan_binding_catalog_does_not_create_identity_schema_for_legacy_rows() {
        let db = fixture();
        db.execute("INSERT INTO input_hardware_table VALUES (1,'Old','Card','ASIO',48000,2,'{}','old','old')", []).unwrap();
        db.execute_batch("PRAGMA query_only=ON").unwrap();
        let result = binding_catalog(&db, "test-machine", "ASIO", || false).unwrap();
        assert_eq!(result["items"][0]["bound"], false);
        assert!(result["items"][0]["device_id"].is_null());
        let exists: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='input_hardware_cpal_identity')", [], |row| row.get(0)).unwrap();
        assert!(!exists);
    }

    #[test]
    fn measured_calibration_reads_a_readonly_snapshot_and_updates_only_the_measured_channel() {
        let mut db = fixture();
        let added = add(&mut db, "A", &device("One")).unwrap();
        let id = added["hardware_id"].as_i64().unwrap();
        let mut calibration = added["mic_cal"].clone();
        calibration["In2"]["deviation_value"] = json!("-0.75");
        calibration["In3"]["is_selected"] = json!(0);
        calibration["In3"]["deviation_value"] = json!("invalid old value");
        calibration["In3"]["legacy_label"] = json!("third");
        db.execute(
            "UPDATE input_hardware_table SET mic_cal=?1 WHERE hardware_id=?2",
            params![calibration.to_string(), id],
        ).unwrap();

        db.execute_batch("PRAGMA query_only=ON").unwrap();
        let before_changes = db.total_changes();
        let target = calibration_target(&mut db, id, 2, "test-machine").unwrap();
        assert_eq!(db.total_changes(), before_changes);
        assert_eq!((target.hardware_id, target.channel_index, target.physical_index), (id, 2, 2));
        assert_eq!(target.device_id, "wasapi:One");
        assert_eq!((target.hostapi.as_str(), target.sample_rate, target.channels), ("Windows WASAPI", 48000, 4));
        assert!(db.is_autocommit());
        db.execute_batch("PRAGMA query_only=OFF").unwrap();

        let saved = save_measured_calibration(&mut db, &target, "test-machine", " +0.25 Pa/V ").unwrap();
        calibration["In3"]["deviation_value"] = json!("+0.25");
        assert_eq!(saved["hardware_id_exact"], id.to_string());
        assert_eq!(saved["mic_cal"], calibration);
        assert_eq!(parse_calibration(&read_calibration(&db, id).unwrap()).unwrap(), calibration);
        assert_eq!(
            save_measured_calibration(&mut db, &target, "test-machine", "0.33").unwrap_err().0,
            "STALE_CALIBRATION_TARGET"
        );
        let latest = calibration_target(&mut db, id, 2, "test-machine").unwrap();
        for invalid in ["0", "-1", "NaN", "1e-3"] {
            assert_eq!(
                save_measured_calibration(&mut db, &latest, "test-machine", invalid).unwrap_err().0,
                "INVALID_ARGUMENT"
            );
        }
        assert_eq!(parse_calibration(&read_calibration(&db, id).unwrap()).unwrap(), calibration);
    }

    #[test]
    fn measured_calibration_never_uses_a_permuted_or_aliased_target() {
        let mut db = fixture();
        let saved = add(&mut db, "A", &device("One")).unwrap();
        let id = saved["hardware_id"].as_i64().unwrap();
        let mut calibration = saved["mic_cal"].clone();
        calibration["In1"]["binding_index"] = json!(3);
        calibration["In4"]["binding_index"] = json!(0);
        db.execute("UPDATE input_hardware_table SET mic_cal=?1 WHERE hardware_id=?2", params![calibration.to_string(), id]).unwrap();
        for index in [0, 3] {
            assert_eq!(
                calibration_target(&mut db, id, index, "test-machine").err().unwrap().0,
                "INVALID_CALIBRATION_MAPPING"
            );
        }
        assert_eq!(calibration_target(&mut db, id, 1, "test-machine").unwrap().physical_index, 1);
        assert_eq!(
            calibration_target(&mut db, id, 4, "test-machine").err().unwrap().0,
            "INVALID_ARGUMENT"
        );
        calibration.as_object_mut().unwrap().remove("In1");
        calibration["In3"]["binding_index"] = json!("invalid legacy binding");
        db.execute("UPDATE input_hardware_table SET mic_cal=?1 WHERE hardware_id=?2", params![calibration.to_string(), id]).unwrap();
        let compatible = calibration_target(&mut db, id, 1, "test-machine").unwrap();
        save_measured_calibration(&mut db, &compatible, "test-machine", "0.5").unwrap();
        assert_eq!(
            calibration_target(&mut db, id, 0, "test-machine").err().unwrap().0,
            "INVALID_CALIBRATION_MAPPING"
        );
        calibration["In4"]["binding_index"] = json!(1);
        db.execute("UPDATE input_hardware_table SET mic_cal=?1 WHERE hardware_id=?2", params![calibration.to_string(), id]).unwrap();
        assert_eq!(
            calibration_target(&mut db, id, 1, "test-machine").err().unwrap().0,
            "INVALID_CALIBRATION_MAPPING"
        );
    }

    #[test]
    fn measured_calibration_rejects_legacy_edits_even_when_values_are_restored() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("hardware-fixture.db");
        let mut db = Connection::open(&path).unwrap();
        create_fixture(&db);
        let saved = add(&mut db, "A", &device("One")).unwrap();
        let id = saved["hardware_id"].as_i64().unwrap();
        let target = calibration_target(&mut db, id, 0, "test-machine").unwrap();
        let original = read_calibration(&db, id).unwrap();
        let legacy = Connection::open(&path).unwrap();
        let mut edited = saved["mic_cal"].clone();
        edited["In2"]["deviation_value"] = json!("9");
        for raw in [edited.to_string(), original.clone()] {
            legacy.execute(
                "UPDATE input_hardware_table SET mic_cal=?1 WHERE hardware_id=?2",
                params![raw, id],
            ).unwrap();
            assert_eq!(
                save_measured_calibration(&mut db, &target, "test-machine", "1.75").unwrap_err().0,
                "STALE_CALIBRATION_TARGET"
            );
            assert_eq!(read_calibration(&db, id).unwrap(), raw);
        }
    }

    #[test]
    fn measured_calibration_reports_an_uncertain_commit_when_sqlite_cannot_upgrade_the_lock() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("hardware-lock.db");
        let mut db = Connection::open(&path).unwrap();
        db.execute_batch("PRAGMA journal_mode=DELETE").unwrap();
        create_fixture(&db);
        let id = add(&mut db, "A", &device("One")).unwrap()["hardware_id"].as_i64().unwrap();
        let target = calibration_target(&mut db, id, 0, "test-machine").unwrap();
        let mut legacy = Connection::open(&path).unwrap();
        let read_transaction = legacy.transaction().unwrap();
        let original = read_calibration(&read_transaction, id).unwrap();
        db.busy_timeout(std::time::Duration::ZERO).unwrap();
        assert_eq!(
            save_measured_calibration(&mut db, &target, "test-machine", "1.25").unwrap_err().0,
            "COMMIT_UNCERTAIN"
        );
        read_transaction.rollback().unwrap();
        assert_eq!(read_calibration(&db, id).unwrap(), original);
    }

    #[test]
    fn add_uses_legacy_calibration_and_rejects_duplicate_identity_or_alias() {
        let mut db = fixture();
        let saved = add(&mut db," 主声卡 ",&device("Interface")).unwrap();
        assert_eq!(saved["alias"],"主声卡");
        assert_eq!(saved["mic_cal"]["In4"],json!({"deviation_value":"0","binding_index":3,"is_selected":1}));
        assert_eq!(add(&mut db,"重复设备",&device("Interface")).unwrap_err().0,"DUPLICATE_DEVICE");
        assert_eq!(add(&mut db,"主声卡",&device("Other")).unwrap_err().0,"DUPLICATE_ALIAS");
        let stored: String = db.query_row("SELECT mic_cal FROM input_hardware_table WHERE hardware_id=?1", [saved["hardware_id"].as_i64().unwrap()], |r| r.get(0)).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&stored).unwrap()["In1"]["binding_index"],0);
    }

    #[test]
    fn calibration_channels_keep_physical_order_past_nine() {
        let mut db = fixture();
        let mut input = device("Twelve-channel device");
        input.channels = 12;
        let id = add(&mut db,"many",&input).unwrap()["hardware_id"].as_i64().unwrap();
        let stored: String = db.query_row("SELECT mic_cal FROM input_hardware_table WHERE hardware_id=?1",[id],|r|r.get(0)).unwrap();
        let object = serde_json::from_str::<Value>(&stored).unwrap();
        let keys = object.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
        assert_eq!(keys, (1..=12).map(|n| format!("In{n}")).collect::<Vec<_>>());
    }

    #[test]
    fn rename_and_delete_respect_alias_uniqueness_and_config_references() {
        let mut db = fixture();
        let first = add(&mut db,"A",&device("One")).unwrap()["hardware_id"].as_i64().unwrap();
        let second = add(&mut db,"B",&device("Two")).unwrap()["hardware_id"].as_i64().unwrap();
        assert_eq!(rename(&mut db,first,"B").unwrap_err().0,"DUPLICATE_ALIAS");
        rename(&mut db,first,"C").unwrap();
        db.execute("INSERT INTO test_config_table(input_hardware_device_id) VALUES (?1)",[first]).unwrap();
        assert_eq!(delete(&mut db,first).unwrap_err().0,"HARDWARE_IN_USE");
        delete(&mut db,second).unwrap();
        let remaining: i64 = db.query_row("SELECT count(*) FROM input_hardware_table",[],|r|r.get(0)).unwrap();
        assert_eq!(remaining,1);
    }

    #[test]
    fn channel_edits_preserve_other_channels_and_legacy_fields() {
        let mut db = fixture();
        let id = add(&mut db,"A",&device("One")).unwrap()["hardware_id"].as_i64().unwrap();
        let first = set_channel_enabled(&mut db,id,1,false).unwrap();
        assert_eq!(first["mic_cal"]["In2"]["is_selected"],0);
        assert_eq!(first["mic_cal"]["In2"]["binding_index"],1);
        let second = set_calibration(&mut db,id,0," +0.25 Pa/V ").unwrap();
        assert_eq!(second["mic_cal"]["In1"]["deviation_value"],"+0.25");
        assert_eq!(second["mic_cal"]["In2"]["is_selected"],0);
        assert_eq!(second["mic_cal"]["In1"]["binding_index"],0);
        assert_eq!(set_channel_enabled(&mut db,id,4,true).unwrap_err().0,"INVALID_ARGUMENT");
        assert_eq!(set_channel_enabled(&mut db,999,0,true).unwrap_err().0,"NOT_FOUND");
        let raw: String = db.query_row("SELECT mic_cal FROM input_hardware_table WHERE hardware_id=?1",[id],|r|r.get(0)).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&raw).unwrap(), second["mic_cal"]);
    }

    #[test]
    fn invalid_calibration_and_malformed_old_data_are_never_overwritten() {
        let mut db = fixture();
        let id = add(&mut db,"A",&device("One")).unwrap()["hardware_id"].as_i64().unwrap();
        for invalid in ["", ".", "+", "NaN", "inf", "1e2", "1.2.3", " 2 xyz", &"9".repeat(400)] {
            assert_eq!(set_calibration(&mut db,id,0,invalid).unwrap_err().0,"INVALID_ARGUMENT", "{invalid}");
        }
        db.execute("UPDATE input_hardware_table SET mic_cal='broken' WHERE hardware_id=?1",[id]).unwrap();
        assert_eq!(set_channel_enabled(&mut db,id,0,true).unwrap_err().0,"INVALID_CALIBRATION");
        let raw: String = db.query_row("SELECT mic_cal FROM input_hardware_table WHERE hardware_id=?1",[id],|r|r.get(0)).unwrap();
        assert_eq!(raw,"broken");
    }

    #[test]
    fn persisted_identity_is_machine_scoped_and_old_client_deletion_cannot_reuse_it() {
        let mut db = fixture();
        let id = add(&mut db,"A",&device("One")).unwrap()["hardware_id"].as_i64().unwrap();
        assert_eq!(bound_device_id(&db,id,"test-machine").unwrap(),"wasapi:One");
        assert_eq!(bound_device_id(&db,id,"other-machine").unwrap_err().0,"HARDWARE_REBIND_REQUIRED");
        rename(&mut db,id,"A renamed").unwrap();
        set_channel_enabled(&mut db,id,0,false).unwrap();
        assert_eq!(bound_device_id(&db,id,"test-machine").unwrap(),"wasapi:One");
        // Simulate a legacy writer with foreign-key enforcement disabled.
        db.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        db.execute("DELETE FROM input_hardware_table WHERE hardware_id=?1",[id]).unwrap();
        db.execute("INSERT INTO input_hardware_table(hardware_id,alias,device_name,hostapi,samplerate,channel_count,mic_cal,created_time,updated_time) VALUES (?1,'reused','One','Windows WASAPI',48000,4,'{}',datetime('now','+8 hours'),datetime('now','+8 hours'))",[id]).unwrap();
        assert_eq!(bound_device_id(&db,id,"test-machine").unwrap_err().0,"HARDWARE_REBIND_REQUIRED");
    }

    #[test]
    fn old_device_without_identity_is_unbound_and_legacy_identity_change_requires_rebinding() {
        let mut db = fixture();
        assert_eq!(bound_device_id(&db,1,"machine").unwrap_err().0,"HARDWARE_REBIND_REQUIRED");
        let id = add(&mut db,"A",&device("One")).unwrap()["hardware_id"].as_i64().unwrap();
        db.execute("UPDATE input_hardware_table SET samplerate=44100 WHERE hardware_id=?1",[id]).unwrap();
        assert_eq!(bound_device_id(&db,id,"test-machine").unwrap_err().0,"HARDWARE_REBIND_REQUIRED");
        db.execute("UPDATE input_hardware_table SET samplerate=48000 WHERE hardware_id=?1",[id]).unwrap();
        assert_eq!(bound_device_id(&db,id,"test-machine").unwrap_err().0,"HARDWARE_REBIND_REQUIRED");
    }

    #[test]
    fn legacy_insert_or_replace_cannot_reuse_an_old_binding_or_confirmation() {
        let mut db = fixture();
        let id = add(&mut db,"A",&device("One")).unwrap()["hardware_id"].as_i64().unwrap();
        let revision = binding_snapshot(&mut db,id,"test-machine").unwrap()["revision"].as_str().unwrap().to_owned();
        db.execute_batch("PRAGMA foreign_keys=OFF; PRAGMA recursive_triggers=OFF;").unwrap();
        db.execute("INSERT OR REPLACE INTO input_hardware_table(hardware_id,alias,device_name,hostapi,samplerate,channel_count,mic_cal,created_time,updated_time) SELECT hardware_id,alias,device_name,hostapi,samplerate,channel_count,mic_cal,created_time,updated_time FROM input_hardware_table WHERE hardware_id=?1",[id]).unwrap();
        assert_eq!(bound_device_id(&db,id,"test-machine").unwrap_err().0,"HARDWARE_REBIND_REQUIRED");
        assert_eq!(bind(&mut db,id,&device("One"),true,&revision).unwrap_err().0,"STALE_BINDING_CONFIRMATION");
    }

    #[test]
    fn missing_insert_guard_cannot_silently_restore_a_legacy_binding() {
        let mut db = fixture();
        let id = add(&mut db,"A",&device("One")).unwrap()["hardware_id"].as_i64().unwrap();
        let old_revision = binding_snapshot(&mut db,id,"test-machine").unwrap()["revision"].as_str().unwrap().to_owned();
        db.execute_batch("DROP TRIGGER input_hardware_cpal_identity_after_insert").unwrap();
        assert_eq!(bound_device_id(&db,id,"test-machine").unwrap_err().0,"HARDWARE_REBIND_REQUIRED");
        let refreshed = binding_snapshot(&mut db,id,"test-machine").unwrap();
        assert_eq!(refreshed["bound"],false);
        assert_ne!(refreshed["revision"].as_str().unwrap(),old_revision);
        assert_eq!(bind(&mut db,id,&device("One"),true,&old_revision).unwrap_err().0,"STALE_BINDING_CONFIRMATION");
    }

    #[test]
    fn any_missing_guard_invalidates_bindings_and_old_confirmations_before_recreation() {
        for guard in ["input_hardware_cpal_identity_after_insert", "input_hardware_cpal_identity_after_update_v2",
            "input_hardware_cpal_identity_after_delete", "input_hardware_binding_revision_insert",
            "input_hardware_binding_revision_update", "input_hardware_binding_revision_delete"] {
            let mut db = fixture();
            let id = add(&mut db,"A",&device("One")).unwrap()["hardware_id"].as_i64().unwrap();
            let before = binding_snapshot(&mut db,id,"test-machine").unwrap();
            let revision = before["revision"].as_str().unwrap().to_owned();
            let calibration = before["mic_cal"].to_string();
            db.execute_batch(&format!("DROP TRIGGER {guard}")).unwrap();
            db.execute("UPDATE input_hardware_table SET mic_cal='{}',samplerate=44100 WHERE hardware_id=?1",[id]).unwrap();
            db.execute("UPDATE input_hardware_table SET mic_cal=?1,samplerate=48000 WHERE hardware_id=?2",params![calibration,id]).unwrap();
            assert_eq!(bound_device_id(&db,id,"test-machine").unwrap_err().0,"HARDWARE_REBIND_REQUIRED", "{guard}");
            let after = binding_snapshot(&mut db,id,"test-machine").unwrap();
            assert_eq!(after["bound"],false, "{guard}");
            assert_ne!(after["revision"].as_str().unwrap(),revision, "{guard}");
            assert_eq!(bind(&mut db,id,&device("One"),true,&revision).unwrap_err().0,"STALE_BINDING_CONFIRMATION", "{guard}");
        }
    }

    #[test]
    fn legacy_primary_key_change_cannot_attach_an_orphaned_binding() {
        let mut db = fixture();
        let id = add(&mut db,"A",&device("One")).unwrap()["hardware_id"].as_i64().unwrap();
        let reused = id + 100;
        db.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        db.execute("INSERT INTO input_hardware_cpal_identity(hardware_id,device_id,machine_fingerprint,device_name,hostapi,samplerate,channel_count,created_time,version,valid) SELECT ?1,device_id,machine_fingerprint,device_name,hostapi,samplerate,channel_count,created_time,version,valid FROM input_hardware_cpal_identity WHERE hardware_id=?2",params![reused,id]).unwrap();
        db.execute("UPDATE input_hardware_table SET hardware_id=?1 WHERE hardware_id=?2",params![reused,id]).unwrap();
        assert_eq!(bound_device_id(&db,reused,"test-machine").unwrap_err().0,"HARDWARE_REBIND_REQUIRED");
    }

    #[test]
    fn older_update_trigger_is_not_mistaken_for_the_primary_key_guard() {
        let mut db = fixture();
        let id = add(&mut db,"A",&device("One")).unwrap()["hardware_id"].as_i64().unwrap();
        db.execute_batch("DROP TRIGGER input_hardware_cpal_identity_after_update_v2; CREATE TRIGGER input_hardware_cpal_identity_after_update AFTER UPDATE OF device_name ON input_hardware_table BEGIN UPDATE input_hardware_cpal_identity SET valid=0 WHERE hardware_id=OLD.hardware_id; END;").unwrap();
        assert_eq!(bound_device_id(&db,id,"test-machine").unwrap_err().0,"HARDWARE_REBIND_REQUIRED");
        assert_eq!(binding_snapshot(&mut db,id,"test-machine").unwrap()["bound"],false);
    }

    #[test]
    fn explicit_rebind_preserves_calibration_and_config_and_checks_confirmation_and_identity() {
        let mut db = fixture();
        let id = add(&mut db,"A",&device("One")).unwrap()["hardware_id"].as_i64().unwrap();
        set_calibration(&mut db,id,0,"0.75").unwrap();
        let target = calibration_target(&mut db, id, 0, "test-machine").unwrap();
        db.execute("INSERT INTO test_config_table(input_hardware_device_id) VALUES (?1)",[id]).unwrap();
        let mut replacement = device("One");
        replacement.device_id = "wasapi:new".into();
        replacement.machine_fingerprint = "new-machine".into();
        let revision = binding_snapshot(&mut db,id,"test-machine").unwrap()["revision"].as_str().unwrap().to_owned();
        assert_eq!(bind(&mut db,id,&replacement,false,&revision).unwrap_err().0,"CALIBRATION_CONFIRMATION_REQUIRED");
        let mut wrong = replacement.clone();
        wrong.name = "Other".into();
        assert_eq!(bind(&mut db,id,&wrong,true,&revision).unwrap_err().0,"HARDWARE_MISMATCH");
        assert_eq!(bound_device_id(&db,id,"test-machine").unwrap(),"wasapi:One");
        bind(&mut db,id,&replacement,true,&revision).unwrap();
        assert_eq!(bound_device_id(&db,id,"new-machine").unwrap(),"wasapi:new");
        assert_eq!(bound_device_id(&db,id,"test-machine").unwrap_err().0,"HARDWARE_REBIND_REQUIRED");
        assert_eq!(
            save_measured_calibration(&mut db, &target, "new-machine", "9.0").unwrap_err().0,
            "STALE_CALIBRATION_TARGET"
        );
        let raw: String = db.query_row("SELECT mic_cal FROM input_hardware_table WHERE hardware_id=?1",[id],|r|r.get(0)).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&raw).unwrap()["In1"]["deviation_value"],"0.75");
        let used: i64 = db.query_row("SELECT count(*) FROM test_config_table WHERE input_hardware_device_id=?1",[id],|r|r.get(0)).unwrap();
        assert_eq!(used,1);
    }

    #[test]
    fn confirmation_revision_detects_legacy_calibration_changes_and_is_one_time() {
        let mut db = fixture();
        let id = add(&mut db,"A",&device("One")).unwrap()["hardware_id"].as_i64().unwrap();
        let before = binding_snapshot(&mut db,id,"test-machine").unwrap();
        let stale = before["revision"].as_str().unwrap().to_owned();
        db.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        let mut changed = before["mic_cal"].clone();
        changed["In1"]["deviation_value"] = json!("9");
        db.execute("UPDATE input_hardware_table SET mic_cal=?1 WHERE hardware_id=?2", params![changed.to_string(), id]).unwrap();
        assert_eq!(bind(&mut db,id,&device("One"),true,&stale).unwrap_err().0,"STALE_BINDING_CONFIRMATION");
        let after = binding_snapshot(&mut db,id,"test-machine").unwrap();
        assert_eq!(after["mic_cal"]["In1"]["deviation_value"],"9");
        let fresh = after["revision"].as_str().unwrap().to_owned();
        assert_ne!(stale, fresh);
        bind(&mut db,id,&device("One"),true,&fresh).unwrap();
        assert_eq!(bind(&mut db,id,&device("One"),true,&fresh).unwrap_err().0,"STALE_BINDING_CONFIRMATION");
    }

    #[test]
    fn legacy_delete_reinsert_same_id_and_identical_values_invalidates_confirmation() {
        let mut db = fixture();
        let id = add(&mut db,"A",&device("One")).unwrap()["hardware_id"].as_i64().unwrap();
        let old = binding_snapshot(&mut db,id,"test-machine").unwrap()["revision"].as_str().unwrap().to_owned();
        let target = calibration_target(&mut db, id, 0, "test-machine").unwrap();
        db.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        let row: (String,String,String,f64,i64,String,String,String) = db.query_row(
            "SELECT alias,device_name,hostapi,samplerate,channel_count,mic_cal,created_time,updated_time FROM input_hardware_table WHERE hardware_id=?1",
            [id], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?,row.get(6)?,row.get(7)?))).unwrap();
        db.execute("DELETE FROM input_hardware_table WHERE hardware_id=?1",[id]).unwrap();
        db.execute("INSERT INTO input_hardware_table(hardware_id,alias,device_name,hostapi,samplerate,channel_count,mic_cal,created_time,updated_time) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![id,row.0,row.1,row.2,row.3,row.4,row.5,row.6,row.7]).unwrap();
        assert_eq!(bind(&mut db,id,&device("One"),true,&old).unwrap_err().0,"STALE_BINDING_CONFIRMATION");
        assert_eq!(bound_device_id(&db,id,"test-machine").unwrap_err().0,"HARDWARE_REBIND_REQUIRED");
        assert_eq!(
            save_measured_calibration(&mut db, &target, "test-machine", "9.0").unwrap_err().0,
            "HARDWARE_REBIND_REQUIRED"
        );
        let status = binding_snapshot(&mut db, id, "test-machine").unwrap();
        bind(&mut db, id, &device("One"), true, status["revision"].as_str().unwrap()).unwrap();
        assert_eq!(
            save_measured_calibration(&mut db, &target, "test-machine", "9.0").unwrap_err().0,
            "STALE_CALIBRATION_TARGET"
        );
        assert_eq!(read_calibration(&db, id).unwrap(), row.5);
    }

    #[test]
    fn binding_rejects_duplicate_out_of_range_and_nonfinite_calibration() {
        let mut db = fixture();
        let id = add(&mut db,"A",&device("One")).unwrap()["hardware_id"].as_i64().unwrap();
        let initial = binding_snapshot(&mut db,id,"test-machine").unwrap();
        let mut invalid = initial["mic_cal"].clone();
        invalid["In2"]["binding_index"] = json!(0);
        db.execute("UPDATE input_hardware_table SET mic_cal=?1 WHERE hardware_id=?2", params![invalid.to_string(), id]).unwrap();
        let snapshot = binding_snapshot(&mut db,id,"test-machine").unwrap();
        assert_eq!(snapshot["calibration_valid"], false);
        assert_eq!(bind(&mut db,id,&device("One"),true,snapshot["revision"].as_str().unwrap()).unwrap_err().0,"INVALID_CALIBRATION");
        invalid["In2"]["binding_index"] = json!(4);
        db.execute("UPDATE input_hardware_table SET mic_cal=?1 WHERE hardware_id=?2", params![invalid.to_string(), id]).unwrap();
        assert_eq!(binding_snapshot(&mut db,id,"test-machine").unwrap()["calibration_valid"], false);
        invalid["In2"]["binding_index"] = json!(1);
        invalid["In1"]["deviation_value"] = json!("NaN");
        db.execute("UPDATE input_hardware_table SET mic_cal=?1 WHERE hardware_id=?2", params![invalid.to_string(), id]).unwrap();
        assert_eq!(binding_snapshot(&mut db,id,"test-machine").unwrap()["calibration_valid"], false);
    }

    #[test]
    fn oversized_utf8_calibration_is_rejected_before_text_is_returned_and_not_overwritten() {
        let mut db = fixture();
        let id = add(&mut db,"A",&device("One")).unwrap()["hardware_id"].as_i64().unwrap();
        let large = json!({"In1":{"deviation_value":"校".repeat((MAX_CALIBRATION_BYTES as usize / 3) + 1)}}).to_string();
        db.execute("UPDATE input_hardware_table SET mic_cal=?1 WHERE hardware_id=?2", params![large,id]).unwrap();
        let before: i64 = db.query_row("SELECT length(CAST(mic_cal AS BLOB)) FROM input_hardware_table WHERE hardware_id=?1", [id], |row| row.get(0)).unwrap();
        assert!(before > MAX_CALIBRATION_BYTES);
        assert_eq!(binding_snapshot(&mut db,id,"test-machine").unwrap_err().0,"INVALID_CALIBRATION");
        assert_eq!(set_channel_enabled(&mut db,id,0,true).unwrap_err().0,"INVALID_CALIBRATION");
        let revision: String = db.query_row("SELECT revision FROM input_hardware_binding_revision WHERE hardware_id=?1",[id],|row|row.get(0)).unwrap();
        assert_eq!(bind(&mut db,id,&device("One"),true,&revision).unwrap_err().0,"INVALID_CALIBRATION");
        let after: i64 = db.query_row("SELECT length(CAST(mic_cal AS BLOB)) FROM input_hardware_table WHERE hardware_id=?1", [id], |row| row.get(0)).unwrap();
        assert_eq!(before, after);
    }
}
