//! Durable pre-trigger reservations for capture IDs, paths and snapshots.
//!
//! Reservations do not create a WAV or claim that capture has started or
//! succeeded. Only `ReserveOutcome::New` authorizes one initial attempt. An
//! existing request always needs recovery/inspection; never automatically
//! trigger it again, even after restart or an indeterminate commit.
//!
//! The caller must use one shared legacy database for all cooperating capture
//! processes, gate this blocking work against live capture, and prohibit legacy
//! writers that do not understand these reservations. SQLite and files are not
//! one transaction: the actor must still exclusively create the WAV, verify
//! its directory identity, and check the old audio table at metadata commit.
//! `CaptureActor::start` remains an unreserved prototype. Production must make
//! it accept and consume `NewCapturePermit` rather than a raw start request;
//! this type alone does not integrate or enforce that missing connection.

use crate::capture_manifest::CaptureManifest;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior};
use sha2::{Digest, Sha256};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

/// Keep this aligned with CaptureActor's bounded manifest serialization.
pub const MAX_MANIFEST_BYTES: usize = 128 * 1024;
pub const MAX_JSON_DEPTH: usize = 64;
const MAX_PATH_BYTES: usize = 32768;
const MAX_ID_BYTES: usize = 128;

const TABLE_SQL: &str = "CREATE TABLE capture_reservations_v1 (\n\
    request_id TEXT NOT NULL PRIMARY KEY,\n\
    run_id TEXT NOT NULL COLLATE NOCASE UNIQUE,\n\
    audio_data_id TEXT NOT NULL COLLATE NOCASE UNIQUE,\n\
    wav_path TEXT NOT NULL COLLATE NOCASE UNIQUE,\n\
    directory_id BLOB NOT NULL,\n\
    leaf_name TEXT NOT NULL COLLATE NOCASE,\n\
    manifest_json BLOB NOT NULL,\n\
    integrity_sha256 BLOB NOT NULL,\n\
    reserved_at TEXT NOT NULL,\n\
    UNIQUE(directory_id, leaf_name)\n\
)";
const UPDATE_SQL: &str = "CREATE TRIGGER capture_reservations_v1_no_update BEFORE UPDATE ON capture_reservations_v1 BEGIN SELECT RAISE(ABORT, 'capture reservation is immutable'); END";
const DELETE_SQL: &str = "CREATE TRIGGER capture_reservations_v1_no_delete BEFORE DELETE ON capture_reservations_v1 BEGIN SELECT RAISE(ABORT, 'capture reservation is immutable'); END";
const LEAF_INDEX_SQL: &str = "CREATE INDEX capture_reservations_v1_leaf ON capture_reservations_v1(leaf_name COLLATE NOCASE)";
// SQLite REPLACE can suppress DELETE triggers when recursive_triggers is off.
const REPLACE_SQL: &str = "CREATE TRIGGER capture_reservations_v1_no_replace BEFORE INSERT ON capture_reservations_v1 WHEN EXISTS(SELECT 1 FROM capture_reservations_v1 WHERE request_id=NEW.request_id OR run_id IN (NEW.run_id,NEW.audio_data_id) OR audio_data_id IN (NEW.run_id,NEW.audio_data_id) OR wav_path=NEW.wav_path OR (directory_id=NEW.directory_id AND leaf_name=NEW.leaf_name)) BEGIN SELECT RAISE(ABORT, 'capture reservation is immutable'); END";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryError {
    pub code: &'static str,
    pub message: String,
}
impl std::fmt::Display for RegistryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl std::error::Error for RegistryError {}
type Result<T> = std::result::Result<T, RegistryError>;

