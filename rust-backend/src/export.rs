//! Loss-averse export of existing recordings and their legacy SQLite metadata.
//! The archive is built in the destination directory and published only after
//! every selected file and the pre-existing target have been rechecked.

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
#[cfg(not(windows))]
use sha1::{Digest, Sha1};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};
use std::time::SystemTime;
use tempfile::NamedTempFile;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

#[derive(Debug, PartialEq, Eq)]
pub struct ExportSummary {
    pub record_count: usize,
}

/// Outcome of requesting cancellation. Only `Accepted` guarantees that this
/// export will not publish its archive. Once publication starts, cancellation
/// waits for the atomic operation to finish and returns `AlreadyFinished`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    Accepted,
    AlreadyFinished,
    Indeterminate,
}

/// One control per export, shared between the worker and its owner.
#[derive(Default)]
pub struct ExportControl {
    cancelled: AtomicBool,
    finished: Mutex<bool>,
}

impl ExportControl {
    pub fn new() -> Self {
        Self::default()
    }

    /// Serializes cancellation against the publication operation. The caller
    /// must still join the worker to wait for temporary-file cleanup.
    pub fn cancel(&self) -> CancelOutcome {
        let finished = match self.finished.lock() {
            Ok(guard) => guard,
            Err(_) => return CancelOutcome::Indeterminate,
        };
        if *finished {
            return CancelOutcome::AlreadyFinished;
        }
        self.cancelled.store(true, Ordering::Release);
        CancelOutcome::Accepted
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Run a prepared file publication against the same gate as cancellation.
    pub fn commit(&self, action: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
        let mut finished = self
            .finished
            .lock()
            .map_err(|_| "导出提交状态异常".to_string())?;
        if *finished {
            return Err("导出任务已结束".into());
        }
        if self.is_cancelled() {
            return Err("导出已取消".into());
        }
        // Hold the gate for the complete atomic operation. A concurrent cancel
        // waits and cannot claim it was accepted after publication has begun.
        let result = action();
        *finished = true;
        result
    }

    fn finish(&self) {
        if let Ok(mut finished) = self.finished.lock() {
            *finished = true;
        }
    }
}

#[derive(Debug)]
struct Record {
    id: String,
    file_path: String,
    product_model: String,
    sample_rate: i64,
    record_date: String,
    labels: Option<String>,
    label_source: Option<String>,
    barcode: Option<String>,
    analyse_config: Option<String>,
    config_content: Option<String>,
    archive_path: String,
}

struct Source {
    path: PathBuf,
    file: File,
    initial: Stamp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Stamp {
    identity: FileIdentity,
    len: u64,
    modified: SystemTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileIdentity(u64, u64);

/// Create the legacy ZIP format with one SQLite file and one audio file per ID.
/// Cancellation is checked before expensive operations and for every I/O block.
/// Atomic publication shares a gate with `ExportControl::cancel`.
pub fn export_records(
    conn: &Connection,
    ids: &[String],
    target_path: &Path,
    control: &ExportControl,
) -> Result<ExportSummary, String> {
    let result = export_records_impl(
        conn,
        ids,
        target_path,
        &|| control.is_cancelled(),
        &|temp, path, overwrite| control.commit(|| publish(temp, path, overwrite)),
    );
    control.finish();
    result
}

/// Publish a generated file under the same cancellation and target-protection
/// rules as recording export. The builder writes only to a fresh file in the
/// destination directory; cancellation accepted before commit leaves any old
/// destination untouched. Cross-process edits after the last identity check
/// still require application-wide ownership coordination.
pub(crate) fn export_generated<T>(
    conn: &Connection,
    target_path: &Path,
    control: &ExportControl,
    build: impl FnOnce(&mut File, &dyn Fn() -> bool) -> Result<T, String>,
) -> Result<T, String> {
    export_generated_with_lease(
        conn, None, target_path, control, &|| false, || Ok(()), build,
    )
}

/// Copy long-running package assets without admission. For develop exports,
/// guard the configuration DB's directory and any separate active data directory.
/// Recheck the configuration DB version and target under the publication guard.
pub(crate) fn export_generated_with_lease<T, L>(
    conn: &Connection,
    develop_data_dir: Option<&Path>,
    target_path: &Path,
    control: &ExportControl,
    stop: &dyn Fn() -> bool,
    acquire: impl FnOnce() -> Result<L, String>,
    build: impl FnOnce(&mut File, &dyn Fn() -> bool) -> Result<T, String>,
) -> Result<T, String> {
    let result = (|| {
        let cancelled = || control.is_cancelled() || stop();
        check_cancelled(&cancelled)?;
        let target_path = absolute_path(target_path)?;
        let parent = target_path
            .parent()
            .filter(|path| path.is_dir())
            .ok_or("目标目录不存在")?;
        target_path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| safe_component(name))
            .ok_or("目标文件名不安全")?;
        let target_before = target_stamp(&target_path)?;
        protect_target(
            conn,
            develop_data_dir,
            &target_path,
            target_before.as_ref(),
            &cancelled,
        )?;
        check_cancelled(&cancelled)?;
        let mut temp =
            NamedTempFile::new_in(parent).map_err(|e| format!("无法创建临时归档：{e}"))?;
        let summary = build(temp.as_file_mut(), &cancelled)?;
        check_cancelled(&cancelled)?;
        temp.as_file()
            .sync_all()
            .map_err(|e| format!("无法同步归档：{e}"))?;
        let version = target_before.as_ref().map(|_| database_version(conn)).transpose()?;
        if target_stamp(&target_path)? != target_before {
            return Err("目标文件在导出期间发生变化，请重新导出".into());
        }
        protect_target(
            conn,
            develop_data_dir,
            &target_path,
            target_before.as_ref(),
            &cancelled,
        )?;
        check_cancelled(&cancelled)?;
        control.commit(|| {
            let _lease = acquire()?;
            check_cancelled(&cancelled)?;
            if version.map(|_| database_version(conn)).transpose()? != version
                || target_stamp(&target_path)? != target_before
            {
                return Err("目标文件或本地记录在导出期间发生变化，请重新导出".into());
            }
            publish(temp, &target_path, target_before.is_some())
        })?;
        Ok(summary)
    })();
    control.finish();
    result
}

fn database_version(conn: &Connection) -> Result<i64, String> {
    conn.query_row("PRAGMA main.data_version", [], |row| row.get(0))
        .map_err(|error| format!("无法核对导出目标的数据库版本：{error}"))
}

fn export_records_impl(
    conn: &Connection,
    ids: &[String],
    target_path: &Path,
    is_cancelled: &dyn Fn() -> bool,
    publish_hook: &dyn Fn(NamedTempFile, &Path, bool) -> Result<(), String>,
) -> Result<ExportSummary, String> {
    check_cancelled(is_cancelled)?;
    if ids.is_empty() {
        return Err("请先选择要导出的音频记录".into());
    }
    let mut seen = HashSet::new();
    if ids
        .iter()
        .any(|id| id.trim().is_empty() || !seen.insert(id.as_str()))
    {
        return Err("音频记录 ID 为空或重复".into());
    }

    let target_path = absolute_path(target_path)?;
    let parent = target_path.parent().ok_or("目标目录无效")?;
    if !parent.is_dir() {
        return Err("目标目录不存在".into());
    }
    let target_name = target_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("目标文件名无效")?;
    if !safe_component(target_name) {
        return Err("目标文件名不安全".into());
    }
    let stem = target_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .ok_or("目标文件名无效")?;
    let db_name = format!("{stem}.db");
    if !safe_component(&db_name) {
        return Err("导出数据库文件名不安全".into());
    }

    let target_before = target_stamp(&target_path)?;
    protect_target(conn, None, &target_path, target_before.as_ref(), is_cancelled)?;
    let records = load_records(conn, ids, is_cancelled)?;
    let mut paths_seen = HashSet::new();
    for record in &records {
        if !paths_seen.insert(record.archive_path.to_lowercase()) {
            return Err(format!("导出文件名重复：{}", record.archive_path));
        }
    }

    // Keep source handles open. Windows opens them without write/delete sharing,
    // so another process cannot modify or replace a recording during export.
    let mut sources = Vec::with_capacity(records.len());
    for record in &records {
        check_cancelled(is_cancelled)?;
        let path = normalize_source_path(&record.file_path)?;
        let file =
            open_recording(&path).map_err(|e| format!("无法读取音频 {}：{e}", path.display()))?;
        let initial = stamp(&file).map_err(|e| format!("无法检查音频 {}：{e}", path.display()))?;
        if !file.metadata().map_err(|e| e.to_string())?.is_file() {
            return Err(format!("音频不是普通文件：{}", path.display()));
        }
        if target_before
            .as_ref()
            .is_some_and(|target| target.identity == initial.identity)
        {
            return Err("导出目标不能覆盖音频文件".into());
        }
        sources.push(Source {
            path,
            file,
            initial,
        });
    }

    let db_temp = NamedTempFile::new_in(parent).map_err(|e| format!("无法创建临时数据库：{e}"))?;
    write_export_database(db_temp.path(), &records, is_cancelled)?;
    db_temp
        .as_file()
        .sync_all()
        .map_err(|e| format!("无法同步导出数据库：{e}"))?;
    check_cancelled(is_cancelled)?;

    let mut zip_temp =
        NamedTempFile::new_in(parent).map_err(|e| format!("无法创建临时归档：{e}"))?;
    {
        let mut zip = ZipWriter::new(zip_temp.as_file_mut());
        let mut database =
            File::open(db_temp.path()).map_err(|e| format!("无法读取导出数据库：{e}"))?;
        start_entry(
            &mut zip,
            &db_name,
            database.metadata().map_err(|e| e.to_string())?.len(),
        )?;
        copy_checked(&mut database, &mut zip, is_cancelled)?;
        for (record, source) in records.iter().zip(sources.iter_mut()) {
            check_source(source)?;
            source
                .file
                .seek(SeekFrom::Start(0))
                .map_err(|e| e.to_string())?;
            start_entry(&mut zip, &record.archive_path, source.initial.len)?;
            let (written, _hash) = copy_checked(&mut source.file, &mut zip, is_cancelled)?;
            if written != source.initial.len {
                return Err(format!("音频长度发生变化：{}", source.path.display()));
            }
            check_source(source)?;
            // Without Windows' deny-write/delete sharing, verify the streamed
            // contents a second time as well as checking file metadata.
            #[cfg(not(windows))]
            {
                source
                    .file
                    .seek(SeekFrom::Start(0))
                    .map_err(|e| e.to_string())?;
                let (verified_len, verified_hash) = hash_checked(&mut source.file, is_cancelled)?;
                if verified_len != written || verified_hash != _hash {
                    return Err(format!("音频内容发生变化：{}", source.path.display()));
                }
                check_source(source)?;
            }
        }
        zip.finish().map_err(|e| format!("无法完成归档：{e}"))?;
    }
    zip_temp
        .as_file()
        .sync_all()
        .map_err(|e| format!("无法同步归档：{e}"))?;
    for source in &sources {
        check_cancelled(is_cancelled)?;
        check_source(source)?;
    }
    // For an existing target this detects concurrent changes up to this check;
    // mainstream filesystems offer no portable atomic compare-and-replace by
    // file identity. Another process can still modify the target in the small
    // interval before persist. Callers must not concurrently edit that target.
    if target_stamp(&target_path)? != target_before {
        return Err("目标文件在导出期间发生变化，请重新导出".into());
    }
    protect_target(conn, None, &target_path, target_before.as_ref(), is_cancelled)?;
    check_cancelled(is_cancelled)?;
    publish_hook(zip_temp, &target_path, target_before.is_some())?;
    Ok(ExportSummary {
        record_count: records.len(),
    })
}

fn publish(temp: NamedTempFile, target: &Path, overwrite: bool) -> Result<(), String> {
    // tempfile uses a same-volume atomic replace (MoveFileExW with
    // MOVEFILE_REPLACE_EXISTING on Windows). If it fails the prior target stays.
    if overwrite {
        temp.persist(target)
            .map_err(|e| format!("无法发布归档：{}", e.error))?;
    } else {
        // Do not overwrite a file created after the last target check.
        temp.persist_noclobber(target)
            .map_err(|e| format!("无法发布归档：{}", e.error))?;
    }
    Ok(())
}

fn check_cancelled(cancel: &dyn Fn() -> bool) -> Result<(), String> {
    if cancel() {
        Err("导出已取消".into())
    } else {
        Ok(())
    }
}

fn load_records(
    conn: &Connection,
    ids: &[String],
    cancel: &dyn Fn() -> bool,
) -> Result<Vec<Record>, String> {
    // Gather a single consistent metadata snapshot; release the read transaction
    // before opening audio or writing ZIP data so recording is not held up.
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("无法读取记录：{e}"))?;
    let mut records = Vec::with_capacity(ids.len());
    {
        let mut stmt = tx.prepare("SELECT audio_data_id,file_path,product_model,sample_rate,record_date,labels,label_source,barcode,analyse_config,config_content FROM audio_data_table WHERE audio_data_id=?1").map_err(|e| e.to_string())?;
        for id in ids {
            check_cancelled(cancel)?;
            let record = stmt
                .query_row([id], |row| {
                    Ok(Record {
                        id: row.get(0)?,
                        file_path: row.get(1)?,
                        product_model: row.get(2)?,
                        sample_rate: row.get(3)?,
                        record_date: row.get(4)?,
                        labels: row.get(5)?,
                        label_source: row.get(6)?,
                        barcode: row.get(7)?,
                        analyse_config: row.get(8)?,
                        config_content: row.get(9)?,
                        archive_path: String::new(),
                    })
                })
                .optional()
                .map_err(|e| format!("无法读取记录 {id}：{e}"))?
                .ok_or_else(|| format!("音频记录不存在：{id}"))?;
            let mut record = record;
            let trimmed = record.id.trim();
            let source = normalize_source_path(&record.file_path)?;
            let extension = source
                .extension()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .map(|s| format!(".{s}"))
                .unwrap_or_else(|| ".wav".to_string());
            let filename = format!("{trimmed}{extension}");
            if !safe_component(trimmed) || !safe_component(&filename) {
                return Err(format!("音频记录 ID 或文件扩展名不安全：{}", record.id));
            }
            let folder = match record.labels.as_deref().unwrap_or("").trim() {
                "OK" => "OK",
                "NG" => "NG",
                _ => "not_labeled",
            };
            record.archive_path = format!("{folder}/{filename}");
            records.push(record);
        }
    }
    tx.commit().map_err(|e| format!("无法完成记录读取：{e}"))?;
    Ok(records)
}

fn write_export_database(
    path: &Path,
    records: &[Record],
    cancel: &dyn Fn() -> bool,
) -> Result<(), String> {
    let mut db = Connection::open(path).map_err(|e| format!("无法创建导出数据库：{e}"))?;
    let tx = db.transaction().map_err(|e| e.to_string())?;
    tx.execute_batch("CREATE TABLE \"audio_data_table\" (\"audio_data_id\" TEXT NOT NULL PRIMARY KEY, \"file_path\" TEXT NOT NULL, \"product_model\" TEXT NOT NULL, \"sample_rate\" INTEGER NOT NULL, \"record_date\" TEXT NOT NULL, \"labels\" TEXT, \"label_source\" TEXT, \"barcode\" TEXT, \"analyse_config\" TEXT, \"config_content\" TEXT); CREATE UNIQUE INDEX \"exportaudiodatatable_file_path\" ON \"audio_data_table\" (\"file_path\");").map_err(|e| e.to_string())?;
    {
        let mut stmt = tx.prepare("INSERT INTO audio_data_table (audio_data_id,file_path,product_model,sample_rate,record_date,labels,label_source,barcode,analyse_config,config_content) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)").map_err(|e| e.to_string())?;
        for r in records {
            check_cancelled(cancel)?;
            stmt.execute(params![
                r.id,
                r.archive_path,
                r.product_model,
                r.sample_rate,
                r.record_date,
                r.labels,
                r.label_source,
                r.barcode,
                r.analyse_config,
                r.config_content
            ])
            .map_err(|e| format!("无法写入导出记录 {}：{e}", r.id))?;
        }
    }
    tx.commit()
        .map_err(|e| format!("无法提交导出数据库：{e}"))?;
    db.close()
        .map_err(|(_, e)| format!("无法关闭导出数据库：{e}"))?;
    Ok(())
}

fn start_entry(zip: &mut ZipWriter<&mut File>, name: &str, size: u64) -> Result<(), String> {
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .large_file(size >= u32::MAX as u64);
    zip.start_file(name, options)
        .map_err(|e| format!("无法添加归档条目 {name}：{e}"))
}

fn copy_checked(
    reader: &mut impl Read,
    writer: &mut impl Write,
    cancel: &dyn Fn() -> bool,
) -> Result<(u64, Option<Vec<u8>>), String> {
    #[cfg(not(windows))]
    let mut digest = Sha1::new();
    let mut count = 0u64;
    let mut buf = [0u8; 64 * 1024];
    loop {
        check_cancelled(cancel)?;
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("读取文件失败：{e}"))?;
        if n == 0 {
            break;
        }
        writer
            .write_all(&buf[..n])
            .map_err(|e| format!("写入归档失败：{e}"))?;
        #[cfg(not(windows))]
        digest.update(&buf[..n]);
        count += n as u64;
    }
    #[cfg(not(windows))]
    let hash = Some(digest.finalize().to_vec());
    #[cfg(windows)]
    let hash = None;
    Ok((count, hash))
}

