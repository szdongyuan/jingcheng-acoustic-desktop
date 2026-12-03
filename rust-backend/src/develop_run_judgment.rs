//! Revision-bound manual judgment of a develop run.
//!
//! Verifying a selected result and updating the judgment are separate. The
//! result file stays pinned across the short write, which compares the
//! original attempt and every relevant row fact again before committing.

use std::{
    collections::HashSet,
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Read},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    sync::{Mutex, OnceLock},
    time::{Duration, SystemTime},
};

use flate2::bufread::ZlibDecoder;
use jingchen_backend::anchored_wav::AnchoredDirectory;
use rusqlite::{
    limits::Limit, named_params, params, Connection, OpenFlags, OptionalExtension,
    TransactionBehavior,
};
use serde::{
    de::{DeserializeOwned, IgnoredAny, MapAccess, Visitor},
    Deserialize,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
};

use crate::develop_run_history::schema_version;
use crate::fault_types::normalize_fault_types;

pub(crate) const MAX_DB_RESULT_BYTES: i64 = 1024 * 1024;
const MAX_RAW_ARTIFACT_BYTES: u64 = 256 * 1024 * 1024;
const MAX_COMPRESSED_ARTIFACT_BYTES: u64 = MAX_RAW_ARTIFACT_BYTES + 1024 * 1024;
const ARTIFACT_SCHEMA: &str = "analysis-result-artifact/v1";

type RpcError = (&'static str, String);
type Result<T> = std::result::Result<T, RpcError>;

#[path = "develop_archive_faults.rs"]
pub(crate) mod archive_faults;

#[derive(PartialEq, Eq)]
struct Expected {
    causal_revision: i64,
    manual_judgment_revision: Option<i64>,
    latest_successful_attempt_id: String,
}

struct Request<'a> {
    run_id: &'a str,
    expected: Expected,
    judgment: &'a str,
    fault_type: Option<&'a str>,
}

impl<'a> Request<'a> {
    fn read(params: &'a Value) -> Result<Self> {
        let run_id = request_id(params)?;
        let expected = &params["expected"];
        let causal_revision = positive_revision(&expected["causal_revision"])
            .ok_or_else(|| invalid("缺少有效的因果版本"))?;
        let manual_judgment_revision = match expected.get("manual_judgment_revision") {
            Some(Value::Null) => None,
            Some(value) => {
                Some(positive_revision(value).ok_or_else(|| invalid("人工判定版本无效"))?)
            }
            None => return Err(invalid("缺少人工判定版本")),
        };
        let latest_successful_attempt_id = expected["latest_successful_attempt_id"]
            .as_str()
            .filter(|value| develop_uuid(value))
            .ok_or_else(|| invalid("缺少最近成功分析编号"))?
            .to_owned();
        let judgment = params["judgment"]
            .as_str()
            .filter(|value| matches!(*value, "PASS" | "FAIL"))
            .ok_or_else(|| invalid("判定须为 PASS 或 FAIL"))?;
        let fault_type = match params.get("fault_type") {
            Some(Value::Null) => None,
            Some(Value::String(value)) if !value.is_empty() && value.len() <= 128 => {
                Some(value.as_str())
            }
            _ => return Err(invalid("故障类型须为有效名称或空值")),
        };
        Ok(Self {
            run_id,
            expected: Expected {
                causal_revision,
                manual_judgment_revision,
                latest_successful_attempt_id,
            },
            judgment,
            fault_type,
        })
    }
}

#[allow(dead_code)]
pub(crate) fn target(db_path: &Path, params: &Value) -> Result<Value> {
    target_with_cancellation(db_path, params, || false)
}

pub(crate) fn target_with_cancellation(
    db_path: &Path,
    params: &Value,
    cancelled: impl Fn() -> bool,
) -> Result<Value> {
    check_cancelled(&cancelled)?;
    let id = request_id(params)?;
    let mut conn = open(db_path, false)?;
    let facts = read_snapshot(&mut conn, id)?;
    let _result = verify_result(db_path, &facts, &cancelled)?;
    check_cancelled(&cancelled)?;
    if read_snapshot(&mut conn, id)? != facts {
        return Err(stale());
    }
    Ok(facts.target_wire(id))
}

#[allow(dead_code)]
pub(crate) fn judge(db_path: &Path, params: &Value) -> Result<Value> {
    judge_with_cancellation(db_path, params, || false)
}

pub(crate) fn judge_with_cancellation(
    db_path: &Path,
    params: &Value,
    cancelled: impl Fn() -> bool,
) -> Result<Value> {
    let prepared = prepare_judgment(db_path, params, &cancelled)?;
    commit(prepared, cancelled)
}

pub(crate) struct PreparedJudgment<'a> {
    conn: Connection,
    request: Request<'a>,
    facts: Facts,
    _result: Option<PinnedArtifact>,
}

pub(crate) fn prepare_judgment<'a>(
    db_path: &Path,
    params: &'a Value,
    cancelled: impl Fn() -> bool,
) -> Result<PreparedJudgment<'a>> {
    check_cancelled(&cancelled)?;
    let request = Request::read(params)?;
    let mut conn = open(db_path, true)?;
    let facts = read_snapshot(&mut conn, request.run_id)?;
    if request.expected != facts.expected {
        return Err(stale());
    }
    let valid_fault = match (request.judgment, request.fault_type) {
        ("PASS", None) => true,
        ("FAIL", None) => facts.fault_types.is_empty(),
        ("FAIL", Some(name)) => facts.fault_types.iter().any(|value| value == name),
        _ => false,
    };
    if !valid_fault {
        return Err((
            "MANUAL_FAULT_TYPE_MISMATCH",
            "故障类型与运行时冻结的配置不符".into(),
        ));
    }
    let result = verify_result(db_path, &facts, &cancelled)?;
    check_cancelled(&cancelled)?;
    Ok(PreparedJudgment {
        conn,
        request,
        facts,
        _result: result,
    })
}

pub(crate) fn commit(
    mut prepared: PreparedJudgment<'_>,
    cancelled: impl Fn() -> bool,
) -> Result<Value> {
    check_cancelled(&cancelled)?;
    apply(
        &mut prepared.conn,
        &prepared.request,
        prepared.facts,
        &cancelled,
    )
}

fn open(path: &Path, writable: bool) -> Result<Connection> {
    if !path.is_absolute() {
        return Err(invalid("运行历史需要绝对数据库路径"));
    }
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            (
                "RUN_HISTORY_DATABASE_MISSING",
                "未找到独立运行数据库".into(),
            )
        } else {
            db_error(error)
        }
    })?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(("RUN_HISTORY_DATABASE", "运行数据库必须是普通文件".into()));
    }
    let access = if writable {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let conn = Connection::open_with_flags(
        path,
        access | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(db_error)?;
    conn.busy_timeout(Duration::from_millis(125))
        .map_err(db_error)?;
    conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, 4 * 1024 * 1024);
    conn.pragma_update(None, "foreign_keys", true)
        .map_err(db_error)?;
    if writable {
        conn.pragma_update(Some(rusqlite::DatabaseName::Main), "synchronous", "EXTRA")
            .map_err(db_error)?;
    }
    Ok(conn)
}