fn error(code: &'static str, message: impl Into<String>) -> RegistryError {
    RegistryError {
        code,
        message: message.into(),
    }
}
fn database_error(e: impl std::fmt::Display) -> RegistryError {
    error("DATABASE_ERROR", format!("采集预留数据库操作失败：{e}"))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Reservation {
    pub request_id: String,
    pub manifest: CaptureManifest,
    /// Original bytes, retained exactly, not reserialized or normalized.
    pub manifest_json: Vec<u8>,
    /// Opaque identity of the directory at reservation time. It must be
    /// checked again when the actor exclusively creates the WAV.
    pub directory_id: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReservationSummary {
    pub request_id: String,
    pub run_id: String,
    pub audio_data_id: String,
    pub wav_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReservationPage {
    pub entries: Vec<ReservationSummary>,
    /// Pass this value to the next call. A listed row still requires `get`
    /// and explicit recovery; listing never authorizes another capture.
    pub next_request_id: Option<String>,
}

/// A one-time authorization returned only by a newly committed reservation.
/// The permit cannot be cloned or constructed by callers. Consumers may view
/// the reservation but should accept and consume the permit itself when they
/// are ready to start; an `ExistingNeedsRecovery` is never a permit.
///
/// ```compile_fail
/// use jingchen_backend::capture_registry::NewCapturePermit;
/// fn duplicate(permit: &NewCapturePermit) -> NewCapturePermit { permit.clone() }
/// ```
///
/// ```compile_fail
/// use jingchen_backend::capture_registry::{NewCapturePermit, Reservation};
/// fn forge(reservation: Reservation) -> NewCapturePermit {
///     NewCapturePermit { reservation }
/// }
/// ```
#[derive(Debug, PartialEq)]
#[must_use = "a new capture permit must be consumed by the capture owner or kept for recovery"]
pub struct NewCapturePermit {
    reservation: Reservation,
}

impl NewCapturePermit {
    /// Read-only metadata; cloning this recovery data does not clone a permit.
    pub fn reservation(&self) -> &Reservation {
        &self.reservation
    }
}

#[derive(Debug, PartialEq)]
pub enum ReserveOutcome {
    New(NewCapturePermit),
    ExistingNeedsRecovery(Reservation),
}

/// Draw an independent CSPRNG-derived 8.3 WAV name. This does not reserve or
/// create the file; collisions must be rejected by both the registry and the
/// later exclusive create. After a reservation commits, any create failure
/// requires recovery instead of silently changing the reserved request.
pub fn generate_wav_name() -> Result<String> {
    generate_wav_name_with(|bytes| getrandom::fill(bytes).map_err(|e| e.to_string()))
}

fn generate_wav_name_with(
    mut fill: impl FnMut(&mut [u8; 8]) -> std::result::Result<(), String>,
) -> Result<String> {
    const SPACE: u64 = 36u64.pow(8);
    const ALPHABET: &[u8; 36] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let ceiling = (1u128 << 64) - ((1u128 << 64) % u128::from(SPACE));
    for _ in 0..4 {
        let mut bytes = [0u8; 8];
        fill(&mut bytes).map_err(|e| error("RANDOM_ERROR", format!("无法生成录音文件名：{e}")))?;
        let number = u64::from_le_bytes(bytes);
        if u128::from(number) >= ceiling {
            continue;
        }
        let mut value = number % SPACE;
        let mut name = [b'0'; 8];
        for byte in name.iter_mut().rev() {
            *byte = ALPHABET[(value % 36) as usize];
            value /= 36;
        }
        return Ok(format!("{}.WAV", std::str::from_utf8(&name).unwrap()));
    }
    Err(error("RANDOM_ERROR", "无法获取无偏随机录音文件名"))
}

pub struct CaptureRegistry {
    conn: Connection,
}

impl CaptureRegistry {
    /// Open an existing legacy DB on a dedicated, short-lived connection.
    /// Creating the additive table/triggers requires the caller's write and
    /// capture-operation authorization. No database or WAV is created here.
    pub fn open(path: &Path) -> Result<Self> {
        if !path.is_absolute() {
            return Err(error("INVALID_ARGUMENT", "数据库路径必须为绝对路径"));
        }
        let metadata = std::fs::symlink_metadata(path)
            .map_err(|e| error("DATABASE_ERROR", format!("无法检查旧数据库：{e}")))?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(error("DATABASE_ERROR", "旧数据库必须是已存在的普通文件"));
        }
        let mut conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(database_error)?;
        conn.busy_timeout(Duration::from_secs(2))
            .map_err(database_error)?;
        conn.pragma_update(Some(rusqlite::DatabaseName::Main), "foreign_keys", "ON")
            .map_err(database_error)?;
        prepare_durability(&conn)?;
        // Check the legacy schema before adding anything to it.
        conn.prepare("SELECT audio_data_id, file_path FROM audio_data_table LIMIT 0")
            .map_err(database_error)?;
        install_schema(&mut conn)?;
        Ok(Self { conn })
    }

    /// Atomically reserve a request. On an indeterminate commit, query this
    /// request after reopening; do not generate new IDs or start capture.
    pub fn reserve(&mut self, request_id: &str, manifest_json: &[u8]) -> Result<ReserveOutcome> {
        reserve_impl(&mut self.conn, request_id, manifest_json, &NoFaults)
    }

    /// A read is never an authorization to capture; it is recovery evidence.
    pub fn get(&self, request_id: &str) -> Result<Option<Reservation>> {
        validate_id(request_id, "请求 ID")?;
        find_by_request(&self.conn, request_id)
    }

    /// Look up a previously reserved run without changing its state.
    pub fn get_by_run(&self, run_id: &str) -> Result<Option<Reservation>> {
        validate_id(run_id, "运行 ID")?;
        let request: Option<String> = self
            .conn
            .query_row(
                "SELECT request_id FROM capture_reservations_v1 WHERE run_id=?1",
                [run_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(database_error)?;
        request
            .map(|id| self.get(&id))
            .transpose()
            .map(Option::flatten)
    }

    /// Enumerate reserved IDs after restart without loading all snapshots.
    pub fn list(&self, after: Option<&str>, page_size: usize) -> Result<ReservationPage> {
        if let Some(cursor) = after {
            validate_id(cursor, "分页位置")?;
        }
        if !(1..=100).contains(&page_size) {
            return Err(error("INVALID_ARGUMENT", "分页大小必须在 1 到 100 之间"));
        }
        let mut stmt = self.conn.prepare("SELECT CASE WHEN typeof(request_id)='text' AND length(CAST(request_id AS BLOB))<=128 THEN request_id END, CASE WHEN typeof(run_id)='text' AND length(CAST(run_id AS BLOB))<=128 THEN run_id END, CASE WHEN typeof(audio_data_id)='text' AND length(CAST(audio_data_id AS BLOB))<=128 THEN audio_data_id END, CASE WHEN typeof(wav_path)='text' AND length(CAST(wav_path AS BLOB))<=32768 THEN wav_path END FROM capture_reservations_v1 WHERE (?1 IS NULL OR request_id COLLATE BINARY > ?1) ORDER BY request_id COLLATE BINARY LIMIT ?2").map_err(database_error)?;
        let rows = stmt
            .query_map(rusqlite::params![after, (page_size + 1) as i64], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })
            .map_err(database_error)?;
        let mut entries = Vec::with_capacity(page_size + 1);
        for row in rows {
            let (Some(request_id), Some(run_id), Some(audio_data_id), Some(wav_path)) =
                row.map_err(database_error)?
            else {
                return Err(error("INVALID_REGISTRY", "预留摘要损坏或超过限制"));
            };
            validate_id(&request_id, "请求 ID")
                .map_err(|_| error("INVALID_REGISTRY", "预留请求 ID 无效"))?;
            validate_id(&run_id, "运行 ID")
                .map_err(|_| error("INVALID_REGISTRY", "预留运行 ID 无效"))?;
            validate_id(&audio_data_id, "音频 ID")
                .map_err(|_| error("INVALID_REGISTRY", "预留音频 ID 无效"))?;
            let wav_path = validate_wav_path(Path::new(&wav_path))
                .map_err(|_| error("INVALID_REGISTRY", "预留音频路径无效"))?;
            entries.push(ReservationSummary {
                request_id,
                run_id,
                audio_data_id,
                wav_path,
            });
        }
        let next_request_id = if entries.len() > page_size {
            entries.pop();
            entries.last().map(|entry| entry.request_id.clone())
        } else {
            None
        };
        Ok(ReservationPage {
            entries,
            next_request_id,
        })
    }
}

fn validate_id(id: &str, name: &str) -> Result<()> {
    if id.is_empty()
        || id.len() > MAX_ID_BYTES
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(error(
            "INVALID_ARGUMENT",
            format!("{name}必须为不超过 128 字节的字母、数字、下划线或连字符"),
        ));
    }
    Ok(())
}

fn prepare_durability(conn: &Connection) -> Result<()> {
    if !conn.is_autocommit() || conn.path().is_none_or(str::is_empty) {
        return Err(error(
            "UNSAFE_DATABASE",
            "预留必须使用没有活动事务的持久数据库连接",
        ));
    }
    let mode: String = conn
        .query_row("PRAGMA main.journal_mode", [], |row| row.get(0))
        .map_err(database_error)?;
    if !["delete", "truncate", "persist", "wal"]
        .iter()
        .any(|allowed| mode.eq_ignore_ascii_case(allowed))
    {
        return Err(error(
            "UNSAFE_DATABASE",
            format!("数据库日志模式 {mode} 不可靠"),
        ));
    }
    conn.pragma_update(Some(rusqlite::DatabaseName::Main), "synchronous", "EXTRA")
        .map_err(database_error)?;
    validate_durability(conn)
}

fn validate_durability(conn: &Connection) -> Result<()> {
    let mode: String = conn
        .query_row("PRAGMA main.journal_mode", [], |row| row.get(0))
        .map_err(database_error)?;
    let sync: i64 = conn
        .query_row("PRAGMA main.synchronous", [], |row| row.get(0))
        .map_err(database_error)?;
    if sync != 3
        || !["delete", "truncate", "persist", "wal"]
            .iter()
            .any(|allowed| mode.eq_ignore_ascii_case(allowed))
    {
        return Err(error(
            "UNSAFE_DATABASE",
            "数据库同步设置或日志模式不满足持久预留要求",
        ));
    }
    Ok(())
}

fn install_schema(conn: &mut Connection) -> Result<()> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(database_error)?;
    validate_durability(&tx)?;
    let existing: Option<String> = tx
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name=?1 COLLATE NOCASE",
            ["capture_reservations_v1"],
            |row| row.get(0),
        )
        .optional()
        .map_err(database_error)?;
    match existing {
        None => {
            tx.execute_batch(TABLE_SQL).map_err(database_error)?;
            tx.execute_batch(UPDATE_SQL).map_err(database_error)?;
            tx.execute_batch(DELETE_SQL).map_err(database_error)?;
            tx.execute_batch(REPLACE_SQL).map_err(database_error)?;
            tx.execute_batch(LEAF_INDEX_SQL).map_err(database_error)?;
        }
        Some(ref sql) if sql == TABLE_SQL => {
            for (name, expected) in [
                ("capture_reservations_v1_no_update", UPDATE_SQL),
                ("capture_reservations_v1_no_delete", DELETE_SQL),
                ("capture_reservations_v1_no_replace", REPLACE_SQL),
            ] {
                let actual: Option<String> = tx.query_row("SELECT sql FROM sqlite_master WHERE type='trigger' AND name=?1 COLLATE NOCASE", [name], |row| row.get(0)).optional().map_err(database_error)?;
                if actual.as_deref() != Some(expected) {
                    return Err(error("INVALID_REGISTRY", "预留表的不可变约束缺失或不匹配"));
                }
            }
            let index: Option<String> = tx
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type='index' AND name=?1 COLLATE NOCASE",
                    ["capture_reservations_v1_leaf"],
                    |row| row.get(0),
                )
                .optional()
                .map_err(database_error)?;
            if index.as_deref() != Some(LEAF_INDEX_SQL) {
                return Err(error("INVALID_REGISTRY", "预留路径索引缺失或不匹配"));
            }
        }
        Some(_) => return Err(error("INVALID_REGISTRY", "现有预留表结构不兼容，未修改")),
    }
    tx.commit().map_err(|e| {
        error(
            "COMMIT_UNCERTAIN",
            format!("预留表初始化结果未确认，请重新打开检查：{e}"),
        )
    })
}

