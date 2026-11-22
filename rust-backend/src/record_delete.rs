//! Loss-averse deletion of one legacy recording.
//!
//! SQLite and a filesystem rename are not one atomic transaction.  A staged
//! file is therefore kept on every indeterminate outcome, using the naming
//! convention understood by `scripts/recover_deleted_audio.py`.  A caller
//! must run this on a worker that is excluded from capture and other hardware/
//! storage mutations.  It must not silently retry an indeterminate result.

use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use sha2::{Digest, Sha256};
use std::path::{Component, Path, PathBuf};

use crate::record_identity::RecordIdentity;
#[cfg(windows)]
use crate::{
    capture_manifest::{DeletionBinding, ManifestStore},
    record_identity::{self, AudioDigest, FileLocation, PreparedAudio},
};

pub type DeleteError = (&'static str, String);
type Result<T> = std::result::Result<T, DeleteError>;

#[derive(Debug, PartialEq, Eq)]
pub struct DeleteSummary {
    pub record_id: String,
}

/// The exact fields the user reviewed in the list. They are compared as
/// stored values inside the same immediate transaction as the deletion.
/// This check alone cannot detect identical-row/file ABA replacement and is
/// not sufficient to expose deletion without a generation and file identity.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct RecordSnapshot {
    pub audio_data_id: String,
    pub file_path: String,
    pub sample_rate: i64,
    pub record_date: Option<String>,
    pub product_model: Option<String>,
    pub barcode: Option<String>,
    pub labels: Option<String>,
    pub label_source: Option<String>,
    pub analyse_config: Option<String>,
}

fn fail(code: &'static str, text: impl Into<String>) -> DeleteError {
    (code, text.into())
}

fn db_error(e: impl std::fmt::Display) -> DeleteError {
    fail("DATABASE_ERROR", format!("无法删除录音记录：{e}"))
}

fn validate_snapshot(snapshot: &RecordSnapshot) -> Result<()> {
    if snapshot.audio_data_id.is_empty() || snapshot.audio_data_id.trim() != snapshot.audio_data_id
        || snapshot.audio_data_id.len() > 4096
        || snapshot.file_path.len() > 32768 || snapshot.sample_rate <= 0 || snapshot.sample_rate > i64::from(u32::MAX)
        || [&snapshot.record_date, &snapshot.product_model, &snapshot.barcode, &snapshot.labels, &snapshot.label_source, &snapshot.analyse_config].into_iter().any(|value| value.as_ref().is_some_and(|text| text.len() > 4096)) {
        return Err(fail("INVALID_ARGUMENT", "记录快照的标识、路径、采样率或字段无效"));
    }
    Ok(())
}

fn check_cancelled(cancelled: &impl Fn() -> bool) -> Result<()> {
    if cancelled() {
        return Err(fail("CANCELLED", "已取消录音删除，未修改记录或文件"));
    }
    Ok(())
}

/// Delete the database row and its recording. `conn` must be a dedicated,
/// short-lived writable legacy database connection without an existing
/// transaction. This connection is upgraded to `synchronous=EXTRA`; no other
/// connection's settings are changed. The caller must enforce permissions and
/// exclude capture, export and other storage mutations for this O(records +
/// WAV bytes) operation, which reads the recording and checks other records
/// for aliases and hard links. Neither format validation nor a complete read
/// proves that the file actually belongs to this database row.
///
/// An error with `RECOVERY_REQUIRED` or `COMMIT_UNCERTAIN` includes both the
/// original and possible staged path. Neither path should be automatically
/// removed or overwritten. The recovery tool can inspect the staged file.
pub fn delete_record_checked(conn: &mut Connection, snapshot: &RecordSnapshot) -> Result<DeleteSummary> {
    validate_snapshot(snapshot)?;
    delete_impl_with_snapshot(conn, &snapshot.audio_data_id, Some(snapshot), &NoFaults)
}

/// Check the selected rows in one SQLite snapshot after the caller installed
/// the identity guard. Each result follows the input order. Potentially large
/// WAV reads happen after that snapshot ends. Keep the resulting identities
/// in the current backend login until confirmation.
#[cfg(windows)]
pub fn prepare_delete_identities(
    conn: &mut Connection,
    snapshots: &[RecordSnapshot],
    cancelled: impl Fn() -> bool,
) -> Result<Vec<Result<RecordIdentity>>> {
    check_cancelled(&cancelled)?;
    if snapshots.is_empty() || snapshots.len() > 200 {
        return Err(fail("INVALID_ARGUMENT", "请选择 1 到 200 条录音"));
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred).map_err(db_error)?;
    let base = record_identity::identity_snapshot(&tx)?;
    let mut rows = Vec::with_capacity(snapshots.len());
    for snapshot in snapshots {
        check_cancelled(&cancelled)?;
        rows.push((|| {
            validate_snapshot(snapshot)?;
            let row = record_identity::prepare_row(&tx, base, snapshot.clone())?;
            let binding = read_deletion_binding(&tx, snapshot)?;
            Ok((row, binding))
        })());
    }
    tx.commit().map_err(db_error)?;

    let mut identities = Vec::with_capacity(snapshots.len());
    for (snapshot, row) in snapshots.iter().zip(rows) {
        check_cancelled(&cancelled)?;
        let result = row.and_then(|(row, binding)| {
            prepare_audio(snapshot, binding.as_ref(), &cancelled).map(|audio| row.with_audio(audio))
        });
        check_cancelled(&cancelled)?;
        identities.push(result);
    }
    Ok(identities)
}

/// Delete exactly one separately confirmed result. `prior_deletions` counts
/// this batch's own already confirmed mutations to the guarded table.
/// The caller must explicitly authorize metadata-only deletion when
/// `identity.has_audio_file()` is false. Cancellation is observed up to the
/// first filesystem rename or SQL DELETE, then recovery owns completion.
#[cfg(windows)]
pub fn delete_verified(
    conn: &mut Connection,
    identity: &RecordIdentity,
    prior_deletions: usize,
    cancelled: impl Fn() -> bool,
) -> Result<DeleteSummary> {
    check_cancelled(&cancelled)?;
    let proof = identity.prepared_audio()?;
    let snapshot = identity.snapshot();
    let id = &snapshot.audio_data_id;
    if !conn.is_autocommit() {
        return Err(fail("EXISTING_TRANSACTION", "不能在已有数据库事务内删除录音"));
    }
    prepare_durability(conn)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_error)?;
    validate_durability(&tx)?;
    record_identity::verify_delete_row(&tx, identity, prior_deletions)?;
    let binding = read_deletion_binding(&tx, snapshot)?;
    let witness = binding.as_ref().map(|binding| binding.witness);

    match proof {
        PreparedAudio::Present { stamp, digest } => {
            let original = normalize_path(&snapshot.file_path)?;
            let expected_witness = match digest {
                AudioDigest::Witnessed(witness) => Some(*witness),
                AudioDigest::Legacy(_) => None,
            };
            verify_witness(expected_witness, witness)?;
            let mut recording = platform::Recording::open(&original)?;
            let locked = record_identity::stamp_locked_audio(recording.file_mut())?;
            if &locked != stamp {
                return Err(fail("STALE_AUDIO", "录音文件身份或修改状态已变化"));
            }
            if let Some(binding) = &binding {
                verify_bound_location(binding, &recording.parent_location()?, &original, Some(&locked.location))?;
                let mut reader = CancelReader { file: recording.file_mut(), cancelled: &cancelled };
                let verified = crate::capture_manifest::verify_recorded_wav_digest_reader(&binding.manifest, &mut reader);
                check_cancelled(&cancelled)?;
                verified.map_err(|error| fail("UNPROVEN_RECORD", format!("无法确认原生录音摘要：{error}")))?;
            } else if let AudioDigest::Legacy(expected) = digest {
                reject_unwitnessed_journal(id, &recording.parent_location()?)?;
                if hash_audio(recording.file_mut(), &cancelled)? != *expected {
                    return Err(fail("STALE_AUDIO", "录音文件内容已变化，请刷新后重新确认"));
                }
            }
            recording.reject_database_files(&tx)?;
            reject_other_record_references_cancellable(&tx, id, |path| recording.same_file(path), &cancelled)?;
            stage_and_delete(tx, id, &original, recording, true, &NoFaults, &cancelled)
        }
        PreparedAudio::Missing { parent, witness: expected_witness } => {
            let original = normalize_path(&snapshot.file_path)?;
            verify_witness(*expected_witness, witness)?;
            let path = platform::PreparedPath::new(&original)?;
            if path.parent_location() != parent {
                return Err(fail("STALE_AUDIO", "录音所在目录已变化，请刷新后重新确认"));
            }
            if let Some(binding) = &binding {
                verify_bound_location(binding, parent, &original, None)?;
            } else {
                reject_unwitnessed_journal(id, parent)?;
            }
            path.check_missing(id, &cancelled)?;
            delete_metadata_only(tx, id, &cancelled, || path.check_missing(id, &|| false))
        }
        PreparedAudio::NoPath => {
            verify_witness(None, witness)?;
            if !snapshot.file_path.is_empty() {
                return Err(fail("STALE_RECORD", "录音路径已变化，请刷新后重新确认"));
            }
            delete_metadata_only(tx, id, &cancelled, || Ok(()))
        }
    }
}

#[cfg(windows)]
fn delete_metadata_only(
    tx: rusqlite::Transaction<'_>,
    id: &str,
    cancelled: &impl Fn() -> bool,
    recheck: impl FnOnce() -> Result<()>,
) -> Result<DeleteSummary> {
    if let Err(error) = delete_row(&tx, id, true, cancelled).and_then(|_| recheck()) {
        tx.rollback().map_err(|error| fail("COMMIT_UNCERTAIN",
            format!("缺失音频记录的数据库回滚结果未确认：{error}")))?;
        return Err(error);
    }
    tx.commit().map_err(|error| fail("COMMIT_UNCERTAIN",
        format!("缺失音频记录的数据库提交结果未确认：{error}；请刷新核对记录")))?;
    Ok(DeleteSummary { record_id: id.to_owned() })
}

#[cfg(windows)]
fn read_deletion_binding(
    tx: &rusqlite::Transaction<'_>,
    snapshot: &RecordSnapshot,
) -> Result<Option<DeletionBinding>> {
    let binding = ManifestStore::deletion_binding(tx, &snapshot.audio_data_id, &snapshot.file_path)
        .map_err(|error| fail("UNPROVEN_RECORD", format!("无法确认原生录音凭证：{error}")))?;
    // The generated ID plus the native storage namespace identifies an orphan
    // even when its reservation was lost. Local legacy paths may use custom IDs.
    let native_id = snapshot.audio_data_id.as_bytes();
    if binding.is_none()
        && native_id.len() == 38
        && native_id[..6].eq_ignore_ascii_case(b"audio_")
        && native_id[6..].iter().all(u8::is_ascii_hexdigit)
        && crate::anchored_wav::is_canonical_volume_path(Path::new(&snapshot.file_path))
    {
        return Err(fail("UNPROVEN_RECORD", "原生录音缺少可核对的入库凭证"));
    }
    Ok(binding)
}

#[cfg(windows)]
fn reject_unwitnessed_journal(id: &str, parent: &FileLocation) -> Result<()> {
    if id.len() > 128 || !id.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte)) {
        return Ok(());
    }
    let journal = parent.final_path.join(format!("{id}.capture.json"));
    match std::fs::symlink_metadata(&journal) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(_) => Err(fail("UNPROVEN_RECORD", "录音存在未核对的原生清单")),
        Err(error) => Err(fail("AUDIO_FILE_ERROR", format!("无法确认录音清单状态：{error}"))),
    }
}

#[cfg(windows)]
fn verify_witness(expected: Option<[u8; 32]>, actual: Option<[u8; 32]>) -> Result<()> {
    if expected != actual {
        return Err(fail("STALE_RECORD", "录音入库凭证已变化，请刷新后重新确认"));
    }
    Ok(())
}