#[cfg(not(windows))]
fn hash_checked(
    reader: &mut File,
    cancel: &dyn Fn() -> bool,
) -> Result<(u64, Option<Vec<u8>>), String> {
    copy_checked(reader, &mut io::sink(), cancel)
}

fn check_source(source: &Source) -> Result<(), String> {
    let current =
        stamp(&source.file).map_err(|e| format!("无法检查音频 {}：{e}", source.path.display()))?;
    let path_file = File::open(&source.path)
        .map_err(|e| format!("音频文件已无法访问 {}：{e}", source.path.display()))?;
    let path_stamp =
        stamp(&path_file).map_err(|e| format!("无法检查音频 {}：{e}", source.path.display()))?;
    if current != source.initial || path_stamp != source.initial {
        return Err(format!(
            "音频文件在导出期间发生变化：{}",
            source.path.display()
        ));
    }
    Ok(())
}

fn stamp(file: &File) -> io::Result<Stamp> {
    let meta = file.metadata()?;
    Ok(Stamp {
        identity: file_identity(file)?,
        len: meta.len(),
        modified: meta.modified()?,
    })
}

fn target_stamp(path: &Path) -> Result<Option<Stamp>, String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("无法检查导出目标：{e}")),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err("导出目标必须是普通文件，不能是符号链接或目录".into());
    }
    let file = File::open(path).map_err(|e| format!("无法检查导出目标：{e}"))?;
    stamp(&file)
        .map(Some)
        .map_err(|e| format!("无法检查导出目标：{e}"))
}