trait Faults {
    fn before_commit(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn after_commit(&self) -> std::io::Result<()> {
        Ok(())
    }
}
struct NoFaults;
impl Faults for NoFaults {}

fn reserve_impl(
    conn: &mut Connection,
    request_id: &str,
    manifest_json: &[u8],
    faults: &dyn Faults,
) -> Result<ReserveOutcome> {
    validate_id(request_id, "请求 ID")?;
    let manifest = parse_prepared_manifest(manifest_json)?;
    if !conn.is_autocommit() {
        return Err(error("UNSAFE_DATABASE", "不能在已有事务中创建预留"));
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(database_error)?;
    validate_durability(&tx)?;
    if let Some(existing) = find_by_request(&tx, request_id)? {
        if existing.manifest_json != manifest_json {
            return Err(error(
                "RESERVATION_CONFLICT",
                "请求 ID 已用于不同的采集清单",
            ));
        }
        tx.commit().map_err(|e| {
            error(
                "COMMIT_UNCERTAIN",
                format!("无法结束预留读取，请重新查询：{e}"),
            )
        })?;
        return Ok(ReserveOutcome::ExistingNeedsRecovery(existing));
    }
    let path = validate_wav_path(&manifest.wav_path)?;
    let parent = path
        .parent()
        .ok_or_else(|| error("INVALID_PATH", "录音路径缺少父目录"))?;
    let directory = platform::open_directory(parent)?;
    let directory_id = directory.identity()?;
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => return Err(error("PATH_CONFLICT", "录音目标已存在，不能预留或覆盖")),
        Err(e) => return Err(error("PATH_UNAVAILABLE", format!("无法检查录音目标：{e}"))),
    }
    let leaf = leaf_name(&path)?;
    reject_reserved_path_aliases(&tx, leaf, &directory_id)?;
    reject_legacy_conflicts(&tx, &manifest, &directory_id)?;
    let ids_used: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM capture_reservations_v1 WHERE run_id IN (?1,?2) OR audio_data_id IN (?1,?2))", [&manifest.run_id, &manifest.audio_data_id], |row| row.get(0)).map_err(database_error)?;
    if ids_used {
        return Err(error(
            "RESERVATION_CONFLICT",
            "运行 ID 或音频 ID 已被其他请求预留",
        ));
    }
    let digest = reservation_digest(request_id, &directory_id, manifest_json);
    if let Err(e) = tx.execute("INSERT INTO capture_reservations_v1(request_id,run_id,audio_data_id,wav_path,directory_id,leaf_name,manifest_json,integrity_sha256,reserved_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,datetime('now'))",
        rusqlite::params![request_id, manifest.run_id, manifest.audio_data_id, path.to_str(), directory_id, leaf, manifest_json, &digest[..]]) {
        if matches!(e, rusqlite::Error::SqliteFailure(ref code, _) if code.code == rusqlite::ErrorCode::ConstraintViolation) {
            return Err(error("RESERVATION_CONFLICT", "运行 ID、音频 ID 或录音路径已被其他请求预留"));
        }
        return Err(database_error(e));
    }
    faults
        .before_commit()
        .map_err(|e| error("DATABASE_ERROR", format!("预留提交前失败：{e}")))?;
    tx.commit().map_err(|e| {
        error(
            "COMMIT_UNCERTAIN",
            format!("预留提交结果未确认；请先查询请求 {request_id}，禁止自动重录：{e}"),
        )
    })?;
    faults.after_commit().map_err(|e| {
        error(
            "COMMIT_UNCERTAIN",
            format!("预留已提交但响应失败；请先查询请求 {request_id}，禁止自动重录：{e}"),
        )
    })?;
    Ok(ReserveOutcome::New(NewCapturePermit {
        reservation: Reservation {
            request_id: request_id.to_owned(),
            manifest,
            manifest_json: manifest_json.to_vec(),
            directory_id,
        },
    }))
}

fn validate_json_depth(bytes: &[u8]) -> Result<()> {
    if bytes.is_empty() || bytes.len() > MAX_MANIFEST_BYTES {
        return Err(error("INVALID_MANIFEST", "采集清单为空或超过大小限制"));
    }
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for byte in bytes {
        if in_string {
            if escaped {
                escaped = false;
            } else if *byte == b'\\' {
                escaped = true;
            } else if *byte == b'"' {
                in_string = false;
            }
        } else {
            match byte {
                b'"' => in_string = true,
                b'{' | b'[' => {
                    depth += 1;
                    if depth > MAX_JSON_DEPTH {
                        return Err(error("INVALID_MANIFEST", "采集清单嵌套过深"));
                    }
                }
                b'}' | b']' => {
                    depth = depth
                        .checked_sub(1)
                        .ok_or_else(|| error("INVALID_MANIFEST", "采集清单结构无效"))?;
                }
                _ => {}
            }
        }
    }
    if in_string || depth != 0 {
        return Err(error("INVALID_MANIFEST", "采集清单结构不完整"));
    }
    Ok(())
}

// serde_json::Value accepts duplicate object keys with last-value-wins. That
// would make an apparently immutable snapshot ambiguous, so reject duplicates
// at every depth before parsing the typed manifest.
struct UniqueJson;
impl<'de> serde::Deserialize<'de> for UniqueJson {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = UniqueJson;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("JSON without duplicate keys")
            }
            fn visit_bool<E: serde::de::Error>(
                self,
                _: bool,
            ) -> std::result::Result<Self::Value, E> {
                Ok(UniqueJson)
            }
            fn visit_i64<E: serde::de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(UniqueJson)
            }
            fn visit_u64<E: serde::de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(UniqueJson)
            }
            fn visit_f64<E: serde::de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(UniqueJson)
            }
            fn visit_str<E: serde::de::Error>(
                self,
                _: &str,
            ) -> std::result::Result<Self::Value, E> {
                Ok(UniqueJson)
            }
            fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(UniqueJson)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<UniqueJson>()?.is_some() {}
                Ok(UniqueJson)
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut keys = std::collections::HashSet::new();
                while let Some(key) = map.next_key::<String>()? {
                    if !keys.insert(key) {
                        return Err(serde::de::Error::custom("duplicate JSON object key"));
                    }
                    map.next_value::<UniqueJson>()?;
                }
                Ok(UniqueJson)
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

fn parse_prepared_manifest(bytes: &[u8]) -> Result<CaptureManifest> {
    validate_json_depth(bytes)?;
    serde_json::from_slice::<UniqueJson>(bytes).map_err(|e| {
        error(
            "INVALID_MANIFEST",
            format!("采集清单包含歧义或无效 JSON：{e}"),
        )
    })?;
    let manifest: CaptureManifest = serde_json::from_slice(bytes)
        .map_err(|e| error("INVALID_MANIFEST", format!("采集清单无效：{e}")))?;
    serde_json::to_writer(ManifestSizeLimit { size: 0 }, &manifest)
        .map_err(|_| error("INVALID_MANIFEST", "清单序列化后超过采集器大小限制"))?;
    validate_id(&manifest.run_id, "运行 ID")?;
    validate_id(&manifest.audio_data_id, "音频 ID")?;
    if manifest
        .run_id
        .eq_ignore_ascii_case(&manifest.audio_data_id)
    {
        return Err(error("INVALID_MANIFEST", "运行 ID 与音频 ID 不能相同"));
    }
    if manifest.source_channels.len() > 1024 {
        return Err(error("INVALID_MANIFEST", "采集通道数超过限制"));
    }
    validate_wav_path(&manifest.wav_path)?;
    let prepared = manifest.canonical_prepared()
        .map_err(|e| error("INVALID_MANIFEST", e.to_string()))?;
    if manifest != prepared {
        return Err(error(
            "INVALID_MANIFEST",
            "仅能预留未开始采集且无状态变更的清单",
        ));
    }
    Ok(manifest)
}

struct ManifestSizeLimit {
    size: usize,
}
impl std::io::Write for ManifestSizeLimit {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > MAX_MANIFEST_BYTES.saturating_sub(self.size) {
            return Err(std::io::Error::other("manifest exceeds capture limit"));
        }
        self.size += bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn validate_wav_path(path: &Path) -> Result<PathBuf> {
    validate_absolute_local_path(path)?;
    let leaf = leaf_name(path)?;
    let stem = leaf
        .strip_suffix(".WAV")
        .filter(|stem| {
            (1..=8).contains(&stem.len())
                && stem
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
        })
        .ok_or_else(|| {
            error(
                "INVALID_PATH",
                "录音文件名必须为 1–8 位 ASCII 大写字母或数字加 .WAV",
            )
        })?;
    if reserved_windows_name(stem) {
        return Err(error("INVALID_PATH", "录音文件名是系统保留名称"));
    }
    Ok(path.to_owned())
}

fn validate_absolute_local_path(path: &Path) -> Result<()> {
    let text = path
        .to_str()
        .filter(|s| !s.is_empty() && s.len() <= MAX_PATH_BYTES)
        .ok_or_else(|| error("INVALID_PATH", "录音路径为空、过长或不是 Unicode"))?;
    if text.trim() != text
        || text
            .split(['/', '\\'])
            .any(|part| part == "." || part == "..")
        || !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, Component::CurDir | Component::ParentDir))
    {
        return Err(error(
            "INVALID_PATH",
            "录音路径必须是不含 .、.. 和首尾空白的绝对路径",
        ));
    }
    platform::validate_local_path(path)?;
    for part in path.components() {
        if let Component::Normal(name) = part {
            let name = name
                .to_str()
                .ok_or_else(|| error("INVALID_PATH", "路径包含无法解析的名称"))?;
            if name.ends_with([' ', '.'])
                || name
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
                || reserved_windows_name(name.split('.').next().unwrap_or(""))
            {
                return Err(error(
                    "INVALID_PATH",
                    "路径包含尾点、空格、数据流或系统保留名称",
                ));
            }
        }
    }
    leaf_name(path)?;
    Ok(())
}