fn positive_revision(value: &Value) -> Option<i64> {
    let wire = value.as_str()?;
    let number = wire.parse::<i64>().ok()?;
    (number > 0 && number.to_string() == wire).then_some(number)
}

fn request_id(params: &Value) -> Result<&str> {
    params["run_id"]
        .as_str()
        .filter(|value| develop_run_id(value))
        .ok_or_else(|| invalid("运行编号无效"))
}

pub(crate) fn develop_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes[14] == b'4'
        && matches!(bytes[19], b'8' | b'9' | b'a' | b'b')
        && bytes
            .iter()
            .copied()
            .enumerate()
            .all(|(index, byte)| match index {
                8 | 13 | 18 | 23 => byte == b'-',
                _ => is_hex(byte),
            })
}

pub(crate) fn sanitize_run_sn_token(raw: Option<&str>) -> String {
    let trimmed = raw.map(str::trim).unwrap_or("");
    let mut mapped = String::with_capacity(trimmed.len().min(64));
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' {
            mapped.push(ch);
        } else if !mapped.ends_with('_') {
            mapped.push('_');
        }
    }
    let stripped = mapped.trim_start_matches(['_', '-']).trim_end_matches('_');
    let truncated = &stripped[..stripped.len().min(48)];
    let token = truncated.trim_end_matches('_');
    if token.is_empty() {
        "NOSN".to_owned()
    } else {
        token.to_owned()
    }
}

pub(crate) fn develop_run_id(value: &str) -> bool {
    develop_uuid(value) || canonical_readable_run_id(value)
}

pub(crate) fn canonical_readable_run_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    // Suffix `_\d{8}_\d{6}_[A-Z0-9]{6}` is 23 bytes; `<SN_TOKEN>` is 1..=48 bytes -> 24..=71 bytes.
    if !(24..=71).contains(&bytes.len()) {
        return false;
    }
    let sn_end = bytes.len() - 23;
    if !(1..=48).contains(&sn_end)
        || !bytes[0].is_ascii_alphanumeric()
        || !bytes[1..sn_end]
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        || bytes[sn_end] != b'_'
        || bytes[sn_end + 9] != b'_'
        || bytes[sn_end + 16] != b'_'
    {
        return false;
    }
    let date_bytes = &bytes[sn_end + 1..sn_end + 9];
    let time_bytes = &bytes[sn_end + 10..sn_end + 16];
    let rand_bytes = &bytes[sn_end + 17..];
    if !date_bytes.iter().all(u8::is_ascii_digit)
        || !time_bytes.iter().all(u8::is_ascii_digit)
        || !rand_bytes
            .iter()
            .all(|&b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return false;
    }
    let parse_num = |slice: &[u8]| -> u32 {
        slice
            .iter()
            .fold(0u32, |acc, &b| acc * 10 + u32::from(b - b'0'))
    };
    let year = parse_num(&date_bytes[0..4]);
    let month = parse_num(&date_bytes[4..6]);
    let day = parse_num(&date_bytes[6..8]);
    let hour = parse_num(&time_bytes[0..2]);
    let minute = parse_num(&time_bytes[2..4]);
    let second = parse_num(&time_bytes[4..6]);
    if !(1..=9999).contains(&year) || !(1..=12).contains(&month) {
        return false;
    }
    let is_leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap {
                29
            } else {
                28
            }
        }
        _ => return false,
    };
    (1..=max_day).contains(&day) && hour <= 23 && minute <= 59 && second <= 60
}

const RAND6_ALPHABET: &[u8; 36] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";

pub(crate) fn draw_rand6() -> std::result::Result<[u8; 6], String> {
    let mut out = [0u8; 6];
    let mut filled = 0usize;
    let mut buf = [0u8; 16];
    while filled < 6 {
        getrandom::fill(&mut buf).map_err(|e| format!("无法读取系统安全随机数：{e}"))?;
        for &byte in &buf {
            // 252 == 36 * 7: reject 252..=255 for zero modulo bias across [0-9A-Z].
            if byte < 252 {
                out[filled] = RAND6_ALPHABET[usize::from(byte % 36)];
                filled += 1;
                if filled == 6 {
                    break;
                }
            }
        }
    }
    Ok(out)
}

fn format_utc8_timestamp(now: SystemTime) -> std::result::Result<String, String> {
    let secs = match now.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).map_err(|_| "系统时间超出支持范围".to_owned())?,
        Err(e) => {
            let neg = i64::try_from(e.duration().as_secs())
                .map_err(|_| "系统时间超出支持范围".to_owned())?;
            -neg
        }
    };
    let utc8_secs = secs
        .checked_add(8 * 3600)
        .ok_or_else(|| "系统时间超出支持范围".to_owned())?;
    let days = utc8_secs.div_euclid(86_400);
    let sec_of_day = utc8_secs.rem_euclid(86_400);
    let hour = sec_of_day / 3600;
    let minute = (sec_of_day % 3600) / 60;
    let second = sec_of_day % 60;
    // Howard Hinnant's civil_from_days algorithm (exact proleptic Gregorian calendar).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    if !(1..=9999).contains(&year) {
        return Err("系统时间年份超出支持范围".into());
    }
    Ok(format!(
        "{year:04}{month:02}{day:02}_{hour:02}{minute:02}{second:02}"
    ))
}

#[allow(dead_code)]
pub(crate) fn generate_develop_run_id(
    sn: Option<&str>,
    now: SystemTime,
) -> std::result::Result<String, String> {
    let token = sanitize_run_sn_token(sn);
    let ts = format_utc8_timestamp(now)?;
    let rand6 = draw_rand6()?;
    let rand_str = std::str::from_utf8(&rand6).expect("ASCII [0-9A-Z]");
    Ok(format!("{token}_{ts}_{rand_str}"))
}

static IN_FLIGHT_RUN_IDS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn in_flight_run_ids() -> &'static Mutex<HashSet<String>> {
    IN_FLIGHT_RUN_IDS.get_or_init(|| Mutex::new(HashSet::new()))
}

#[derive(Debug)]
pub(crate) struct RunIdReservation {
    run_id: String,
    upper_key: String,
}

impl RunIdReservation {
    pub(crate) fn run_id(&self) -> &str {
        &self.run_id
    }
}

impl Drop for RunIdReservation {
    fn drop(&mut self) {
        let mut set = in_flight_run_ids()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set.remove(&self.upper_key);
    }
}

