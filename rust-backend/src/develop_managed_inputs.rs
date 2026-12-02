//! Read-only develop managed-input assets.
//!
//! The stored endpoint descriptor and opaque UID belong to the previous
//! backend. They do not establish a CPAL device identity, availability, or
//! ownership of an input stream.

use std::{collections::BTreeSet, fmt, fmt::Write, path::Path};

use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{json, value::RawValue, Value};
use sha2::{Digest, Sha256};
use windows_sys::Win32::Globalization::{IsNormalizedString, NormalizationC};

use crate::{
    database,
    develop_channel_workbench::{self, RangeState},
};

pub(crate) const MAX_MANAGED_INPUTS: usize = 6;
pub(crate) const MAX_CHANNELS: u16 = 508;
const MAX_V1_CALIBRATION_BYTES: usize = 64 * 1024;
// Migrated corrections can need more decimal digits than their v1 values.
const MAX_CALIBRATION_BYTES: usize = 128 * 1024;
pub(crate) const CALIBRATION_VERSION: u8 = 2;

// A malformed or oversized stored field becomes a wrong SQL type, never
// an empty value or a null that might hide a bad backend UID.
const PROJECTION: &str = "
    hardware_id,
    CASE WHEN typeof(alias)='text' AND length(CAST(alias AS BLOB))<=384 THEN alias END,
    hardware_revision,
    CASE WHEN stable_backend_uid IS NULL THEN NULL
         WHEN typeof(stable_backend_uid)='text' AND length(CAST(stable_backend_uid AS BLOB))<=256
         THEN stable_backend_uid ELSE 0 END,
    CASE WHEN typeof(descriptor_device_name)='text'
         AND length(CAST(descriptor_device_name AS BLOB))<=256 THEN descriptor_device_name END,
    CASE WHEN typeof(descriptor_hostapi_name)='text'
         AND length(CAST(descriptor_hostapi_name AS BLOB))<=256 THEN descriptor_hostapi_name END,
    descriptor_sample_rate_hz,
    descriptor_input_channels,
    calibration_revision,
    CASE WHEN typeof(calibration_json)='text'
         AND length(CAST(calibration_json AS BLOB))<=131072 THEN calibration_json END";