fn reserved_windows_name(stem: &str) -> bool {
    let stem = stem.to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    ) {
        return true;
    }
    false
}

fn leaf_name(path: &Path) -> Result<&str> {
    path.file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| error("INVALID_PATH", "录音文件名无效"))
}

fn reject_reserved_path_aliases(
    tx: &Transaction<'_>,
    leaf: &str,
    directory_id: &[u8],
) -> Result<()> {
    // A directory's numeric file ID can change after removal/recreation or on
    // some filesystems across reboot. Recheck matching names using current IDs.
    let mut stmt = tx.prepare("SELECT CASE WHEN typeof(wav_path)='text' AND length(CAST(wav_path AS BLOB))<=32768 THEN wav_path END FROM capture_reservations_v1 WHERE leaf_name=?1 COLLATE NOCASE").map_err(database_error)?;
    let paths = stmt
        .query_map([leaf], |row| row.get::<_, Option<String>>(0))
        .map_err(database_error)?;
    for value in paths {
        let value = value
            .map_err(database_error)?
            .ok_or_else(|| error("INVALID_REGISTRY", "已预留音频路径无效"))?;
        let path = validate_wav_path(Path::new(&value))
            .map_err(|_| error("INVALID_REGISTRY", "已预留音频路径无效"))?;
        let parent = path
            .parent()
            .ok_or_else(|| error("INVALID_REGISTRY", "已预留音频目录无效"))?;
        let existing = platform::open_directory(parent).map_err(|e| {
            error(
                "RESERVATION_AMBIGUOUS",
                format!("无法检查已有同名预留的目录：{}", e.message),
            )
        })?;
        if existing.identity()? == directory_id {
            return Err(error(
                "RESERVATION_CONFLICT",
                "同一录音路径已被其他请求预留",
            ));
        }
    }
    Ok(())
}

fn reject_legacy_conflicts(
    tx: &Transaction<'_>,
    manifest: &CaptureManifest,
    directory_id: &[u8],
) -> Result<()> {
    let exists: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM audio_data_table WHERE audio_data_id COLLATE NOCASE IN (?1,?2) OR file_path=?3 COLLATE NOCASE)", rusqlite::params![manifest.audio_data_id, manifest.run_id, manifest.wav_path.to_str()], |row| row.get(0)).map_err(database_error)?;
    if exists {
        return Err(error("LEGACY_CONFLICT", "音频 ID 或录音路径已存在于旧记录"));
    }
    let leaf = leaf_name(&manifest.wav_path)?;
    // Validate every old path before comparing names: trailing dots/spaces,
    // ADS and other Win32 aliases can refer to an as-yet nonexistent target.
    let mut stmt = tx.prepare("SELECT CASE WHEN file_path IS NULL OR file_path='' THEN '' WHEN typeof(file_path)='text' AND length(CAST(file_path AS BLOB))<=32768 THEN file_path ELSE NULL END FROM audio_data_table").map_err(database_error)?;
    let paths = stmt
        .query_map([], |row| row.get::<_, Option<String>>(0))
        .map_err(database_error)?;
    for value in paths {
        let value = value
            .map_err(database_error)?
            .ok_or_else(|| error("LEGACY_PATH_AMBIGUOUS", "旧记录包含无法检查的音频路径"))?;
        let path = Path::new(&value);
        validate_absolute_local_path(path).map_err(|e| {
            error(
                "LEGACY_PATH_AMBIGUOUS",
                format!("旧记录路径不规范：{}", e.message),
            )
        })?;
        let Some(other_leaf) = path.file_name().and_then(|s| s.to_str()) else {
            return Err(error("LEGACY_PATH_AMBIGUOUS", "旧记录音频路径无法检查"));
        };
        let parent = path
            .parent()
            .ok_or_else(|| error("LEGACY_PATH_AMBIGUOUS", "旧记录音频目录无法检查"))?;
        let old_dir = platform::open_directory(parent).map_err(|e| {
            error(
                "LEGACY_PATH_AMBIGUOUS",
                format!("无法确认旧录音目录：{}", e.message),
            )
        })?;
        if platform::same_filename(other_leaf, leaf)? && old_dir.identity()? == directory_id {
            return Err(error("LEGACY_CONFLICT", "旧记录引用同一录音目录和文件名"));
        }
    }
    Ok(())
}

fn find_by_request(conn: &Connection, request_id: &str) -> Result<Option<Reservation>> {
    let row: Option<(Option<String>, Option<String>, Option<String>, Option<String>, Option<Vec<u8>>, Option<Vec<u8>>, Option<Vec<u8>>)> = conn.query_row(
        "SELECT CASE WHEN typeof(run_id)='text' AND length(CAST(run_id AS BLOB))<=128 THEN run_id END, CASE WHEN typeof(audio_data_id)='text' AND length(CAST(audio_data_id AS BLOB))<=128 THEN audio_data_id END, CASE WHEN typeof(wav_path)='text' AND length(CAST(wav_path AS BLOB))<=32768 THEN wav_path END, CASE WHEN typeof(leaf_name)='text' AND length(CAST(leaf_name AS BLOB))<=255 THEN leaf_name END, CASE WHEN typeof(directory_id)='blob' AND length(directory_id)=16 THEN directory_id END, CASE WHEN typeof(manifest_json)='blob' AND length(manifest_json)<=131072 THEN manifest_json END, CASE WHEN typeof(integrity_sha256)='blob' AND length(integrity_sha256)=32 THEN integrity_sha256 END FROM capture_reservations_v1 WHERE request_id=?1",
        [request_id], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?,row.get(6)?)),
    ).optional().map_err(database_error)?;
    let row = match row {
        None => return Ok(None),
        Some(row) => row,
    };
    let (
        Some(run),
        Some(audio),
        Some(path),
        Some(leaf),
        Some(directory_id),
        Some(bytes),
        Some(digest),
    ) = row
    else {
        return Err(error("INVALID_REGISTRY", "采集预留记录损坏或超过限制"));
    };
    if &reservation_digest(request_id, &directory_id, &bytes)[..] != digest.as_slice() {
        return Err(error("INVALID_REGISTRY", "采集预留校验失败"));
    }
    let manifest = parse_prepared_manifest(&bytes).map_err(|e| {
        error(
            "INVALID_REGISTRY",
            format!("预留清单无法读取：{}", e.message),
        )
    })?;
    if manifest.run_id != run
        || manifest.audio_data_id != audio
        || manifest.wav_path.to_str() != Some(path.as_str())
        || manifest.wav_path.file_name().and_then(|name| name.to_str()) != Some(leaf.as_str())
    {
        return Err(error("INVALID_REGISTRY", "预留索引与原始清单不一致"));
    }
    Ok(Some(Reservation {
        request_id: request_id.to_owned(),
        manifest,
        manifest_json: bytes,
        directory_id,
    }))
}

fn reservation_digest(request_id: &str, directory_id: &[u8], manifest: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"jingchen-capture-reservation-v1\0");
    for part in [request_id.as_bytes(), directory_id, manifest] {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part);
    }
    hash.finalize().into()
}

/// Check that a reservation still resolves to the same directory. This alone
/// is not an atomic create: the caller must prevent directory redirection while
/// creating the WAV exclusively, then verify the resulting file/parent.
pub fn verify_reserved_directory(reservation: &Reservation) -> Result<()> {
    let parent = reservation
        .manifest
        .wav_path
        .parent()
        .ok_or_else(|| error("INVALID_PATH", "录音路径缺少父目录"))?;
    if platform::open_directory(parent)?.identity()? != reservation.directory_id {
        return Err(error("DIRECTORY_CHANGED", "录音目录与预留时不同，禁止采集"));
    }
    Ok(())
}