fn protect_target(
    conn: &Connection,
    develop_data_dir: Option<&Path>,
    target: &Path,
    target_stamp: Option<&Stamp>,
    cancel: &dyn Fn() -> bool,
) -> Result<(), String> {
    let Some(target_stamp) = target_stamp else {
        return Ok(());
    };
    let database_path = conn.path().map(Path::new);
    if let Some(path) = database_path {
        protect_database_files(path, target_stamp)?;
    }
    let develop: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name='managed_audio_input_table')
             AND NOT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name='audio_data_table')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| format!("无法读取数据库结构：{error}"))?;
    let paths = if develop {
        let config_dir = database_path
            .filter(|path| !path.as_os_str().is_empty())
            .and_then(Path::parent);
        // APP_DB_PATH can place the configuration outside the active archive.
        // Keep guarding the old location too, but scan an aliased directory once.
        let active_dir = develop_data_dir
            .filter(|dir| !config_dir.is_some_and(|config| same_directory(config, dir)));
        let mut paths = Vec::new();
        for directory in config_dir.into_iter().chain(active_dir) {
            check_cancelled(cancel)?;
            paths.extend(develop_audio_paths(directory, database_path, target_stamp, cancel)?);
        }
        paths
    } else {
        read_audio_paths(conn, "SELECT file_path FROM audio_data_table", cancel)?
    };
    for text in paths {
        check_cancelled(cancel)?;
        let path = normalize_source_path(&text)?;
        if same_existing_file(&path, target_stamp)?
            || (develop && same_existing_file(&path.with_extension("JCR"), target_stamp)?)
        {
            return Err(format!("导出目标不能覆盖音频文件：{}", target.display()));
        }
    }
    // A golden sample is usually a separately managed WAV rather than an
    // audio_data_table record. Inspect every configuration, not just the
    // records being exported, and compare identities to cover hard links.
    for text in golden_sample_paths(conn, cancel)? {
        check_cancelled(cancel)?;
        // Legacy GoldenSampleService resolves these paths using abspath, not
        // shell expansion. A relative path (including ~) cannot be resolved
        // safely without knowing the old process's working directory.
        if !Path::new(&text).is_absolute() {
            return Err("黄金样本路径是相对路径，无法确认旧程序的原始工作目录".into());
        }
        let path = normalize_source_path(&text)
            .map_err(|error| format!("无法确认黄金样本路径：{error}"))?;
        if same_existing_file(&path, target_stamp)? {
            return Err(format!(
                "导出目标不能覆盖黄金样本文件：{}",
                target.display()
            ));
        }
    }
    Ok(())
}

