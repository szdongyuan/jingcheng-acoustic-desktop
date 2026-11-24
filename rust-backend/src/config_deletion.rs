//! Exact confirmation and atomic removal of a configuration and its owned rows.

use std::fs::OpenOptions;
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use jingchen_backend::config_id_history;
use rusqlite::{
    ffi, types::ValueRef, Connection, OptionalExtension, Transaction, TransactionBehavior,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use windows_sys::Win32::{
    Foundation::{HANDLE, INVALID_HANDLE_VALUE},
    Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandleEx, FILE_ID_INFO, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    },
};

use crate::{config_output, database};

type Error = (&'static str, String);
type Result<T> = std::result::Result<T, Error>;
type Fingerprint = [u8; 32];

const CONFIG_TABLE: &str = "test_config_table";
const CHANNELS: &str = "channel_config_table";
const AI_BINDING: &str = "test_config_ai_binding_table";
const OUTPUT: &str = "jingchen_config_output_v1";
const SQLITE_WORK_BUDGET: Duration = Duration::from_millis(250);
const MAX_SNAPSHOT_BYTES: usize = 8 * 1024 * 1024;
const MAX_CHANNEL_ROWS: usize = 1024;

#[derive(Default)]
pub(crate) struct ConfigDeletion {
    pending: Mutex<Option<Confirmation>>,
}

struct Confirmation {
    epoch: u64,
    config_id: i64,
    token: String,
    database_path: PathBuf,
    file_id: DatabaseFileId,
    observer: Option<Connection>,
    data_version: i64,
    snapshot: Snapshot,
    attempted: bool,
}

impl ConfigDeletion {
    pub(crate) fn revoke_session(&self) {
        *self.lock() = None;
    }

    fn lock(&self) -> MutexGuard<'_, Option<Confirmation>> {
        self.pending.lock().unwrap_or_else(|error| {
            // A driver or application panic is reconciled by readback. The
            // original confirmation must not become usable for a second write.
            let mut pending = PoisonError::into_inner(error);
            if let Some(pending) = pending.as_mut() {
                pending.attempted = true;
            }
            self.pending.clear_poison();
            pending
        })
    }

    pub(crate) fn call(
        &self,
        method: &str,
        epoch: u64,
        db_path: &Path,
        params: &Value,
    ) -> Result<Value> {
        let mut state = self.lock();
        if state.as_ref().is_some_and(|pending| pending.epoch != epoch) {
            *state = None;
        }
        let config_id = parse_config_id(&params["config_id"])?;
        if method == "config.delete_prepare" {
            let (pending, response) = Self::prepare(epoch, db_path, config_id)?;
            *state = Some(pending);
            return Ok(response);
        }
        let pending = state
            .as_mut()
            .filter(|pending| {
                pending.config_id == config_id
                    && pending.database_path == db_path
                    && Some(pending.token.as_str()) == params["confirmation"].as_str()
            })
            .ok_or_else(stale_confirmation)?;

        match method {
            "config.delete" => {
                pending.execute(db_path)?;
                Ok(json!({"config_id":config_id.to_string(),"deleted":true}))
            }
            "config.delete_status" => {
                let phase = pending.status(db_path)?;
                Ok(json!({"config_id":config_id.to_string(),"phase":phase}))
            }
            _ => Err(("METHOD_NOT_FOUND", "未知的配置删除操作".into())),
        }
    }

    fn prepare(epoch: u64, db_path: &Path, config_id: i64) -> Result<(Confirmation, Value)> {
        // Keep the same pager for data_version comparison across calls. This
        // connection holds no transaction or in-process lease while parked.
        let mut observer = database::open_device_settings(db_path, false).map_err(db_error)?;
        let file_id = connection_file_id(&observer)?;
        verify_path(db_path, &file_id)?;
        let (data_version, snapshot) = read_snapshot(&mut observer, config_id)?;
        let snapshot = snapshot.ok_or_else(|| ("NOT_FOUND", "配置不存在或已被删除".into()))?;
        let mut random = [0_u8; 24];
        getrandom::fill(&mut random)
            .map_err(|err| ("BACKEND_ERROR", format!("无法生成配置删除确认码：{err}")))?;
        let token: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let response = json!({
            "config_id":config_id.to_string(), "config_name":snapshot.name, "confirmation":token,
            "channels_removed":snapshot.channels, "ai_binding_removed":snapshot.has_ai_binding,
        });
        let pending = Confirmation {
            epoch,
            config_id,
            token,
            database_path: db_path.to_owned(),
            file_id,
            observer: Some(observer),
            data_version,
            snapshot,
            attempted: false,
        };
        Ok((pending, response))
    }
}