#[cfg(windows)]
mod platform {
    use super::{error, Result};
    use std::fs::{File, OpenOptions};
    use std::os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    };
    use std::path::{Component, Path, Prefix};
    use windows_sys::Win32::Globalization::{
        CompareStringOrdinal, CSTR_EQUAL, CSTR_GREATER_THAN, CSTR_LESS_THAN,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        GetDriveTypeW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    pub struct Directory(File);
    fn drive_letter(path: &Path) -> Result<u8> {
        match path.components().next() {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => Ok(drive),
                _ => Err(error("INVALID_PATH", "不支持网络或设备路径")),
            },
            _ => Err(error("INVALID_PATH", "路径缺少本地磁盘")),
        }
    }
    pub fn validate_local_path(path: &Path) -> Result<()> {
        drive_letter(path).map(|_| ())
    }
    fn ensure_local_drive_online(path: &Path) -> Result<()> {
        let drive = drive_letter(path)?;
        let root: Vec<u16> = format!("{}:\\", char::from(drive))
            .encode_utf16()
            .chain(Some(0))
            .collect();
        // DRIVE_REMOVABLE (2), DRIVE_FIXED (3). Mapped network drives fail.
        if !matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3) {
            return Err(error("INVALID_PATH", "无法确认路径位于本地磁盘"));
        }
        Ok(())
    }
    pub fn same_filename(left: &str, right: &str) -> Result<bool> {
        let left: Vec<u16> = left.encode_utf16().collect();
        let right: Vec<u16> = right.encode_utf16().collect();
        let left_len =
            i32::try_from(left.len()).map_err(|_| error("INVALID_PATH", "文件名过长"))?;
        let right_len =
            i32::try_from(right.len()).map_err(|_| error("INVALID_PATH", "文件名过长"))?;
        if left_len == 0 || right_len == 0 {
            return Err(error("INVALID_PATH", "文件名为空"));
        }
        match unsafe { CompareStringOrdinal(left.as_ptr(), left_len, right.as_ptr(), right_len, 1) }
        {
            CSTR_EQUAL => Ok(true),
            CSTR_LESS_THAN | CSTR_GREATER_THAN => Ok(false),
            _ => Err(error(
                "INVALID_PATH",
                format!("无法比较文件名：{}", std::io::Error::last_os_error()),
            )),
        }
    }
    pub fn open_directory(path: &Path) -> Result<Directory> {
        ensure_local_drive_online(path)?;
        let file = OpenOptions::new()
            .read(true)
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .map_err(|e| error("PATH_UNAVAILABLE", format!("无法检查录音目录：{e}")))?;
        let meta = file
            .metadata()
            .map_err(|e| error("PATH_UNAVAILABLE", format!("无法检查录音目录：{e}")))?;
        if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(error("INVALID_PATH", "录音目录不是普通目录或为重解析点"));
        }
        Ok(Directory(file))
    }
    impl Directory {
        pub fn identity(&self) -> Result<Vec<u8>> {
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            if unsafe { GetFileInformationByHandle(self.0.as_raw_handle(), &mut info) } == 0 {
                return Err(error(
                    "PATH_UNAVAILABLE",
                    format!("无法确认录音目录身份：{}", std::io::Error::last_os_error()),
                ));
            }
            let volume = u64::from(info.dwVolumeSerialNumber);
            let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
            if index == 0 {
                return Err(error("PATH_UNAVAILABLE", "文件系统未提供稳定的目录身份"));
            }
            let mut key = Vec::with_capacity(16);
            key.extend_from_slice(&volume.to_le_bytes());
            key.extend_from_slice(&index.to_le_bytes());
            Ok(key)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::candidate_coverage::CandidateCoverage;
    use crate::pretrigger_alignment::CandidateRange;
    use crate::pretrigger_ring::GenerationTrigger;
    use crate::qpc_alignment::{AssumedErrorBounds, TriggerQpc};
    use crate::capture_manifest::{LegacyMetadata, ManifestPhase};
    use serde_json::json;
    use std::fs;
    use std::sync::{Arc, Barrier};

    fn database(dir: &Path) -> PathBuf {
        let path = dir.join("legacy.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY, file_path TEXT UNIQUE, product_model TEXT);").unwrap();
        db.execute(
            "INSERT INTO audio_data_table VALUES('legacy-id',?1,'preserve')",
            [dir.join("legacy.wav").to_str().unwrap()],
        )
        .unwrap();
        path
    }
    fn manifest(dir: &Path, run: &str, audio: &str, leaf: &str) -> CaptureManifest {
        CaptureManifest::new(
            run.into(),
            audio.into(),
            dir.join(leaf.replace('-', "").to_ascii_uppercase()),
            48000,
            vec![0, 1],
            96000,
            LegacyMetadata {
                product_model: "型号".into(),
                record_date: "2026-01-01T12:00:00+08:00".into(),
                barcode: Some("SN".into()),
                analyse_config: Some("配置".into()),
            },
            json!({"gain":0.052151499999999996_f64}),
            json!({"order":"工单"}),
            json!({"In1":"1.5"}),
        )
        .unwrap()
    }
    fn raw(value: &CaptureManifest) -> Vec<u8> {
        serde_json::to_vec(value).unwrap()
    }
    fn reserve_new(
        registry: &mut CaptureRegistry,
        request: &str,
        value: &CaptureManifest,
    ) -> Reservation {
        match registry.reserve(request, &raw(value)).unwrap() {
            ReserveOutcome::New(permit) => permit.reservation().clone(),
            _ => panic!("expected new reservation"),
        }
    }

    #[test]
    fn valid_candidate_envelope_is_rejected_without_changing_database_or_wavs() {
        fn rows(conn: &Connection, table: &str) -> Vec<Vec<rusqlite::types::Value>> {
            let mut query = conn.prepare(&format!("SELECT * FROM {table} ORDER BY 1")).unwrap();
            let columns = query.column_count();
            let result = query.query_map([], |row| {
                (0..columns).map(|index| row.get(index)).collect()
            }).unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap();
            result
        }

        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path());
        let mut registry = CaptureRegistry::open(&db).unwrap();
        let retained = manifest(dir.path(), "retained-run", "retained-audio", "KEEP0001.WAV");
        reserve_new(&mut registry, "retained-request", &retained);
        fs::write(&retained.wav_path, b"previous recording: retain exactly").unwrap();
        let legacy_path = dir.path().join("legacy.wav");
        fs::write(&legacy_path, b"legacy recording: retain exactly").unwrap();

        let candidate = |leaf| {
            let original = manifest(dir.path(), "candidate-run", "candidate-audio", leaf);
            let plan = CandidateCoverage::new(
                CandidateRange {
                    earliest: 100,
                    latest: 102,
                    sample_rate: original.sample_rate,
                    assumed_errors: Some(AssumedErrorBounds { trigger_ns: 50, capture_ns: 100 }),
                    max_adjacent_error_ns: 1_000,
                    trigger: GenerationTrigger {
                        generation: 7,
                        qpc: TriggerQpc::new(123_456, 10_000_000).unwrap(),
                    },
                },
                original.expected_frames - 2,
            ).unwrap();
            // This constructor validates the complete v2 envelope, rather than
            // merely changing a v1 version number or testing malformed input.
            original.with_candidate_coverage(&plan, None).unwrap()
        };
        let missing = candidate("NEWENV01.WAV");
        let occupied = candidate("KEEP0001.WAV");
        assert_eq!(missing.version, crate::capture_manifest::CANDIDATE_MANIFEST_VERSION);
        assert!(!missing.wav_path.exists());

        let old_rows = rows(&registry.conn, "audio_data_table");
        let reservations = rows(&registry.conn, "capture_reservations_v1");
        let schema_version: i64 = registry.conn.pragma_query_value(None, "schema_version", |row| row.get(0)).unwrap();
        let changes = registry.conn.total_changes();
        for envelope in [&missing, &occupied] {
            assert_eq!(registry.reserve("candidate-request", &raw(envelope)).unwrap_err().code,
                "INVALID_MANIFEST");
        }
        assert_eq!(rows(&registry.conn, "audio_data_table"), old_rows);
        assert_eq!(rows(&registry.conn, "capture_reservations_v1"), reservations);
        assert_eq!(registry.conn.pragma_query_value::<i64, _>(None, "schema_version", |row| row.get(0)).unwrap(), schema_version);
        assert_eq!(registry.conn.total_changes(), changes);
        assert!(!missing.wav_path.exists());
        assert_eq!(fs::read(&retained.wav_path).unwrap(), b"previous recording: retain exactly");
        assert_eq!(fs::read(&legacy_path).unwrap(), b"legacy recording: retain exactly");
    }

    #[test]
    fn reservation_persists_original_bytes_and_retry_never_authorizes_recapture() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path());
        let value = manifest(dir.path(), "run-1", "audio-1", "audio-1.wav");
        let mut bytes = raw(&value);
        bytes.extend_from_slice(b" \n\t");
        let mut registry = CaptureRegistry::open(&db).unwrap();
        let first = match registry.reserve("request-1", &bytes).unwrap() {
            ReserveOutcome::New(permit) => permit.reservation().clone(),
            _ => panic!(),
        };
        assert_eq!(first.manifest_json, bytes);
        assert_eq!(
            first.manifest.config_snapshot["gain"].as_f64(),
            Some(0.052151499999999996_f64)
        );
        assert!(!value.wav_path.exists());
        drop(registry);
        fs::write(&value.wav_path, b"partial recording").unwrap();
        let mut registry = CaptureRegistry::open(&db).unwrap();
        let again = registry.reserve("request-1", &bytes).unwrap();
        assert_eq!(again, ReserveOutcome::ExistingNeedsRecovery(first.clone()));
        assert_eq!(registry.get("request-1").unwrap(), Some(first.clone()));
        assert_eq!(registry.get_by_run("run-1").unwrap(), Some(first));
        assert_eq!(fs::read(value.wav_path).unwrap(), b"partial recording");
        let old: String = registry
            .conn
            .query_row(
                "SELECT product_model FROM audio_data_table WHERE audio_data_id='legacy-id'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(old, "preserve");
    }

    #[test]
    fn dropping_a_new_permit_never_reissues_capture_authority() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path());
        let value = manifest(dir.path(), "run-permit", "audio-permit", "TOKEN123.WAV");
        let bytes = raw(&value);
        let mut registry = CaptureRegistry::open(&db).unwrap();
        let permit = match registry.reserve("request-permit", &bytes).unwrap() {
            ReserveOutcome::New(permit) => permit,
            other => panic!("expected the only new permit: {other:?}"),
        };
        assert_eq!(permit.reservation().request_id, "request-permit");
        assert_eq!(permit.reservation().manifest_json, bytes);
        drop(permit);
        assert!(matches!(
            registry.reserve("request-permit", &bytes).unwrap(),
            ReserveOutcome::ExistingNeedsRecovery(_)
        ));
        drop(registry);
        let mut reopened = CaptureRegistry::open(&db).unwrap();
        assert!(matches!(
            reopened.reserve("request-permit", &bytes).unwrap(),
            ReserveOutcome::ExistingNeedsRecovery(_)
        ));
        assert!(!value.wav_path.exists());
    }

    #[test]
    fn different_snapshots_or_competing_ids_and_paths_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path());
        let mut registry = CaptureRegistry::open(&db).unwrap();
        let first = manifest(dir.path(), "run-1", "audio-1", "audio-1.wav");
        reserve_new(&mut registry, "req-1", &first);
        let mut changed = first.clone();
        changed.config_snapshot = json!({"gain":2});
        assert_eq!(
            registry.reserve("req-1", &raw(&changed)).unwrap_err().code,
            "RESERVATION_CONFLICT"
        );
        for value in [
            manifest(dir.path(), "RUN-1", "audio-2", "two.wav"),
            manifest(dir.path(), "run-2", "AUDIO-1", "three.wav"),
            manifest(dir.path(), "audio-1", "audio-2", "four.wav"),
            manifest(dir.path(), "run-2", "audio-2", "AUDIO-1.WAV"),
        ] {
            assert_eq!(
                registry.reserve("req-2", &raw(&value)).unwrap_err().code,
                "RESERVATION_CONFLICT"
            );
            assert!(!value.wav_path.exists());
        }
        assert_eq!(
            registry.get("req-1").unwrap().unwrap().manifest_json,
            raw(&first)
        );
    }

    #[test]
    fn old_audio_ids_and_paths_are_not_reused_even_if_file_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path());
        let existing = dir.path().join("old.wav");
        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "INSERT INTO audio_data_table VALUES ('other',?1,'unchanged')",
            [existing.to_str().unwrap()],
        )
        .unwrap();
        drop(conn);
        let mut registry = CaptureRegistry::open(&db).unwrap();
        let id_conflict = manifest(dir.path(), "run-a", "legacy-id", "new.wav");
        assert_eq!(
            registry
                .reserve("req-a", &raw(&id_conflict))
                .unwrap_err()
                .code,
            "LEGACY_CONFLICT"
        );
        let path_conflict = manifest(dir.path(), "run-b", "audio-b", "OLD.WAV");
        assert_eq!(
            registry
                .reserve("req-b", &raw(&path_conflict))
                .unwrap_err()
                .code,
            "LEGACY_CONFLICT"
        );
        assert!(!existing.exists());
    }

    #[test]
    fn existing_file_missing_db_and_incompatible_schema_are_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.db");
        assert!(CaptureRegistry::open(&missing).is_err());
        assert!(!missing.exists());
        let bad_db = dir.path().join("bad.db");
        let conn = Connection::open(&bad_db).unwrap();
        conn.execute_batch("CREATE TABLE audio_data_table(audio_data_id TEXT, file_path TEXT); CREATE TABLE capture_reservations_v1(unrelated TEXT); INSERT INTO capture_reservations_v1 VALUES('keep');").unwrap();
        drop(conn);
        assert!(CaptureRegistry::open(&bad_db).is_err());
        let conn = Connection::open(&bad_db).unwrap();
        assert_eq!(
            conn.query_row("SELECT unrelated FROM capture_reservations_v1", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap(),
            "keep"
        );

        let db = database(dir.path());
        let existing = dir.path().join("present.wav");
        fs::write(&existing, b"recording").unwrap();
        let mut registry = CaptureRegistry::open(&db).unwrap();
        let value = manifest(dir.path(), "run-1", "audio-1", "present.wav");
        assert_eq!(
            registry.reserve("req-1", &raw(&value)).unwrap_err().code,
            "PATH_CONFLICT"
        );
        assert_eq!(fs::read(existing).unwrap(), b"recording");
    }

    #[test]
    fn invalid_oversize_deep_or_already_started_manifests_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path());
        let mut registry = CaptureRegistry::open(&db).unwrap();
        let value = manifest(dir.path(), "run-1", "audio-1", "one.wav");
        assert_eq!(
            registry
                .reserve("req", &vec![b' '; MAX_MANIFEST_BYTES + 1])
                .unwrap_err()
                .code,
            "INVALID_MANIFEST"
        );
        let nested = format!(
            "{}0{}",
            "[".repeat(MAX_JSON_DEPTH + 1),
            "]".repeat(MAX_JSON_DEPTH + 1)
        );
        assert_eq!(
            registry.reserve("req", nested.as_bytes()).unwrap_err().code,
            "INVALID_MANIFEST"
        );
        let mut started = value.clone();
        started.phase = ManifestPhase::Capturing;
        assert_eq!(
            registry.reserve("req", &raw(&started)).unwrap_err().code,
            "INVALID_MANIFEST"
        );
        let encoded = String::from_utf8(raw(&value)).unwrap();
        let ambiguous = encoded.replacen(
            "\"config_snapshot\":{",
            "\"config_snapshot\":{\"x\":1,\"x\":2,",
            1,
        );
        assert_ne!(encoded, ambiguous);
        assert_eq!(
            registry
                .reserve("req", ambiguous.as_bytes())
                .unwrap_err()
                .code,
            "INVALID_MANIFEST"
        );
        let old_config = serde_json::to_string(&value.config_snapshot).unwrap();
        let many_small_numbers = format!("[{}]", vec!["1e9"; 11000].join(","));
        let compact = encoded.replacen(
            &format!("\"config_snapshot\":{old_config}"),
            &format!("\"config_snapshot\":{many_small_numbers}"),
            1,
        );
        assert!(compact.len() < MAX_MANIFEST_BYTES);
        assert_eq!(
            registry
                .reserve("req", compact.as_bytes())
                .unwrap_err()
                .code,
            "INVALID_MANIFEST"
        );
        let mut relative = value.clone();
        relative.wav_path = PathBuf::from("relative.wav");
        assert_eq!(
            registry.reserve("req", &raw(&relative)).unwrap_err().code,
            "INVALID_PATH"
        );
        assert_eq!(
            registry.reserve(" req", &raw(&value)).unwrap_err().code,
            "INVALID_ARGUMENT"
        );
        assert_eq!(registry.get("req").unwrap(), None);
        assert!(!value.wav_path.exists());
    }

    #[test]
    fn random_83_names_are_independent_and_do_not_use_a_fallback() {
        assert_eq!(
            generate_wav_name_with(|bytes| {
                *bytes = [0; 8];
                Ok(())
            })
            .unwrap(),
            "00000000.WAV"
        );
        let mut calls = 0;
        let value = generate_wav_name_with(|bytes| {
            calls += 1;
            *bytes = if calls == 1 { [255; 8] } else { [1; 8] };
            Ok(())
        })
        .unwrap();
        assert_eq!(calls, 2);
        assert!(validate_wav_path(&std::env::temp_dir().join(value)).is_ok());
        assert_eq!(
            generate_wav_name_with(|_| Err("entropy unavailable".into()))
                .unwrap_err()
                .code,
            "RANDOM_ERROR"
        );
        let generated = generate_wav_name().unwrap();
        assert_eq!(generated.len(), 12);
        assert!(generated[..8]
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()));
    }

    #[test]
    fn rejects_long_lowercase_and_short_alias_target_names_before_creating_files() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path());
        let mut registry = CaptureRegistry::open(&db).unwrap();
        let mut value = manifest(dir.path(), "run-1", "audio-1", "GOOD.WAV");
        for name in [
            "LongRecordingName.wav",
            "LONGRE~1.WAV",
            "lower.WAV",
            "BAD-NAME.WAV",
            "CON.WAV",
            "NINECHARS.WAV",
            "GOOD.wav",
        ] {
            value.wav_path = dir.path().join(name);
            assert_eq!(
                registry.reserve("req", &raw(&value)).unwrap_err().code,
                "INVALID_PATH"
            );
            assert!(!value.wav_path.exists());
        }
    }

    #[cfg(windows)]
    #[test]
    fn win32_ambiguous_legacy_paths_are_rejected_before_name_filtering() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path());
        let mut registry = CaptureRegistry::open(&db).unwrap();
        let target = dir.path().join("ABC.WAV");
        let value = manifest(dir.path(), "run-1", "audio-1", "ABC.WAV");
        for suffix in [".", " ", "::$DATA"] {
            let old_path = format!("{}{suffix}", target.display());
            registry
                .conn
                .execute(
                    "UPDATE audio_data_table SET file_path=?1 WHERE audio_data_id='legacy-id'",
                    [&old_path],
                )
                .unwrap();
            assert_eq!(
                registry.reserve("req", &raw(&value)).unwrap_err().code,
                "LEGACY_PATH_AMBIGUOUS"
            );
            assert!(!target.exists());
            fs::write(&target, b"real windows path").unwrap();
            assert_eq!(fs::read(&old_path).unwrap(), b"real windows path");
            fs::remove_file(&target).unwrap();
        }
        for old_path in [
            "relative.wav".to_string(),
            r"\\server\share\x.wav".to_string(),
            dir.path()
                .join("missing-parent")
                .join("OLD.WAV")
                .display()
                .to_string(),
        ] {
            registry
                .conn
                .execute(
                    "UPDATE audio_data_table SET file_path=?1 WHERE audio_data_id='legacy-id'",
                    [&old_path],
                )
                .unwrap();
            assert_eq!(
                registry.reserve("req", &raw(&value)).unwrap_err().code,
                "LEGACY_PATH_AMBIGUOUS"
            );
            assert!(!target.exists());
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_unicode_filename_comparison_is_ordinal_and_checked() {
        assert!(platform::same_filename("Ä.WAV", "ä.wav").unwrap());
        assert!(!platform::same_filename("Ä.WAV", "A.WAV").unwrap());
        assert_eq!(
            platform::same_filename("", "A.WAV").unwrap_err().code,
            "INVALID_PATH"
        );
    }

    #[cfg(windows)]
    #[test]
    fn existing_and_future_windows_short_name_aliases_are_never_reserved() {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;
        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path());
        let mut registry = CaptureRegistry::open(&db).unwrap();
        let long = dir.path().join("LongRecordingName.wav");
        fs::write(&long, b"existing recording").unwrap();
        let input: Vec<u16> = long.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut buffer = vec![0u16; 32768];
        let size =
            unsafe { GetShortPathNameW(input.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) }
                as usize;
        assert!(size > 0 && size < buffer.len());
        let short = PathBuf::from(std::ffi::OsString::from_wide(&buffer[..size]));
        let mut value = manifest(dir.path(), "run-1", "audio-1", "GOOD.WAV");
        value.wav_path = short;
        assert_eq!(
            registry.reserve("req", &raw(&value)).unwrap_err().code,
            "INVALID_PATH"
        );
        assert_eq!(fs::read(&long).unwrap(), b"existing recording");
        fs::remove_file(&long).unwrap();
        registry
            .conn
            .execute(
                "UPDATE audio_data_table SET file_path=?1 WHERE audio_data_id='legacy-id'",
                [dir.path().join("LONGRE~1.WAV").to_str().unwrap()],
            )
            .unwrap();
        value.wav_path = long.clone();
        assert_eq!(
            registry.reserve("req", &raw(&value)).unwrap_err().code,
            "INVALID_PATH"
        );
        assert!(!long.exists());
    }

    #[test]
    fn immutable_rows_and_checksum_detect_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path());
        let mut registry = CaptureRegistry::open(&db).unwrap();
        let value = manifest(dir.path(), "run-1", "audio-1", "one.wav");
        reserve_new(&mut registry, "req", &value);
        assert!(registry
            .conn
            .execute("UPDATE capture_reservations_v1 SET manifest_json=x'31'", [])
            .is_err());
        assert!(registry
            .conn
            .execute("DELETE FROM capture_reservations_v1", [])
            .is_err());
        assert!(registry.conn.execute("INSERT OR REPLACE INTO capture_reservations_v1 SELECT * FROM capture_reservations_v1", []).is_err());
        registry.conn.execute_batch("DROP TRIGGER capture_reservations_v1_no_update; UPDATE capture_reservations_v1 SET manifest_json=x'31';").unwrap();
        assert_eq!(registry.get("req").unwrap_err().code, "INVALID_REGISTRY");
    }

    struct FailBefore;
    impl Faults for FailBefore {
        fn before_commit(&self) -> std::io::Result<()> {
            Err(std::io::Error::other("injected"))
        }
    }
    struct FailAfter;
    impl Faults for FailAfter {
        fn after_commit(&self) -> std::io::Result<()> {
            Err(std::io::Error::other("injected"))
        }
    }
    #[test]
    fn transaction_failure_and_lost_response_have_distinct_recovery_semantics() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path());
        let mut registry = CaptureRegistry::open(&db).unwrap();
        let value = manifest(dir.path(), "run-1", "audio-1", "one.wav");
        assert_eq!(
            reserve_impl(&mut registry.conn, "req", &raw(&value), &FailBefore)
                .unwrap_err()
                .code,
            "DATABASE_ERROR"
        );
        assert_eq!(registry.get("req").unwrap(), None);
        assert_eq!(
            reserve_impl(&mut registry.conn, "req", &raw(&value), &FailAfter)
                .unwrap_err()
                .code,
            "COMMIT_UNCERTAIN"
        );
        drop(registry);
        let mut registry = CaptureRegistry::open(&db).unwrap();
        assert!(matches!(
            registry.reserve("req", &raw(&value)).unwrap(),
            ReserveOutcome::ExistingNeedsRecovery(_)
        ));
        assert!(!value.wav_path.exists());
    }

    #[test]
    fn concurrent_identical_requests_produce_only_one_new_reservation() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path());
        let first = CaptureRegistry::open(&db).unwrap();
        let second = CaptureRegistry::open(&db).unwrap();
        let value = manifest(dir.path(), "run-1", "audio-1", "one.wav");
        let bytes = raw(&value);
        let barrier = Arc::new(Barrier::new(2));
        let threads: Vec<_> = [first, second]
            .into_iter()
            .map(|mut registry| {
                let barrier = barrier.clone();
                let bytes = bytes.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    registry.reserve("req", &bytes)
                })
            })
            .collect();
        let results: Vec<_> = threads
            .into_iter()
            .map(|thread| thread.join().unwrap().unwrap())
            .collect();
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, ReserveOutcome::New(_)))
                .count(),
            1
        );
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, ReserveOutcome::ExistingNeedsRecovery(_)))
                .count(),
            1
        );
        assert!(!value.wav_path.exists());
    }

    #[test]
    fn concurrent_competing_requests_cannot_reserve_one_wav_path() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path());
        let first = CaptureRegistry::open(&db).unwrap();
        let second = CaptureRegistry::open(&db).unwrap();
        let values = [
            manifest(dir.path(), "run-1", "audio-1", "one.wav"),
            manifest(dir.path(), "run-2", "audio-2", "one.wav"),
        ];
        let barrier = Arc::new(Barrier::new(2));
        let threads: Vec<_> = [first, second]
            .into_iter()
            .zip(values)
            .enumerate()
            .map(|(index, (mut registry, value))| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    registry.reserve(&format!("req-{index}"), &raw(&value))
                })
            })
            .collect();
        let results: Vec<_> = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect();
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Ok(ReserveOutcome::New(_))))
                .count(),
            1
        );
        assert_eq!(
            results
                .iter()
                .filter(
                    |result| matches!(result, Err(error) if error.code == "RESERVATION_CONFLICT")
                )
                .count(),
            1
        );
        assert!(!dir.path().join("one.wav").exists());
    }

    #[test]
    fn recovery_list_is_bounded_and_continues_from_a_stable_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path());
        let mut registry = CaptureRegistry::open(&db).unwrap();
        for index in 0..3 {
            let value = manifest(
                dir.path(),
                &format!("run-{index}"),
                &format!("audio-{index}"),
                &format!("audio-{index}.wav"),
            );
            reserve_new(&mut registry, &format!("req-{index}"), &value);
        }
        drop(registry);
        let registry = CaptureRegistry::open(&db).unwrap();
        let first = registry.list(None, 2).unwrap();
        assert_eq!(
            first
                .entries
                .iter()
                .map(|entry| entry.request_id.as_str())
                .collect::<Vec<_>>(),
            ["req-0", "req-1"]
        );
        assert_eq!(first.next_request_id.as_deref(), Some("req-1"));
        let second = registry.list(first.next_request_id.as_deref(), 2).unwrap();
        assert_eq!(
            second
                .entries
                .iter()
                .map(|entry| entry.request_id.as_str())
                .collect::<Vec<_>>(),
            ["req-2"]
        );
        assert_eq!(second.next_request_id, None);
        assert_eq!(
            registry.list(None, 101).unwrap_err().code,
            "INVALID_ARGUMENT"
        );
    }

    #[test]
    fn commit_failure_leaves_no_partial_reservation() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path());
        let mut registry = CaptureRegistry::open(&db).unwrap();
        registry.conn.execute_batch("CREATE TABLE guard_parent(id INTEGER PRIMARY KEY); CREATE TABLE guard_child(id INTEGER REFERENCES guard_parent(id) DEFERRABLE INITIALLY DEFERRED); CREATE TRIGGER fail_capture_commit AFTER INSERT ON capture_reservations_v1 BEGIN INSERT INTO guard_child VALUES(9); END;").unwrap();
        let value = manifest(dir.path(), "run-1", "audio-1", "one.wav");
        assert_eq!(
            registry.reserve("req", &raw(&value)).unwrap_err().code,
            "COMMIT_UNCERTAIN"
        );
        assert_eq!(registry.get("req").unwrap(), None);
        assert!(!value.wav_path.exists());
    }

    #[test]
    fn process_exit_before_and_after_commit_never_creates_a_wav_or_retriggers() {
        const FLAG: &str = "JINGCHEN_REGISTRY_CRASH_FIXTURE";
        const MODE: &str = "JINGCHEN_REGISTRY_CRASH_AFTER_COMMIT";
        if let Some(root) = std::env::var_os(FLAG) {
            struct Crash(bool);
            impl Faults for Crash {
                fn before_commit(&self) -> std::io::Result<()> {
                    if !self.0 {
                        std::process::exit(91);
                    }
                    Ok(())
                }
                fn after_commit(&self) -> std::io::Result<()> {
                    if self.0 {
                        std::process::exit(92);
                    }
                    Ok(())
                }
            }
            let root = PathBuf::from(root);
            let mut registry = CaptureRegistry::open(&root.join("legacy.db")).unwrap();
            let value = manifest(&root, "run-1", "audio-1", "one.wav");
            let _ = reserve_impl(
                &mut registry.conn,
                "req",
                &raw(&value),
                &Crash(std::env::var_os(MODE).is_some()),
            );
            panic!("crash hook not reached");
        }
        for after_commit in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let db = database(dir.path());
            drop(CaptureRegistry::open(&db).unwrap());
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child.arg("--exact").arg("capture_registry::tests::process_exit_before_and_after_commit_never_creates_a_wav_or_retriggers").env(FLAG, dir.path());
            if after_commit {
                child.env(MODE, "1");
            }
            let output = child.output().unwrap();
            assert_eq!(
                output.status.code(),
                Some(if after_commit { 92 } else { 91 }),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let mut registry = CaptureRegistry::open(&db).unwrap();
            let value = manifest(dir.path(), "run-1", "audio-1", "one.wav");
            if after_commit {
                assert!(matches!(
                    registry.reserve("req", &raw(&value)).unwrap(),
                    ReserveOutcome::ExistingNeedsRecovery(_)
                ));
            } else {
                assert_eq!(registry.get("req").unwrap(), None);
            }
            assert!(!value.wav_path.exists());
        }
    }

    #[test]
    fn changed_recording_directory_invalidates_a_reservation() {
        let dir = tempfile::tempdir().unwrap();
        let recording_dir = dir.path().join("recordings");
        fs::create_dir(&recording_dir).unwrap();
        let db = database(dir.path());
        let mut registry = CaptureRegistry::open(&db).unwrap();
        let value = manifest(&recording_dir, "run-1", "audio-1", "one.wav");
        let reserved = reserve_new(&mut registry, "req", &value);
        verify_reserved_directory(&reserved).unwrap();
        drop(registry);
        fs::rename(&recording_dir, dir.path().join("previous")).unwrap();
        let mut registry = CaptureRegistry::open(&db).unwrap();
        assert_eq!(registry.get("req").unwrap(), Some(reserved.clone()));
        assert_eq!(registry.list(None, 10).unwrap().entries.len(), 1);
        assert!(matches!(
            registry.reserve("req", &raw(&value)).unwrap(),
            ReserveOutcome::ExistingNeedsRecovery(_)
        ));
        assert!(verify_reserved_directory(&reserved).is_err());
        fs::create_dir(&recording_dir).unwrap();
        assert_eq!(
            verify_reserved_directory(&reserved).unwrap_err().code,
            "DIRECTORY_CHANGED"
        );
        assert!(!value.wav_path.exists());
    }

    #[cfg(windows)]
    #[test]
    fn differently_spelled_parent_alias_cannot_reserve_the_same_target() {
        use std::os::windows::fs::symlink_dir;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let child = real.join("child");
        fs::create_dir_all(&child).unwrap();
        let alias = dir.path().join("alias");
        if let Err(error) = symlink_dir(&real, &alias) {
            eprintln!("symlink creation unavailable on this Windows host: {error}");
            return;
        }
        let db = database(dir.path());
        let mut registry = CaptureRegistry::open(&db).unwrap();
        let first = manifest(&child, "run-1", "audio-1", "target.wav");
        reserve_new(&mut registry, "req-1", &first);
        let other = manifest(&alias.join("child"), "run-2", "audio-2", "TARGET.WAV");
        assert_eq!(
            registry.reserve("req-2", &raw(&other)).unwrap_err().code,
            "RESERVATION_CONFLICT"
        );
        // A restart or directory recreation can change the stored numeric ID;
        // the old path still resolves to the same target through the alias.
        fs::rename(&child, real.join("previous-child")).unwrap();
        fs::create_dir(&child).unwrap();
        assert_eq!(
            registry.reserve("req-2", &raw(&other)).unwrap_err().code,
            "RESERVATION_CONFLICT"
        );
        assert!(!first.wav_path.exists());
        assert!(!other.wav_path.exists());
    }
}