pub(crate) fn reserve_unique_run_id(
    run_db_path: &Path,
    sn: Option<&str>,
    check_import_audio: bool,
) -> Result<RunIdReservation> {
    reserve_unique_run_id_at(
        run_db_path,
        sn,
        SystemTime::now(),
        check_import_audio,
        draw_rand6,
    )
}

pub(crate) fn reserve_unique_run_id_at(
    run_db_path: &Path,
    sn: Option<&str>,
    now: SystemTime,
    check_import_audio: bool,
    mut draw: impl FnMut() -> std::result::Result<[u8; 6], String>,
) -> Result<RunIdReservation> {
    let mut in_flight = in_flight_run_ids()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let token = sanitize_run_sn_token(sn);
    let ts = format_utc8_timestamp(now).map_err(|msg| ("RUN_ID_CLOCK", msg))?;
    for _ in 0..1024 {
        let rand6 = draw().map_err(|msg| ("RUN_ID_CSPRNG", msg))?;
        if !rand6
            .iter()
            .all(|&b| b.is_ascii_uppercase() || b.is_ascii_digit())
        {
            return Err(("RUN_ID_CSPRNG", "生成的运行随机码不是大写字母或数字".into()));
        }
        let rand_str = std::str::from_utf8(&rand6).expect("ASCII [0-9A-Z]");
        let candidate = format!("{token}_{ts}_{rand_str}");
        let upper = candidate.to_ascii_uppercase();
        if in_flight.contains(&upper) {
            continue;
        }
        if run_id_exists_in_db(run_db_path, &candidate)? {
            continue;
        }
        if check_import_audio && import_artifact_exists(run_db_path, &candidate, &upper)? {
            continue;
        }
        in_flight.insert(upper.clone());
        return Ok(RunIdReservation {
            run_id: candidate,
            upper_key: upper,
        });
    }
    Err(("RUN_ID_EXHAUSTED", "无法分配不冲突的运行编号".into()))
}

fn run_id_exists_in_db(run_db_path: &Path, candidate: &str) -> Result<bool> {
    if !run_db_path.is_absolute() {
        return Ok(false);
    }
    let metadata = match fs::symlink_metadata(run_db_path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(db_error(error)),
    };
    if !metadata.is_file() || metadata.len() == 0 {
        return Ok(false);
    }
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(("RUN_HISTORY_DATABASE", "运行数据库必须是普通文件".into()));
    }
    let conn = Connection::open_with_flags(
        run_db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(db_error)?;
    conn.busy_timeout(Duration::from_millis(250))
        .map_err(db_error)?;
    let has_run_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type='table' AND name='run')",
            [],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    if !has_run_table {
        return Ok(false);
    }
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.run WHERE LOWER(run_id) = LOWER(?1) LIMIT 1)",
        [candidate],
        |row| row.get(0),
    )
    .map_err(db_error)
}