type RpcError = (&'static str, String);
type Result<T> = std::result::Result<T, RpcError>;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct ManagedInputAsset {
    #[serde(serialize_with = "exact_unsigned")]
    pub(crate) hardware_id: u64,
    pub(crate) alias: String,
    #[serde(serialize_with = "exact_unsigned")]
    pub(crate) hardware_revision: u64,
    /// Verbatim identifier supplied by the old backend, never a CPAL ID.
    pub(crate) stable_backend_uid: Option<String>,
    pub(crate) descriptor: StoredEndpointDescriptor,
    #[serde(serialize_with = "exact_unsigned")]
    pub(crate) calibration_revision: u64,
    pub(crate) calibration_sha256: String,
    pub(crate) calibration: CalibrationAsset,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct StoredEndpointDescriptor {
    pub(crate) device_name: String,
    pub(crate) hostapi_name: String,
    pub(crate) sample_rate_hz: f64,
    pub(crate) input_channels: u16,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct CalibrationAsset {
    pub(crate) version: u8,
    pub(crate) channels: Vec<CalibrationChannel>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct CalibrationChannel {
    pub(crate) channel_index: u16,
    pub(crate) trusted: bool,
    #[serde(serialize_with = "exact_unsigned")]
    pub(crate) channel_calibration_revision: u64,
    pub(crate) correction_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) standard_spl: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct FrozenCalibrationChannel {
    pub(crate) channel_index: u16,
    #[serde(serialize_with = "exact_unsigned")]
    pub(crate) channel_calibration_revision: u64,
    pub(crate) correction_db: f64,
}

impl ManagedInputAsset {
    pub(crate) fn is_dyblue(&self) -> bool {
        self.descriptor.hostapi_name.eq_ignore_ascii_case("dyblue")
    }

    /// Project the sorted physical channel references. The caller keeps the
    /// configured WAV column order separately. This only proves calibration
    /// metadata and must be paired with a separately verified native owner.
    pub(crate) fn freeze_referenced_channels(
        &self,
        expected_hardware_revision: u64,
        expected_calibration_revision: u64,
        referenced: &[u16],
    ) -> Result<Vec<FrozenCalibrationChannel>> {
        if self.hardware_revision != expected_hardware_revision
            || self.calibration_revision != expected_calibration_revision
        {
            return Err((
                "MANAGED_INPUT_STALE",
                "受管输入的硬件或校准版本已变化".into(),
            ));
        }
        if referenced.is_empty()
            || referenced.windows(2).any(|pair| pair[0] >= pair[1])
            || referenced
                .last()
                .is_some_and(|&channel| channel >= self.descriptor.input_channels)
        {
            return Err(("INVALID_ARGUMENT", "录音引用的物理通道无效".into()));
        }
        referenced
            .iter()
            .map(|&channel| {
                let raw = self
                    .calibration
                    .channels
                    .get(usize::from(channel))
                    .filter(|entry| entry.channel_index == channel && entry.trusted)
                    .ok_or_else(|| calibration_required(channel))?;
                let correction_db = raw
                    .correction_db
                    .ok_or_else(|| calibration_required(channel))?;
                Ok(FrozenCalibrationChannel {
                    channel_index: channel,
                    channel_calibration_revision: raw.channel_calibration_revision,
                    correction_db,
                })
            })
            .collect()
    }
}

fn calibration_required(channel: u16) -> RpcError {
    (
        "CALIBRATION_REQUIRED",
        format!("物理通道 {} 没有可信的校准", u32::from(channel) + 1),
    )
}

pub(crate) fn list_enriched(path: &Path, data: &Path) -> Result<Value> {
    let files = develop_channel_workbench::lock(data)?;
    files.ensure_v2_migrated(path)?;
    let conn = database::open_device_settings(path, true).map_err(db_error)?;
    let tx = conn.unchecked_transaction().map_err(db_error)?;
    let assets = read_inventory(&tx)?;
    let ranges = files.reconcile(&assets)?;
    let inputs = assets
        .iter()
        .map(|asset| {
            enrich_managed_asset(
                &ranges,
                asset,
                managed_input_in_use(&tx, asset.hardware_id)?,
            )
        })
        .collect::<Result<Vec<_>>>()?;
    tx.commit().map_err(db_error)?;
    Ok(json!({"source":"managed_audio_input_table","inputs":inputs}))
}

pub(crate) fn managed_input_in_use(conn: &Connection, hardware_id: u64) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.test_config_table WHERE input_hardware_device_id=?1)",
        [hardware_id as i64],
        |row| row.get(0),
    )
    .map_err(db_error)
}

pub(crate) fn enrich_managed_asset(
    ranges: &RangeState,
    asset: &ManagedInputAsset,
    in_use: bool,
) -> Result<Value> {
    let mut dto = json!(asset);
    dto["in_use"] = json!(in_use);
    let channel_ranges = ranges.enriched_ranges(asset)?;
    if asset.is_dyblue() {
        dto["dyblue_channel_ranges"] = channel_ranges.clone();
    }
    dto["channel_ranges"] = channel_ranges;
    Ok(dto)
}

#[cfg(test)]
pub(crate) fn inventory(path: &Path) -> Result<Vec<ManagedInputAsset>> {
    let conn = database::open_device_settings(path, true).map_err(db_error)?;
    let tx = conn.unchecked_transaction().map_err(db_error)?;
    let assets = read_inventory(&tx)?;
    tx.commit().map_err(db_error)?;
    Ok(assets)
}

#[cfg(test)]
pub(crate) fn get(path: &Path, hardware_id: i64) -> Result<Option<ManagedInputAsset>> {
    let conn = database::open_device_settings(path, true).map_err(db_error)?;
    let tx = conn.unchecked_transaction().map_err(db_error)?;
    let asset = read_by_hardware_id(&tx, hardware_id)?;
    tx.commit().map_err(db_error)?;
    Ok(asset)
}

/// Use the configuration's own read transaction to freeze the corresponding
/// managed input. Identical IDs in the older hardware table are unrelated.
pub(crate) fn read_by_hardware_id(
    conn: &Connection,
    hardware_id: i64,
) -> Result<Option<ManagedInputAsset>> {
    if hardware_id <= 0 {
        return Err(("INVALID_ARGUMENT", "受管输入 ID 无效".into()));
    }
    require_table(conn)?;
    let mut query = conn
        .prepare(&format!(
            "SELECT {PROJECTION}, EXISTS(SELECT 1 FROM main.managed_audio_input_table AS other
             WHERE other.hardware_id<>a.hardware_id AND
              (other.alias=a.alias COLLATE BINARY
               OR other.stable_backend_uid=a.stable_backend_uid COLLATE BINARY)) AS duplicate_identity
         FROM main.managed_audio_input_table AS a WHERE hardware_id=?1 LIMIT 2",
        ))
        .map_err(db_error)?;
    let mut rows = query.query([hardware_id]).map_err(db_error)?;
    let Some(row) = rows.next().map_err(db_error)? else {
        return Ok(None);
    };
    if row.get::<_, bool>("duplicate_identity").map_err(db_error)? {
        return Err(invalid_asset("受管输入别名或历史后端标识重复"));
    }
    let asset = read_asset(row)?;
    if rows.next().map_err(db_error)?.is_some() {
        return Err(invalid_asset("受管输入 ID 重复"));
    }
    Ok(Some(asset))
}