#[cfg(unix)]
mod platform {
    use super::{error, Result};
    use std::fs::{self, File};
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;
    pub struct Directory(File);
    pub fn validate_local_path(_: &Path) -> Result<()> {
        Ok(())
    }
    pub fn same_filename(left: &str, right: &str) -> Result<bool> {
        Ok(left.to_lowercase() == right.to_lowercase())
    }
    pub fn open_directory(path: &Path) -> Result<Directory> {
        let before = fs::symlink_metadata(path)
            .map_err(|e| error("PATH_UNAVAILABLE", format!("无法检查录音目录：{e}")))?;
        if !before.is_dir() || before.file_type().is_symlink() {
            return Err(error("INVALID_PATH", "录音目录不是普通目录或为符号链接"));
        }
        let file = File::open(path)
            .map_err(|e| error("PATH_UNAVAILABLE", format!("无法打开录音目录：{e}")))?;
        let after = file
            .metadata()
            .map_err(|e| error("PATH_UNAVAILABLE", format!("无法检查录音目录：{e}")))?;
        if !after.is_dir() || before.dev() != after.dev() || before.ino() != after.ino() {
            return Err(error("DIRECTORY_CHANGED", "录音目录在检查时发生变化"));
        }
        Ok(Directory(file))
    }
    impl Directory {
        pub fn identity(&self) -> Result<Vec<u8>> {
            let meta = self
                .0
                .metadata()
                .map_err(|e| error("PATH_UNAVAILABLE", format!("无法确认录音目录身份：{e}")))?;
            let mut key = Vec::with_capacity(16);
            key.extend_from_slice(&meta.dev().to_le_bytes());
            key.extend_from_slice(&meta.ino().to_le_bytes());
            Ok(key)
        }
    }
}

#[cfg(not(any(windows, unix)))]
mod platform {
    use super::{error, Result};
    use std::path::Path;
    pub struct Directory;
    pub fn validate_local_path(_: &Path) -> Result<()> {
        Err(error("UNSUPPORTED_PLATFORM", "当前平台不支持录音路径检查"))
    }
    pub fn same_filename(_: &str, _: &str) -> Result<bool> {
        unreachable!()
    }
    pub fn open_directory(_: &Path) -> Result<Directory> {
        Err(error(
            "UNSUPPORTED_PLATFORM",
            "当前平台无法确认录音目录身份",
        ))
    }
    impl Directory {
        pub fn identity(&self) -> Result<Vec<u8>> {
            unreachable!()
        }
    }
}