fn import_artifact_exists(run_db_path: &Path, candidate: &str, upper: &str) -> Result<bool> {
    if !run_db_path.is_absolute() {
        return Ok(false);
    }
    let Some(parent) = run_db_path.parent() else {
        return Ok(false);
    };
    let run_audio = parent.join("run_audio");
    match fs::symlink_metadata(&run_audio) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(db_error(error)),
    }
    for direct in [
        run_audio.join(format!("{candidate}.wav")),
        run_audio.join(format!(".import-{candidate}.json")),
    ] {
        match fs::symlink_metadata(&direct) {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(db_error(error)),
        }
    }
    let wav_upper = format!("{upper}.WAV");
    let witness_upper = format!(".IMPORT-{upper}.JSON");
    let staged_prefix = format!(".IMPORT-{upper}-");
    for entry in fs::read_dir(&run_audio).map_err(db_error)? {
        let entry = entry.map_err(db_error)?;
        let name = entry.file_name();
        let Some(text) = name.to_str() else {
            continue;
        };
        let entry_upper = text.to_ascii_uppercase();
        if entry_upper == wav_upper
            || entry_upper == witness_upper
            || (entry_upper.starts_with(&staged_prefix) && entry_upper.ends_with(".WAV.PART"))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_hex(byte: u8) -> bool {
    matches!(byte, b'0'..=b'9' | b'a'..=b'f')
}

pub(crate) fn valid_terminal_revision(
    state: &str,
    judgment: Option<&str>,
    source: &str,
    causal_revision: i64,
    manual_revision: Option<i64>,
    terminal_at: Option<&str>,
) -> bool {
    state == "SUCCEEDED"
        && matches!(judgment, Some("PASS" | "FAIL"))
        && causal_revision > 0
        && terminal_at.is_some_and(|terminal| !terminal.is_empty())
        && match source {
            "AUTOMATIC" => manual_revision.is_none(),
            "MANUAL" => manual_revision.is_some_and(|revision| revision > 0),
            _ => false,
        }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FrozenEnvelope {
    schema: String,
    config: FrozenConfig,
    #[serde(rename = "workorder", deserialize_with = "ignore_object")]
    _workorder: (),
    #[serde(rename = "channel_mapping", deserialize_with = "ignore_object")]
    _channel_mapping: (),
    #[serde(rename = "analysis", deserialize_with = "ignore_object")]
    _analysis: (),
}

#[derive(Deserialize)]
struct FrozenConfig {
    config_id: i64,
    config_name: String,
    fault_types: Vec<String>,
    manual_judgment_buttons_visible: bool,
}

pub(crate) fn permitted_fault_types(payload: Option<&str>, config_id: i64) -> Option<Vec<String>> {
    let envelope: FrozenEnvelope = serde_json::from_str(payload?).ok()?;
    let config = envelope.config;
    if envelope.schema != "analysis-input/v1"
        || config_id <= 0
        || config.config_id != config_id
        || config.config_name.trim().is_empty()
        || config.config_name.contains('\0')
        || !config.manual_judgment_buttons_visible
        || normalize_fault_types(&config.fault_types).ok()? != config.fault_types
    {
        return None;
    }
    Some(config.fault_types)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResultEnvelope<T> {
    judgment: String,
    result: T,
}

#[derive(Deserialize)]
#[serde(transparent)]
struct IgnoredResult(#[serde(deserialize_with = "ignore_object")] ());

fn ignore_object<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<(), D::Error> {
    struct IgnoreObject;
    impl<'de> Visitor<'de> for IgnoreObject {
        type Value = ();
        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a JSON object")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<(), A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(())
        }
    }
    deserializer.deserialize_map(IgnoreObject)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArtifactRef {
    schema: String,
    codec: String,
    artifact_file: String,
    sha256: String,
    compressed_bytes: u64,
    uncompressed_bytes: u64,
    judgment: String,
}

fn artifact_reference(raw: &str, attempt_id: &str, judgment: &str) -> Option<ArtifactRef> {
    let reference: ArtifactRef = serde_json::from_str(raw).ok()?;
    if reference.schema != ARTIFACT_SCHEMA
        || reference.codec != "zlib"
        || reference.judgment != judgment
        || reference.sha256.len() != 64
        || !reference.sha256.bytes().all(is_hex)
        || reference.artifact_file != format!("{attempt_id}.{}.json.zlib", reference.sha256)
        || !(1..=MAX_RAW_ARTIFACT_BYTES).contains(&reference.uncompressed_bytes)
        || !(1..=MAX_COMPRESSED_ARTIFACT_BYTES).contains(&reference.compressed_bytes)
    {
        return None;
    }
    Some(reference)
}

pub(crate) fn manual_result_hint(
    raw: Option<&str>,
    attempt_id: &str,
    judgment: Option<&str>,
) -> (bool, bool) {
    let Some((raw, judgment)) = raw.zip(judgment) else {
        return (false, false);
    };
    if !develop_uuid(attempt_id) || !matches!(judgment, "PASS" | "FAIL") {
        return (false, false);
    }
    if let Ok(inline) = serde_json::from_str::<ResultEnvelope<IgnoredResult>>(raw) {
        let valid = inline.judgment == judgment;
        return (valid, valid);
    }
    (
        artifact_reference(raw, attempt_id, judgment).is_some(),
        false,
    )
}

#[derive(PartialEq, Eq)]
struct Facts {
    expected: Expected,
    fault_types: Vec<String>,
    frozen_config: String,
    judgment: String,
    judgment_source: String,
    fault_type: Option<String>,
    attempt_audio: String,
    attempt_judgment: String,
    result_payload: String,
}

impl Facts {
    fn target_wire(&self, id: &str) -> Value {
        json!({
            "run_id":id, "manual_judgment_allowed":true,
            "expected":{
                "causal_revision":self.expected.causal_revision.to_string(),
                "manual_judgment_revision":self.expected.manual_judgment_revision.map(|value| value.to_string()),
                "latest_successful_attempt_id":self.expected.latest_successful_attempt_id,
            },
            "fault_types":self.fault_types, "judgment":self.judgment,
            "judgment_source":self.judgment_source,"fault_type":self.fault_type,
        })
    }
}

fn read_snapshot(conn: &mut Connection, id: &str) -> Result<Facts> {
    let tx = conn.transaction().map_err(db_error)?;
    schema_version(&tx)?;
    let facts = read_facts(&tx, id)?;
    tx.commit().map_err(db_error)?;
    Ok(facts)
}

struct RunFacts {
    config_id: i64,
    state: String,
    judgment: Option<String>,
    source: String,
    fault_type: Option<String>,
    causal: i64,
    manual: Option<i64>,
    terminal_at: Option<String>,
    snapshot: Option<String>,
}

fn read_facts(conn: &Connection, id: &str) -> Result<Facts> {
    let run: RunFacts = conn.query_row(
        "SELECT config_id,state,judgment,judgment_source,fault_type,causal_revision,
             manual_judgment_revision,terminal_at,
             CASE WHEN typeof(config_snapshot_json)='text' AND length(CAST(config_snapshot_json AS BLOB)) <= ?2
             THEN config_snapshot_json END
         FROM main.run WHERE run_id=?1 COLLATE BINARY",
        params![id,MAX_DB_RESULT_BYTES], |row| Ok(RunFacts {
            config_id:row.get(0)?, state:row.get(1)?, judgment:row.get(2)?, source:row.get(3)?,
            fault_type:row.get(4)?, causal:row.get(5)?, manual:row.get(6)?, terminal_at:row.get(7)?,
            snapshot:row.get(8)?,
        }),
    ).optional().map_err(db_error)?.ok_or_else(|| ("NOT_FOUND", "运行记录不存在或已删除".into()))?;
    if !valid_terminal_revision(
        &run.state,
        run.judgment.as_deref(),
        &run.source,
        run.causal,
        run.manual,
        run.terminal_at.as_deref(),
    ) {
        return Err(unavailable("仅已完成并具有有效判定的运行可人工判定"));
    }
    let fault_types = permitted_fault_types(run.snapshot.as_deref(), run.config_id)
        .ok_or_else(|| unavailable("本次运行冻结的配置未启用人工判定或故障词表不可用"))?;
    let analysis_running: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.analysis_attempt WHERE run_id=?1 COLLATE BINARY AND state IN ('QUEUED','RUNNING'))",
        [id], |row| row.get(0),
    ).map_err(db_error)?;
    if analysis_running {
        return Err(unavailable("本次运行仍有分析任务进行中"));
    }

    let (attempt, attempt_audio, attempt_judgment, result_payload, linked_audio): (String, String, String, Option<String>, bool) = conn.query_row(
        "SELECT a.attempt_id,a.audio_id,a.judgment,
             CASE WHEN typeof(a.result_payload_json)='text' AND length(CAST(a.result_payload_json AS BLOB)) <= ?2
             THEN a.result_payload_json END,
             EXISTS(SELECT 1 FROM main.audio AS w WHERE w.run_id=a.run_id AND w.audio_id=a.audio_id)
         FROM main.analysis_attempt AS a WHERE a.run_id=?1 COLLATE BINARY AND a.state='SUCCEEDED'
         ORDER BY a.terminal_at DESC,a.attempt_id DESC LIMIT 1",
        params![id,MAX_DB_RESULT_BYTES], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?)),
    ).optional().map_err(db_error)?.ok_or_else(|| unavailable("没有已保存的成功分析结果"))?;
    if !linked_audio {
        return Err(unavailable("成功分析与本次录音凭据不匹配"));
    }
    let result_payload = result_payload.ok_or_else(|| unavailable("已保存分析结果缺失或过大"))?;
    Ok(Facts {
        expected: Expected {
            causal_revision: run.causal,
            manual_judgment_revision: run.manual,
            latest_successful_attempt_id: attempt,
        },
        fault_types,
        frozen_config: run.snapshot.expect("validated frozen configuration"),
        judgment: run.judgment.expect("validated terminal judgment"),
        judgment_source: run.source,
        fault_type: run.fault_type,
        attempt_audio,
        attempt_judgment,
        result_payload,
    })
}

struct PinnedArtifact {
    _directory: AnchoredDirectory,
    _file: File,
}

fn verify_result(
    db_path: &Path,
    facts: &Facts,
    cancelled: &impl Fn() -> bool,
) -> Result<Option<PinnedArtifact>> {
    Ok(read_saved_result::<IgnoredResult>(
        db_path,
        &facts.result_payload,
        &facts.expected.latest_successful_attempt_id,
        &facts.attempt_judgment,
        MAX_RAW_ARTIFACT_BYTES,
        cancelled,
    )?
    ._artifact)
}

pub(crate) struct VerifiedSavedResult<T> {
    pub(crate) result: T,
    _artifact: Option<PinnedArtifact>,
}