fn protect_database_files(path: &Path, target: &Stamp) -> Result<(), String> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut candidate = path.as_os_str().to_owned();
        candidate.push(suffix);
        if same_existing_file(Path::new(&candidate), target)? {
            return Err("导出目标不能覆盖数据库或其辅助文件".into());
        }
    }
    Ok(())
}

fn same_directory(left: &Path, right: &Path) -> bool {
    left == right
        || matches!((fs::canonicalize(left), fs::canonicalize(right)), (Ok(a), Ok(b)) if a == b)
}

/// Protect the separate develop databases before reading the recording registry.
fn develop_audio_paths(
    directory: &Path,
    database_path: Option<&Path>,
    target: &Stamp,
    cancel: &dyn Fn() -> bool,
) -> Result<Vec<String>, String> {
    let run_path = directory.join("run_v2.db");
    protect_database_files(&run_path, target)?;
    for name in [
        "jingchen.db",
        "develop_cpal_bindings.db",
        "develop_plc_effects.db",
        "develop_station_generations.db",
        "develop_stream_generations.db",
    ] {
        let path = directory.join(name);
        if Some(path.as_path()) != database_path {
            protect_database_files(&path, target)?;
        }
    }
    match fs::symlink_metadata(&run_path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("无法检查运行数据库：{error}")),
    }
    let run_db = Connection::open_with_flags(
        &run_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| format!("无法打开运行数据库：{error}"))?;
    run_db
        .execute_batch("PRAGMA query_only=ON")
        .map_err(|error| format!("无法初始化运行数据库：{error}"))?;
    read_audio_paths(&run_db, "SELECT final_path FROM main.audio", cancel)
}

fn read_audio_paths(
    conn: &Connection,
    sql: &str,
    cancel: &dyn Fn() -> bool,
) -> Result<Vec<String>, String> {
    // Finish the SQLite read before touching the filesystem. Holding a cursor
    // across a large file scan can otherwise delay recording commits.
    let mut stmt = conn.prepare(sql).map_err(|e| e.to_string())?;
    let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
    let mut paths = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        check_cancelled(cancel)?;
        paths.push(row.get::<_, String>(0).map_err(|e| e.to_string())?);
    }
    Ok(paths)
}

fn golden_sample_paths(
    conn: &Connection,
    cancel: &dyn Fn() -> bool,
) -> Result<Vec<String>, String> {
    // Some accepted legacy schemas predate golden samples. table_xinfo also
    // sees generated/hidden columns, so a readable golden path is not skipped.
    let mut found_table = false;
    let mut found_column = false;
    {
        let mut stmt = conn
            .prepare("PRAGMA table_xinfo(channel_config_table)")
            .map_err(|error| format!("无法读取黄金样本结构：{error}"))?;
        let mut rows = stmt
            .query([])
            .map_err(|error| format!("无法读取黄金样本结构：{error}"))?;
        while let Some(row) = rows
            .next()
            .map_err(|error| format!("无法读取黄金样本结构：{error}"))?
        {
            found_table = true;
            let name: String = row
                .get(1)
                .map_err(|error| format!("无法读取黄金样本结构：{error}"))?;
            found_column |= name.eq_ignore_ascii_case("golden_sample_path");
        }
    }
    if !found_table {
        return Err("缺少通道配置表，无法检查黄金样本".into());
    }
    if !found_column {
        return Ok(Vec::new());
    }
    let mut stmt = conn
        .prepare("SELECT golden_sample_path FROM channel_config_table WHERE golden_sample_path IS NOT NULL")
        .map_err(|error| format!("无法读取黄金样本路径：{error}"))?;
    let mut rows = stmt
        .query([])
        .map_err(|error| format!("无法读取黄金样本路径：{error}"))?;
    let mut paths = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|error| format!("无法读取黄金样本路径：{error}"))?
    {
        check_cancelled(cancel)?;
        let value = row
            .get_ref(0)
            .map_err(|error| format!("无法读取黄金样本路径：{error}"))?;
        let bytes = match value {
            // Peewee TextField decodes UTF-8 BLOBs before normalizing them.
            rusqlite::types::ValueRef::Text(bytes) | rusqlite::types::ValueRef::Blob(bytes) => {
                bytes
            }
            _ => return Err("黄金样本路径不是有效文本".into()),
        };
        let text = std::str::from_utf8(bytes).map_err(|_| "黄金样本路径不是有效 UTF-8")?;
        // str.strip() in the legacy loader also removes U+001C–U+001F.
        let text =
            text.trim_matches(|ch: char| ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch));
        if !text.is_empty() {
            paths.push(text.to_owned());
        }
    }
    Ok(paths)
}