impl Confirmation {
    fn execute(&mut self, path: &Path) -> Result<()> {
        if self.attempted {
            return Err(stale_confirmation());
        }
        // Consume the token before any attempt. The receipt is still usable
        // for an explicit readback, including after an uncertain COMMIT.
        self.attempted = true;
        verify_path(path, &self.file_id)?;
        let conn = self.observer.as_mut().ok_or_else(stale_confirmation)?;
        let result = execute_delete(
            conn,
            self.config_id,
            self.data_version,
            &self.snapshot,
            || verify_path(path, &self.file_id),
        );
        if result.is_ok() || !conn.is_autocommit() {
            // Success keeps only a scoped receipt. A failed rollback cannot
            // leave the parked observer holding locks either.
            self.observer.take();
        }
        result
    }

    fn status(&mut self, path: &Path) -> Result<&'static str> {
        verify_path(path, &self.file_id)?;
        if self
            .observer
            .as_ref()
            .is_some_and(|conn| !conn.is_autocommit())
        {
            self.observer.take();
        }
        let (version_matches, current) = if let Some(observer) = &mut self.observer {
            let (version, snapshot) = read_snapshot(observer, self.config_id)?;
            (version == self.data_version, snapshot)
        } else {
            let mut reader = database::open_device_settings(path, true).map_err(db_error)?;
            if connection_file_id(&reader)? != self.file_id {
                return Err(stale_config());
            }
            (false, read_snapshot(&mut reader, self.config_id)?.1)
        };
        verify_path(path, &self.file_id)?;
        Ok(match current {
            None => "missing",
            Some(current) if version_matches && current == self.snapshot => "unchanged",
            Some(_) => "changed",
        })
    }
}

#[derive(PartialEq, Eq)]
struct DatabaseFileId(u64, [u8; 16]);

fn verify_path(path: &Path, expected: &DatabaseFileId) -> Result<()> {
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(path)
        .map_err(db_error)?;
    if &file_id(file.as_raw_handle())? != expected {
        return Err(stale_config());
    }
    Ok(())
}

fn connection_file_id(conn: &Connection) -> Result<DatabaseFileId> {
    let mut handle: HANDLE = std::ptr::null_mut();
    // SAFETY: Windows SQLite borrows its currently open main file HANDLE.
    // The live Connection owns that handle through the immediate identity read.
    let rc = unsafe {
        ffi::sqlite3_file_control(
            conn.handle(),
            c"main".as_ptr(),
            ffi::SQLITE_FCNTL_WIN32_GET_HANDLE,
            (&mut handle as *mut HANDLE).cast(),
        )
    };
    if rc != ffi::SQLITE_OK || handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(("DATABASE_ERROR", "无法确认已打开的配置数据库文件".into()));
    }
    file_id(handle)
}

fn file_id(handle: HANDLE) -> Result<DatabaseFileId> {
    let mut info = FILE_ID_INFO::default();
    // SAFETY: the caller holds a live handle, and info is writable FileIdInfo storage.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(db_error(std::io::Error::last_os_error()));
    }
    Ok(DatabaseFileId(
        info.VolumeSerialNumber,
        info.FileId.Identifier,
    ))
}

fn read_snapshot(conn: &mut Connection, id: i64) -> Result<(i64, Option<Snapshot>)> {
    with_deadline(conn, |conn| {
        let tx = conn.transaction().map_err(db_error)?;
        let version = data_version(&tx)?;
        let snapshot = Snapshot::read(&tx, id)?;
        tx.commit().map_err(db_error)?;
        Ok((version, snapshot))
    })
}