/// Validate and optionally project one stored result. For a compressed
/// attachment the exact file stays pinned for the caller's DB recheck.
pub(crate) fn read_saved_result<T: DeserializeOwned>(
    db_path: &Path,
    raw: &str,
    attempt_id: &str,
    judgment: &str,
    max_result_bytes: u64,
    cancelled: &impl Fn() -> bool,
) -> Result<VerifiedSavedResult<T>> {
    check_cancelled(cancelled)?;
    if !develop_uuid(attempt_id) || !matches!(judgment, "PASS" | "FAIL") {
        return Err(unavailable("已保存分析结果的尝试编号或原判定无效"));
    }
    if let Ok(inline) = serde_json::from_str::<ResultEnvelope<T>>(raw) {
        if inline.judgment != judgment {
            return Err(unavailable("已保存分析结果的原判定与数据库不一致"));
        }
        check_cancelled(cancelled)?;
        return Ok(VerifiedSavedResult {
            result: inline.result,
            _artifact: None,
        });
    }
    let reference = artifact_reference(raw, attempt_id, judgment)
        .ok_or_else(|| unavailable("已保存的分析结果内容或索引无效"))?;
    if reference.uncompressed_bytes > max_result_bytes {
        return Err((
            "RUN_HISTORY_RESULT_TOO_LARGE",
            "已保存分析结果超过单次历史图表显示容量".into(),
        ));
    }
    let directory = db_path
        .parent()
        .ok_or_else(|| unavailable("独立运行库目录不可用"))?
        .join("run_results");
    let pinned = AnchoredDirectory::open(&directory)
        .map_err(|error| unavailable(format!("分析结果所在目录不可用：{error}")))?;
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(
            pinned
                .resolved_guid_directory()
                .join(&reference.artifact_file),
        )
        .map_err(|error| unavailable(format!("无法读取已保存的分析结果：{error}")))?;
    let metadata = file.metadata().map_err(db_error)?;
    if !metadata.is_file()
        || metadata.len() != reference.compressed_bytes
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        return Err(unavailable("分析结果文件身份或长度无效"));
    }
    let result = read_compressed_result::<T>(&mut file, &reference, cancelled);
    check_cancelled(cancelled)?;
    Ok(VerifiedSavedResult {
        result: result?,
        _artifact: Some(PinnedArtifact {
            _directory: pinned,
            _file: file,
        }),
    })
}

struct DigestReader<'a, R, C> {
    reader: R,
    cancelled: &'a C,
    digest: Sha256,
    bytes: u64,
}

impl<R: Read, C: Fn() -> bool> Read for DigestReader<'_, R, C> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if (self.cancelled)() {
            return Err(io::Error::other("analysis result verification cancelled"));
        }
        let count = self.reader.read(bytes)?;
        self.digest.update(&bytes[..count]);
        self.bytes += count as u64;
        Ok(count)
    }
}

fn read_compressed_result<T: DeserializeOwned>(
    file: &mut impl Read,
    reference: &ArtifactRef,
    cancelled: &impl Fn() -> bool,
) -> Result<T> {
    let decoder = ZlibDecoder::new(BufReader::new(file));
    let reader = DigestReader {
        reader: decoder.take(reference.uncompressed_bytes + 1),
        cancelled,
        digest: Sha256::new(),
        bytes: 0,
    };
    let mut input = BufReader::with_capacity(64 * 1024, reader);
    let mut parser = serde_json::Deserializer::from_reader(&mut input);
    let result = ResultEnvelope::<T>::deserialize(&mut parser)
        .and_then(|result| {
            parser.end()?;
            Ok(result)
        })
        .map_err(|error| unavailable(format!("无法核验分析结果内容：{error}")))?;
    let reader = input.into_inner();
    let compressed = reader.reader.into_inner();
    if result.judgment != reference.judgment
        || reader.bytes != reference.uncompressed_bytes
        || compressed.total_in() != reference.compressed_bytes
        || format!("{:x}", reader.digest.finalize()) != reference.sha256
    {
        return Err(unavailable("分析结果的内容、压缩边界或摘要与原凭据不符"));
    }
    Ok(result.result)
}

fn apply(
    conn: &mut Connection,
    request: &Request<'_>,
    expected: Facts,
    cancelled: &impl Fn() -> bool,
) -> Result<Value> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    schema_version(&tx)?;
    let current = read_facts(&tx, request.run_id).map_err(|error| {
        if matches!(error.0, "NOT_FOUND" | "MANUAL_JUDGMENT_UNAVAILABLE") {
            stale()
        } else {
            error
        }
    })?;
    if current != expected || current.expected != request.expected {
        return Err(stale());
    }
    check_cancelled(cancelled)?;
    let previous = current.expected.manual_judgment_revision;
    let causal = current.expected.causal_revision;
    let revision = previous
        .unwrap_or_default()
        .max(causal)
        .checked_add(1)
        .ok_or_else(|| unavailable("人工判定版本已达到上限"))?;
    let (seconds, microseconds) =
        jingchen_backend::wall_clock::timestamp_parts(&tx, SystemTime::now(), 0)
            .map_err(db_error)?;
    let judged_at = format!("{seconds}.{microseconds:06}Z");
    let before = tx.total_changes();
    let changed = tx.execute(
        "UPDATE OR ABORT main.run SET judgment=:judgment,judgment_source='MANUAL',fault_type=:fault,
            judged_at=:time,updated_at=:time,manual_judgment_revision=:next_revision
         WHERE run_id=:id COLLATE BINARY AND state='SUCCEEDED'
            AND typeof(causal_revision)='integer' AND causal_revision=:causal
            AND manual_judgment_revision IS :previous
            AND (SELECT attempt_id FROM main.analysis_attempt WHERE run_id=:id COLLATE BINARY AND state='SUCCEEDED'
                 ORDER BY terminal_at DESC,attempt_id DESC LIMIT 1)=:attempt COLLATE BINARY",
        named_params! {
            ":judgment":request.judgment,":fault":request.fault_type,":time":judged_at,
            ":next_revision":revision,":id":request.run_id,":causal":causal,":previous":previous,
            ":attempt":request.expected.latest_successful_attempt_id,
        },
    ).map_err(db_error)?;
    if changed != 1 {
        return Err(stale());
    }
    if tx.total_changes().checked_sub(before) != Some(1) {
        return Err((
            "UNEXPECTED_SIDE_EFFECT",
            "人工判定触发了额外数据库变更，已回滚".into(),
        ));
    }
    tx.commit().map_err(|error| {
        (
            "COMMIT_UNCERTAIN",
            format!("人工判定提交结果待核对：{error}"),
        )
    })?;
    let label = if request.judgment == "PASS" {
        "良品"
    } else {
        request.fault_type.unwrap_or("不良")
    };
    Ok(json!({
        "outcome":"committed","run_id":request.run_id,"causal_revision":causal.to_string(),
        "manual_judgment_revision":revision.to_string(),"latest_successful_attempt_id":request.expected.latest_successful_attempt_id,
        "judgment":request.judgment,"judgment_source":"MANUAL","fault_type":request.fault_type,"fault_label":label,
        "judged_at":judged_at,
    }))
}