fn same_existing_file(path: &Path, target: &Stamp) -> Result<bool, String> {
    match File::open(path) {
        Ok(file) => Ok(file_identity(&file)
            .map_err(|e| format!("无法检查文件 {}：{e}", path.display()))?
            == target.identity),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("无法检查文件 {}：{e}", path.display())),
    }
}

fn absolute_path(path: &Path) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() {
        return Err("目标路径为空".into());
    }
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()
            .map_err(|e| e.to_string())?
            .join(path))
    }
}

fn normalize_source_path(value: &str) -> Result<PathBuf, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("音频路径为空".into());
    }
    let path = if value == "~" || value.starts_with("~/") || value.starts_with("~\\") {
        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .ok_or("无法解析音频路径中的 ~")?;
        PathBuf::from(home).join(value[1..].trim_start_matches(['/', '\\']))
    } else {
        PathBuf::from(value)
    };
    // A legacy relative recording was resolved against the old application's
    // working directory, which is not necessarily the Electron sidecar's
    // current directory. Guessing can export (or overwrite) the wrong file.
    if !path.is_absolute() {
        return Err("录音路径是相对路径，无法确认旧程序的原始工作目录".into());
    }
    Ok(path)
}

fn safe_component(value: &str) -> bool {
    if value.is_empty() || value == "." || value == ".." || value.ends_with([' ', '.']) {
        return false;
    }
    if value.chars().any(|c| {
        c.is_control() || matches!(c, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
    }) {
        return false;
    }
    let stem = value.split('.').next().unwrap_or("").to_ascii_uppercase();
    !matches!(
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
    )
}

#[cfg(windows)]
fn open_recording(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .share_mode(1 /* FILE_SHARE_READ */)
        .open(path)
}

#[cfg(not(windows))]
fn open_recording(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).open(path)
}

#[cfg(unix)]
fn file_identity(file: &File) -> io::Result<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    Ok(FileIdentity(meta.dev(), meta.ino()))
}

#[cfg(windows)]
fn file_identity(file: &File) -> io::Result<FileIdentity> {
    use std::os::windows::io::AsRawHandle;
    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[repr(C)]
    struct HandleInfo {
        attributes: u32,
        created: FileTime,
        accessed: FileTime,
        modified: FileTime,
        volume: u32,
        size_high: u32,
        size_low: u32,
        links: u32,
        index_high: u32,
        index_low: u32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandle(handle: *mut std::ffi::c_void, info: *mut HandleInfo) -> i32;
    }
    let mut info = std::mem::MaybeUninit::<HandleInfo>::uninit();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let info = unsafe { info.assume_init() };
    Ok(FileIdentity(
        info.volume as u64,
        ((info.index_high as u64) << 32) | info.index_low as u64,
    ))
}