pub(crate) fn read_inventory(conn: &Connection) -> Result<Vec<ManagedInputAsset>> {
    require_table(conn)?;
    let mut query = conn.prepare(&format!(
        "SELECT {PROJECTION} FROM main.managed_audio_input_table ORDER BY alias COLLATE BINARY, hardware_id LIMIT ?1",
    )).map_err(db_error)?;
    let mut rows = query
        .query(params![MAX_MANAGED_INPUTS + 1])
        .map_err(db_error)?;
    let mut assets = Vec::new();
    let (mut ids, mut aliases, mut uids) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    while let Some(row) = rows.next().map_err(db_error)? {
        if assets.len() == MAX_MANAGED_INPUTS {
            return Err(invalid_asset("受管输入数超过 develop 的 6 台容量"));
        }
        let asset = read_asset(row)?;
        if !ids.insert(asset.hardware_id)
            || !aliases.insert(asset.alias.clone())
            || asset
                .stable_backend_uid
                .as_ref()
                .is_some_and(|uid| !uids.insert(uid.clone()))
        {
            return Err(invalid_asset("受管输入 ID、别名或历史后端标识重复"));
        }
        assets.push(asset);
    }
    Ok(assets)
}

fn require_table(conn: &Connection) -> Result<()> {
    let kind: Option<String> = conn.query_row(
        "SELECT type FROM main.sqlite_schema WHERE name='managed_audio_input_table' COLLATE NOCASE",
        [], |row| row.get(0),
    ).optional().map_err(db_error)?;
    match kind.as_deref() {
        Some("table") => Ok(()),
        None => Err((
            "MANAGED_INPUT_SCHEMA",
            "数据库缺少 develop 的受管输入表".into(),
        )),
        _ => Err(("MANAGED_INPUT_SCHEMA", "受管输入表不是实际数据表".into())),
    }
}