#[cfg(windows)]
fn verify_bound_location(
    binding: &DeletionBinding,
    parent: &FileLocation,
    original: &Path,
    file: Option<&FileLocation>,
) -> Result<()> {
    let leaf = original.file_name().ok_or_else(|| fail("INVALID_AUDIO_PATH", "录音路径不含文件名"))?;
    if parent.volume_serial != binding.volume_serial
        || parent.file_id != binding.directory_file_id
        || parent.final_path.join(leaf) != binding.manifest.wav_path
        || file.is_some_and(|file| file.volume_serial != binding.volume_serial
            || file.file_id != binding.wav_file_id || file.final_path != binding.manifest.wav_path)
    {
        return Err(fail("UNPROVEN_RECORD", "录音的目录或文件身份与入库凭证不一致"));
    }
    Ok(())
}

#[cfg(windows)]
fn prepare_audio(
    snapshot: &RecordSnapshot,
    binding: Option<&DeletionBinding>,
    cancelled: &impl Fn() -> bool,
) -> Result<PreparedAudio> {
    if snapshot.file_path.is_empty() && binding.is_none() {
        return Ok(PreparedAudio::NoPath);
    }
    let original = normalize_path(&snapshot.file_path)?;
    let path = platform::PreparedPath::new(&original)?;
    let parent = path.parent_location();
    if binding.is_none() {
        reject_unwitnessed_journal(&snapshot.audio_data_id, parent)?;
    }
    let file = path.open_read()?;
    if let Some(mut file) = file {
        let stamp = record_identity::stamp_locked_audio(&file)?;
        if stamp.location.final_path.parent() != Some(parent.final_path.as_path()) {
            return Err(fail("STALE_AUDIO", "录音与已锁定的父目录不一致"));
        }
        path.check_candidates(&snapshot.audio_data_id, cancelled)?;
        let digest = if let Some(binding) = binding {
            verify_bound_location(binding, parent, &original, Some(&stamp.location))?;
            AudioDigest::Witnessed(binding.witness)
        } else {
            let mut reader = CancelReader { file: &mut file, cancelled };
            let validated = crate::wav_validation::validate_wav(&mut reader, snapshot.sample_rate as u32);
            check_cancelled(cancelled)?;
            validated.map_err(|error| fail("INVALID_AUDIO_FORMAT", format!("无法确认录音 WAV 格式：{error}；未删除")))?;
            AudioDigest::Legacy(hash_audio(&mut file, cancelled)?)
        };
        if record_identity::stamp_locked_audio(&file)? != stamp {
            return Err(fail("STALE_AUDIO", "录音文件在确认期间发生变化"));
        }
        Ok(PreparedAudio::Present { stamp, digest })
    } else {
        path.check_missing(&snapshot.audio_data_id, cancelled)?;
        if let Some(binding) = binding {
            verify_bound_location(binding, parent, &original, None)?;
        }
        Ok(PreparedAudio::Missing { parent: parent.clone(), witness: binding.map(|binding| binding.witness) })
    }
}

#[cfg(windows)]
struct CancelReader<'a, F> {
    file: &'a mut std::fs::File,
    cancelled: &'a F,
}

#[cfg(windows)]
impl<F: Fn() -> bool> CancelReader<'_, F> {
    fn check(&self) -> std::io::Result<()> {
        if (self.cancelled)() {
            // read_exact retries Interrupted, so use a terminal I/O error.
            return Err(std::io::Error::other("录音删除已取消"));
        }
        Ok(())
    }
}

#[cfg(windows)]
impl<F: Fn() -> bool> std::io::Read for CancelReader<'_, F> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.check()?;
        self.file.read(buffer)
    }
}

#[cfg(windows)]
impl<F: Fn() -> bool> std::io::Seek for CancelReader<'_, F> {
    fn seek(&mut self, position: std::io::SeekFrom) -> std::io::Result<u64> {
        self.check()?;
        self.file.seek(position)
    }
}

#[cfg(windows)]
fn hash_audio(file: &mut std::fs::File, cancelled: &impl Fn() -> bool) -> Result<[u8; 32]> {
    use std::io::{Read, Seek, SeekFrom};

    let mut reader = CancelReader { file, cancelled };
    let fingerprint = (|| {
        reader.seek(SeekFrom::Start(0))?;
        let mut hash = Sha256::new();
        let mut buffer = [0; 64 * 1024];
        loop {
            let count = reader.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            hash.update(&buffer[..count]);
        }
        Ok::<_, std::io::Error>(hash.finalize().into())
    })();
    check_cancelled(cancelled)?;
    fingerprint.map_err(|error| fail("AUDIO_FILE_ERROR", format!("无法读取录音摘要：{error}")))
}

#[cfg(not(windows))]
pub fn prepare_delete_identities(
    _: &mut Connection, _: &[RecordSnapshot], _: impl Fn() -> bool,
) -> Result<Vec<Result<RecordIdentity>>> {
    Err(fail("UNSUPPORTED_PLATFORM", "当前系统不能安全确认录音删除"))
}

#[cfg(not(windows))]
pub fn delete_verified(
    _: &mut Connection, _: &RecordIdentity, _: usize, _: impl Fn() -> bool,
) -> Result<DeleteSummary> {
    Err(fail("UNSUPPORTED_PLATFORM", "当前系统不能安全删除录音"))
}

#[cfg(test)]
fn delete_record(conn: &mut Connection, record_id: &str) -> Result<DeleteSummary> { delete_impl(conn, record_id, &NoFaults) }

trait Faults {
    fn after_stage(&self, _original: &Path, _staged: &Path) -> std::io::Result<()> { Ok(()) }
    fn before_commit(&self, _original: &Path, _staged: &Path) -> std::io::Result<()> { Ok(()) }
    fn after_commit(&self, _original: &Path, _staged: &Path) -> std::io::Result<()> { Ok(()) }
}
struct NoFaults;
impl Faults for NoFaults {}

#[cfg(test)]
fn delete_impl(conn: &mut Connection, record_id: &str, faults: &dyn Faults) -> Result<DeleteSummary> {
    delete_impl_with_snapshot(conn, record_id, None, faults)
}

fn delete_impl_with_snapshot(conn: &mut Connection, record_id: &str, expected: Option<&RecordSnapshot>, faults: &dyn Faults) -> Result<DeleteSummary> {
    let id = record_id.trim();
    if id.is_empty() || id.len() > 4096 {
        return Err(fail("INVALID_ARGUMENT", "录音 ID 为空或过长"));
    }
    if id != record_id {
        return Err(fail("INVALID_ARGUMENT", "录音 ID 含首尾空白，无法安全确认删除对象"));
    }
    if !conn.is_autocommit() {
        return Err(fail("EXISTING_TRANSACTION", "不能在已有数据库事务内删除录音"));
    }
    prepare_durability(conn)?;

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_error)?;
    validate_durability(&tx)?;
    // A damaged/older schema need not enforce unique IDs. Collation may also
    // cause distinct textual IDs to match the same parameter. If more than one
    // row matches, excluding the ID from shared-file scanning is unsafe (a
    // DELETE trigger can ignore one row while DELETE still reports one change).
    let ambiguous: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM audio_data_table WHERE audio_data_id=?1 LIMIT 1 OFFSET 1)",
        [id], |row| row.get(0),
    ).map_err(db_error)?;
    if ambiguous {
        return Err(fail("AMBIGUOUS_RECORD", "录音 ID 匹配多条记录，无法安全确认删除对象"));
    }
    if let Some(expected) = expected {
        let actual: Option<RecordSnapshot> = tx.query_row(
            "SELECT audio_data_id,file_path,sample_rate,record_date,product_model,barcode,labels,label_source,analyse_config FROM audio_data_table WHERE audio_data_id=?1 AND typeof(audio_data_id)='text' AND length(CAST(audio_data_id AS BLOB))<=4096 AND typeof(file_path)='text' AND length(CAST(file_path AS BLOB))<=32768 AND typeof(sample_rate)='integer' AND sample_rate BETWEEN 1 AND 4294967295 AND (record_date IS NULL OR (typeof(record_date)='text' AND length(CAST(record_date AS BLOB))<=4096)) AND (product_model IS NULL OR (typeof(product_model)='text' AND length(CAST(product_model AS BLOB))<=4096)) AND (barcode IS NULL OR (typeof(barcode)='text' AND length(CAST(barcode AS BLOB))<=4096)) AND (labels IS NULL OR (typeof(labels)='text' AND length(CAST(labels AS BLOB))<=4096)) AND (label_source IS NULL OR (typeof(label_source)='text' AND length(CAST(label_source AS BLOB))<=4096)) AND (analyse_config IS NULL OR (typeof(analyse_config)='text' AND length(CAST(analyse_config AS BLOB))<=4096))",
            [id], |row| Ok(RecordSnapshot { audio_data_id: row.get(0)?, file_path: row.get(1)?, sample_rate: row.get(2)?, record_date: row.get(3)?, product_model: row.get(4)?, barcode: row.get(5)?, labels:row.get(6)?,label_source:row.get(7)?,analyse_config:row.get(8)? }),
        ).optional().map_err(db_error)?;
        let actual = actual.ok_or_else(|| fail("STALE_RECORD", "录音记录不存在或内容无效，请刷新列表"))?;
        if &actual != expected { return Err(fail("STALE_RECORD", "记录内容已变化，请刷新并重新选择后确认")); }
    }
    let saved: Option<(Option<String>, i64)> = tx.query_row(
        "SELECT CASE WHEN typeof(file_path)='text' AND length(CAST(file_path AS BLOB)) <= 32768 THEN file_path ELSE NULL END, sample_rate FROM audio_data_table WHERE audio_data_id=?1",
        [id], |row| Ok((row.get(0)?,row.get(1)?)),
    ).optional().map_err(db_error)?;
    let (stored_path, sample_rate) = saved.ok_or_else(|| fail("NOT_FOUND", "录音记录不存在"))?;
    let stored_path = stored_path
        .filter(|path| !path.trim().is_empty())
        .ok_or_else(|| fail("INVALID_AUDIO_PATH", "录音路径为空、过长或不是文本；未删除记录"))?;
    let sample_rate = u32::try_from(sample_rate).ok().filter(|rate| *rate > 0)
        .ok_or_else(|| fail("INVALID_AUDIO_FORMAT", "录音记录的采样率无效；未删除"))?;
    let original = normalize_path(&stored_path)?;

    // The source and each ancestor stay open and deny delete sharing until
    // commit and cleanup. No target path is ever opened with write access.
    let mut recording = platform::Recording::open(&original)?;
    recording.validate_wav(sample_rate)?;
    recording.reject_database_files(&tx)?;
    reject_other_record_references(&tx, id, |path| recording.same_file(path))?;
    stage_and_delete(tx, id, &original, recording, false, faults, &|| false)
}

fn stage_and_delete(
    tx: rusqlite::Transaction<'_>,
    id: &str,
    original: &Path,
    mut recording: platform::Recording,
    verified: bool,
    faults: &dyn Faults,
    cancelled: &impl Fn() -> bool,
) -> Result<DeleteSummary> {
    let staged = stage_path(original, id)?;
    recording.reject_existing_candidates_cancellable(id, cancelled)?;
    check_cancelled(cancelled)?;
    if let Err(e) = recording.rename_to(&staged) {
        return Err(fail("RECOVERY_REQUIRED", format!("暂存录音的结果未确认：{e}；{}；未提交数据库删除", recovery_locations(&recording, original, &staged))));
    }
    if let Err(e) = recording.verify_staged(original, &staged).and_then(|_| faults.after_stage(original, &staged)) {
        return rollback_and_restore(tx, recording, original, &staged, format!("暂存检查失败：{e}"));
    }
    if let Err(e) = recording.reject_extra_candidates(id, &staged) {
        return rollback_and_restore(tx, recording, original, &staged, e.1);
    }
    if let Err(error) = delete_row(&tx, id, verified, &|| false) {
        return rollback_and_restore(tx, recording, original, &staged, error.1);
    }
    if let Err(e) = faults.before_commit(original, &staged) {
        return rollback_and_restore(tx, recording, original, &staged, format!("数据库提交前检查失败：{e}"));
    }
    if let Err(e) = recording.verify_staged(original, &staged) {
        return rollback_and_restore(tx, recording, original, &staged, format!("数据库提交前录音状态变化：{e}"));
    }
    if let Err(e) = tx.commit() {
        // An indeterminate commit must keep the staged recording.
        return Err(fail("COMMIT_UNCERTAIN", format!("数据库提交结果未确认：{e}；请检查记录；{}", recovery_locations(&recording, original, &staged))));
    }
    if let Err(e) = faults.after_commit(original, &staged) {
        return Err(fail("CLEANUP_REQUIRED", format!("记录已删除，但暂存录音尚未清理：{e}；{}", recovery_locations(&recording, original, &staged))));
    }
    recording.remove_staged(&staged)?;
    Ok(DeleteSummary { record_id: id.to_owned() })
}