fn execute_delete(
    conn: &mut Connection,
    id: i64,
    expected_version: i64,
    expected: &Snapshot,
    recheck_path: impl FnOnce() -> Result<()>,
) -> Result<()> {
    with_deadline(conn, |conn| {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let removed = (|| {
            // Same-connection data_version inside the write lock witnesses even
            // an exact ABA caused by an older client. Other database changes
            // conservatively require a new confirmation.
            if data_version(&tx)? != expected_version
                || Snapshot::read(&tx, id)?.as_ref() != Some(expected)
            {
                return Err(stale_config());
            }
            remove_owned_rows(&tx, id, expected)?;
            let changes_before = tx.total_changes();
            config_id_history::record_deletion(&tx, id).map_err(db_error)?;
            if tx.total_changes().checked_sub(changes_before) != Some(1) {
                return Err(side_effect());
            }
            recheck_path()
        })();
        tx.progress_handler(0, None::<fn() -> bool>);
        if let Err(error) = removed {
            if !tx.is_autocommit() {
                tx.rollback().map_err(uncertain)?;
            }
            return Err(error);
        }
        tx.commit().map_err(uncertain)
    })
}

fn remove_owned_rows(tx: &Transaction<'_>, id: i64, expected: &Snapshot) -> Result<()> {
    let retired = config_output::retire_on_overwrite(tx, id)?;
    let mut output_budget = MAX_SNAPSHOT_BYTES;
    let retired_slot = read_output_slot(tx, id, &mut output_budget)?;
    if !OutputSlot::attest_retirement(expected.output.as_ref(), retired_slot.as_ref(), retired) {
        return Err(side_effect());
    }
    // Explicit child removal works both with the official FK CASCADE layout
    // and with older local schemas that omitted the cascade.
    for (table, count) in [
        (CHANNELS, expected.channels),
        (AI_BINDING, usize::from(expected.has_ai_binding)),
        (CONFIG_TABLE, 1),
    ] {
        delete_rows(tx, table, id, count)?;
    }
    for table in [CONFIG_TABLE, CHANNELS, AI_BINDING] {
        if has_table(tx, table)? {
            let sql = format!("SELECT EXISTS(SELECT 1 FROM main.{table} WHERE config_id=?1)");
            if tx
                .query_row(&sql, [id], |row| row.get::<_, bool>(0))
                .map_err(db_error)?
            {
                return Err(side_effect());
            }
        }
    }
    if read_output_slot(tx, id, &mut output_budget)? != retired_slot {
        return Err(side_effect());
    }
    Ok(())
}