fn read_asset(row: &Row<'_>) -> Result<ManagedInputAsset> {
    let row_error = |error| invalid_asset(format!("受管输入字段无效：{error}"));
    let hardware_id: u64 = row.get(0).map_err(row_error)?;
    let alias: String = row.get(1).map_err(row_error)?;
    let hardware_revision: u64 = row.get(2).map_err(row_error)?;
    let stable_backend_uid: Option<String> = row.get(3).map_err(row_error)?;
    let device_name: String = row.get(4).map_err(row_error)?;
    let hostapi_name: String = row.get(5).map_err(row_error)?;
    let sample_rate_hz: f64 = row.get(6).map_err(row_error)?;
    let input_channels: u16 = row.get(7).map_err(row_error)?;
    let calibration_revision: u64 = row.get(8).map_err(row_error)?;
    let canonical_calibration = row
        .get_ref(9)
        .map_err(row_error)?
        .as_str()
        .map_err(|_| invalid_asset("缺少有效的规范校准 JSON"))?;
    if hardware_id == 0 || hardware_revision == 0 {
        return Err(invalid_asset("受管输入 ID 或硬件版本无效"));
    }
    if alias != alias.trim_matches(python_whitespace)
        || !(1..=96).contains(&alias.chars().count())
        || alias.len() > 384
        || !is_nfc(&alias)
    {
        return Err(invalid_asset("受管输入别名不符合 develop 规范"));
    }
    if stable_backend_uid.as_ref().is_some_and(|uid| {
        !(1..=256).contains(&uid.len())
            || uid != uid.trim_matches(python_whitespace)
            || uid.chars().any(char::is_control)
    }) {
        return Err(invalid_asset("历史稳定设备标识无效"));
    }
    if [device_name.as_str(), hostapi_name.as_str()]
        .into_iter()
        .any(|name| !(1..=256).contains(&name.len()) || !is_nfc(name))
        || !sample_rate_hz.is_finite()
        || sample_rate_hz <= 0.0
        || !(1..=MAX_CHANNELS).contains(&input_channels)
    {
        return Err(invalid_asset("输入设备描述、采样率或通道数无效"));
    }
    let calibration = parse_calibration_json(canonical_calibration, input_channels)?;
    Ok(ManagedInputAsset {
        hardware_id,
        alias,
        hardware_revision,
        stable_backend_uid,
        descriptor: StoredEndpointDescriptor {
            device_name,
            hostapi_name,
            sample_rate_hz,
            input_channels,
        },
        calibration_revision,
        calibration_sha256: format!("{:x}", Sha256::digest(canonical_calibration.as_bytes())),
        calibration,
    })
}

pub(crate) fn python_whitespace(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '\u{001c}'..='\u{001f}')
}