fn check_cancelled(cancelled: &impl Fn() -> bool) -> Result<()> {
    if cancelled() {
        Err((
            "MANUAL_JUDGMENT_CANCELLED",
            "人工判定核验已让位，请重新核对后操作".into(),
        ))
    } else {
        Ok(())
    }
}

fn stale() -> RpcError {
    (
        "STALE_RUN",
        "运行、人工判定或分析结果已变化，请重新核对".into(),
    )
}

fn unavailable(message: impl Into<String>) -> RpcError {
    ("MANUAL_JUDGMENT_UNAVAILABLE", message.into())
}

fn invalid(message: &str) -> RpcError {
    ("INVALID_ARGUMENT", message.into())
}

fn db_error(error: impl fmt::Display) -> RpcError {
    (
        "RUN_HISTORY_DATABASE",
        format!("人工判定数据库读写失败：{error}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::ZlibEncoder, Compression};
    use std::{
        io::Write,
        path::PathBuf,
        sync::{Arc, Barrier},
        thread,
    };

    const RUN: &str = "00000000-0000-4000-8000-000000000001";
    const ATTEMPT: &str = "00000000-0000-4000-8000-000000000002";
    const LATER: &str = "00000000-0000-4000-8000-000000000003";
    const AUDIO: &str = "00000000-0000-4000-8000-000000000004";
    const FAULTS: &[&str] = &[
        "振动频率异常",
        "转子碰擦",
        "轴承异响",
        "低频噪声",
        "高频尖鸣",
        "间歇性冲击",
        "风扇松动",
        "转速波动",
        "电流偏高",
        "装配失衡",
    ];
    const INLINE: &str = r#"{"judgment":"PASS","result":{"source":"fixture","charts":[]}}"#;

    fn fixture(names: &[&str]) -> (tempfile::TempDir, PathBuf, Connection) {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("run_v2.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA application_id=1245924688; PRAGMA user_version=3;
             CREATE TABLE run(run_id TEXT PRIMARY KEY,config_id INTEGER,state TEXT,judgment TEXT,
                 judgment_source TEXT,fault_type TEXT,causal_revision INTEGER,
                 manual_judgment_revision INTEGER,terminal_at TEXT,config_snapshot_json TEXT,
                 judged_at TEXT,updated_at TEXT);
             CREATE TABLE audio(run_id TEXT PRIMARY KEY,audio_id TEXT);
             CREATE TABLE analysis_attempt(attempt_id TEXT PRIMARY KEY,run_id TEXT,
                 audio_id TEXT, judgment TEXT, state TEXT, terminal_at TEXT,result_payload_json TEXT);",
        ).unwrap();
        let frozen = json!({"schema":"analysis-input/v1","config":{
            "config_id":7,"config_name":"布局-定子","fault_types":names,"manual_judgment_buttons_visible":true},
            "workorder":{"sn":"S-01"},"channel_mapping":{},"analysis":{}});
        conn.execute("INSERT INTO run VALUES(?1,7,'SUCCEEDED','PASS','AUTOMATIC',NULL,8,NULL,
            '2026-11-22T00:00:04.000000Z',?2,'2026-11-22T00:00:04.000000Z','2026-11-22T00:00:04.000000Z')",
            params![RUN, frozen.to_string()]).unwrap();
        conn.execute("INSERT INTO audio VALUES(?1,?2)", params![RUN, AUDIO])
            .unwrap();
        conn.execute(
            "INSERT INTO analysis_attempt VALUES(?1,?2,?3,'PASS','SUCCEEDED','2026-11-22T00:00:04.000000Z',?4)",
            params![ATTEMPT,RUN,AUDIO,INLINE],
        ).unwrap();
        (temporary, path, conn)
    }

    fn request(expected: Value, judgment: &str, fault: Option<&str>) -> Value {
        json!({"run_id":RUN,"expected":expected,"judgment":judgment,"fault_type":fault})
    }

    fn read_target(path: &Path) -> Value {
        target(path, &json!({"run_id":RUN})).unwrap()
    }

    fn put_artifact(path: &Path, conn: &Connection) -> PathBuf {
        let dir = path.parent().unwrap().join("run_results");
        fs::create_dir_all(&dir).unwrap();
        let hash = format!("{:x}", Sha256::digest(INLINE.as_bytes()));
        let leaf = format!("{ATTEMPT}.{hash}.json.zlib");
        let artifact = dir.join(&leaf);
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(INLINE.as_bytes()).unwrap();
        let compressed = encoder.finish().unwrap();
        fs::write(&artifact, &compressed).unwrap();
        let reference = json!({
            "schema":ARTIFACT_SCHEMA,"codec":"zlib","artifact_file":leaf,
            "compressed_bytes":compressed.len(),"uncompressed_bytes":INLINE.len(),
            "judgment":"PASS","sha256":hash,
        });
        conn.execute(
            "UPDATE analysis_attempt SET result_payload_json=?1 WHERE attempt_id=?2",
            params![reference.to_string(), ATTEMPT],
        )
        .unwrap();
        artifact
    }

    #[test]
    fn all_ten_frozen_faults_advance_the_manual_revision_without_rewriting_analysis() {
        let (_temporary, path, conn) = fixture(FAULTS);
        for (index, fault) in FAULTS.iter().enumerate() {
            let target = read_target(&path);
            assert_eq!(target["fault_types"], json!(FAULTS));
            assert_eq!(target["expected"]["causal_revision"], "8");
            let params = request(target["expected"].clone(), "FAIL", Some(fault));
            let result = judge(&path, &params).unwrap();
            assert_eq!(result["outcome"], "committed");
            assert_eq!(result["manual_judgment_revision"], (9 + index).to_string());
            assert_eq!(result["fault_label"], *fault);
            assert_eq!(result["judgment_source"], "MANUAL");
            assert!(result["judged_at"]
                .as_str()
                .is_some_and(|time| time.len() == 27 && time.ends_with('Z')));
            assert_eq!(judge(&path, &params).unwrap_err().0, "STALE_RUN");
        }
        let target = read_target(&path);
        assert_eq!(target["fault_type"], "装配失衡");
        let pass = judge(&path, &request(target["expected"].clone(), "PASS", None)).unwrap();
        assert_eq!(pass["manual_judgment_revision"], "19");
        assert_eq!(pass["fault_label"], "良品");
        assert_eq!(pass["fault_type"], Value::Null);
        assert_eq!(
            conn.query_row(
                "SELECT result_payload_json FROM analysis_attempt",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            INLINE
        );
    }

    #[test]
    fn concurrent_preparations_cannot_both_apply_the_same_null_revision() {
        let (_temporary, path, _conn) = fixture(FAULTS);
        let target = read_target(&path);
        let both_ready = Arc::new(Barrier::new(2));
        let outcomes = thread::scope(|executor| {
            let tasks: Vec<_> = FAULTS[..2]
                .iter()
                .map(|fault| {
                    let expected = target["expected"].clone();
                    let both_ready = Arc::clone(&both_ready);
                    let path = &path;
                    executor.spawn(move || {
                        let params = request(expected, "FAIL", Some(fault));
                        let prepared = prepare_judgment(path, &params, || false).unwrap();
                        both_ready.wait();
                        commit(prepared, || false)
                    })
                })
                .collect();
            tasks
                .into_iter()
                .map(|task| task.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(outcomes.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            outcomes
                .into_iter()
                .find_map(|result| result.err())
                .unwrap()
                .0,
            "STALE_RUN"
        );
        assert_eq!(
            read_target(&path)["expected"]["manual_judgment_revision"],
            "9"
        );
    }

    #[test]
    fn validates_real_artifact_and_rechecks_same_attempt_payload_under_commit() {
        let (_temporary, path, conn) = fixture(FAULTS);
        let file = put_artifact(&path, &conn);
        let target = read_target(&path);
        let params = request(target["expected"].clone(), "FAIL", Some(FAULTS[0]));
        let prepared = prepare_judgment(&path, &params, || false).unwrap();
        assert!(fs::rename(&file, file.with_extension("moved")).is_err());
        let replaced = r#"{"judgment":"PASS","result":{"source":"enriched"}} "#;
        conn.execute(
            "UPDATE analysis_attempt SET result_payload_json=?1 WHERE attempt_id=?2",
            params![replaced, ATTEMPT],
        )
        .unwrap();
        assert_eq!(commit(prepared, || false).unwrap_err().0, "STALE_RUN");
        assert_eq!(
            read_target(&path)["expected"]["manual_judgment_revision"],
            Value::Null
        );

        let path_to_artifact = put_artifact(&path, &conn);
        let mut corrupt = fs::read(&path_to_artifact).unwrap();
        let last = corrupt.len() - 1;
        corrupt[last] ^= 0x20;
        fs::write(&path_to_artifact, corrupt).unwrap();
        assert_eq!(
            target_with_cancellation(&path, &json!({"run_id":RUN}), || false)
                .unwrap_err()
                .0,
            "MANUAL_JUDGMENT_UNAVAILABLE"
        );
        fs::remove_file(&path_to_artifact).unwrap();
        assert_eq!(
            judge(&path, &params).unwrap_err().0,
            "MANUAL_JUDGMENT_UNAVAILABLE"
        );
        let file = put_artifact(&path, &conn);
        assert!(file.is_file());
        assert_eq!(
            judge(&path, &params).unwrap()["manual_judgment_revision"],
            "9"
        );
    }

    #[test]
    fn stale_latest_attempt_wrong_fault_and_source_state_cannot_write() {
        let (_temporary, path, conn) = fixture(FAULTS);
        let current = read_target(&path);
        assert_eq!(
            judge(&path, &request(current["expected"].clone(), "FAIL", None))
                .unwrap_err()
                .0,
            "MANUAL_FAULT_TYPE_MISMATCH"
        );
        assert_eq!(
            judge(
                &path,
                &request(
                    current["expected"].clone(),
                    "FAIL",
                    Some("目录中有但本次未配置")
                )
            )
            .unwrap_err()
            .0,
            "MANUAL_FAULT_TYPE_MISMATCH"
        );
        let wrong_revision = json!({"causal_revision":"8","manual_judgment_revision":"6","latest_successful_attempt_id":ATTEMPT});
        assert_eq!(
            judge(&path, &request(wrong_revision, "PASS", None))
                .unwrap_err()
                .0,
            "STALE_RUN"
        );

        conn.execute(
            "INSERT INTO analysis_attempt VALUES(?1,?2,?3,'PASS','SUCCEEDED','2026-11-22T00:00:05.000000Z',?4)",
            params![LATER,RUN,AUDIO,INLINE],
        ).unwrap();
        let old_attempt = request(current["expected"].clone(), "PASS", None);
        assert_eq!(judge(&path, &old_attempt).unwrap_err().0, "STALE_RUN");
        let fresh = read_target(&path);
        assert_eq!(fresh["expected"]["latest_successful_attempt_id"], LATER);

        conn.execute("UPDATE run SET state='ACTIVE' WHERE run_id=?1", [RUN])
            .unwrap();
        assert_eq!(
            judge(&path, &request(fresh["expected"].clone(), "PASS", None))
                .unwrap_err()
                .0,
            "MANUAL_JUDGMENT_UNAVAILABLE"
        );
        conn.execute(
            "UPDATE run SET state='SUCCEEDED',config_snapshot_json=json_set(config_snapshot_json,
            '$.config.manual_judgment_buttons_visible',json('false')) WHERE run_id=?1",
            [RUN],
        )
        .unwrap();
        assert_eq!(
            target(&path, &json!({"run_id":RUN})).unwrap_err().0,
            "MANUAL_JUDGMENT_UNAVAILABLE"
        );
        assert_eq!(
            conn.query_row("SELECT judgment_source FROM run", [], |row| row
                .get::<_, String>(0))
                .unwrap(),
            "AUTOMATIC"
        );
    }

    #[test]
    fn accepts_generic_fail_only_when_frozen_options_are_explicitly_empty() {
        let (_temporary, path, _conn) = fixture(&[]);
        let target = read_target(&path);
        assert_eq!(target["fault_types"], json!([]));
        assert_eq!(
            judge(&path, &request(target["expected"].clone(), "FAIL", None)).unwrap()
                ["fault_label"],
            "不良"
        );
    }

    #[test]
    fn sanitizes_sn_tokens_and_validates_dual_run_ids_with_exact_calendar_rules() {
        use std::time::UNIX_EPOCH;

        assert_eq!(sanitize_run_sn_token(None), "NOSN");
        assert_eq!(sanitize_run_sn_token(Some("")), "NOSN");
        assert_eq!(sanitize_run_sn_token(Some("   \t\r\n  ")), "NOSN");
        assert_eq!(sanitize_run_sn_token(Some("---___///中文")), "NOSN");
        assert_eq!(sanitize_run_sn_token(Some("  M-1-  ")), "M-1-");
        assert_eq!(
            sanitize_run_sn_token(Some(" _-SN/2026 #01·轴_ ")),
            "SN_2026_01"
        );
        let long_sn = format!("{}//TAIL", "A".repeat(47));
        let truncated = sanitize_run_sn_token(Some(&long_sn));
        assert_eq!(truncated, "A".repeat(47));
        assert!(!truncated.ends_with('_'));
        let exact_48 = sanitize_run_sn_token(Some(&"B-".repeat(30)));
        assert_eq!(exact_48.len(), 48);

        let fixed_time = UNIX_EPOCH + Duration::from_secs(1_796_257_815); // 2026-12-03 00:30:15 UTC -> 08:30:15 UTC+8
        let generated = generate_develop_run_id(Some("MD3726120204558"), fixed_time).unwrap();
        assert!(
            generated.starts_with("MD3726120204558_20261203_083015_"),
            "unexpected generated run_id: {generated}"
        );
        assert_eq!(generated.len(), 15 + 1 + 8 + 1 + 6 + 1 + 6);
        assert!(develop_run_id(&generated));

        let nosn_generated = generate_develop_run_id(None, fixed_time).unwrap();
        assert!(nosn_generated.starts_with("NOSN_20261203_083015_"));
        assert!(develop_run_id(&nosn_generated));

        for valid in [
            RUN,
            "a_20261203_083015_A3F9K2",
            "M-1-_20240229_235960_000000",
            "SN_01_20000229_000000_ZZZZZZ",
            &format!("{}_20261231_235959_ABC123", "X".repeat(48)),
        ] {
            assert!(develop_run_id(valid), "expected valid run_id: {valid}");
        }

        for invalid_id in [
            "",
            "12345678-1234-4321-8234-12345678000A", // uppercase UUIDv4
            "_SN_20261203_083015_A3F9K2",
            "-SN_20261203_083015_A3F9K2",
            "SN_20261203_083015_a3f9k2", // lowercase rand6
            "SN_20260229_083015_A3F9K2", // 2026 is not leap year
            "SN_19000229_083015_A3F9K2", // 1900 is not leap year
            "SN_20260431_083015_A3F9K2", // April has 30 days
            "SN_20260010_083015_A3F9K2", // month 00
            "SN_20261310_083015_A3F9K2", // month 13
            "SN_20261200_083015_A3F9K2", // day 00
            "SN_20261203_240000_A3F9K2", // hour 24
            "SN_20261203_086000_A3F9K2", // minute 60
            "SN_20261203_083061_A3F9K2", // second 61
            "SN_00000101_000000_A3F9K2", // year 0000
            &format!("{}_20261231_235959_ABC123", "X".repeat(49)), // > 48 SN token (72 bytes)
        ] {
            assert!(
                !develop_run_id(invalid_id),
                "expected invalid run_id: {invalid_id}"
            );
        }
    }

    #[test]
    fn serialized_case_insensitive_reservation_avoids_inflight_db_and_import_witness_collisions() {
        use std::collections::VecDeque;
        use std::time::UNIX_EPOCH;

        let (_temporary, db_path, conn) = fixture(FAULTS);
        let run_audio = db_path.parent().unwrap().join("run_audio");
        fs::create_dir_all(&run_audio).unwrap();
        let fixed_time = UNIX_EPOCH + Duration::from_secs(1_796_257_815); // 20261203_083015 UTC+8

        // Seed DB with lowercase "db-sn_20261203_083015_DBCOLL"
        conn.execute(
            "INSERT INTO run(run_id, config_id, state) VALUES(?1, 7, 'SUCCEEDED')",
            params!["db-sn_20261203_083015_DBCOLL"],
        )
        .unwrap();

        // Seed run_audio with lowercase wav and witness files for "part-a"
        fs::write(run_audio.join("part-a_20261203_083015_WAVCOL.wav"), b"riff").unwrap();
        fs::write(
            run_audio.join(".import-part-a_20261203_083015_WITCOL.json"),
            b"{}",
        )
        .unwrap();
        fs::write(
            run_audio.join(".import-part-a_20261203_083015_PRTCOL-0123456789abcdef0123456789abcdef.wav.part"),
            b"part",
        )
        .unwrap();

        // 1. In-flight case-insensitive collision ("part-a" held -> "PART-A" draws next code)
        let mut codes = VecDeque::from(["INFLGT", "UNIQUE"]);
        let held = reserve_unique_run_id_at(
            &db_path,
            Some("part-a"),
            fixed_time,
            false,
            || Ok(*codes.pop_front().unwrap().as_bytes().first_chunk::<6>().unwrap()),
        )
        .unwrap();
        assert_eq!(held.run_id(), "part-a_20261203_083015_INFLGT");

        let mut codes2 = VecDeque::from(["INFLGT", "NEXT01"]);
        let second = reserve_unique_run_id_at(
            &db_path,
            Some("PART-A"),
            fixed_time,
            false,
            || Ok(*codes2.pop_front().unwrap().as_bytes().first_chunk::<6>().unwrap()),
        )
        .unwrap();
        assert_eq!(second.run_id(), "PART-A_20261203_083015_NEXT01");

        // Dropping `held` releases its in-flight slot.
        drop(held);
        let mut codes3 = VecDeque::from(["INFLGT"]);
        let reclaimed = reserve_unique_run_id_at(
            &db_path,
            Some("PART-A"),
            fixed_time,
            false,
            || Ok(*codes3.pop_front().unwrap().as_bytes().first_chunk::<6>().unwrap()),
        )
        .unwrap();
        assert_eq!(reclaimed.run_id(), "PART-A_20261203_083015_INFLGT");
        drop(reclaimed);
        drop(second);

        // 2. DB case-insensitive collision ("DB-SN" collides with "db-sn_..._DBCOLL")
        let mut db_codes = VecDeque::from(["DBCOLL", "DBOK02"]);
        let db_reserved = reserve_unique_run_id_at(
            &db_path,
            Some("DB-SN"),
            fixed_time,
            false,
            || Ok(*db_codes.pop_front().unwrap().as_bytes().first_chunk::<6>().unwrap()),
        )
        .unwrap();
        assert_eq!(db_reserved.run_id(), "DB-SN_20261203_083015_DBOK02");
        drop(db_reserved);

        // 3. Offline import WAV / witness / staged-part case-only collisions
        let mut import_codes = VecDeque::from(["WAVCOL", "WITCOL", "PRTCOL", "IMPOK3"]);
        let import_reserved = reserve_unique_run_id_at(
            &db_path,
            Some("PART-A"),
            fixed_time,
            true,
            || Ok(*import_codes.pop_front().unwrap().as_bytes().first_chunk::<6>().unwrap()),
        )
        .unwrap();
        assert_eq!(import_reserved.run_id(), "PART-A_20261203_083015_IMPOK3");
        drop(import_reserved);

        // 4. Succeeds without blocking even while another connection holds BEGIN IMMEDIATE on run_v2.db
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        let under_writer_lock = reserve_unique_run_id(&db_path, Some("LOCK-TEST"), false).unwrap();
        assert!(under_writer_lock.run_id().starts_with("LOCK-TEST_"));
        conn.execute_batch("ROLLBACK").unwrap();
    }
}