fn delete_rows(tx: &Transaction<'_>, table: &str, id: i64, count: usize) -> Result<()> {
    if count == 0 {
        return Ok(());
    }
    let sql = format!("DELETE FROM main.{table} WHERE config_id=?1");
    let before = tx.total_changes();
    if tx.execute(&sql, [id]).map_err(db_error)? != count
        || tx.total_changes().checked_sub(before) != Some(count as u64)
    {
        return Err(side_effect());
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
struct Snapshot {
    name: String,
    config: TableRows,
    channel_rows: TableRows,
    ai_rows: TableRows,
    channels: usize,
    has_ai_binding: bool,
    output: Option<OutputSlot>,
}

impl Snapshot {
    fn read(tx: &Transaction<'_>, id: i64) -> Result<Option<Self>> {
        let mut budget = MAX_SNAPSHOT_BYTES;
        let (config, name) = read_rows(tx, CONFIG_TABLE, id, 1, &mut budget)?;
        let Some(name) = name else { return Ok(None) };
        let (channel_rows, _) = read_rows(tx, CHANNELS, id, MAX_CHANNEL_ROWS, &mut budget)?;
        let (ai_rows, _) = read_rows(tx, AI_BINDING, id, 1, &mut budget)?;
        let output = read_output_slot(tx, id, &mut budget)?;
        Ok(Some(Self {
            name,
            config,
            channels: channel_rows.rows.len(),
            has_ai_binding: !ai_rows.rows.is_empty(),
            channel_rows,
            ai_rows,
            output,
        }))
    }
}

#[derive(Default, PartialEq, Eq)]
struct TableRows {
    columns: Vec<String>,
    rows: Vec<Fingerprint>,
}

fn read_rows(
    tx: &Transaction<'_>,
    table: &str,
    id: i64,
    limit: usize,
    budget: &mut usize,
) -> Result<(TableRows, Option<String>)> {
    if !has_table(tx, table)? {
        if table == CONFIG_TABLE {
            return Err(schema_error());
        }
        return Ok((TableRows::default(), None));
    }
    let sql = format!("SELECT * FROM main.{table} WHERE config_id=?1 LIMIT ?2");
    let mut stmt = tx.prepare(&sql).map_err(db_error)?;
    let id_column = stmt.column_index("config_id").map_err(|_| schema_error())?;
    let name_column = if table == CONFIG_TABLE {
        Some(
            stmt.column_index("config_name")
                .map_err(|_| schema_error())?,
        )
    } else {
        None
    };
    let columns: Vec<_> = stmt.column_names().into_iter().map(str::to_owned).collect();
    let mut rows = stmt
        .query(rusqlite::params![id, (limit + 1) as i64])
        .map_err(db_error)?;
    let mut snapshots = Vec::new();
    let mut name = None;
    while let Some(row) = rows.next().map_err(db_error)? {
        if snapshots.len() == limit
            || row.get_ref(id_column).map_err(db_error)? != ValueRef::Integer(id)
        {
            return Err(schema_error());
        }
        if let Some(index) = name_column {
            let raw = row.get_ref(index).map_err(db_error)?;
            let text = raw
                .as_str()
                .ok()
                .filter(|text| {
                    !text.trim().is_empty() && text.len() <= 4096 && !text.contains('\0')
                })
                .ok_or(("INVALID_CONFIG", "配置名称无法用于删除确认".into()))?;
            name = Some(text.to_owned());
        }
        let mut hash = Sha256::new();
        for index in 0..columns.len() {
            hash_value(&mut hash, row.get_ref(index).map_err(db_error)?, budget)?;
        }
        snapshots.push(hash.finalize().into());
    }
    snapshots.sort_unstable();
    Ok((
        TableRows {
            columns,
            rows: snapshots,
        },
        name,
    ))
}

#[derive(PartialEq, Eq)]
struct OutputSlot {
    generation: Fingerprint,
    valid_generation: bool,
    bound: bool,
    fingerprint: Fingerprint,
}

impl OutputSlot {
    fn attest_retirement(before: Option<&Self>, after: Option<&Self>, retired: bool) -> bool {
        if let Some(before) = before.filter(|slot| slot.bound) {
            retired
                && after.is_some_and(|slot| {
                    !slot.bound && slot.valid_generation && slot.generation != before.generation
                })
        } else {
            !retired && before == after
        }
    }
}

fn read_output_slot(
    tx: &Transaction<'_>,
    id: i64,
    budget: &mut usize,
) -> Result<Option<OutputSlot>> {
    if !has_table(tx, OUTPUT)? {
        return Ok(None);
    }
    let mut stmt = tx.prepare(
        "SELECT config_id,generation,binding FROM main.jingchen_config_output_v1 WHERE config_id=?1 LIMIT 2",
    ).map_err(db_error)?;
    let mut rows = stmt.query([id]).map_err(db_error)?;
    let Some(row) = rows.next().map_err(db_error)? else {
        return Ok(None);
    };
    let owner = row.get_ref(0).map_err(db_error)?;
    if owner != ValueRef::Integer(id) {
        return Err(schema_error());
    }
    let generation = row.get_ref(1).map_err(db_error)?;
    let valid_generation = matches!(generation, ValueRef::Text(bytes) if bytes.len() == 32
        && bytes.iter().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b)));
    let binding = row.get_ref(2).map_err(db_error)?;
    let bound = binding != ValueRef::Null;
    let mut hash = Sha256::new();
    hash_value(&mut hash, generation, budget)?;
    let generation_hash = hash.clone().finalize().into();
    hash_value(&mut hash, binding, budget)?;
    let fingerprint = hash.finalize().into();
    if rows.next().map_err(db_error)?.is_some() {
        return Err(schema_error());
    }
    Ok(Some(OutputSlot {
        generation: generation_hash,
        valid_generation,
        bound,
        fingerprint,
    }))
}