fn is_nfc(text: &str) -> bool {
    let wide: Vec<_> = text.encode_utf16().collect();
    // The nonempty bounded slice owns the source units for the entire call,
    // and a positive length makes normalization independent of a terminator.
    unsafe { IsNormalizedString(NormalizationC, wide.as_ptr(), wide.len() as i32) != 0 }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyCalibration {
    version: u8,
    channels: Vec<LegacyChannel>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyChannel {
    channel_index: u16,
    trusted: bool,
    channel_calibration_revision: i64,
    correction_db: Option<Box<RawValue>>,
    #[serde(default)]
    standard_spl: Option<Box<RawValue>>,
}

pub(crate) fn parse_calibration_json(raw: &str, input_channels: u16) -> Result<CalibrationAsset> {
    if raw.len() > MAX_CALIBRATION_BYTES || !(1..=MAX_CHANNELS).contains(&input_channels) {
        return Err(invalid_asset("校准 JSON 超出容量或物理通道数无效"));
    }
    let legacy: LegacyCalibration = serde_json::from_str(raw)
        .map_err(|error| invalid_asset(format!("无法解析校准 JSON：{error}")))?;
    if !matches!(legacy.version, 1 | CALIBRATION_VERSION)
        || (legacy.version == 1 && raw.len() > MAX_V1_CALIBRATION_BYTES)
        || legacy.channels.len() != usize::from(input_channels)
    {
        return Err(invalid_asset("校准版本或通道数量与设备描述不符"));
    }
    let mut channels = Vec::with_capacity(legacy.channels.len());
    for (index, entry) in legacy.channels.into_iter().enumerate() {
        if usize::from(entry.channel_index) != index {
            return Err(invalid_asset("校准通道须从 0 开始连续并按顺序保存"));
        }
        let revision = u64::try_from(entry.channel_calibration_revision)
            .map_err(|_| invalid_asset("物理通道校准版本无效"))?;
        let correction_db = match (entry.trusted, entry.correction_db.as_deref()) {
            (false, None) => None,
            (true, Some(value)) => {
                let limit = if legacy.version == 1 { 400.0 } else { 520.0 };
                let correction = value
                    .get()
                    .parse::<f64>()
                    .ok()
                    .filter(|value| (-limit..=limit).contains(value))
                    .ok_or_else(|| {
                        invalid_asset(format!("可信通道须有有限的 -{limit} 至 {limit} dB 修正值"))
                    })?;
                Some(correction)
            }
            _ => return Err(invalid_asset("校准可信状态与通道修正值不一致")),
        };
        let standard_spl = entry
            .standard_spl
            .as_deref()
            .map(|value| {
                value
                    .get()
                    .parse::<f64>()
                    .ok()
                    .filter(|spl| entry.trusted && spl.is_finite() && *spl > 0.0)
                    .ok_or_else(|| invalid_asset("标准声压须为可信通道的有限正数"))
            })
            .transpose()?;
        channels.push(CalibrationChannel {
            channel_index: entry.channel_index,
            trusted: entry.trusted,
            channel_calibration_revision: revision,
            correction_db,
            standard_spl,
        });
    }
    if encode_calibration_version(legacy.version, &channels) != raw {
        return Err(invalid_asset("校准 JSON 未使用 develop 的规范表示"));
    }
    Ok(CalibrationAsset {
        version: legacy.version,
        channels,
    })
}

/// Python's frozen calibration format uses an integer revision in storage,
/// rather than the exact decimal-string revision the UI receives.
pub(crate) fn encode_calibration_json(channels: &[CalibrationChannel]) -> String {
    encode_calibration_version(CALIBRATION_VERSION, channels)
}

fn encode_calibration_version(version: u8, channels: &[CalibrationChannel]) -> String {
    let mut canonical = format!(r#"{{"version":{version},"channels":["#);
    for (index, channel) in channels.iter().enumerate() {
        if index != 0 {
            canonical.push(',');
        }
        write!(&mut canonical,
            r#"{{"channel_index":{},"trusted":{},"channel_calibration_revision":{},"correction_db":"#,
            channel.channel_index, channel.trusted, channel.channel_calibration_revision,
        ).expect("writing JSON to a string");
        if let Some(value) = channel.correction_db {
            write_python_float(&mut canonical, value);
        } else {
            canonical.push_str("null");
        }
        if let Some(value) = channel.standard_spl {
            canonical.push_str(r#","standard_spl":"#);
            write_python_float(&mut canonical, value);
        }
        canonical.push('}');
    }
    canonical.push_str("]}");
    canonical
}

fn write_python_float(output: &mut String, value: f64) {
    // Within the supported dB range, Rust and CPython use the same shortest
    // finite decimal and scientific threshold. CPython pads the exponent
    // to at least two digits and always writes an explicit exponent sign.
    let shortest = format!("{value:?}");
    if let Some((mantissa, exponent)) = shortest.split_once('e') {
        let exponent = exponent
            .parse::<i32>()
            .expect("finite float formatter exponent");
        write!(output, "{mantissa}e{exponent:+03}").expect("writing JSON to a string");
    } else {
        output.push_str(&shortest);
    }
}

fn exact_unsigned<S: Serializer>(
    value: &u64,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.serialize_str(&value.to_string())
}

fn invalid_asset(detail: impl Into<String>) -> RpcError {
    ("MANAGED_INPUT_INVALID", detail.into())
}

fn db_error(error: impl fmt::Display) -> RpcError {
    (
        "DATABASE_ERROR",
        format!("无法读取 develop 受管输入：{error}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const HARDWARE_ID: i64 = 9_007_199_254_740_993;
    const HARDWARE_REVISION: i64 = 9_007_199_254_740_995;
    const CALIBRATION_REVISION: i64 = 9_007_199_254_740_997;
    #[test]
    fn v2_accepts_migrated_correction_extremes_without_widening_v1() {
        for db in [-520.0, 520.0] {
            let v1 = CALIBRATION.replace("-1.25", &format!("{db:.1}"));
            let v2 = v1.replacen("\"version\":1", "\"version\":2", 1);
            assert!(parse_calibration_json(&v1, 2).is_err());
            let parsed = parse_calibration_json(&v2, 2).unwrap();
            assert_eq!(parsed.version, 2);
            assert_eq!(parsed.channels[0].correction_db, Some(db));
            assert_eq!(encode_calibration_json(&parsed.channels), v2);
        }
    }

    #[test]
    fn v2_keeps_large_legacy_assets_when_migration_expands_decimal_values() {
        let mut channels: Vec<_> = (0..MAX_CHANNELS)
            .map(|channel_index| CalibrationChannel {
                channel_index,
                trusted: true,
                channel_calibration_revision: 9_999_999_999_999,
                correction_db: Some(-1.25),
                standard_spl: Some(94.0),
            })
            .collect();
        let legacy = encode_calibration_version(1, &channels);
        assert!(parse_calibration_json(&legacy, MAX_CHANNELS).is_ok());
        for channel in &mut channels {
            channel.correction_db = channel.correction_db.map(|db| db - 20.0 * 0.5_f64.log10());
        }
        let migrated = encode_calibration_json(&channels);
        assert!(migrated.len() > MAX_V1_CALIBRATION_BYTES);
        assert!(parse_calibration_json(&migrated, MAX_CHANNELS).is_ok());
        assert!(parse_calibration_json(
            &migrated.replacen("\"version\":2", "\"version\":1", 1),
            MAX_CHANNELS
        )
        .is_err());
    }

    const CALIBRATION: &str = concat!(
        r#"{"version":1,"channels":[{"channel_index":0,"trusted":true,"#,
        r#""channel_calibration_revision":2,"correction_db":-1.25},"#,
        r#"{"channel_index":1,"trusted":false,"channel_calibration_revision":3,"correction_db":null}]}"#,
    );

    fn install_schema(conn: &Connection) {
        conn.execute_batch(
            "CREATE TABLE managed_audio_input_table(
                hardware_id INTEGER PRIMARY KEY AUTOINCREMENT,alias TEXT NOT NULL UNIQUE,
                hardware_revision INTEGER NOT NULL,stable_backend_uid TEXT UNIQUE,
                descriptor_device_name TEXT NOT NULL,descriptor_hostapi_name TEXT NOT NULL,
                descriptor_sample_rate_hz REAL NOT NULL,descriptor_input_channels INTEGER NOT NULL,
                calibration_revision INTEGER NOT NULL,calibration_json TEXT NOT NULL,
                created_time TEXT NOT NULL,updated_time TEXT NOT NULL
             );
             CREATE TABLE input_hardware_table(hardware_id INTEGER PRIMARY KEY, device_name TEXT);
             CREATE TABLE test_config_table(input_hardware_device_id INTEGER);
             INSERT INTO input_hardware_table VALUES(9007199254740993,'同号的旧表记录');",
        )
        .unwrap();
    }

    fn seed(conn: &Connection, id: i64, alias: &str, uid: Option<&str>) {
        conn.execute(
            "INSERT INTO managed_audio_input_table VALUES(?1,?2,?3,?4,'阵列 microphone','Windows WASAPI',
                48000,2,?5,?6,'2026-11-22 10:00:00','2026-11-22 10:00:00')",
            params![id,alias,HARDWARE_REVISION,uid,CALIBRATION_REVISION,CALIBRATION],
        ).unwrap();
    }

    #[test]
    fn projects_the_develop_asset_without_resolving_a_same_id_legacy_endpoint() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("disposable-config.db");
        let conn = Connection::open(&path).unwrap();
        install_schema(&conn);
        seed(
            &conn,
            HARDWARE_ID,
            "É 号声卡",
            Some("legacy-portaudio-opaque-id"),
        );
        let before = conn
            .pragma_query_value(None, "schema_version", |row| row.get::<_, i64>(0))
            .unwrap();
        let dto = list_enriched(&path, temp.path()).unwrap();
        let first = &dto["inputs"][0];
        assert_eq!(dto["source"], "managed_audio_input_table");
        assert_eq!(first["hardware_id"], HARDWARE_ID.to_string());
        assert_eq!(first["hardware_revision"], HARDWARE_REVISION.to_string());
        assert_eq!(
            first["calibration_revision"],
            CALIBRATION_REVISION.to_string()
        );
        assert_eq!(first["stable_backend_uid"], "legacy-portaudio-opaque-id");
        assert_eq!(
            first["descriptor"],
            json!({"device_name":"阵列 microphone","hostapi_name":"Windows WASAPI",
            "sample_rate_hz":48000.0,"input_channels":2})
        );
        assert_eq!(
            first["calibration"]["channels"][0],
            json!({"channel_index":0,"trusted":true,
            "channel_calibration_revision":"2","correction_db":-1.25})
        );
        assert_eq!(first["calibration"]["version"], 2);
        let migrated = CALIBRATION.replacen("\"version\":1", "\"version\":2", 1);
        assert_eq!(
            first["calibration_sha256"],
            format!("{:x}", Sha256::digest(migrated.as_bytes()))
        );
        assert!(!dto.to_string().contains("同号的旧表记录"));
        assert!(!dto.to_string().contains("cpal_device_id"));
        assert!(get(&path, 99).unwrap().is_none());
        assert_eq!(
            conn.pragma_query_value(None, "schema_version", |row| row.get::<_, i64>(0))
                .unwrap(),
            before
        );

        let asset = get(&path, HARDWARE_ID).unwrap().unwrap();
        let frozen = asset
            .freeze_referenced_channels(HARDWARE_REVISION as u64, CALIBRATION_REVISION as u64, &[0])
            .unwrap();
        assert_eq!(frozen[0].correction_db, -1.25);
        assert_eq!(frozen[0].channel_calibration_revision, 2);
        assert_eq!(
            asset
                .freeze_referenced_channels(
                    HARDWARE_REVISION as u64,
                    CALIBRATION_REVISION as u64,
                    &[1]
                )
                .unwrap_err()
                .0,
            "CALIBRATION_REQUIRED"
        );
        assert_eq!(
            asset
                .freeze_referenced_channels(
                    HARDWARE_REVISION as u64,
                    (CALIBRATION_REVISION - 1) as u64,
                    &[0]
                )
                .unwrap_err()
                .0,
            "MANAGED_INPUT_STALE"
        );
        assert_eq!(
            asset
                .freeze_referenced_channels(
                    HARDWARE_REVISION as u64,
                    CALIBRATION_REVISION as u64,
                    &[0, 0]
                )
                .unwrap_err()
                .0,
            "INVALID_ARGUMENT"
        );
    }

    #[test]
    fn exact_lookup_rejects_bad_asset_fields_without_borrowing_from_other_tables() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE input_hardware_table(hardware_id INTEGER PRIMARY KEY);")
            .unwrap();
        assert_eq!(
            read_by_hardware_id(&conn, 1).unwrap_err().0,
            "MANAGED_INPUT_SCHEMA"
        );
        conn.execute_batch("DROP TABLE input_hardware_table;")
            .unwrap();
        install_schema(&conn);
        seed(&conn, 1, "真实别名", None);
        seed(&conn, 2, "e\u{0301}", None);
        assert_eq!(
            read_inventory(&conn).unwrap_err().0,
            "MANAGED_INPUT_INVALID"
        );
        assert_eq!(
            read_by_hardware_id(&conn, 2).unwrap_err().0,
            "MANAGED_INPUT_INVALID"
        );
        assert!(read_by_hardware_id(&conn, 1)
            .unwrap()
            .unwrap()
            .stable_backend_uid
            .is_none());
        conn.execute(
            "UPDATE managed_audio_input_table SET stable_backend_uid=' padded' WHERE hardware_id=1",
            [],
        )
        .unwrap();
        assert_eq!(
            read_by_hardware_id(&conn, 1).unwrap_err().0,
            "MANAGED_INPUT_INVALID"
        );
        conn.execute("UPDATE managed_audio_input_table SET stable_backend_uid=NULL,descriptor_sample_rate_hz=0 WHERE hardware_id=1",[]).unwrap();
        assert_eq!(
            read_by_hardware_id(&conn, 1).unwrap_err().0,
            "MANAGED_INPUT_INVALID"
        );
        conn.execute("UPDATE managed_audio_input_table SET descriptor_sample_rate_hz=48000,hardware_revision=0 WHERE hardware_id=1",[]).unwrap();
        assert_eq!(
            read_by_hardware_id(&conn, 1).unwrap_err().0,
            "MANAGED_INPUT_INVALID"
        );
    }

    fn one_channel(trusted: bool, correction: &str) -> String {
        format!(
            r#"{{"version":1,"channels":[{{"channel_index":0,"trusted":{trusted},"channel_calibration_revision":0,"correction_db":{correction}}}]}}"#
        )
    }

    #[test]
    fn accepts_python_float_spelling_and_rejects_noncanonical_json() {
        for canonical in [
            "-400.0",
            "400.0",
            "0.0001",
            "-0.0",
            "1e-06",
            "5e-324",
            "2.2250738585072014e-308",
        ] {
            let saved = parse_calibration_json(&one_channel(true, canonical), 1).unwrap();
            assert_eq!(
                saved.channels[0].correction_db.unwrap().to_bits(),
                canonical.parse::<f64>().unwrap().to_bits()
            );
        }
        for invalid in [
            "0", "-400", "400.001", "1e-6", "1e-006", "0.000001", "null", "NaN", "true",
            "\"-1.0\"", "0.00",
        ] {
            assert!(
                parse_calibration_json(&one_channel(true, invalid), 1).is_err(),
                "{invalid}"
            );
        }
        assert!(parse_calibration_json(&one_channel(false, "0.0"), 1).is_err());
        assert!(parse_calibration_json(&one_channel(false, "null"), 1).is_ok());
        assert!(parse_calibration_json(&one_channel(false, "null"), 2).is_err());
        assert!(parse_calibration_json(&one_channel(false, "null"), 509).is_err());
        assert!(parse_calibration_json(
            &one_channel(false, "null").replace(
                r#""channel_index":0"#,
                r#""channel_index":0,"channel_index":0"#
            ),
            1
        )
        .is_err());
        assert!(parse_calibration_json(
            &one_channel(false, "null").replace(r#","correction_db":null"#, ""),
            1
        )
        .is_err());
        assert!(parse_calibration_json(&format!(" {}", one_channel(false, "null")), 1).is_err());
        assert!(parse_calibration_json(
            &CALIBRATION.replace(
                r#""channels":[{"channel_index":0"#,
                r#""channels":[{"channel_index":1"#
            ),
            2
        )
        .is_err());
    }

    #[test]
    fn reference_spl_is_additive_in_canonical_calibration_json() {
        let historical = parse_calibration_json(CALIBRATION, 2).unwrap();
        assert_eq!(
            encode_calibration_version(historical.version, &historical.channels),
            CALIBRATION
        );

        let measured = CALIBRATION.replace(
            r#""correction_db":-1.25}"#,
            r#""correction_db":-1.25,"standard_spl":114.0}"#,
        );
        let saved = parse_calibration_json(&measured, 2).unwrap();
        assert_eq!(
            encode_calibration_version(saved.version, &saved.channels),
            measured
        );
        assert_eq!(json!(saved)["channels"][0]["standard_spl"], 114.0);
        assert!(json!(saved)["channels"][1].get("standard_spl").is_none());
        for invalid in ["0.0", "-94.0", "1e+999", "true", r#""94.0""#] {
            assert!(parse_calibration_json(&measured.replace("114.0", invalid), 2).is_err());
        }
        assert!(parse_calibration_json(
            &CALIBRATION.replace("null}", r#"null,"standard_spl":94.0}"#),
            2,
        )
        .is_err());
    }

    #[test]
    fn inventory_enforces_the_develop_six_asset_limit() {
        let conn = Connection::open_in_memory().unwrap();
        install_schema(&conn);
        for index in 1..=6 {
            seed(&conn, index, &format!("设备 {index}"), None);
        }
        assert_eq!(read_inventory(&conn).unwrap().len(), 6);
        seed(&conn, 7, "超过上限", None);
        assert_eq!(
            read_inventory(&conn).unwrap_err().0,
            "MANAGED_INPUT_INVALID"
        );
    }
}