#[cfg(not(any(unix, windows)))]
fn file_identity(_file: &File) -> io::Result<FileIdentity> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "无法安全检查文件身份",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::sync::{mpsc, Arc};
    use std::time::Duration;
    use zip::ZipArchive;

    // Exercise fault injection without weakening the production cancellation gate.
    fn export_records(
        conn: &Connection,
        ids: &[String],
        target: &Path,
        cancel: &dyn Fn() -> bool,
    ) -> Result<ExportSummary, String> {
        let control = ExportControl::new();
        let result = export_records_impl(conn, ids, target, cancel, &|temp, path, overwrite| {
            control.commit(|| publish(temp, path, overwrite))
        });
        control.finish();
        result
    }

    fn fixture(dir: &Path) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE audio_data_table (audio_data_id TEXT PRIMARY KEY, file_path TEXT NOT NULL, product_model TEXT NOT NULL, sample_rate INTEGER NOT NULL, record_date TEXT NOT NULL, labels TEXT, label_source TEXT, barcode TEXT, analyse_config TEXT, config_content TEXT); CREATE TABLE channel_config_table (channel_config_id INTEGER PRIMARY KEY, golden_sample_path TEXT);").unwrap();
        for (id, label, bytes) in [
            ("a", "OK", b"RIFF first".as_slice()),
            ("b", "NG", b"RIFF second".as_slice()),
        ] {
            let path = dir.join(format!("{id}.wav"));
            fs::write(&path, bytes).unwrap();
            conn.execute("INSERT INTO audio_data_table VALUES (?1,?2,'M1',48000,'2026-01-01T10:00:00+08:00',?3,'manual','SN-1','Cfg','{}')", params![id,path.to_str().unwrap(),label]).unwrap();
        }
        conn
    }

    fn develop_config(dir: &Path) -> Connection {
        let conn = Connection::open(dir.join("jingchen.db")).unwrap();
        conn.execute_batch(include_str!("../tests/fixtures/develop_package_config.sql"))
            .unwrap();
        conn
    }

    #[test]
    fn develop_config_package_creates_and_replaces_unprotected_targets() {
        use crate::config_package_import::read_config_package;
        use crate::config_package_io::export_config_only;

        let dir = tempfile::tempdir().unwrap();
        let conn = develop_config(dir.path());
        let target = dir.path().join("config.dy");
        for name in ["Develop package", "Changed configuration"] {
            conn.execute("UPDATE test_config_table SET config_name=?1", [name])
                .unwrap();
            export_config_only(&conn, 1, &target, &ExportControl::new()).unwrap();
            let package = read_config_package(File::open(&target).unwrap(), &|| false).unwrap();
            assert_eq!(package.config["config_name"], name);
            assert_eq!(package.config["monitor_channel_index"], 2);
        }
    }

    #[test]
    fn develop_config_package_preserves_databases_and_registered_artifacts() {
        use crate::config_package_io::export_config_only;
        use crate::wav_store::{FinishMode, WavOutcome, WavSpec, WavStore};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let conn = develop_config(root);
        let wav = root.join("recording.WAV");
        let mut writer = WavStore::create_new(
            &wav,
            WavSpec { sample_rate: 48_000, channels: 1, expected_frames: 1 },
        )
        .unwrap();
        writer.append(&[0.125]).unwrap();
        assert_eq!(writer.finish(FinishMode::Complete).outcome, WavOutcome::Complete);
        let journal = wav.with_extension("JCR");
        fs::write(&journal, b"recovery journal").unwrap();
        let runs = root.join("run_v2.db");
        let run_db = Connection::open(&runs).unwrap();
        run_db.execute_batch("CREATE TABLE audio (audio_id TEXT PRIMARY KEY, final_path TEXT NOT NULL UNIQUE);")
            .unwrap();
        run_db.execute(
            "INSERT INTO audio VALUES ('recording', ?1)",
            [wav.to_str().unwrap()],
        )
        .unwrap();
        drop(run_db);
        let golden = root.join("golden.wav");
        fs::copy(&wav, &golden).unwrap();
        conn.execute(
            "UPDATE channel_config_table SET golden_sample_path=?1",
            [golden.to_str().unwrap()],
        )
        .unwrap();

        let mut protected = vec![
            (root.join("jingchen.db"), "数据库"),
            (runs, "数据库"),
            (wav, "音频文件"),
            (journal, "音频文件"),
            (golden, "黄金样本"),
        ];
        for name in [
            "develop_cpal_bindings.db",
            "develop_plc_effects.db",
            "develop_station_generations.db",
            "develop_stream_generations.db",
        ] {
            for suffix in ["", "-wal", "-shm", "-journal"] {
                let path = root.join(format!("{name}{suffix}"));
                fs::write(&path, b"database or sidecar").unwrap();
                protected.push((path, "数据库"));
            }
        }
        for (path, message) in protected {
            let original = fs::read(&path).unwrap();
            let alias = root.join("protected.dy");
            fs::hard_link(&path, &alias).unwrap();
            for target in [&path, &alias] {
                let error = export_config_only(&conn, 1, target, &ExportControl::new()).unwrap_err();
                assert!(error.contains(message), "{}: {error}", target.display());
                assert_eq!(fs::read(target).unwrap(), original);
            }
            fs::remove_file(alias).unwrap();
        }

        let target = root.join("ordinary.dy");
        fs::write(&target, b"old package").unwrap();
        export_config_only(&conn, 1, &target, &ExportControl::new()).unwrap();
        assert_ne!(fs::read(target).unwrap(), b"old package");
    }

    #[test]
    fn ambiguous_relative_recording_is_not_exported_and_existing_target_is_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let conn = fixture(dir.path());
        conn.execute("UPDATE audio_data_table SET file_path='relative-recording.wav' WHERE audio_data_id='a'", []).unwrap();
        let target = dir.path().join("report.zip");
        fs::write(&target, b"previous archive").unwrap();
        let error = export_records(&conn, &["a".into()], &target, &|| false).unwrap_err();
        assert!(error.contains("相对路径"));
        assert_eq!(fs::read(target).unwrap(), b"previous archive");
    }

    #[test]
    fn archive_contains_legacy_database_and_exact_audio() {
        let dir = tempfile::tempdir().unwrap();
        let conn = fixture(dir.path());
        let target = dir.path().join("report.zip");
        fs::write(&target, b"previous").unwrap();
        let result = export_records(&conn, &["a".into(), "b".into()], &target, &|| false).unwrap();
        assert_eq!(result.record_count, 2);
        let mut archive = ZipArchive::new(File::open(&target).unwrap()).unwrap();
        assert_eq!(archive.len(), 3);
        let mut audio = Vec::new();
        archive
            .by_name("OK/a.wav")
            .unwrap()
            .read_to_end(&mut audio)
            .unwrap();
        assert_eq!(audio, b"RIFF first");
        let mut audio = Vec::new();
        archive
            .by_name("NG/b.wav")
            .unwrap()
            .read_to_end(&mut audio)
            .unwrap();
        assert_eq!(audio, b"RIFF second");
        let mut db_bytes = Vec::new();
        archive
            .by_name("report.db")
            .unwrap()
            .read_to_end(&mut db_bytes)
            .unwrap();
        let db_path = dir.path().join("unpacked.db");
        fs::write(&db_path, db_bytes).unwrap();
        let db = Connection::open(db_path).unwrap();
        let record: (String, String, i64, String, String) = db.query_row("SELECT file_path,product_model,sample_rate,label_source,config_content FROM audio_data_table WHERE audio_data_id='a'", [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).unwrap();
        assert_eq!(
            record,
            (
                "OK/a.wav".into(),
                "M1".into(),
                48000,
                "manual".into(),
                "{}".into()
            )
        );
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM audio_data_table", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
    }

    #[test]
    fn missing_or_cancelled_export_keeps_existing_target() {
        let dir = tempfile::tempdir().unwrap();
        let conn = fixture(dir.path());
        let target = dir.path().join("report.zip");
        fs::write(&target, b"old").unwrap();
        fs::remove_file(dir.path().join("b.wav")).unwrap();
        assert!(export_records(&conn, &["a".into(), "b".into()], &target, &|| false).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"old");
        fs::write(dir.path().join("b.wav"), b"RIFF second").unwrap();
        let calls = Cell::new(0);
        let cancel = || {
            calls.set(calls.get() + 1);
            calls.get() >= 12
        };
        assert!(
            export_records(&conn, &["a".into(), "b".into()], &target, &cancel)
                .unwrap_err()
                .contains("取消")
        );
        assert_eq!(fs::read(&target).unwrap(), b"old");
        let names: HashSet<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 3, "temporary files must be removed");
    }

    #[test]
    fn missing_audio_does_not_create_target() {
        let dir = tempfile::tempdir().unwrap();
        let conn = fixture(dir.path());
        fs::remove_file(dir.path().join("b.wav")).unwrap();
        let target = dir.path().join("new.zip");
        assert!(export_records(&conn, &["b".into()], &target, &|| false).is_err());
        assert!(!target.exists());
    }

    #[test]
    fn accepted_cancellation_wins_even_after_last_poll() {
        let dir = tempfile::tempdir().unwrap();
        let conn = fixture(dir.path());
        let target = dir.path().join("report.zip");
        fs::write(&target, b"old").unwrap();
        let control = ExportControl::new();
        let result = export_records_impl(
            &conn,
            &["a".into()],
            &target,
            &|| false,
            &|temp, path, overwrite| {
                assert_eq!(control.cancel(), CancelOutcome::Accepted);
                control.commit(|| publish(temp, path, overwrite))
            },
        );
        control.finish();
        assert!(result.unwrap_err().contains("取消"));
        assert_eq!(fs::read(target).unwrap(), b"old");
        assert_eq!(control.cancel(), CancelOutcome::AlreadyFinished);
    }

    #[test]
    fn cancel_waits_for_publication_and_reports_it_was_too_late() {
        let control = Arc::new(ExportControl::new());
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker_control = Arc::clone(&control);
        let worker = std::thread::spawn(move || {
            worker_control.commit(|| {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(())
            })
        });
        entered_rx.recv().unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        let cancel_control = Arc::clone(&control);
        let canceller = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            result_tx.send(cancel_control.cancel()).unwrap();
        });
        started_rx.recv().unwrap();
        assert!(result_rx.recv_timeout(Duration::from_millis(50)).is_err());
        release_tx.send(()).unwrap();
        assert_eq!(
            result_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            CancelOutcome::AlreadyFinished
        );
        worker.join().unwrap().unwrap();
        canceller.join().unwrap();
    }

    #[test]
    fn stream_read_and_write_failures_are_reported() {
        struct BrokenReader;
        impl Read for BrokenReader {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("simulated read error"))
            }
        }
        struct BrokenWriter;
        impl Write for BrokenWriter {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::other("simulated write error"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        assert!(copy_checked(&mut BrokenReader, &mut io::sink(), &|| false)
            .unwrap_err()
            .contains("读取文件失败"));
        assert!(
            copy_checked(&mut &b"audio"[..], &mut BrokenWriter, &|| false)
                .unwrap_err()
                .contains("写入归档失败")
        );
    }

    #[cfg(windows)]
    #[test]
    fn selected_audio_cannot_be_modified_while_export_is_in_progress() {
        let dir = tempfile::tempdir().unwrap();
        let conn = fixture(dir.path());
        let source = dir.path().join("a.wav");
        let target = dir.path().join("new.zip");
        let calls = Cell::new(0);
        let attempted = Cell::new(false);
        let probe = || {
            calls.set(calls.get() + 1);
            if calls.get() == 6 {
                attempted.set(true);
                assert!(OpenOptions::new().write(true).open(&source).is_err());
            }
            false
        };
        export_records(&conn, &["a".into()], &target, &probe).unwrap();
        assert!(attempted.get());
        assert_eq!(fs::read(source).unwrap(), b"RIFF first");
    }

    #[cfg(unix)]
    #[test]
    fn changing_source_during_export_does_not_publish() {
        let dir = tempfile::tempdir().unwrap();
        let conn = fixture(dir.path());
        let source = dir.path().join("a.wav");
        let target = dir.path().join("new.zip");
        let calls = Cell::new(0);
        let mutate = || {
            calls.set(calls.get() + 1);
            if calls.get() == 6 {
                fs::write(&source, b"modified").unwrap();
            }
            false
        };
        assert!(export_records(&conn, &["a".into()], &target, &mutate).is_err());
        assert!(!target.exists());
    }

    #[test]
    fn rejects_unsafe_and_duplicate_archive_names() {
        let dir = tempfile::tempdir().unwrap();
        let conn = fixture(dir.path());
        let target = dir.path().join("report.zip");
        conn.execute(
            "UPDATE audio_data_table SET audio_data_id='../escape' WHERE audio_data_id='a'",
            [],
        )
        .unwrap();
        assert!(export_records(&conn, &["../escape".into()], &target, &|| false).is_err());
        assert!(!target.exists());
        conn.execute(
            "UPDATE audio_data_table SET audio_data_id='a' WHERE audio_data_id='../escape'",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO audio_data_table SELECT 'A',file_path,product_model,sample_rate,record_date,labels,label_source,barcode,analyse_config,config_content FROM audio_data_table WHERE audio_data_id='a'", []).unwrap();
        assert!(
            export_records(&conn, &["a".into(), "A".into()], &target, &|| false)
                .unwrap_err()
                .contains("重复")
        );
        assert!(!target.exists());
        assert!(export_records(&conn, &["a".into(), "a".into()], &target, &|| false).is_err());
    }

    #[test]
    fn cannot_overwrite_any_audio_or_its_hardlink() {
        let dir = tempfile::tempdir().unwrap();
        let conn = fixture(dir.path());
        let target = dir.path().join("other.zip");
        fs::hard_link(dir.path().join("b.wav"), &target).unwrap();
        assert!(export_records(&conn, &["a".into()], &target, &|| false)
            .unwrap_err()
            .contains("音频"));
        assert_eq!(fs::read(dir.path().join("b.wav")).unwrap(), b"RIFF second");
        assert_eq!(fs::read(target).unwrap(), b"RIFF second");
    }

    #[test]
    fn cannot_overwrite_a_golden_sample_or_its_hardlink() {
        let dir = tempfile::tempdir().unwrap();
        let conn = fixture(dir.path());
        let golden = dir.path().join("golden.wav");
        let alias = dir.path().join("golden-alias.zip");
        fs::write(&golden, b"golden sample").unwrap();
        fs::hard_link(&golden, &alias).unwrap();
        // The configuration path is not in audio_data_table. Surrounding
        // Python whitespace is stripped by the old configuration loader.
        let stored = format!("\u{1c}{}\u{1f}", golden.display());
        conn.execute(
            "INSERT INTO channel_config_table (golden_sample_path) VALUES (?1),(''),('  '),(NULL)",
            [stored],
        )
        .unwrap();
        for target in [&golden, &alias] {
            assert!(export_records(&conn, &["a".into()], target, &|| false)
                .unwrap_err()
                .contains("黄金样本"));
            let control = ExportControl::new();
            assert!(
                export_generated(&conn, target, &control, |_, _| -> Result<(), String> {
                    panic!("a protected sample must be rejected before building")
                })
                .unwrap_err()
                .contains("黄金样本")
            );
            assert_eq!(fs::read(&golden).unwrap(), b"golden sample");
            assert_eq!(fs::read(&alias).unwrap(), b"golden sample");
        }
    }

    #[test]
    fn generated_export_preserves_target_on_cancel_or_concurrent_change() {
        let dir = tempfile::tempdir().unwrap();
        let conn = fixture(dir.path());
        let target = dir.path().join("config.dy");
        fs::write(&target, b"original").unwrap();
        let control = ExportControl::new();
        let result = export_generated(&conn, &target, &control, |file, _| {
            file.write_all(b"unpublished").map_err(|e| e.to_string())?;
            assert_eq!(control.cancel(), CancelOutcome::Accepted);
            Ok(())
        });
        assert!(result.unwrap_err().contains("取消"));
        assert_eq!(fs::read(&target).unwrap(), b"original");

        let control = ExportControl::new();
        let result = export_generated(&conn, &target, &control, |file, _| {
            file.write_all(b"unpublished").map_err(|e| e.to_string())?;
            fs::write(&target, b"externally modified").map_err(|e| e.to_string())?;
            Ok(())
        });
        assert!(result.unwrap_err().contains("目标文件"));
        assert_eq!(fs::read(&target).unwrap(), b"externally modified");
        assert_eq!(control.cancel(), CancelOutcome::AlreadyFinished);

        let control = ExportControl::new();
        let result = export_generated(&conn, &target, &control, |file, _| {
            file.write_all(b"complete").map_err(|e| e.to_string())?;
            Ok(42)
        })
        .unwrap();
        assert_eq!(result, 42);
        assert_eq!(fs::read(&target).unwrap(), b"complete");
        assert_eq!(control.cancel(), CancelOutcome::AlreadyFinished);
    }

    #[test]
    fn guarded_publication_rejects_a_binding_added_after_the_protection_scan() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("guarded-export.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE audio_data_table (file_path TEXT);
             CREATE TABLE channel_config_table (golden_sample_path TEXT);",
        ).unwrap();
        let writer = Connection::open(&db_path).unwrap();
        let target = dir.path().join("config.dy");
        fs::write(&target, b"previous package").unwrap();
        let result = export_generated_with_lease(
            &conn, None, &target, &ExportControl::new(), &|| false,
            || {
                writer.execute("INSERT INTO channel_config_table (golden_sample_path) VALUES (?1)",
                    [target.to_str().unwrap()]).map_err(|error| error.to_string())?;
                Ok(())
            },
            |file, _| file.write_all(b"staged replacement").map_err(|error| error.to_string()),
        );
        assert!(result.unwrap_err().contains("本地记录在导出期间发生变化"));
        assert_eq!(fs::read(&target).unwrap(), b"previous package");
    }

    #[test]
    fn detects_golden_sample_binding_added_during_export() {
        let dir = tempfile::tempdir().unwrap();
        let conn = fixture(dir.path());
        let target = dir.path().join("report.zip");
        fs::write(&target, b"existing target").unwrap();
        let calls = Cell::new(0);
        let added = Cell::new(false);
        let add_binding = || {
            calls.set(calls.get() + 1);
            if calls.get() == 6 {
                conn.execute(
                    "INSERT INTO channel_config_table (golden_sample_path) VALUES (?1)",
                    [target.to_str().unwrap()],
                )
                .unwrap();
                added.set(true);
            }
            false
        };
        assert!(export_records(&conn, &["a".into()], &target, &add_binding)
            .unwrap_err()
            .contains("黄金样本"));
        assert!(added.get());
        assert_eq!(fs::read(target).unwrap(), b"existing target");
    }

    #[test]
    fn missing_golden_column_preserves_old_export_behavior() {
        let dir = tempfile::tempdir().unwrap();
        let conn = fixture(dir.path());
        conn.execute_batch("DROP TABLE channel_config_table; CREATE TABLE channel_config_table (channel_config_id INTEGER PRIMARY KEY);")
            .unwrap();
        let target = dir.path().join("report.zip");
        fs::write(&target, b"previous archive").unwrap();
        export_records(&conn, &["a".into()], &target, &|| false).unwrap();
        assert!(fs::read(target).unwrap().starts_with(b"PK"));
    }

    #[test]
    fn unreadable_golden_references_and_missing_table_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let conn = fixture(dir.path());
        let target = dir.path().join("report.zip");
        fs::write(&target, b"existing target").unwrap();
        conn.execute(
            "INSERT INTO channel_config_table (golden_sample_path) VALUES ('relative.wav')",
            [],
        )
        .unwrap();
        assert!(export_records(&conn, &["a".into()], &target, &|| false)
            .unwrap_err()
            .contains("黄金样本"));
        conn.execute_batch("DELETE FROM channel_config_table; INSERT INTO channel_config_table (golden_sample_path) VALUES (X'FF');")
            .unwrap();
        assert!(export_records(&conn, &["a".into()], &target, &|| false)
            .unwrap_err()
            .contains("黄金样本"));
        conn.execute_batch("DROP TABLE channel_config_table;")
            .unwrap();
        assert!(export_records(&conn, &["a".into()], &target, &|| false)
            .unwrap_err()
            .contains("通道配置表"));
        assert_eq!(fs::read(target).unwrap(), b"existing target");
    }

    #[test]
    fn changed_target_is_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let conn = fixture(dir.path());
        let target = dir.path().join("report.zip");
        fs::write(&target, b"old").unwrap();
        let calls = Cell::new(0);
        let mutate = || {
            calls.set(calls.get() + 1);
            if calls.get() == 8 {
                fs::write(&target, b"changed by another writer").unwrap();
            }
            false
        };
        assert!(export_records(&conn, &["a".into()], &target, &mutate)
            .unwrap_err()
            .contains("目标文件"));
        assert_eq!(fs::read(target).unwrap(), b"changed by another writer");
    }

    #[test]
    fn rejects_database_as_export_target() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("source.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("CREATE TABLE audio_data_table (audio_data_id TEXT, file_path TEXT);")
            .unwrap();
        assert!(export_records(&conn, &["x".into()], &db_path, &|| false)
            .unwrap_err()
            .contains("数据库"));
        assert_eq!(
            conn.query_row("SELECT count(*) FROM audio_data_table", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
}