fn has_table(conn: &Connection, name: &str) -> Result<bool> {
    let kind = conn
        .query_row(
            "SELECT type FROM pragma_table_list(?1) WHERE schema='main' AND name=?1 COLLATE NOCASE",
            [name],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(db_error)?;
    match kind.as_deref() {
        None => Ok(false),
        Some("table") => Ok(true),
        Some(_) => Err(schema_error()),
    }
}

fn hash_value(hash: &mut Sha256, value: ValueRef<'_>, budget: &mut usize) -> Result<()> {
    let (tag, payload): (u8, &[u8]) = match value {
        ValueRef::Null => (0, &[]),
        ValueRef::Integer(value) => return hash_bytes(hash, 1, &value.to_le_bytes(), budget),
        ValueRef::Real(value) => {
            return hash_bytes(hash, 2, &value.to_bits().to_le_bytes(), budget)
        }
        ValueRef::Text(bytes) => (3, bytes),
        ValueRef::Blob(bytes) => (4, bytes),
    };
    hash_bytes(hash, tag, payload, budget)
}

fn hash_bytes(hash: &mut Sha256, tag: u8, bytes: &[u8], budget: &mut usize) -> Result<()> {
    *budget = budget
        .checked_sub(bytes.len() + 1)
        .ok_or(("INVALID_CONFIG", "配置内容过大，无法核对删除确认".into()))?;
    hash.update([tag]);
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
    Ok(())
}

fn with_deadline<T>(
    conn: &mut Connection,
    operation: impl FnOnce(&mut Connection) -> Result<T>,
) -> Result<T> {
    let deadline = Instant::now() + SQLITE_WORK_BUDGET;
    conn.progress_handler(500, Some(move || Instant::now() >= deadline));
    let result = operation(conn);
    conn.progress_handler(0, None::<fn() -> bool>);
    result
}

fn data_version(conn: &Connection) -> Result<i64> {
    conn.query_row("PRAGMA main.data_version", [], |row| row.get(0))
        .map_err(db_error)
}

fn parse_config_id(raw: &Value) -> Result<i64> {
    raw.as_str()
        .filter(|value| {
            (1..=19).contains(&value.len())
                && !value.starts_with('0')
                && value.bytes().all(|byte| byte.is_ascii_digit())
        })
        .and_then(|value| value.parse().ok())
        .ok_or(("INVALID_ARGUMENT", "配置 ID 无效".into()))
}

fn stale_confirmation() -> Error {
    (
        "STALE_DELETE_CONFIRMATION",
        "删除确认无效或已使用，请重新读取配置".into(),
    )
}

fn stale_config() -> Error {
    (
        "STALE_CONFIG",
        "数据库或配置已变化，请重新核对后再删除".into(),
    )
}

fn schema_error() -> Error {
    (
        "INVALID_SCHEMA",
        "数据库配置关系无法核对，无法安全删除".into(),
    )
}

fn side_effect() -> Error {
    (
        "UNEXPECTED_SIDE_EFFECT",
        "配置删除触发了额外数据库修改，已回滚".into(),
    )
}

fn db_error(error: impl std::fmt::Display) -> Error {
    ("DATABASE_ERROR", format!("无法核对或删除配置：{error}"))
}

fn uncertain(error: impl std::fmt::Display) -> Error {
    (
        "COMMIT_UNCERTAIN",
        format!("配置删除结果未确认，请查询当前配置：{error}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use jingchen_backend::audio_output::{OutputEndpoint, OutputHost};

    const CONFIG: i64 = 9_007_199_254_740_993;
    const SESSION: u64 = 12;

    fn fixture() -> (tempfile::TempDir, PathBuf, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jingchen.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, config_name TEXT,
                output_device_name TEXT, output_device_hostapi TEXT, output_device_samplerate REAL,
                updated_time TEXT, future_raw BLOB);
             INSERT INTO test_config_table VALUES
                (9007199254740993,'目标',NULL,NULL,NULL,'old',X'FFFE'),
                (9007199254740994,'邻居',NULL,NULL,NULL,'other',X'ABCD');",
        )
        .unwrap();
        (dir, path, conn)
    }

    fn prepare(api: &ConfigDeletion, path: &Path) -> Value {
        api.call(
            "config.delete_prepare",
            SESSION,
            path,
            &json!({"config_id":CONFIG.to_string()}),
        )
        .unwrap()
    }

    fn confirmation(prepared: &Value) -> Value {
        json!({"config_id":prepared["config_id"],"confirmation":prepared["confirmation"]})
    }

    fn count(conn: &Connection, table: &str) -> i64 {
        conn.query_row(&format!("SELECT count(*) FROM main.{table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
    }

    #[test]
    fn removes_only_exact_config_and_owned_rows_and_keeps_output_tombstone() {
        let (_dir, path, mut writer) = fixture();
        writer.execute_batch(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE channel_config_table(channel_config_id INTEGER PRIMARY KEY,
                config_id INTEGER REFERENCES test_config_table ON DELETE CASCADE, channel_index INTEGER,
                golden_sample_path TEXT);
             CREATE TABLE ai_toolchain_table(toolchain_id TEXT PRIMARY KEY);
             CREATE TABLE test_config_ai_binding_table(binding_id INTEGER PRIMARY KEY,
                config_id INTEGER UNIQUE REFERENCES test_config_table ON DELETE CASCADE,
                toolchain_id TEXT REFERENCES ai_toolchain_table);
             CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY, config_snapshot TEXT NOT NULL);
             CREATE TABLE ai_execution_table(execution_id TEXT, config_id INTEGER);
             CREATE TABLE plc_table(plc_id INTEGER PRIMARY KEY);
             CREATE TABLE input_hardware_table(hardware_id INTEGER PRIMARY KEY);
             CREATE TABLE capture_reservations_v2(request_id TEXT PRIMARY KEY);
             INSERT INTO channel_config_table VALUES(1,9007199254740993,0,'do-not-remove.wav'),
                (2,9007199254740993,1,'golden.wav'),(3,9007199254740994,0,'neighbor.wav');
             INSERT INTO ai_toolchain_table VALUES('shared');
             INSERT INTO test_config_ai_binding_table VALUES(1,9007199254740993,'shared'),
                (2,9007199254740994,'shared');
             INSERT INTO audio_data_table VALUES('archived','frozen');
             INSERT INTO ai_execution_table VALUES('prior',9007199254740993);
             INSERT INTO plc_table VALUES(1);
             INSERT INTO input_hardware_table VALUES(1);
             INSERT INTO capture_reservations_v2 VALUES('prior');",
        ).unwrap();
        let golden = path.with_file_name("do-not-remove.wav");
        std::fs::write(&golden, b"shared legacy golden").unwrap();
        let endpoint = OutputEndpoint {
            host: OutputHost::Wasapi,
            device_id: "fake-endpoint".into(),
            device_name: "Speaker".into(),
            sample_rate: 48_000,
        };
        config_output::bind_test_output(&mut writer, CONFIG, endpoint.clone()).unwrap();
        config_output::bind_test_output(&mut writer, CONFIG + 1, endpoint).unwrap();
        let slot =
            |id| {
                writer.query_row(
            "SELECT generation,binding FROM jingchen_config_output_v1 WHERE config_id=?1", [id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        ).unwrap()
            };
        let old_slot = slot(CONFIG);
        let neighbor = slot(CONFIG + 1);

        let api = ConfigDeletion::default();
        let prepared = prepare(&api, &path);
        assert_eq!(prepared["config_id"], CONFIG.to_string());
        assert_eq!(prepared["config_name"], "目标");
        assert_eq!(prepared["channels_removed"], 2);
        assert_eq!(prepared["ai_binding_removed"], true);
        assert!(!has_table(&writer, "jingchen_config_id_history_v1").unwrap());
        let params = confirmation(&prepared);
        assert_eq!(
            api.call("config.delete_status", SESSION, &path, &params)
                .unwrap()["phase"],
            "unchanged"
        );
        assert_eq!(
            api.call("config.delete", SESSION, &path, &params).unwrap(),
            json!({"config_id":CONFIG.to_string(),"deleted":true})
        );
        assert_eq!(
            api.call("config.delete_status", SESSION, &path, &params)
                .unwrap()["phase"],
            "missing"
        );
        assert_eq!(
            api.call("config.delete", SESSION, &path, &params)
                .unwrap_err()
                .0,
            "STALE_DELETE_CONFIRMATION"
        );
        for table in [
            CONFIG_TABLE,
            CHANNELS,
            AI_BINDING,
            "ai_toolchain_table",
            "audio_data_table",
            "ai_execution_table",
            "plc_table",
            "input_hardware_table",
            "capture_reservations_v2",
        ] {
            assert_eq!(count(&writer, table), 1, "{table}");
        }
        let retired = slot(CONFIG);
        assert_ne!(retired.0, old_slot.0);
        assert!(retired.1.is_none());
        assert_eq!(slot(CONFIG + 1), neighbor);
        assert_eq!(std::fs::read(golden).unwrap(), b"shared legacy golden");
        assert_eq!(
            writer
                .query_row(
                    "SELECT config_id FROM jingchen_config_id_history_v1",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            CONFIG
        );
    }

    #[test]
    fn same_bytes_delete_and_reinsert_revokes_confirmation_in_rollback_and_wal_modes() {
        for mode in ["DELETE", "WAL"] {
            let (_dir, path, writer) = fixture();
            let established = writer
                .query_row(&format!("PRAGMA journal_mode={mode}"), [], |row| {
                    row.get::<_, String>(0)
                })
                .unwrap();
            assert_eq!(established.to_ascii_uppercase(), mode);
            let api = ConfigDeletion::default();
            let params = confirmation(&prepare(&api, &path));

            writer.execute_batch(
                "BEGIN IMMEDIATE;
                 DELETE FROM test_config_table WHERE config_id=9007199254740993;
                 INSERT INTO test_config_table VALUES(9007199254740993,'目标',NULL,NULL,NULL,'old',X'FFFE');
                 COMMIT;",
            ).unwrap();
            assert_eq!(
                api.call("config.delete", SESSION, &path, &params)
                    .unwrap_err()
                    .0,
                "STALE_CONFIG"
            );
            assert_eq!(
                api.call("config.delete_status", SESSION, &path, &params)
                    .unwrap()["phase"],
                "changed"
            );
            assert_eq!(count(&writer, CONFIG_TABLE), 2);
            assert!(!has_table(&writer, "jingchen_config_id_history_v1").unwrap());
        }
    }

    #[test]
    fn status_is_read_only_and_tokens_are_scoped_to_session_db_and_exact_string_id() {
        let (_dir, path, writer) = fixture();
        let (_other_dir, other_path, other) = fixture();
        let api = ConfigDeletion::default();
        assert_eq!(
            api.call(
                "config.delete_prepare",
                SESSION,
                &path,
                &json!({"config_id":CONFIG})
            )
            .unwrap_err()
            .0,
            "INVALID_ARGUMENT"
        );
        let params = confirmation(&prepare(&api, &path));
        let mut wrong_id = params.clone();
        wrong_id["config_id"] = json!((CONFIG + 1).to_string());
        assert_eq!(
            api.call("config.delete", SESSION, &path, &wrong_id)
                .unwrap_err()
                .0,
            "STALE_DELETE_CONFIRMATION"
        );
        assert_eq!(
            api.call("config.delete", SESSION, &other_path, &params)
                .unwrap_err()
                .0,
            "STALE_DELETE_CONFIRMATION"
        );
        let original_id = connection_file_id(&writer).unwrap();
        assert_eq!(
            verify_path(&other_path, &original_id).unwrap_err().0,
            "STALE_CONFIG"
        );
        let version = data_version(&writer).unwrap();
        assert_eq!(
            api.call("config.delete_status", SESSION, &path, &params)
                .unwrap()["phase"],
            "unchanged"
        );
        assert_eq!(data_version(&writer).unwrap(), version);
        api.revoke_session();
        assert_eq!(
            api.call("config.delete_status", SESSION + 1, &path, &params)
                .unwrap_err()
                .0,
            "STALE_DELETE_CONFIRMATION"
        );
        assert_eq!(count(&writer, CONFIG_TABLE), 2);
        assert_eq!(count(&other, CONFIG_TABLE), 2);
    }

    #[test]
    fn legacy_child_rows_without_foreign_keys_and_missing_optional_binding_table_are_supported() {
        let (_dir, path, writer) = fixture();
        writer
            .execute_batch(
                "CREATE TABLE channel_config_table(config_id INTEGER, channel_index INTEGER);
             INSERT INTO channel_config_table VALUES(9007199254740993,2),(9007199254740994,3);",
            )
            .unwrap();
        let api = ConfigDeletion::default();
        let prepared = prepare(&api, &path);
        assert_eq!(prepared["channels_removed"], 1);
        assert_eq!(prepared["ai_binding_removed"], false);
        assert_eq!(
            api.call("config.delete", SESSION, &path, &confirmation(&prepared))
                .unwrap()["deleted"],
            true
        );
        assert_eq!(count(&writer, CONFIG_TABLE), 1);
        assert_eq!(count(&writer, CHANNELS), 1);
        assert!(!has_table(&writer, AI_BINDING).unwrap());
        assert!(!has_table(&writer, OUTPUT).unwrap());
    }

    #[test]
    fn rolls_back_unexpected_trigger_or_foreign_key_effects() {
        for extra in [
            "CREATE TABLE unowned(config_id INTEGER); INSERT INTO unowned VALUES(9007199254740993);
             CREATE TRIGGER poison AFTER DELETE ON test_config_table BEGIN DELETE FROM unowned WHERE config_id=OLD.config_id; END;",
            "CREATE TABLE unowned(config_id INTEGER REFERENCES test_config_table ON DELETE CASCADE);
             INSERT INTO unowned VALUES(9007199254740993);",
        ] {
            let (_dir, path, writer) = fixture();
            writer.execute_batch(extra).unwrap();
            let api = ConfigDeletion::default();
            let params = confirmation(&prepare(&api, &path));
            assert_eq!(api.call("config.delete", SESSION, &path, &params).unwrap_err().0, "UNEXPECTED_SIDE_EFFECT");
            assert_eq!(api.call("config.delete_status", SESSION, &path, &params).unwrap()["phase"], "unchanged");
            assert_eq!(count(&writer, CONFIG_TABLE), 2);
            assert_eq!(count(&writer, "unowned"), 1);
            assert!(!has_table(&writer, "jingchen_config_id_history_v1").unwrap());
        }
    }

    #[test]
    fn commit_failure_leaves_readback_receipt_but_cannot_be_replayed() {
        let (_dir, path, writer) = fixture();
        writer.execute_batch(
            "CREATE TABLE unowned(config_id INTEGER REFERENCES test_config_table DEFERRABLE INITIALLY DEFERRED);
             INSERT INTO unowned VALUES(9007199254740993);",
        ).unwrap();
        let api = ConfigDeletion::default();
        let params = confirmation(&prepare(&api, &path));
        assert_eq!(
            api.call("config.delete", SESSION, &path, &params)
                .unwrap_err()
                .0,
            "COMMIT_UNCERTAIN"
        );
        assert_eq!(
            api.call("config.delete_status", SESSION, &path, &params)
                .unwrap()["phase"],
            "unchanged"
        );
        assert_eq!(
            api.call("config.delete", SESSION, &path, &params)
                .unwrap_err()
                .0,
            "STALE_DELETE_CONFIRMATION"
        );
        assert_eq!(count(&writer, CONFIG_TABLE), 2);
        assert!(!has_table(&writer, "jingchen_config_id_history_v1").unwrap());
    }

    #[test]
    fn deletes_develop_schema_configuration_with_managed_audio_input_table() {
        let (_dir, path, writer) = fixture();
        writer
            .execute_batch(
                "CREATE TABLE managed_audio_input_table(hardware_id INTEGER PRIMARY KEY, alias TEXT);
                 INSERT INTO managed_audio_input_table VALUES(1, 'Dongyuan 6CH');
                 CREATE TABLE channel_config_table(channel_config_id INTEGER PRIMARY KEY,
                    config_id INTEGER, channel_index INTEGER);
                 INSERT INTO channel_config_table VALUES(10, 9007199254740993, 0), (11, 9007199254740994, 0);",
            )
            .unwrap();
        let api = ConfigDeletion::default();
        let prepared = prepare(&api, &path);
        assert_eq!(prepared["channels_removed"], 1);
        assert_eq!(
            api.call("config.delete", SESSION, &path, &confirmation(&prepared))
                .unwrap(),
            json!({"config_id":CONFIG.to_string(),"deleted":true})
        );
        assert_eq!(count(&writer, CONFIG_TABLE), 1);
        assert_eq!(count(&writer, CHANNELS), 1);
        assert_eq!(count(&writer, "managed_audio_input_table"), 1);
    }
}