fn delete_row(tx: &rusqlite::Transaction<'_>, id: &str, verified: bool, cancelled: &impl Fn() -> bool) -> Result<()> {
    // The verified path allows the exact identity guard increment. No other
    // trigger or FK side effect may retarget a recording after the alias scan.
    let baseline = verified.then(|| crate::record_identity::record_mutation_baseline(tx)).transpose()?;
    let before_delete = tx.total_changes();
    check_cancelled(cancelled)?;
    let changed = tx.execute("DELETE FROM audio_data_table WHERE audio_data_id=?1", [id])
        .map_err(|error| fail("DELETE_FAILED", format!("数据库删除失败：{error}")))?;
    if changed != 1 {
        return Err(fail("DELETE_FAILED", "录音记录不存在或已变化"));
    }
    if let Some(baseline) = baseline {
        baseline.verify(changed)?;
    } else if tx.total_changes().checked_sub(before_delete) != Some(1) {
        return Err(fail("DELETE_FAILED", "删除触发了其他数据库变更，无法确认录音引用；未删除"));
    }
    let remaining: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM audio_data_table WHERE audio_data_id=?1)",
        [id], |row| row.get(0),
    ).map_err(|error| fail("DELETE_FAILED", format!("删除后无法确认目标记录状态：{error}")))?;
    if remaining {
        return Err(fail("DELETE_FAILED", "删除后目标 ID 仍有记录，无法安全确认删除对象"));
    }
    Ok(())
}

fn validate_durability(conn: &Connection) -> Result<()> {
    if conn.path().is_none_or(str::is_empty) {
        return Err(fail("UNSAFE_DATABASE_CONFIGURATION", "删除录音需要持久化数据库"));
    }
    let mode: String = conn.query_row("PRAGMA main.journal_mode", [], |row| row.get(0)).map_err(db_error)?;
    if !["delete", "truncate", "persist", "wal"].iter().any(|allowed| mode.eq_ignore_ascii_case(allowed)) {
        return Err(fail("UNSAFE_DATABASE_CONFIGURATION", format!("数据库日志模式 {mode} 不提供安全回滚；未删除")));
    }
    let sync: i64 = conn.query_row("PRAGMA main.synchronous", [], |row| row.get(0)).map_err(db_error)?;
    if sync != 3 {
        return Err(fail("UNSAFE_DATABASE_CONFIGURATION", "无法确认数据库同步级别为 EXTRA；未删除"));
    }
    Ok(())
}

fn prepare_durability(conn: &Connection) -> Result<()> {
    if conn.path().is_none_or(str::is_empty) {
        return Err(fail("UNSAFE_DATABASE_CONFIGURATION", "删除录音需要持久化数据库"));
    }
    let mode: String = conn.query_row("PRAGMA main.journal_mode", [], |row| row.get(0)).map_err(db_error)?;
    if !["delete", "truncate", "persist", "wal"].iter().any(|allowed| mode.eq_ignore_ascii_case(allowed)) {
        return Err(fail("UNSAFE_DATABASE_CONFIGURATION", format!("数据库日志模式 {mode} 不提供安全回滚；未删除")));
    }
    conn.pragma_update(Some(rusqlite::DatabaseName::Main), "synchronous", "EXTRA")
        .map_err(|e| fail("UNSAFE_DATABASE_CONFIGURATION", format!("无法启用数据库 EXTRA 同步；未删除：{e}")))?;
    validate_durability(conn)
}

fn rollback_and_restore<T>(tx: rusqlite::Transaction<'_>, mut recording: platform::Recording, original: &Path, staged: &Path, reason: String) -> Result<T> {
    if let Err(e) = tx.rollback() {
        return Err(fail("COMMIT_UNCERTAIN", format!("{reason}；数据库回滚结果未确认：{e}。请检查记录；{}", recovery_locations(&recording, original, staged))));
    }
    match recording.rename_to(original).and_then(|_| recording.verify_restored(original, staged)) {
        Ok(()) => Err(fail("DELETE_FAILED", format!("{reason}；已回滚数据库并恢复原录音"))),
        Err(e) => Err(fail("RECOVERY_REQUIRED", format!("{reason}；数据库已回滚，但录音恢复结果未确认：{e}。{}", recovery_locations(&recording, original, staged)))),
    }
}

fn recovery_locations(recording: &platform::Recording, original: &Path, staged: &Path) -> String {
    let actual = recording.current_location().map(|path| path.display().to_string()).unwrap_or_else(|| "无法确认（请关闭程序后检查）".into());
    format!("请检查原路径 {}、预期暂存路径 {}；当前句柄路径 {actual}", original.display(), staged.display())
}

pub(crate) fn normalize_path(value: &str) -> Result<PathBuf> {
    let text = value.trim();
    if text.is_empty() { return Err(fail("INVALID_AUDIO_PATH", "录音路径为空")); }
    if text != value || text.split(['/', '\\']).any(|part| part == "." || part == "..") {
        return Err(fail("INVALID_AUDIO_PATH", "录音路径包含空白或 .、.. 等不规范路径段，无法安全删除"));
    }
    let expanded = PathBuf::from(text);
    if !expanded.is_absolute() {
        return Err(fail("INVALID_AUDIO_PATH", "相对录音路径的旧版运行目录未知，无法安全删除；请先使用恢复工具核对"));
    }
    #[cfg(windows)]
    if matches!(expanded.components().next(), Some(Component::Prefix(prefix))
        if matches!(prefix.kind(), std::path::Prefix::Verbatim(_)))
        && !crate::anchored_wav::is_canonical_volume_path(&expanded) {
        return Err(fail("UNSUPPORTED_AUDIO_PATH", "设备路径不是规范的本地卷 GUID 路径"));
    }
    let absolute = expanded;
    let mut path = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir | Component::ParentDir => return Err(fail("INVALID_AUDIO_PATH", "录音路径包含 . 或 ..，无法安全删除")),
            other => path.push(other.as_os_str()),
        }
    }
    if path.file_name().is_none() { return Err(fail("INVALID_AUDIO_PATH", "录音路径没有文件名")); }
    Ok(path)
}

fn stage_prefix(id: &str) -> String { format!(".audio-delete-{:x}-", Sha256::digest(id.as_bytes())) }

fn stage_path(original: &Path, id: &str) -> Result<PathBuf> {
    let mut random = [0u8; 16];
    getrandom::fill(&mut random).map_err(|e| fail("RANDOM_ERROR", format!("无法创建安全暂存名：{e}")))?;
    let suffix: String = random.iter().map(|b| format!("{b:02x}")).collect();
    Ok(original.parent().ok_or_else(|| fail("INVALID_AUDIO_PATH", "录音没有父目录"))?.join(format!("{}{suffix}.wav", stage_prefix(id))))
}

fn reject_other_record_references(tx: &rusqlite::Transaction<'_>, id: &str, mut same_file: impl FnMut(&Path) -> Result<bool>) -> Result<()> {
    reject_other_record_references_cancellable(tx, id, &mut same_file, &|| false)
}

fn reject_other_record_references_cancellable(
    tx: &rusqlite::Transaction<'_>,
    id: &str,
    mut same_file: impl FnMut(&Path) -> Result<bool>,
    cancelled: &impl Fn() -> bool,
) -> Result<()> {
    // Do not GROUP BY file_path: a legacy column can use NOCASE collation,
    // while the actual Windows directory may distinguish differently-cased
    // names. Every row must be checked by its file identity.
    let mut stmt = tx.prepare("SELECT CASE WHEN file_path IS NULL OR file_path='' THEN '' WHEN typeof(file_path)='text' AND length(CAST(file_path AS BLOB))<=32768 THEN file_path ELSE NULL END FROM audio_data_table WHERE audio_data_id IS NOT ?1").map_err(db_error)?;
    let paths = stmt.query_map([id], |row| row.get::<_, Option<String>>(0)).map_err(db_error)?;
    for path in paths {
        check_cancelled(cancelled)?;
        let path = path.map_err(db_error)?.ok_or_else(|| fail("INVALID_AUDIO_PATH", "其他录音存在无效路径，无法确认是否共享文件；未删除"))?;
        if path.trim().is_empty() { continue; }
        let path = normalize_path(&path)?;
        if same_file(&path)? {
            return Err(fail("AUDIO_IN_USE", format!("其他录音也引用该文件：{}；未删除", path.display())));
        }
    }
    Ok(())
}

#[cfg(windows)]
mod platform {
    use super::{check_cancelled, fail, stage_prefix, DeleteError, Result};
    use crate::record_identity::{stamp_locked_parent, FileLocation};
    use rusqlite::Connection;
    use std::fs::{self, File, OpenOptions};
    use std::io;
    use std::os::windows::{ffi::{OsStrExt, OsStringExt}, fs::{MetadataExt, OpenOptionsExt}, io::AsRawHandle};
    use std::path::{Component, Path, PathBuf, Prefix};
    use windows_sys::Win32::Foundation::{GENERIC_READ, RtlNtStatusToDosError, STATUS_PENDING};
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
    use windows_sys::Wdk::Storage::FileSystem::{FileRenameInformation, FILE_RENAME_INFORMATION, NtSetInformationFile};
    use windows_sys::Win32::Storage::FileSystem::{
        GetDriveTypeW, GetFileInformationByHandle, GetFinalPathNameByHandleW, SetFileInformationByHandle,
        BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FILE_TRAVERSE, FileDispositionInfo, VOLUME_NAME_GUID,
    };

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Identity { volume: u32, index: u64 }

    #[derive(PartialEq, Eq)]
    struct Stamp { len: u64, modified: std::time::SystemTime }

    fn stamp(file: &File) -> io::Result<Stamp> {
        let metadata = file.metadata()?;
        Ok(Stamp { len: metadata.len(), modified: metadata.modified()? })
    }

    fn identity(file: &File) -> io::Result<Identity> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
        if ok == 0 { return Err(io::Error::last_os_error()); }
        Ok(Identity { volume: info.dwVolumeSerialNumber, index: ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64 })
    }

    fn final_path(file: &File) -> io::Result<PathBuf> {
        let mut buffer = vec![0u16; 32768];
        let length = unsafe { GetFinalPathNameByHandleW(file.as_raw_handle(), buffer.as_mut_ptr(), buffer.len() as u32, VOLUME_NAME_GUID) } as usize;
        if length == 0 { return Err(io::Error::last_os_error()); }
        if length >= buffer.len() { return Err(io::Error::other("句柄路径过长")); }
        Ok(PathBuf::from(std::ffi::OsString::from_wide(&buffer[..length])))
    }

    fn audio_error(path: &Path, e: impl std::fmt::Display) -> DeleteError {
        fail("AUDIO_FILE_ERROR", format!("无法安全处理录音 {}：{e}", path.display()))
    }

    /// Lock every ancestor against rename/replacement before opening a child.
    /// Reject junctions as well as ordinary symlinks, including the final file.
    fn open_ancestors(path: &Path) -> Result<Vec<File>> {
        let parent = path.parent().ok_or_else(|| fail("INVALID_AUDIO_PATH", "录音没有父目录"))?;
        let volume_guid_path = crate::anchored_wav::is_canonical_volume_path(path);
        let mut current = PathBuf::new();
        let mut directories = Vec::new();
        let mut previous_actual: Option<PathBuf> = None;
        for part in parent.components() {
            match part {
                Component::Prefix(prefix) => match prefix.kind() {
                    Prefix::Disk(_) | Prefix::VerbatimDisk(_) => current.push(part.as_os_str()),
                    Prefix::Verbatim(_) if volume_guid_path => current.push(part.as_os_str()),
                    _ => return Err(fail("UNSUPPORTED_AUDIO_PATH", "网络或设备路径不支持安全删除录音")),
                },
                Component::RootDir | Component::Normal(_) => {
                    if let Component::Normal(name) = part {
                        let name = name.to_string_lossy();
                        if name.contains(':') || name.ends_with([' ', '.']) {
                            return Err(fail("INVALID_AUDIO_PATH", "录音目录包含无法安全解析的名称"));
                        }
                    }
                    current.push(part.as_os_str());
                    if matches!(part, Component::RootDir) {
                        let wide: Vec<u16> = current.as_os_str().encode_wide().chain(Some(0)).collect();
                        // DRIVE_REMOVABLE (2) and DRIVE_FIXED (3): no UNC or mapped network drive.
                        if !matches!(unsafe { GetDriveTypeW(wide.as_ptr()) }, 2 | 3) {
                            return Err(fail("UNSUPPORTED_AUDIO_PATH", "该磁盘不支持确认安全的本地文件删除"));
                        }
                    }
                    let directory = OpenOptions::new().read(true)
                        .access_mode(FILE_READ_ATTRIBUTES | FILE_TRAVERSE)
                        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                        .open(&current).map_err(|e| audio_error(&current, e))?;
                    let metadata = directory.metadata().map_err(|e| audio_error(&current, e))?;
                    if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                        return Err(fail("INVALID_AUDIO_PATH", format!("录音路径包含重解析点或非目录：{}", current.display())));
                    }
                    let actual = final_path(&directory).map_err(|e| audio_error(&current, format!("无法确认目录实际位置：{e}")))?;
                    if volume_guid_path && matches!(part, Component::RootDir) {
                        let root_matches = current.to_str().zip(actual.to_str()).is_some_and(|(requested, observed)|
                            requested.trim_end_matches('\\').eq_ignore_ascii_case(observed.trim_end_matches('\\')));
                        if !root_matches {
                            return Err(fail("AUDIO_CHANGED", "录音卷根与已锁定句柄不一致；未删除"));
                        }
                    }
                    if previous_actual.as_deref().is_some_and(|previous| actual.parent() != Some(previous)) {
                        return Err(fail("AUDIO_CHANGED", "录音目录或磁盘映射在检查期间发生变化；未删除"));
                    }
                    previous_actual = Some(actual);
                    directories.push(directory);
                }
                _ => return Err(fail("INVALID_AUDIO_PATH", "录音目录路径无法安全解析")),
            }
        }
        if directories.is_empty() { return Err(fail("INVALID_AUDIO_PATH", "录音没有可检查的父目录")); }
        Ok(directories)
    }

    fn checked_leaf(path: &Path) -> Result<&std::ffi::OsStr> {
        let leaf = path.file_name().ok_or_else(|| fail("INVALID_AUDIO_PATH", "录音路径没有文件名"))?;
        let text = leaf.to_string_lossy();
        if text.contains(':') || text.ends_with([' ', '.']) {
            return Err(fail("INVALID_AUDIO_PATH", "录音路径包含无法安全删除的文件名或备用数据流"));
        }
        Ok(leaf)
    }

    /// Retain the original local directories while proving a particular leaf
    /// at the resolved volume path. A missing ancestor is an error.
    pub struct PreparedPath {
        original: PathBuf,
        ancestors: Vec<File>,
        parent: FileLocation,
        resolved_leaf: PathBuf,
    }

    impl PreparedPath {
        pub fn new(path: &Path) -> Result<Self> {
            let leaf = checked_leaf(path)?;
            let ancestors = open_ancestors(path)?;
            let parent = stamp_locked_parent(ancestors.last().unwrap())?;
            let resolved_leaf = parent.final_path.join(leaf);
            Ok(Self { original: path.to_owned(), ancestors, parent, resolved_leaf })
        }

        pub fn parent_location(&self) -> &FileLocation {
            &self.parent
        }

        pub fn open_read(&self) -> Result<Option<File>> {
            match OpenOptions::new().read(true)
                .share_mode(FILE_SHARE_READ)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&self.resolved_leaf)
            {
                Ok(file) => Ok(Some(file)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(audio_error(&self.original, error)),
            }
        }

        pub fn check_candidates(&self, id: &str, cancelled: &impl Fn() -> bool) -> Result<()> {
            check_candidates(&self.parent.final_path, id, None, cancelled)
        }

        pub fn check_missing(&self, id: &str, cancelled: &impl Fn() -> bool) -> Result<()> {
            self.check_candidates(id, cancelled)?;
            if stamp_locked_parent(self.ancestors.last().unwrap())? != self.parent {
                return Err(fail("STALE_AUDIO", "录音所在目录已变化"));
            }
            // Resolve the logical route again so changing a drive mapping
            // cannot assert absence in a different directory.
            let current = open_ancestors(&self.original)?;
            if stamp_locked_parent(current.last().unwrap())? != self.parent {
                return Err(fail("STALE_AUDIO", "录音所在目录或磁盘映射已变化"));
            }
            match fs::symlink_metadata(&self.resolved_leaf) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Ok(_) => Err(fail("STALE_AUDIO", "缺失的录音文件已重新出现，请刷新后重新确认")),
                Err(error) => Err(audio_error(&self.original, error)),
            }
        }
    }

    fn check_candidates(
        parent: &Path,
        id: &str,
        staged: Option<&Path>,
        cancelled: &impl Fn() -> bool,
    ) -> Result<()> {
        let prefix = stage_prefix(id);
        let mut matched = false;
        for entry in fs::read_dir(parent).map_err(|error| audio_error(parent, error))? {
            check_cancelled(cancelled)?;
            let entry = entry.map_err(|error| audio_error(parent, error))?;
            let name = entry.file_name();
            let key = name.to_string_lossy().to_ascii_lowercase();
            if !key.starts_with(&prefix) || !key.ends_with(".wav") {
                continue;
            }
            if !matched && staged.and_then(Path::file_name) == Some(name.as_os_str()) {
                matched = true;
            } else {
                return Err(fail("RECOVERY_REQUIRED", "该录音已有未处理的删除暂存文件，请先检查恢复工具"));
            }
        }
        if staged.is_some() && !matched {
            return Err(fail("RECOVERY_REQUIRED", "暂存录音候选发生变化，请先检查恢复工具"));
        }
        Ok(())
    }

    pub struct Recording {
        file: Option<File>,
        identity: Identity,
        stamp: Stamp,
        parent: PathBuf,
        // Holding every directory open prevents path components being renamed.
        ancestors: Vec<File>,
    }

    impl Recording {
        pub fn current_location(&self) -> Option<PathBuf> {
            final_path(self.file.as_ref()?).ok()
        }

        pub fn open(path: &Path) -> Result<Self> {
            Self::open_inner(path, || Ok(()))
        }

        pub fn file_mut(&mut self) -> &mut File {
            // The native rename is the only operation that can give this
            // handle away, and no verification runs after an uncertain rename.
            self.file.as_mut().expect("unrenamed recording retains its handle")
        }

        pub fn parent_location(&self) -> Result<FileLocation> {
            stamp_locked_parent(self.ancestors.last().unwrap())
        }

        pub fn validate_wav(&mut self, expected_sample_rate: u32) -> Result<()> {
            let file = self.file.as_mut().ok_or_else(|| fail("AUDIO_FILE_ERROR", "录音句柄不可用"))?;
            crate::wav_validation::validate_wav(file, expected_sample_rate)
                .map(|_| ())
                .map_err(|error| fail("INVALID_AUDIO_FORMAT", format!("无法确认录音 WAV 格式：{error}；未删除")))
        }

        #[cfg(test)]
        pub(super) fn open_with_race(path: &Path, hook: impl FnOnce() -> io::Result<()>) -> Result<Self> {
            Self::open_inner(path, hook)
        }

        fn open_inner(path: &Path, hook: impl FnOnce() -> io::Result<()>) -> Result<Self> {
            checked_leaf(path)?;
            let ancestors = open_ancestors(path)?;
            // Hold a preliminary no-write handle while acquiring the DELETE
            // handle. If the name was swapped in between, the identities
            // differ and neither file is touched.
            let inspection = OpenOptions::new().read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path).map_err(|e| audio_error(path, e))?;
            let initial = inspection.metadata().map_err(|e| audio_error(path, e))?;
            if !initial.is_file() || initial.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(fail("INVALID_AUDIO_PATH", format!("录音不是普通文件或是重解析点：{}", path.display())));
            }
            let initial_identity = identity(&inspection).map_err(|e| audio_error(path, e))?;
            let initial_stamp = stamp(&inspection).map_err(|e| audio_error(path, e))?;
            hook().map_err(|e| audio_error(path, e))?;
            let file = OpenOptions::new().read(true).access_mode(GENERIC_READ | DELETE)
                .share_mode(FILE_SHARE_READ).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path).map_err(|e| audio_error(path, e))?;
            let metadata = file.metadata().map_err(|e| audio_error(path, e))?;
            if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(fail("INVALID_AUDIO_PATH", format!("录音不是普通文件或是重解析点：{}", path.display())));
            }
            if metadata.len() == 0 {
                return Err(fail("INVALID_AUDIO_PATH", "录音文件为空，无法确认是否可恢复；未删除"));
            }
            let identity = identity(&file).map_err(|e| audio_error(path, e))?;
            let current_stamp = stamp(&file).map_err(|e| audio_error(path, e))?;
            if identity != initial_identity || current_stamp != initial_stamp {
                return Err(fail("AUDIO_CHANGED", "录音文件在打开期间发生变化；未删除"));
            }
            let actual_file = final_path(&file).map_err(|e| audio_error(path, format!("无法确认录音实际位置：{e}")))?;
            let actual_parent = final_path(ancestors.last().unwrap()).map_err(|e| audio_error(path, format!("无法确认父目录实际位置：{e}")))?;
            if actual_file.parent() != Some(actual_parent.as_path()) {
                return Err(fail("AUDIO_CHANGED", "录音与已锁定的父目录不一致；未删除"));
            }
            Ok(Self { file: Some(file), identity, stamp: current_stamp, parent: path.parent().unwrap().to_owned(), ancestors })
        }

        /// Other rows may contain aliases or hard links. Open them read-only to
        /// compare identities; no operation is performed on these paths.
        pub fn same_file(&self, path: &Path) -> Result<bool> {
            let file = match OpenOptions::new().read(true).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).open(path) {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(audio_error(path, format!("无法排除其他记录对文件的引用：{e}"))),
            };
            let metadata = file.metadata().map_err(|e| audio_error(path, e))?;
            if !metadata.is_file() { return Err(audio_error(path, "其他记录引用的路径不是普通文件")); }
            Ok(identity(&file).map_err(|e| audio_error(path, e))? == self.identity)
        }

        pub fn reject_database_files(&self, conn: &Connection) -> Result<()> {
            if let Some(path) = conn.path() {
                for suffix in ["", "-wal", "-shm", "-journal"] {
                    let path = PathBuf::from(format!("{path}{suffix}"));
                    if self.same_file(&path)? {
                        return Err(fail("AUDIO_IN_USE", "录音路径指向数据库或其辅助文件；未删除"));
                    }
                }
            }
            Ok(())
        }

        pub fn reject_existing_candidates_cancellable(&self, id: &str, cancelled: &impl Fn() -> bool) -> Result<()> {
            let parent = final_path(self.ancestors.last().unwrap()).map_err(|error| audio_error(&self.parent, error))?;
            check_candidates(&parent, id, None, cancelled)
        }
        pub fn reject_extra_candidates(&self, id: &str, staged: &Path) -> Result<()> {
            let parent = final_path(self.ancestors.last().unwrap()).map_err(|error| audio_error(&self.parent, error))?;
            check_candidates(&parent, id, Some(staged), &|| false)
        }

        /// The native FileRenameInformation operation uses the locked source
        /// and parent directory handles; no drive mapping is re-resolved. FALSE
        /// means an existing target is never replaced, also on rollback.
        pub fn rename_to(&mut self, target: &Path) -> io::Result<()> {
            self.rename_inner(target, |handle, io_status, info, bytes| unsafe {
                NtSetInformationFile(handle, io_status, info, bytes, FileRenameInformation)
            })
        }

        #[cfg(test)]
        pub(super) fn rename_with_status(&mut self, target: &Path, status: i32) -> io::Result<()> {
            self.rename_inner(target, |_, _, _, _| status)
        }

        #[cfg(test)]
        pub(super) fn rename_with_completion(&mut self, target: &Path, completion: i32) -> io::Result<()> {
            self.rename_inner(target, |_, io_status, _, _| {
                unsafe { (*io_status).Anonymous.Status = completion; }
                0
            })
        }

        fn rename_inner(&mut self, target: &Path, issue: impl FnOnce(*mut std::ffi::c_void, *mut IO_STATUS_BLOCK, *const std::ffi::c_void, u32) -> i32) -> io::Result<()> {
            if target.parent() != Some(self.parent.as_path()) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "暂存必须位于同一目录"));
            }
            let name: Vec<u16> = target.file_name().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "缺少目标文件名"))?.encode_wide().collect();
            let name_bytes = name.len().checked_mul(2).and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "文件名过长"))?;
            let bytes = std::mem::size_of::<FILE_RENAME_INFORMATION>().checked_add(name_bytes as usize)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "文件名过长"))?;
            let native_bytes = u32::try_from(bytes).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "文件名过长"))?;
            let mut storage = vec![0u64; bytes.div_ceil(std::mem::size_of::<u64>())];
            let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
            let mut io_status = Box::new(IO_STATUS_BLOCK::default());
            // The u64 backing buffer provides the C struct's alignment and
            // enough trailing storage for its variable-length UTF-16 name.
            unsafe {
                (*info).Anonymous.ReplaceIfExists = false;
                (*info).RootDirectory = self.ancestors.last().unwrap().as_raw_handle();
                (*info).FileNameLength = name_bytes;
                std::ptr::copy_nonoverlapping(name.as_ptr(), std::ptr::addr_of_mut!((*info).FileName).cast::<u16>(), name.len());
                let status = issue(self.file.as_ref().unwrap().as_raw_handle(), &mut *io_status, info.cast(), native_bytes);
                // A pending syscall may still be writing IO_STATUS_BLOCK. Do
                // not inspect it before completion; keep it alive instead.
                let completion = if status == 0 { io_status.Anonymous.Status } else { status };
                if status == STATUS_PENDING || completion == STATUS_PENDING {
                    // An unexpectedly asynchronous operation may still write
                    // to both buffers. Keep them and the pinned handles alive
                    // until process exit; report an indeterminate operation.
                    std::mem::forget(storage);
                    std::mem::forget(io_status);
                    if let Some(file) = self.file.take() { std::mem::forget(file); }
                    std::mem::forget(std::mem::take(&mut self.ancestors));
                    return Err(io::Error::other("录音重命名仍在异步完成；请关闭程序后检查原路径和暂存路径"));
                }
                if status != 0 || completion != 0 {
                    let failure = if status != 0 { status } else { completion };
                    return Err(io::Error::from_raw_os_error(RtlNtStatusToDosError(failure) as i32));
                }
            }
            Ok(())
        }

        fn verify_at(&self, expected: &Path, absent: &Path) -> io::Result<()> {
            match fs::symlink_metadata(absent) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {},
                Ok(_) => return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("路径已被其他文件占用：{}", absent.display()))),
                Err(e) => return Err(e),
            }
            let meta = fs::symlink_metadata(expected)?;
            if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(io::Error::other("目标不是普通文件"));
            }
            let file = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(expected)?;
            if identity(&file)? != self.identity || identity(self.file.as_ref().unwrap())? != self.identity
                || stamp(&file)? != self.stamp || stamp(self.file.as_ref().unwrap())? != self.stamp {
                return Err(io::Error::other("录音文件身份或内容状态发生变化"));
            }
            Ok(())
        }
        pub fn verify_staged(&self, original: &Path, staged: &Path) -> io::Result<()> { self.verify_at(staged, original) }
        pub fn verify_restored(&self, original: &Path, staged: &Path) -> io::Result<()> { self.verify_at(original, staged) }

        pub fn remove_staged(mut self, staged: &Path) -> Result<()> {
            let actual = self.current_location();
            let actual_text = actual.as_ref().map(|path| path.display().to_string()).unwrap_or_else(|| "无法确认".into());
            let info = FILE_DISPOSITION_INFO { DeleteFile: true };
            let ok = unsafe { SetFileInformationByHandle(self.file.as_ref().unwrap().as_raw_handle(), FileDispositionInfo,
                (&info as *const FILE_DISPOSITION_INFO).cast(), std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32) };
            if ok == 0 {
                return Err(fail("CLEANUP_REQUIRED", format!("记录已删除，但暂存录音清理结果未确认，请检查 {}（实际路径 {actual_text}）：{}", staged.display(), io::Error::last_os_error())));
            }
            drop(self.file.take());
            match fs::symlink_metadata(staged) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Ok(_) => Err(fail("CLEANUP_REQUIRED", format!("记录已删除，但暂存路径仍存在，请检查 {}（原句柄路径 {actual_text}）", staged.display()))),
                Err(e) => Err(fail("CLEANUP_REQUIRED", format!("记录已删除，但无法确认暂存路径 {}（原句柄路径 {actual_text}）：{e}", staged.display()))),
            }
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::fs::{self, OpenOptions};
    use std::os::windows::fs::OpenOptionsExt;

    const AUDIO: &[u8] = b"RIFF\x28\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0data\x04\0\0\0\x01\0\x02\0";

    #[test]
    fn case_insensitive_sql_collation_does_not_hide_a_distinct_file_reference() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("a.wav");
        let second = directory.path().join("A.wav");
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE audio_data_table(audio_data_id TEXT, file_path TEXT COLLATE NOCASE)").unwrap();
        db.execute("INSERT INTO audio_data_table VALUES ('target',?1),('first',?2),('second',?1)",
            rusqlite::params![second.to_str().unwrap(),first.to_str().unwrap()]).unwrap();
        let tx = db.transaction().unwrap();
        // Simulate a case-sensitive directory: only the second spelling is the
        // target's file, despite the database's NOCASE collation.
        let error = reject_other_record_references(&tx,"target",|path| Ok(path.file_name() == Some(std::ffi::OsStr::new("A.wav")))).unwrap_err();
        assert_eq!(error.0,"AUDIO_IN_USE");
    }

    #[test]
    fn ambiguous_case_insensitive_ids_are_never_deleted_even_with_ignore_trigger() {
        let directory = tempfile::tempdir().unwrap();
        let audio = directory.path().join("shared.wav");
        fs::write(&audio, AUDIO).unwrap();
        let mut db = Connection::open(directory.path().join("legacy.db")).unwrap();
        db.execute_batch("CREATE TABLE audio_data_table(audio_data_id TEXT COLLATE NOCASE, file_path TEXT, sample_rate INTEGER); CREATE TRIGGER preserve_second BEFORE DELETE ON audio_data_table WHEN OLD.audio_data_id COLLATE BINARY='a' BEGIN SELECT RAISE(IGNORE); END;").unwrap();
        db.execute("INSERT INTO audio_data_table VALUES ('A',?1,16000),('a',?1,16000)", [audio.to_str().unwrap()]).unwrap();
        assert_eq!(delete_record(&mut db, "A").unwrap_err().0, "AMBIGUOUS_RECORD");
        assert_eq!(db.query_row("SELECT count(*) FROM audio_data_table", [], |row| row.get::<_, i64>(0)).unwrap(), 2);
        assert_eq!(fs::read(&audio).unwrap(), AUDIO);
    }

    #[test]
    fn delete_trigger_cannot_retarget_another_record_to_the_staged_audio() {
        let directory = tempfile::tempdir().unwrap();
        let (mut db, audio) = fixture(directory.path());
        let other = directory.path().join("other.wav");
        fs::write(&other, AUDIO).unwrap();
        db.execute("INSERT INTO audio_data_table VALUES ('other',?1,16000)", [other.to_str().unwrap()]).unwrap();
        db.execute_batch("CREATE TRIGGER retarget_other BEFORE DELETE ON audio_data_table WHEN OLD.audio_data_id='录音-1' BEGIN UPDATE audio_data_table SET file_path=OLD.file_path WHERE audio_data_id='other'; END;").unwrap();
        let result = delete_record(&mut db, "录音-1").unwrap_err();
        assert_eq!(result.0, "DELETE_FAILED");
        assert!(result.1.contains("其他数据库变更"));
        assert!(exists(&db));
        let saved: String = db.query_row("SELECT file_path FROM audio_data_table WHERE audio_data_id='other'", [], |row| row.get(0)).unwrap();
        assert_eq!(saved, other.to_str().unwrap());
        assert_eq!(fs::read(&audio).unwrap(), AUDIO);
        assert_eq!(fs::read(&other).unwrap(), AUDIO);
        assert!(candidates(directory.path()).is_empty());
    }

    #[test]
    fn delete_trigger_cannot_reinsert_the_selected_id() {
        let directory = tempfile::tempdir().unwrap();
        let (mut db, audio) = fixture(directory.path());
        db.execute_batch("CREATE TRIGGER reinsert_record AFTER DELETE ON audio_data_table BEGIN INSERT INTO audio_data_table VALUES(OLD.audio_data_id,OLD.file_path,OLD.sample_rate); END;").unwrap();
        let result = delete_record(&mut db, "录音-1").unwrap_err();
        assert_eq!(result.0, "DELETE_FAILED");
        assert!(exists(&db));
        assert_eq!(db.query_row("SELECT count(*) FROM audio_data_table", [], |row| row.get::<_, i64>(0)).unwrap(), 1);
        assert_eq!(fs::read(audio).unwrap(), AUDIO);
        assert!(candidates(directory.path()).is_empty());
    }

    fn fixture(dir: &Path) -> (Connection, PathBuf) {
        let db = Connection::open(dir.join("legacy.db")).unwrap();
        db.execute_batch("PRAGMA foreign_keys=ON; CREATE TABLE audio_data_table(audio_data_id TEXT PRIMARY KEY, file_path TEXT NOT NULL, sample_rate INTEGER NOT NULL);").unwrap();
        let audio = dir.join("录音.wav");
        fs::write(&audio, AUDIO).unwrap();
        db.execute("INSERT INTO audio_data_table VALUES ('录音-1',?1,16000)", [audio.to_str().unwrap()]).unwrap();
        (db, audio)
    }

    fn verified_fixture(dir: &Path) -> (Connection, RecordSnapshot, PathBuf) {
        let (mut db, audio) = fixture(dir);
        db.execute_batch(
            "ALTER TABLE audio_data_table ADD COLUMN record_date TEXT;
             ALTER TABLE audio_data_table ADD COLUMN product_model TEXT;
             ALTER TABLE audio_data_table ADD COLUMN barcode TEXT;
             ALTER TABLE audio_data_table ADD COLUMN labels TEXT;
             ALTER TABLE audio_data_table ADD COLUMN label_source TEXT;
             ALTER TABLE audio_data_table ADD COLUMN analyse_config TEXT;",
        ).unwrap();
        crate::record_identity::install(&mut db).unwrap();
        let snapshot = RecordSnapshot {
            audio_data_id: "录音-1".into(),
            file_path: audio.to_str().unwrap().into(),
            sample_rate: 16000,
            record_date: None,
            product_model: None,
            barcode: None,
            labels: None,
            label_source: None,
            analyse_config: None,
        };
        (db, snapshot, audio)
    }

    #[test]
    fn verified_batch_uses_one_generation_and_only_its_own_deletion_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, first, first_path) = verified_fixture(dir.path());
        let second_path = dir.path().join("other.wav");
        fs::write(&second_path, AUDIO).unwrap();
        let second = RecordSnapshot {
            audio_data_id: "audio_0123456789abcdef0123456789abcdef".into(),
            file_path: second_path.to_str().unwrap().into(),
            ..first.clone()
        };
        db.execute(
            "INSERT INTO audio_data_table(audio_data_id,file_path,sample_rate) VALUES(?1,?2,16000)",
            [&second.audio_data_id, &second.file_path],
        ).unwrap();
        let invalid = RecordSnapshot { sample_rate: 48000, ..first.clone() };
        let mut prepared = prepare_delete_identities(&mut db, &[first, invalid, second], || false)
            .unwrap().into_iter();
        let first = prepared.next().unwrap().unwrap();
        assert_eq!(prepared.next().unwrap().unwrap_err().0, "STALE_RECORD");
        let second = prepared.next().unwrap().unwrap();
        assert!(first.has_audio_file() && second.has_audio_file());

        delete_verified(&mut db, &first, 0, || false).unwrap();
        assert!(!first_path.exists());
        assert_eq!(delete_verified(&mut db, &second, 0, || false).unwrap_err().0, "STALE_RECORD");
        assert_eq!(fs::read(&second_path).unwrap(), AUDIO);
        delete_verified(&mut db, &second, 1, || false).unwrap();
        assert!(!second_path.exists());
        assert_eq!(db.query_row("SELECT count(*) FROM audio_data_table", [], |row| row.get::<_, i64>(0)).unwrap(), 0);
    }

    #[test]
    fn verified_delete_detects_equal_length_content_changes_and_identical_row_reinsert() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, snapshot, audio) = verified_fixture(dir.path());
        let prepared = prepare_delete_identities(&mut db, std::slice::from_ref(&snapshot), || false)
            .unwrap().pop().unwrap().unwrap();
        let before = record_identity::stamp_locked_audio(&fs::File::open(&audio).unwrap()).unwrap();
        let mtime = fs::metadata(&audio).unwrap().modified().unwrap();
        let mut different = AUDIO.to_vec();
        *different.last_mut().unwrap() ^= 1;
        fs::write(&audio, &different).unwrap();
        OpenOptions::new().write(true).open(&audio).unwrap()
            .set_times(fs::FileTimes::new().set_modified(mtime)).unwrap();
        assert_eq!(before, record_identity::stamp_locked_audio(&fs::File::open(&audio).unwrap()).unwrap());
        assert_eq!(delete_verified(&mut db, &prepared, 0, || false).unwrap_err().0, "STALE_AUDIO");
        assert_eq!(fs::read(&audio).unwrap(), different);
        assert!(exists(&db));

        let writer = Connection::open(db.path().unwrap()).unwrap();
        writer.execute("DELETE FROM audio_data_table WHERE audio_data_id=?1", [&snapshot.audio_data_id]).unwrap();
        writer.execute(
            "INSERT INTO audio_data_table(audio_data_id,file_path,sample_rate) VALUES(?1,?2,16000)",
            [&snapshot.audio_data_id, &snapshot.file_path],
        ).unwrap();
        assert_eq!(delete_verified(&mut db, &prepared, 0, || false).unwrap_err().0, "STALE_RECORD");
        assert!(exists(&db));
        assert!(candidates(dir.path()).is_empty());
    }

    #[test]
    fn verified_missing_audio_checks_reappearance_and_staged_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, snapshot, audio) = verified_fixture(dir.path());
        fs::remove_file(&audio).unwrap();
        let prepared = prepare_delete_identities(&mut db, std::slice::from_ref(&snapshot), || false)
            .unwrap().pop().unwrap().unwrap();
        assert!(!prepared.has_audio_file());

        let staged = stage_path(&audio, &snapshot.audio_data_id).unwrap();
        fs::write(&staged, AUDIO).unwrap();
        assert_eq!(delete_verified(&mut db, &prepared, 0, || false).unwrap_err().0, "RECOVERY_REQUIRED");
        assert_eq!(fs::read(&staged).unwrap(), AUDIO);
        fs::remove_file(staged).unwrap();
        fs::write(&audio, AUDIO).unwrap();
        assert_eq!(delete_verified(&mut db, &prepared, 0, || false).unwrap_err().0, "STALE_AUDIO");
        assert!(exists(&db));
        assert_eq!(fs::read(&audio).unwrap(), AUDIO);

        fs::remove_file(&audio).unwrap();
        delete_verified(&mut db, &prepared, 0, || false).unwrap();
        assert!(!exists(&db));
        assert!(candidates(dir.path()).is_empty());
    }

    #[test]
    fn verified_empty_path_deletes_only_the_row_and_missing_parent_remains_ineligible() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db,mut snapshot,audio) = verified_fixture(dir.path());
        snapshot.file_path = dir.path().join("unavailable").join("audio.wav").to_str().unwrap().into();
        db.execute("UPDATE audio_data_table SET file_path=?1", [&snapshot.file_path]).unwrap();
        let unavailable = prepare_delete_identities(&mut db, std::slice::from_ref(&snapshot), || false)
            .unwrap().pop().unwrap();
        assert!(unavailable.is_err());
        assert!(exists(&db));

        snapshot.file_path.clear();
        db.execute("UPDATE audio_data_table SET file_path=''", []).unwrap();
        let prepared = prepare_delete_identities(&mut db, &[snapshot], || false)
            .unwrap().pop().unwrap().unwrap();
        assert!(!prepared.has_audio_file());
        delete_verified(&mut db, &prepared, 0, || false).unwrap();
        assert!(!exists(&db));
        assert_eq!(fs::read(&audio).unwrap(), AUDIO);
    }

    #[test]
    fn verified_cancel_during_proof_preserves_row_and_original_name() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db,snapshot,audio) = verified_fixture(dir.path());
        let prepared = prepare_delete_identities(&mut db, &[snapshot], || false)
            .unwrap().pop().unwrap().unwrap();
        let calls = Cell::new(0);
        let cancelled = || {
            calls.set(calls.get() + 1);
            calls.get() >= 3
        };
        assert_eq!(delete_verified(&mut db, &prepared, 0, cancelled).unwrap_err().0, "CANCELLED");
        assert!(exists(&db));
        assert_eq!(fs::read(&audio).unwrap(), AUDIO);
        assert!(candidates(dir.path()).is_empty());
    }

    #[test]
    fn non_wav_or_wrong_rate_is_never_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, audio) = fixture(dir.path());
        fs::write(&audio,b"unrelated nonempty document").unwrap();
        assert_eq!(delete_record(&mut db,"录音-1").unwrap_err().0,"INVALID_AUDIO_FORMAT");
        assert_eq!(fs::read(&audio).unwrap(),b"unrelated nonempty document");
        assert!(exists(&db));
        fs::write(&audio,AUDIO).unwrap();
        db.execute("UPDATE audio_data_table SET sample_rate=48000 WHERE audio_data_id='录音-1'",[]).unwrap();
        assert_eq!(delete_record(&mut db,"录音-1").unwrap_err().0,"INVALID_AUDIO_FORMAT");
        assert_eq!(fs::read(&audio).unwrap(),AUDIO);
        assert!(exists(&db));
    }
    fn exists(db: &Connection) -> bool {
        db.query_row("SELECT EXISTS(SELECT 1 FROM audio_data_table WHERE audio_data_id='录音-1')", [], |row| row.get(0)).unwrap()
    }
    fn candidates(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().path()).filter(|path| path.file_name().unwrap().to_string_lossy().starts_with(&stage_prefix("录音-1"))).collect()
    }

    #[test]
    fn list_snapshot_changes_and_reused_ids_are_rejected_before_touching_audio() {
        for sql in [
            "UPDATE audio_data_table SET audio_data_id='reused'",
            "UPDATE audio_data_table SET file_path='another.wav'",
            "UPDATE audio_data_table SET sample_rate=48000",
            "UPDATE audio_data_table SET record_date='other time'",
            "UPDATE audio_data_table SET product_model='other model'",
            "UPDATE audio_data_table SET barcode='other sn'",
            "UPDATE audio_data_table SET labels='NG'",
            "UPDATE audio_data_table SET label_source='manual'",
            "UPDATE audio_data_table SET analyse_config='other config'",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (mut db, audio) = fixture(dir.path());
            db.execute_batch("ALTER TABLE audio_data_table ADD COLUMN record_date TEXT; ALTER TABLE audio_data_table ADD COLUMN product_model TEXT; ALTER TABLE audio_data_table ADD COLUMN barcode TEXT; ALTER TABLE audio_data_table ADD COLUMN labels TEXT; ALTER TABLE audio_data_table ADD COLUMN label_source TEXT; ALTER TABLE audio_data_table ADD COLUMN analyse_config TEXT; UPDATE audio_data_table SET record_date='original time',product_model='original model',barcode='original sn';").unwrap();
            let snapshot = RecordSnapshot { audio_data_id:"录音-1".into(), file_path:audio.to_str().unwrap().into(), sample_rate:16000, record_date:Some("original time".into()), product_model:Some("original model".into()), barcode:Some("original sn".into()), labels:None,label_source:None,analyse_config:None };
            db.execute(sql, []).unwrap();
            assert_eq!(delete_record_checked(&mut db, &snapshot).unwrap_err().0, "STALE_RECORD", "{sql}");
            assert_eq!(fs::read(audio).unwrap(), AUDIO);
            assert!(candidates(dir.path()).is_empty());
            assert_eq!(db.query_row("SELECT count(*) FROM audio_data_table", [], |row| row.get::<_,i64>(0)).unwrap(), 1);
        }
    }

    #[test]
    fn matching_list_snapshot_deletes_only_the_confirmed_record() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, audio) = fixture(dir.path());
        db.execute_batch("ALTER TABLE audio_data_table ADD COLUMN record_date TEXT; ALTER TABLE audio_data_table ADD COLUMN product_model TEXT; ALTER TABLE audio_data_table ADD COLUMN barcode TEXT; ALTER TABLE audio_data_table ADD COLUMN labels TEXT; ALTER TABLE audio_data_table ADD COLUMN label_source TEXT; ALTER TABLE audio_data_table ADD COLUMN analyse_config TEXT;").unwrap();
        let snapshot = RecordSnapshot { audio_data_id:"录音-1".into(), file_path:audio.to_str().unwrap().into(), sample_rate:16000, record_date:None, product_model:None, barcode:None,labels:None,label_source:None,analyse_config:None };
        assert_eq!(delete_record_checked(&mut db, &snapshot).unwrap().record_id, "录音-1");
        assert!(!audio.exists());
        assert!(!exists(&db));
    }

    #[test]
    fn checked_delete_accepts_local_volume_guid_and_still_blocks_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, audio) = fixture(dir.path());
        db.execute_batch("ALTER TABLE audio_data_table ADD COLUMN record_date TEXT; ALTER TABLE audio_data_table ADD COLUMN product_model TEXT; ALTER TABLE audio_data_table ADD COLUMN barcode TEXT; ALTER TABLE audio_data_table ADD COLUMN labels TEXT; ALTER TABLE audio_data_table ADD COLUMN label_source TEXT; ALTER TABLE audio_data_table ADD COLUMN analyse_config TEXT;").unwrap();
        let canonical_dir = fs::canonicalize(dir.path()).unwrap();
        let anchor = crate::anchored_wav::AnchoredDirectory::open(&canonical_dir).unwrap();
        let guid_audio = anchor.resolved_guid_directory().join(audio.file_name().unwrap());
        drop(anchor);
        assert!(crate::anchored_wav::is_canonical_volume_path(&guid_audio));
        assert_eq!(fs::read(&guid_audio).unwrap(), AUDIO);
        db.execute("UPDATE audio_data_table SET file_path=?1 WHERE audio_data_id='录音-1'", [guid_audio.to_str().unwrap()]).unwrap();
        let snapshot = RecordSnapshot { audio_data_id:"录音-1".into(), file_path:guid_audio.to_str().unwrap().into(),
            sample_rate:16000, record_date:None, product_model:None, barcode:None, labels:None, label_source:None, analyse_config:None };
        let mut stale = snapshot.clone();
        stale.product_model = Some("changed".into());
        assert_eq!(delete_record_checked(&mut db, &stale).unwrap_err().0, "STALE_RECORD");
        assert_eq!(fs::read(&audio).unwrap(), AUDIO);

        let alias = dir.path().join("hardlink.wav");
        fs::hard_link(&audio, &alias).unwrap();
        db.execute("INSERT INTO audio_data_table(audio_data_id,file_path,sample_rate) VALUES('other',?1,16000)", [alias.to_str().unwrap()]).unwrap();
        assert_eq!(delete_record_checked(&mut db, &snapshot).unwrap_err().0, "AUDIO_IN_USE");
        assert_eq!(fs::read(&audio).unwrap(), AUDIO);
        assert!(exists(&db));
        assert!(candidates(dir.path()).is_empty());

        db.execute("DELETE FROM audio_data_table WHERE audio_data_id='other'", []).unwrap();
        assert_eq!(delete_record_checked(&mut db, &snapshot).unwrap().record_id, "录音-1");
        assert!(!audio.exists());
        assert!(!exists(&db));
        assert_eq!(fs::read(alias).unwrap(), AUDIO);
        assert!(candidates(dir.path()).is_empty());
    }

    #[test]
    fn guid_support_never_admits_other_namespaces_or_ambiguous_paths() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, audio) = fixture(dir.path());
        for path in [
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\record.wav",
            r"\\?\Volume{00000000-0000-0000-0000-000000000000}\folder\\record.wav",
            r"\\?\Volume{00000000-0000-0000-0000-000000000000}\folder\..\record.wav",
            r"\\?\Volume{00000000-0000-0000-0000-000000000000}\record.wav:stream",
            r"\\?\Volume{00000000-0000-0000-0000-000000000000}\record.wav",
            r"\\server\share\record.wav",
        ] {
            db.execute("UPDATE audio_data_table SET file_path=?1 WHERE audio_data_id='录音-1'", [path]).unwrap();
            assert!(delete_record(&mut db, "录音-1").is_err(), "{path}");
            assert!(exists(&db));
            assert_eq!(fs::read(&audio).unwrap(), AUDIO);
            assert!(candidates(dir.path()).is_empty());
        }
    }

    #[test]
    fn deletes_one_row_and_only_the_selected_audio() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, audio) = fixture(dir.path());
        let other = dir.path().join("other.wav");
        fs::write(&other, AUDIO).unwrap();
        db.execute("INSERT INTO audio_data_table VALUES ('other',?1,16000)", [other.to_str().unwrap()]).unwrap();
        assert_eq!(delete_record(&mut db, "录音-1").unwrap(), DeleteSummary { record_id: "录音-1".into() });
        assert!(!exists(&db));
        assert!(!audio.exists());
        assert_eq!(fs::read(other).unwrap(), AUDIO);
        assert!(candidates(dir.path()).is_empty());
    }

    #[test]
    fn active_transaction_missing_path_and_missing_record_never_change_files() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, audio) = fixture(dir.path());
        db.execute_batch("BEGIN").unwrap();
        assert_eq!(delete_record(&mut db, "录音-1").unwrap_err().0, "EXISTING_TRANSACTION");
        db.execute_batch("ROLLBACK").unwrap();
        assert_eq!(delete_record(&mut db, "missing").unwrap_err().0, "NOT_FOUND");
        assert_eq!(fs::read(&audio).unwrap(), AUDIO);
        fs::remove_file(&audio).unwrap();
        assert!(delete_record(&mut db, "录音-1").is_err());
        assert!(exists(&db));
        assert!(candidates(dir.path()).is_empty());
    }

    #[test]
    fn unsafe_journal_modes_and_sync_setup_failure_preserve_the_recording() {
        for mode in ["OFF", "MEMORY"] {
            let dir = tempfile::tempdir().unwrap();
            let (mut db, audio) = fixture(dir.path());
            db.pragma_update(None, "journal_mode", mode).unwrap();
            assert_eq!(delete_record(&mut db, "录音-1").unwrap_err().0, "UNSAFE_DATABASE_CONFIGURATION");
            assert!(exists(&db));
            assert_eq!(fs::read(audio).unwrap(), AUDIO);
            assert!(candidates(dir.path()).is_empty());
        }

        unsafe extern "C" fn deny_sync(
            _: *mut std::ffi::c_void, action: i32, name: *const std::ffi::c_char,
            value: *const std::ffi::c_char, _: *const std::ffi::c_char, _: *const std::ffi::c_char,
        ) -> i32 {
            if action == rusqlite::ffi::SQLITE_PRAGMA && !name.is_null() && !value.is_null()
                && std::ffi::CStr::from_ptr(name).to_bytes().eq_ignore_ascii_case(b"synchronous") {
                rusqlite::ffi::SQLITE_DENY
            } else { rusqlite::ffi::SQLITE_OK }
        }
        let dir = tempfile::tempdir().unwrap();
        let (mut db, audio) = fixture(dir.path());
        unsafe { assert_eq!(rusqlite::ffi::sqlite3_set_authorizer(db.handle(), Some(deny_sync), std::ptr::null_mut()), rusqlite::ffi::SQLITE_OK); }
        assert_eq!(delete_record(&mut db, "录音-1").unwrap_err().0, "UNSAFE_DATABASE_CONFIGURATION");
        unsafe { rusqlite::ffi::sqlite3_set_authorizer(db.handle(), None, std::ptr::null_mut()); }
        assert!(exists(&db));
        assert_eq!(fs::read(audio).unwrap(), AUDIO);
        assert!(candidates(dir.path()).is_empty());
    }

    #[test]
    fn sync_upgrade_is_limited_to_the_dedicated_connection() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, _) = fixture(dir.path());
        let peer = Connection::open(dir.path().join("legacy.db")).unwrap();
        peer.pragma_update(None, "synchronous", "NORMAL").unwrap();
        delete_record(&mut db, "录音-1").unwrap();
        let own: i64 = db.query_row("PRAGMA synchronous", [], |row| row.get(0)).unwrap();
        let other: i64 = peer.query_row("PRAGMA synchronous", [], |row| row.get(0)).unwrap();
        assert_eq!((own, other), (3, 1));
    }

    #[test]
    fn ambiguous_relative_paths_do_not_use_the_sidecar_working_directory() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, audio) = fixture(dir.path());
        db.execute("UPDATE audio_data_table SET file_path='recordings/one.wav' WHERE audio_data_id='录音-1'", []).unwrap();
        assert_eq!(delete_record(&mut db, "录音-1").unwrap_err().0, "INVALID_AUDIO_PATH");
        assert!(exists(&db));
        assert_eq!(fs::read(audio).unwrap(), AUDIO);
    }

    #[test]
    fn whitespace_in_legacy_ids_cannot_select_a_different_record() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, audio) = fixture(dir.path());
        let spaced_audio = dir.path().join("spaced.wav");
        fs::write(&spaced_audio, AUDIO).unwrap();
        db.execute("INSERT INTO audio_data_table VALUES (' 录音-1 ',?1,16000)", [spaced_audio.to_str().unwrap()]).unwrap();
        assert_eq!(delete_record(&mut db, " 录音-1 ").unwrap_err().0, "INVALID_ARGUMENT");
        assert!(exists(&db));
        let count: i64 = db.query_row("SELECT count(*) FROM audio_data_table", [], |row| row.get(0)).unwrap();
        assert_eq!(count, 2);
        assert_eq!(fs::read(audio).unwrap(), AUDIO);
        assert_eq!(fs::read(spaced_audio).unwrap(), AUDIO);
        assert!(candidates(dir.path()).is_empty());
    }

    #[test]
    fn dot_segments_are_rejected_without_lexically_redirecting_the_target() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, audio) = fixture(dir.path());
        for path in [
            format!("{}\\nonexistent\\..\\录音.wav", dir.path().display()),
            format!("{}\\.\\录音.wav", dir.path().display()),
        ] {
            db.execute("UPDATE audio_data_table SET file_path=?1 WHERE audio_data_id='录音-1'", [&path]).unwrap();
            assert_eq!(delete_record(&mut db, "录音-1").unwrap_err().0, "INVALID_AUDIO_PATH");
            assert!(exists(&db));
            assert_eq!(fs::read(&audio).unwrap(), AUDIO);
            assert!(candidates(dir.path()).is_empty());
        }
    }

    #[test]
    fn sqlite_delete_failure_rolls_back_and_restores_without_staging_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, audio) = fixture(dir.path());
        db.execute_batch("CREATE TRIGGER deny_delete BEFORE DELETE ON audio_data_table BEGIN SELECT RAISE(ABORT,'injected'); END;").unwrap();
        let error = delete_record(&mut db, "录音-1").unwrap_err();
        assert_eq!(error.0, "DELETE_FAILED");
        assert!(exists(&db));
        assert_eq!(fs::read(audio).unwrap(), AUDIO);
        assert!(candidates(dir.path()).is_empty());
    }

    struct FailBeforeCommit;
    impl Faults for FailBeforeCommit {
        fn before_commit(&self, _: &Path, _: &Path) -> std::io::Result<()> { Err(std::io::Error::other("injected")) }
    }
    #[test]
    fn failure_before_commit_rolls_back_row_and_restores_source() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, audio) = fixture(dir.path());
        assert_eq!(delete_impl(&mut db, "录音-1", &FailBeforeCommit).unwrap_err().0, "DELETE_FAILED");
        assert!(exists(&db));
        assert_eq!(fs::read(audio).unwrap(), AUDIO);
        assert!(candidates(dir.path()).is_empty());
    }

    struct Conflict;
    impl Faults for Conflict {
        fn after_stage(&self, original: &Path, _: &Path) -> std::io::Result<()> {
            fs::write(original, b"new file")?;
            Err(std::io::Error::other("injected"))
        }
    }
    #[test]
    fn rollback_never_overwrites_a_new_file_and_keeps_recovery_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, audio) = fixture(dir.path());
        let error = delete_impl(&mut db, "录音-1", &Conflict).unwrap_err();
        assert_eq!(error.0, "RECOVERY_REQUIRED");
        assert!(exists(&db));
        assert_eq!(fs::read(audio).unwrap(), b"new file");
        let candidates = candidates(dir.path());
        assert_eq!(candidates.len(), 1);
        assert_eq!(fs::read(&candidates[0]).unwrap(), AUDIO);
        assert!(error.1.contains(&candidates[0].display().to_string()));
        assert!(error.1.contains("当前句柄路径 \\\\?\\Volume{"));
        assert!(error.1.contains(&candidates[0].file_name().unwrap().to_string_lossy().to_string()));
    }

    #[test]
    fn deferred_constraint_commit_failure_keeps_staged_audio() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, audio) = fixture(dir.path());
        db.execute_batch("CREATE TABLE dependent(id TEXT REFERENCES audio_data_table(audio_data_id) DEFERRABLE INITIALLY DEFERRED); INSERT INTO dependent VALUES('录音-1');").unwrap();
        let error = delete_record(&mut db, "录音-1").unwrap_err();
        assert_eq!(error.0, "COMMIT_UNCERTAIN");
        assert!(exists(&db));
        assert!(!audio.exists());
        let candidates = candidates(dir.path());
        assert_eq!(candidates.len(), 1);
        assert_eq!(fs::read(&candidates[0]).unwrap(), AUDIO);
        assert!(error.1.contains(&candidates[0].display().to_string()));
    }

    struct AfterCommit;
    impl Faults for AfterCommit {
        fn after_commit(&self, _: &Path, _: &Path) -> std::io::Result<()> { Err(std::io::Error::other("injected")) }
    }
    #[test]
    fn cleanup_failure_reports_committed_row_and_preserves_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, audio) = fixture(dir.path());
        let error = delete_impl(&mut db, "录音-1", &AfterCommit).unwrap_err();
        assert_eq!(error.0, "CLEANUP_REQUIRED");
        assert!(!exists(&db));
        assert!(!audio.exists());
        let candidates = candidates(dir.path());
        assert_eq!(candidates.len(), 1);
        assert_eq!(fs::read(&candidates[0]).unwrap(), AUDIO);
        assert!(error.1.contains(&candidates[0].display().to_string()));
    }

    #[test]
    fn existing_recovery_candidate_blocks_new_delete() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, audio) = fixture(dir.path());
        let staged = dir.path().join(format!("{}old.wav", stage_prefix("录音-1")));
        fs::write(&staged, AUDIO).unwrap();
        assert_eq!(delete_record(&mut db, "录音-1").unwrap_err().0, "RECOVERY_REQUIRED");
        assert!(exists(&db));
        assert_eq!(fs::read(audio).unwrap(), AUDIO);
        assert_eq!(fs::read(staged).unwrap(), AUDIO);
    }

    #[test]
    fn existing_writer_and_shared_record_reference_block_delete() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, audio) = fixture(dir.path());
        let writer = OpenOptions::new().write(true).share_mode(7).open(&audio).unwrap();
        assert!(delete_record(&mut db, "录音-1").is_err());
        drop(writer);
        let link = dir.path().join("hardlink.wav");
        fs::hard_link(&audio, &link).unwrap();
        db.execute("INSERT INTO audio_data_table VALUES ('other',?1,16000)", [link.to_str().unwrap()]).unwrap();
        assert_eq!(delete_record(&mut db, "录音-1").unwrap_err().0, "AUDIO_IN_USE");
        assert!(exists(&db));
        assert_eq!(fs::read(audio).unwrap(), AUDIO);
        assert_eq!(fs::read(link).unwrap(), AUDIO);
    }

    #[test]
    fn nullable_legacy_id_cannot_hide_a_shared_reference() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, audio) = fixture(dir.path());
        db.execute("INSERT INTO audio_data_table VALUES (NULL,?1,16000)", [audio.to_str().unwrap()]).unwrap();
        assert_eq!(delete_record(&mut db, "录音-1").unwrap_err().0, "AUDIO_IN_USE");
        assert!(exists(&db));
        assert_eq!(fs::read(audio).unwrap(), AUDIO);
    }

    #[test]
    fn source_swap_between_inspection_and_locked_open_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("sample.wav");
        let displaced = dir.path().join("old.wav");
        fs::write(&audio, AUDIO).unwrap();
        let result = platform::Recording::open_with_race(&audio, || {
            fs::rename(&audio, &displaced)?;
            fs::write(&audio, b"new file")
        });
        assert!(matches!(result, Err(("AUDIO_CHANGED", _))));
        assert_eq!(fs::read(audio).unwrap(), b"new file");
        assert_eq!(fs::read(displaced).unwrap(), AUDIO);
    }

    #[test]
    fn handle_rename_never_replaces_an_existing_target() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("sample.wav");
        let target = dir.path().join("already-present.wav");
        fs::write(&audio, AUDIO).unwrap();
        fs::write(&target, b"unrelated").unwrap();
        let mut recording = platform::Recording::open(&audio).unwrap();
        assert!(recording.rename_to(&target).is_err());
        drop(recording);
        assert_eq!(fs::read(audio).unwrap(), AUDIO);
        assert_eq!(fs::read(target).unwrap(), b"unrelated");
    }

    #[test]
    fn non_success_rename_status_never_touches_either_path() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("sample.wav");
        let target = dir.path().join("staged.wav");
        fs::write(&audio, AUDIO).unwrap();
        let mut recording = platform::Recording::open(&audio).unwrap();
        assert!(recording.rename_with_status(&target, 0xC0000022u32 as i32).is_err());
        assert!(recording.rename_with_completion(&target, 0xC0000022u32 as i32).is_err());
        drop(recording);
        assert_eq!(fs::read(audio).unwrap(), AUDIO);
        assert!(!target.exists());
    }

    #[test]
    fn pending_rename_is_indeterminate_and_never_commits() {
        const FLAG: &str = "JINGCHEN_DELETE_PENDING_FIXTURE";
        const MODE: &str = "JINGCHEN_DELETE_PENDING_MODE";
        if let Some(root) = std::env::var_os(FLAG) {
            let root = PathBuf::from(root);
            let mut db = Connection::open(root.join("legacy.db")).unwrap();
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
            let audio = root.join("录音.wav");
            let mut recording = platform::Recording::open(&audio).unwrap();
            let error = if std::env::var_os(MODE).is_some() {
                recording.rename_with_completion(&root.join("unconfirmed.wav"), windows_sys::Win32::Foundation::STATUS_PENDING)
            } else {
                recording.rename_with_status(&root.join("unconfirmed.wav"), windows_sys::Win32::Foundation::STATUS_PENDING)
            }.unwrap_err();
            assert!(error.to_string().contains("异步"));
            tx.rollback().unwrap();
            assert!(exists(&db));
            // Exit closes the deliberately retained handles before the parent
            // inspects/cleans its temporary directory.
            std::process::exit(88);
        }
        for completion_pending in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (db, audio) = fixture(dir.path());
            drop(db);
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child.arg("--exact").arg("record_delete::tests::pending_rename_is_indeterminate_and_never_commits").env(FLAG, dir.path());
            if completion_pending { child.env(MODE, "1"); }
            let result = child.output().unwrap();
            assert_eq!(result.status.code(), Some(88), "{}", String::from_utf8_lossy(&result.stderr));
            let db = Connection::open(dir.path().join("legacy.db")).unwrap();
            assert!(exists(&db));
            assert_eq!(fs::read(audio).unwrap(), AUDIO);
            assert!(!dir.path().join("unconfirmed.wav").exists());
        }
    }

    struct CheckLocks { parent: PathBuf, moved: PathBuf, attempted: Cell<bool> }
    impl Faults for CheckLocks {
        fn after_stage(&self, _: &Path, staged: &Path) -> std::io::Result<()> {
            self.attempted.set(true);
            assert!(OpenOptions::new().write(true).open(staged).is_err());
            assert!(fs::rename(staged, staged.with_extension("renamed")).is_err());
            assert!(fs::rename(&self.parent, &self.moved).is_err());
            Err(std::io::Error::other("end lock check"))
        }
    }
    #[test]
    fn staged_file_and_parent_directory_remain_locked() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("recordings");
        fs::create_dir(&sub).unwrap();
        let (mut db, audio) = fixture(&sub);
        let faults = CheckLocks { parent: sub.clone(), moved: dir.path().join("moved"), attempted: Cell::new(false) };
        assert_eq!(delete_impl(&mut db, "录音-1", &faults).unwrap_err().0, "DELETE_FAILED");
        assert!(faults.attempted.get());
        assert_eq!(fs::read(audio).unwrap(), AUDIO);
        assert!(exists(&db));
    }

    #[test]
    fn rejects_nonregular_or_reparse_target() {
        let dir = tempfile::tempdir().unwrap();
        let (mut db, audio) = fixture(dir.path());
        fs::remove_file(&audio).unwrap();
        fs::create_dir(&audio).unwrap();
        assert!(delete_record(&mut db, "录音-1").is_err());
        assert!(exists(&db));
        assert!(audio.is_dir());
    }

    #[test]
    fn rejects_file_and_parent_directory_reparse_points() {
        use std::os::windows::fs::{symlink_dir, symlink_file};
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        let (mut db, audio) = fixture(&real);
        let leaf_link = real.join("link.wav");
        if let Err(error) = symlink_file(&audio, &leaf_link) {
            eprintln!("symlink creation unavailable on this Windows host: {error}");
            return;
        }
        db.execute("UPDATE audio_data_table SET file_path=?1 WHERE audio_data_id='录音-1'", [leaf_link.to_str().unwrap()]).unwrap();
        assert_eq!(delete_record(&mut db, "录音-1").unwrap_err().0, "INVALID_AUDIO_PATH");
        let dir_link = dir.path().join("linked-directory");
        symlink_dir(&real, &dir_link).unwrap();
        let through_link = dir_link.join("录音.wav");
        db.execute("UPDATE audio_data_table SET file_path=?1 WHERE audio_data_id='录音-1'", [through_link.to_str().unwrap()]).unwrap();
        assert_eq!(delete_record(&mut db, "录音-1").unwrap_err().0, "INVALID_AUDIO_PATH");
        assert!(exists(&db));
        assert_eq!(fs::read(audio).unwrap(), AUDIO);
    }

    #[test]
    fn interrupted_process_leaves_record_and_recoverable_candidate() {
        const FLAG: &str = "JINGCHEN_DELETE_CRASH_FIXTURE";
        if let Some(root) = std::env::var_os(FLAG) {
            struct Crash;
            impl Faults for Crash {
                fn before_commit(&self, _: &Path, _: &Path) -> std::io::Result<()> { std::process::exit(87); }
            }
            let mut db = Connection::open(PathBuf::from(root).join("legacy.db")).unwrap();
            let _ = delete_impl(&mut db, "录音-1", &Crash);
            panic!("crash hook was not reached");
        }
        let dir = tempfile::tempdir().unwrap();
        let (db, audio) = fixture(dir.path());
        drop(db);
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact").arg("record_delete::tests::interrupted_process_leaves_record_and_recoverable_candidate")
            .env(FLAG, dir.path()).output().unwrap();
        assert_eq!(result.status.code(), Some(87), "{}", String::from_utf8_lossy(&result.stderr));
        let db = Connection::open(dir.path().join("legacy.db")).unwrap();
        assert!(exists(&db));
        assert!(!audio.exists());
        let candidates = candidates(dir.path());
        assert_eq!(candidates.len(), 1);
        assert_eq!(fs::read(&candidates[0]).unwrap(), AUDIO);
        let recovery = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().join("scripts/recover_deleted_audio.py");
        if let Ok(output) = std::process::Command::new("python").arg(&recovery)
            .arg("--db").arg(dir.path().join("legacy.db")).arg("--record-id").arg("录音-1").arg("--restore").output() {
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            assert_eq!(fs::read(audio).unwrap(), AUDIO);
            assert_eq!(fs::read(&candidates[0]).unwrap(), AUDIO);
        } else {
            eprintln!("python unavailable: skipped cross-language recovery integration");
        }
    }
}

#[cfg(not(windows))]
mod platform {
    use super::{fail, Result};
    use rusqlite::Connection;
    use std::{io, path::Path};
    pub struct Recording;
    impl Recording {
        pub fn current_location(&self) -> Option<std::path::PathBuf> { None }
        pub fn open(_: &Path) -> Result<Self> { Err(fail("UNSUPPORTED_PLATFORM", "当前系统不能安全删除录音，未修改记录或文件")) }
        pub fn validate_wav(&mut self, _: u32) -> Result<()> { unreachable!() }
        pub fn reject_database_files(&self, _: &Connection) -> Result<()> { unreachable!() }
        pub fn same_file(&self, _: &Path) -> Result<bool> { unreachable!() }
        pub fn reject_existing_candidates_cancellable(&self, _: &str, _: &impl Fn() -> bool) -> Result<()> { unreachable!() }
        pub fn reject_extra_candidates(&self, _: &str, _: &Path) -> Result<()> { unreachable!() }
        pub fn rename_to(&mut self, _: &Path) -> io::Result<()> { unreachable!() }
        pub fn verify_staged(&self, _: &Path, _: &Path) -> io::Result<()> { unreachable!() }
        pub fn verify_restored(&self, _: &Path, _: &Path) -> io::Result<()> { unreachable!() }
        pub fn remove_staged(self, _: &Path) -> Result<()> { unreachable!() }
    }
}
