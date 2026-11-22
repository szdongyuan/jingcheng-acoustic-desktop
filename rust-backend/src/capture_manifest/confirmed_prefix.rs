//! Read-only recovery of a previously checkpointed sample prefix.
//!
//! The bound journal and original WAV remain pinned throughout staging and
//! publication. The output is an independent copy, never a business result.
//! This API does not authenticate a maliciously changed database/journal,
//! establish physical timing, or promise bounded filesystem latency.

use super::*;
use crate::anchored_wav::{AnchoredDirectory, AnchoredReadWav};
use crate::capture_registry_v2::ReservationV2;
use crate::wav_validation::{validate_wav_and_hash, WavContainer as ParsedContainer, WavEncoding};
use rusqlite::{functions::FunctionFlags, types::ValueRef};
use sha2::Digest;
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use windows_sys::Win32::Globalization::{CompareStringOrdinal, CSTR_EQUAL};
use windows_sys::Win32::Storage::FileSystem::{
    FileDispositionInfo, FileRenameInfo, SetFileInformationByHandle, DELETE, FILE_DISPOSITION_INFO,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_RENAME_INFO,
    FILE_SHARE_READ,
};

const IO_BLOCK_BYTES: usize = 64 * 1024;
const SNAPSHOT_SQL_WINDOW: Duration = Duration::from_millis(150);
const MAX_COMPARE_UNITS: usize = 32768;

/// Only old, non-complete single-window checkpoints with a writer-produced
/// digest are eligible. An operator partial remains partial evidence.
pub(super) fn recoverable_digest(manifest: &CaptureManifest) -> Option<DurablePayloadDigest> {
    if manifest.validate().is_err()
        || manifest.version != MANIFEST_VERSION
        || !matches!(
            manifest.phase,
            ManifestPhase::Capturing | ManifestPhase::Partial
        )
        || manifest.audio_complete
        || !manifest.header_durable
        || manifest.durable_frames == 0
    {
        return None;
    }
    manifest
        .payload_digest
        .filter(|digest| digest.frames == manifest.durable_frames)
}

/// A verified, independent WAV copy; it grants no authority to insert an
/// archive row or interpret the samples as a complete business window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmedPrefixExport {
    pub frames: u64,
    pub sample_rate: u32,
    pub sha256: [u8; 32],
    pub target: PathBuf,
}

/// Owns the staged file and the original evidence pins until publication or
/// cancellation. Dropping an unpublished stage attempts to delete only the
/// staged file by its held handle; no original path is touched.
#[must_use = "publish the staged copy or drop it to abandon the export"]
pub struct StagedConfirmedPrefix {
    temporary: tempfile::NamedTempFile<File>,
    target_directory: AnchoredDirectory,
    _source: AnchoredReadWav,
    _checkpoint: File,
    result: ConfirmedPrefixExport,
    published: bool,
}

impl Drop for StagedConfirmedPrefix {
    fn drop(&mut self) {
        if !self.published {
            let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
            // SAFETY: this is the still-owned staging handle, created with
            // DELETE access. This never follows a pathname or touches source.
            unsafe {
                SetFileInformationByHandle(
                    self.temporary.as_file().as_raw_handle(),
                    FileDispositionInfo,
                    (&disposition as *const FILE_DISPOSITION_INFO).cast(),
                    std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
                );
            }
        }
    }
}

impl StagedConfirmedPrefix {
    /// Publish the verified staged handle under the selected name without
    /// replacing anything. The caller owns the authorization/cancellation
    /// gate around this short operation; the OS may still block in I/O.
    pub fn publish(mut self) -> Result<ConfirmedPrefixExport, ManifestError> {
        let leaf = self
            .result
            .target
            .file_name()
            .ok_or_else(|| ManifestError::Invalid("export target has no filename".into()))?;
        let guid_path = self.target_directory.resolved_guid_directory().join(leaf);
        let guid_text = guid_path
            .to_str()
            .filter(|s| s.starts_with(r"\\?\"))
            .ok_or_else(|| {
                ManifestError::Invalid("export target has no canonical volume path".into())
            })?;
        // FILE_RENAME_INFO with a null root needs a native absolute name. The
        // parent chain stays pinned, and the GUID name does not re-resolve a
        // drive-letter mapping. ReplaceIfExists is always false.
        let native = format!(r"\??\{}", &guid_text[4..]);
        let wide: Vec<u16> = native.encode_utf16().collect();
        let name_bytes = wide
            .len()
            .checked_mul(2)
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| ManifestError::Invalid("export target name is too long".into()))?;
        let bytes = std::mem::size_of::<FILE_RENAME_INFO>()
            .checked_add(name_bytes as usize)
            .ok_or_else(|| ManifestError::Invalid("export target name is too long".into()))?;
        let native_bytes = u32::try_from(bytes)
            .map_err(|_| ManifestError::Invalid("export target name is too long".into()))?;
        let mut storage = vec![0u64; bytes.div_ceil(std::mem::size_of::<u64>())];
        let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        // SAFETY: the u64 buffer has sufficient alignment and trailing space;
        // FileNameLength is a byte count and the kernel copies it synchronously.
        let ok = unsafe {
            (*info).Anonymous.ReplaceIfExists = false;
            (*info).RootDirectory = std::ptr::null_mut();
            (*info).FileNameLength = name_bytes;
            std::ptr::copy_nonoverlapping(
                wide.as_ptr(),
                std::ptr::addr_of_mut!((*info).FileName).cast::<u16>(),
                wide.len(),
            );
            SetFileInformationByHandle(
                self.temporary.as_file().as_raw_handle(),
                FileRenameInfo,
                info.cast(),
                native_bytes,
            )
        };
        if ok == 0 {
            let error = io::Error::last_os_error();
            return if error.kind() == io::ErrorKind::AlreadyExists {
                Err(ManifestError::Conflict(
                    "export target already exists".into(),
                ))
            } else {
                Err(io_error(error))
            };
        }
        self.published = true;
        Ok(self.result.clone())
    }
}

impl ManifestStore {
    /// Stage a byte-exact, independently verified copy of a non-complete
    /// checkpoint. `expected` binds the operator's choice to this checkpoint.
    /// The caller must provide sticky session/capture cancellation and publish
    /// only while its authorization remains valid. No database row is changed.
    pub fn stage_confirmed_prefix(
        database_path: &Path,
        request_id: &str,
        expected: DurablePayloadDigest,
        target: &Path,
        cancelled: impl Fn() -> bool + Clone + Send + 'static,
    ) -> Result<StagedConfirmedPrefix, ManifestError> {
        check_verification_cancelled(&cancelled)?;
        if !target.is_absolute() || crate::capture_worker::validate_capture_path(target).is_err() {
            return Err(ManifestError::Invalid(
                "export target is not a safe local WAV path".into(),
            ));
        }
        let parent = target
            .parent()
            .ok_or_else(|| ManifestError::Invalid("export target has no directory".into()))?;
        let target_directory = AnchoredDirectory::open(parent)
            .map_err(|error| ManifestError::Conflict(error.to_string()))?;
        let leaf = target
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| ManifestError::Invalid("export target filename is invalid".into()))?;
        let target_guid = target_directory.resolved_guid_directory().join(leaf);

        // A SQLite snapshot must never hold a SHARED lock while opening a
        // directory, checkpoint or WAV. All those OS calls may stall.
        let reservation = read_reservation(database_path, request_id, cancelled.clone())?;
        check_verification_cancelled(&cancelled)?;
        let (source_directory, checkpoint_path) = Self::reserved_checkpoint_location(&reservation)?;
        let checkpoint = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&checkpoint_path)
            .map_err(io_error)?;
        let body = parse_bound_manifest_file(&checkpoint_path, &checkpoint)?;
        Self::validate_bound_reservation(&body.manifest, &body.binding, &reservation)?;
        if manifest_file_id(&checkpoint, body.binding.volume_serial).is_none()
            || recoverable_digest(&body.manifest) != Some(expected)
        {
            return Err(ManifestError::Conflict(
                "checkpoint is not an eligible confirmed prefix".into(),
            ));
        }
        check_verification_cancelled(&cancelled)?;
        let manifest = &body.manifest;
        let source = Self::open_reserved_checkpoint_audio(source_directory, &body)?;
        check_verification_cancelled(&cancelled)?;
        check_database_snapshot(
            database_path,
            request_id,
            &reservation,
            &body,
            target,
            &target_guid,
            cancelled.clone(),
        )?;
        check_verification_cancelled(&cancelled)?;
        let spec = WavSpec {
            sample_rate: manifest.sample_rate,
            channels: manifest.source_channels.len() as u16,
            expected_frames: manifest.expected_frames,
        };
        let header = crate::wav_store::confirmed_prefix_header(spec, manifest.durable_frames)
            .map_err(ManifestError::Invalid)?;

        // The open handle denies all other writes and deletes until we either
        // rename that exact handle or discard it. Temporary namespace cleanup
        // is performed by handle, never through the replaceable old name.
        let temporary = tempfile::Builder::new()
            .prefix(".confirmed-prefix-")
            .suffix(".tmp")
            .disable_cleanup(true)
            .make_in(target_directory.resolved_guid_directory(), |path| {
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .access_mode(FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE)
                    .share_mode(FILE_SHARE_READ)
                    .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                    .open(path)
            })
            .map_err(io_error)?;
        // Arm handle-only cleanup before the first fallible write.
        // Return the volume-GUID path we actually publish beneath, not a drive
        // mapping that could be changed while the staging operation runs.
        let result = ConfirmedPrefixExport {
            frames: manifest.durable_frames,
            sample_rate: manifest.sample_rate,
            sha256: expected.sha256,
            target: target_guid.clone(),
        };
        let mut staged = StagedConfirmedPrefix {
            temporary,
            target_directory,
            _source: source,
            _checkpoint: checkpoint,
            result,
            published: false,
        };
        staged.temporary.write_all(&header).map_err(io_error)?;
        copy_verified_payload(
            manifest,
            expected,
            &mut staged._source,
            &mut staged.temporary,
            &cancelled,
        )?;
        check_verification_cancelled(&cancelled)?;
        staged
            .temporary
            .flush()
            .and_then(|_| staged.temporary.as_file().sync_all())
            .map_err(io_error)?;
        let (info, digest) = {
            let mut reader = CancelReader {
                inner: staged.temporary.as_file_mut(),
                cancelled: &cancelled,
                stopped: false,
            };
            let checked = validate_wav_and_hash(&mut reader, manifest.sample_rate);
            if reader.stopped {
                return Err(ManifestError::Cancelled);
            }
            checked.map_err(|error| {
                ManifestError::Invalid(format!("export WAV verification failed: {error}"))
            })?
        };
        let expected_container = match manifest.container {
            ManifestContainer::Riff => ParsedContainer::Riff,
            ManifestContainer::Rf64 => ParsedContainer::Rf64,
        };
        if info.container != expected_container
            || info.encoding != WavEncoding::IeeeFloat
            || info.channels != spec.channels
            || info.sample_rate != spec.sample_rate
            || info.bits_per_sample != 32
            || info.frames != expected.frames
            || digest != expected.sha256
        {
            return Err(ManifestError::Conflict(
                "staged WAV differs from the confirmed prefix".into(),
            ));
        }
        check_verification_cancelled(&cancelled)?;
        // The source and original journal remain held, but ensure a new
        // business row/target reference has not appeared during the copy.
        check_database_snapshot(
            database_path,
            request_id,
            &reservation,
            &body,
            target,
            &target_guid,
            cancelled.clone(),
        )?;
        check_verification_cancelled(&cancelled)?;
        Ok(staged)
    }
}

/// Read the persisted sample interval from the original bound WAV. The current
/// header and any newer bytes beyond the journal's digest are not consulted.
pub(super) fn copy_verified_payload(
    manifest: &CaptureManifest,
    expected: DurablePayloadDigest,
    source: &mut AnchoredReadWav,
    output: &mut impl Write,
    cancelled: &impl Fn() -> bool,
) -> Result<(), ManifestError> {
    verify_prefix_with_overlap(manifest, expected, source, 0, output, cancelled)
}

/// Verify the entire historical prefix, but forward only frames in
/// `[overlap_start, expected.frames)` to the supplied comparison sink. The
/// caller owns all identity/locking checks and must discard sink output if
/// this function returns an error.
pub(super) fn verify_prefix_with_overlap(
    manifest: &CaptureManifest,
    expected: DurablePayloadDigest,
    source: &mut (impl Read + Seek),
    overlap_start: u64,
    output: &mut dyn Write,
    cancelled: &impl Fn() -> bool,
) -> Result<(), ManifestError> {
    check_verification_cancelled(cancelled)?;
    if overlap_start > expected.frames {
        return Err(ManifestError::Invalid("重叠起点超过已同步前缀".into()));
    }
    let frame_bytes = (manifest.source_channels.len() as u64)
        .checked_mul(4)
        .ok_or_else(|| ManifestError::Invalid("已同步前缀帧大小超出范围".into()))?;
    let overlap_bytes = overlap_start.checked_mul(frame_bytes)
        .ok_or_else(|| ManifestError::Invalid("重叠区间大小超出范围".into()))?;
    let mut remaining = expected.frames.checked_mul(frame_bytes)
        .ok_or_else(|| ManifestError::Invalid("已同步前缀的大小超出范围".into()))?;
    let prefix_end = manifest
        .header_bytes
        .checked_add(remaining)
        .ok_or_else(|| ManifestError::Invalid("已同步前缀的大小超出范围".into()))?;
    if source.seek(SeekFrom::End(0)).map_err(io_error)? < prefix_end {
        return Err(ManifestError::Invalid(
            "原 WAV 早于清单记录的已同步前缀结束".into(),
        ));
    }
    source
        .seek(SeekFrom::Start(manifest.header_bytes))
        .map_err(io_error)?;
    let mut hash = sha2::Sha256::new();
    let mut buffer = [0u8; IO_BLOCK_BYTES];
    let mut offset = 0u64;
    while remaining != 0 {
        check_verification_cancelled(cancelled)?;
        let n = remaining.min(buffer.len() as u64) as usize;
        source.read_exact(&mut buffer[..n]).map_err(read_io_error)?;
        hash.update(&buffer[..n]);
        let skip = overlap_bytes.saturating_sub(offset).min(n as u64) as usize;
        output.write_all(&buffer[skip..n]).map_err(io_error)?;
        remaining -= n as u64;
        offset += n as u64;
    }
    check_verification_cancelled(cancelled)?;
    if <[u8; 32]>::from(hash.finalize()) != expected.sha256 {
        return Err(ManifestError::Conflict("已同步前缀与清单摘要不一致".into()));
    }
    Ok(())
}

struct CancelReader<'a, R, F> {
    inner: R,
    cancelled: &'a F,
    stopped: bool,
}
impl<R, F: Fn() -> bool> CancelReader<'_, R, F> {
    fn check(&mut self) -> io::Result<()> {
        self.stopped |= (self.cancelled)();
        if self.stopped {
            Err(io::Error::other("export cancelled"))
        } else {
            Ok(())
        }
    }
}
impl<R: Read, F: Fn() -> bool> Read for CancelReader<'_, R, F> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.check()?;
        self.inner.read(bytes)
    }
}
impl<R: Seek, F: Fn() -> bool> Seek for CancelReader<'_, R, F> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.check()?;
        self.inner.seek(position)
    }
}

fn read_reservation(
    database_path: &Path,
    request_id: &str,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<ReservationV2, ManifestError> {
    let found = CaptureRegistryV2::lookup_read_only_with_duration(
        database_path,
        request_id,
        SNAPSHOT_SQL_WINDOW,
        cancelled.clone(),
        |_, reservation| Ok::<_, ManifestError>(reservation),
    );
    check_verification_cancelled(&cancelled)?;
    let found = found?;
    found.ok_or_else(|| ManifestError::Invalid("capture reservation was not found".into()))
}

/// Pure SQLite work only: the bound checkpoint and source are already pinned.
/// SQLite's own disk I/O can still stall despite its progress callback.
fn check_database_snapshot(
    database_path: &Path,
    request_id: &str,
    original: &ReservationV2,
    body: &BoundManifestBody<CaptureBinding, CaptureManifest>,
    target: &Path,
    target_guid: &Path,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<(), ManifestError> {
    let checked = CaptureRegistryV2::lookup_read_only_with_duration(
        database_path,
        request_id,
        SNAPSHOT_SQL_WINDOW,
        cancelled.clone(),
        |tx, reservation| -> Result<_, ManifestError> {
            check_verification_cancelled(&cancelled)?;
            // manifest_json is compared byte-for-byte in ReservationV2's
            // derived equality, including floating-point signed zero.
            if &reservation != original {
                return Err(ManifestError::Conflict(
                    "capture reservation changed during export".into(),
                ));
            }
            ManifestStore::validate_bound_reservation(&body.manifest, &body.binding, &reservation)?;
            if crate::capture_registry_v2::metadata_commit_witness(tx, &reservation.request_id)?
                .is_some()
            {
                return Err(ManifestError::Conflict(
                    "recording already has a business commit witness".into(),
                ));
            }
            require_legacy_audio_table(tx)?;
            register_path_compare(tx)?;
            reject_source_references(tx, body)?;
            reject_target_references(tx, target, target_guid)?;
            check_verification_cancelled(&cancelled)?;
            Ok(())
        },
    );
    check_verification_cancelled(&cancelled)?;
    checked?.ok_or_else(|| ManifestError::Conflict("capture reservation disappeared".into()))
}

fn comparison_error(message: &'static str) -> rusqlite::Error {
    rusqlite::Error::UserFunctionError(Box::new(io::Error::new(
        io::ErrorKind::InvalidData,
        message,
    )))
}

fn path_units(value: ValueRef<'_>) -> rusqlite::Result<Option<Vec<u16>>> {
    let raw = match value {
        ValueRef::Null => return Ok(None),
        ValueRef::Text(raw) => raw,
        _ => return Err(comparison_error("recording path is not text")),
    };
    let text =
        std::str::from_utf8(raw).map_err(|_| comparison_error("recording path is not UTF-8"))?;
    let mut units: Vec<u16> = text.encode_utf16().take(MAX_COMPARE_UNITS + 1).collect();
    if units.len() > MAX_COMPARE_UNITS {
        return Err(comparison_error("recording path exceeds the Windows limit"));
    }
    // These lexical forms name the same ordinary drive path on Windows; no
    // filesystem resolution or 8.3/mount-point expansion is attempted.
    for unit in &mut units {
        if *unit == u16::from(b'/') {
            *unit = u16::from(b'\\');
        }
    }
    if units.len() >= 7
        && units[..4]
            == [
                u16::from(b'\\'),
                u16::from(b'\\'),
                u16::from(b'?'),
                u16::from(b'\\'),
            ]
        && ((u16::from(b'A')..=u16::from(b'Z')).contains(&units[4])
            || (u16::from(b'a')..=u16::from(b'z')).contains(&units[4]))
        && units[5] == u16::from(b':')
        && units[6] == u16::from(b'\\')
    {
        units.drain(..4);
    }
    Ok(Some(units))
}

/// Compare UTF-16 names with the same case-insensitive ordinal rule as the
/// Windows filesystem. This does not resolve drive aliases or 8.3 names.
fn register_path_compare(tx: &rusqlite::Transaction<'_>) -> Result<(), ManifestError> {
    tx.create_scalar_function(
        "recovery_path_equal",
        2,
        FunctionFlags::SQLITE_DETERMINISTIC,
        |context| {
            let (Some(left), Some(right)) = (
                path_units(context.get_raw(0))?,
                path_units(context.get_raw(1))?,
            ) else {
                return Ok(false);
            };
            if left.is_empty() || right.is_empty() {
                return Ok(left.is_empty() && right.is_empty());
            }
            // SAFETY: both vectors stay live and have lengths bounded well
            // below i32::MAX; CompareStringOrdinal reads but does not retain.
            let result = unsafe {
                CompareStringOrdinal(
                    left.as_ptr(),
                    left.len() as i32,
                    right.as_ptr(),
                    right.len() as i32,
                    1,
                )
            };
            if result == 0 {
                return Err(comparison_error("Windows path comparison failed"));
            }
            Ok(result == CSTR_EQUAL)
        },
    )
    .map_err(metadata_database_error)
}

fn reject_source_references(
    tx: &rusqlite::Transaction<'_>,
    body: &BoundManifestBody<CaptureBinding, CaptureManifest>,
) -> Result<(), ManifestError> {
    let logical = body
        .binding
        .logical_wav_path
        .to_str()
        .ok_or_else(|| ManifestError::Invalid("source logical path is not Unicode".into()))?;
    let guid = body
        .manifest
        .wav_path
        .to_str()
        .ok_or_else(|| ManifestError::Invalid("source GUID path is not Unicode".into()))?;
    let referenced: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.audio_data_table WHERE audio_data_id=?1 COLLATE NOCASE OR recovery_path_equal(file_path,?2) OR recovery_path_equal(file_path,?3))",
        rusqlite::params![body.manifest.audio_data_id, logical, guid], |row| row.get(0),
    ).map_err(metadata_database_error)?;
    if referenced {
        return Err(ManifestError::Conflict(
            "source path is already referenced by an archive".into(),
        ));
    }
    Ok(())
}

fn reject_target_references(
    tx: &rusqlite::Transaction<'_>,
    target: &Path,
    target_guid: &Path,
) -> Result<(), ManifestError> {
    // An absent filesystem path can still be named by a legacy archive row.
    // Check both selected and volume-GUID paths. Arbitrary legacy aliases and
    // non-cooperating database mutations cannot be excluded by this read.
    let logical = target
        .to_str()
        .ok_or_else(|| ManifestError::Invalid("target path is not Unicode".into()))?;
    let guid = target_guid
        .to_str()
        .ok_or_else(|| ManifestError::Invalid("target GUID path is not Unicode".into()))?;
    let guid_parent = target_guid
        .parent()
        .and_then(Path::to_str)
        .ok_or_else(|| ManifestError::Invalid("target GUID parent is invalid".into()))?;
    let leaf = target
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| ManifestError::Invalid("target filename is invalid".into()))?;
    let referenced: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.audio_data_table WHERE recovery_path_equal(file_path,?1) OR recovery_path_equal(file_path,?2))",
        rusqlite::params![logical, guid], |row| row.get(0),
    ).map_err(metadata_database_error)?;
    if referenced {
        return Err(ManifestError::Conflict(
            "export target is referenced by an archive".into(),
        ));
    }
    for table in ["capture_reservations_v1", "capture_reservations_v2"] {
        let exists: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                [table],
                |r| r.get(0),
            )
            .map_err(metadata_database_error)?;
        if exists {
            let query = if table == "capture_reservations_v1" {
                "SELECT EXISTS(SELECT 1 FROM main.capture_reservations_v1 WHERE recovery_path_equal(wav_path,?1) OR recovery_path_equal(wav_path,?2))"
            } else {
                "SELECT EXISTS(SELECT 1 FROM main.capture_reservations_v2 WHERE recovery_path_equal(logical_wav_path,?1) OR recovery_path_equal(logical_wav_path,?2) OR (recovery_path_equal(resolved_guid_directory,?3) AND recovery_path_equal(leaf_name,?4)))"
            };
            let exists: bool = if table == "capture_reservations_v1" {
                tx.query_row(query, rusqlite::params![logical, guid], |r| r.get(0))
            } else {
                tx.query_row(
                    query,
                    rusqlite::params![logical, guid, guid_parent, leaf],
                    |r| r.get(0),
                )
            }
            .map_err(metadata_database_error)?;
            if exists {
                return Err(ManifestError::Conflict(
                    "export target is already reserved".into(),
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{CaptureBounds, TimingQuality};
    use crate::capture_registry_v2::ReserveV2Outcome;
    use crate::journaled_wav::JournaledWav;
    use serde_json::json;
    use std::process::Command;

    const CHILD_ROOT: &str = "JINGCHEN_TEST_CONFIRMED_PREFIX_ROOT";
    const REQUEST: &str = "prefix-restart-fixture";

    fn paths(root: &Path) -> (PathBuf, PathBuf) {
        (root.join("legacy.db"), root.join("É").join("BOUND01.WAV"))
    }

    fn child_write(root: &Path) -> ! {
        let (database, wav) = paths(root);
        let prepared = CaptureManifest::new(
            "run-prefix".into(),
            "AUDIO01".into(),
            wav,
            48_000,
            vec![1, 0],
            4,
            LegacyMetadata {
                product_model: "M1".into(),
                record_date: "2026-11-16T12:00:00+08:00".into(),
                barcode: None,
                analyse_config: None,
            },
            json!({"config_id": 42}),
            json!({}),
            json!({}),
        )
        .unwrap();
        let mut registry = CaptureRegistryV2::open(&database).unwrap();
        let ReserveV2Outcome::New(permit) = registry
            .reserve(REQUEST, &serde_json::to_vec(&prepared).unwrap())
            .unwrap()
        else {
            panic!("not new")
        };
        let mut writer = JournaledWav::create_reserved(permit).unwrap();
        writer
            .record_timing(CaptureBounds {
                requested_monotonic_seconds: 1.0,
                attach_sample: 0,
                attach_monotonic_seconds: 1.0 + 0.5 / 48_000.0,
                timing_quality: TimingQuality::EstimatedCaptureClock,
                warmup_frames: 2400,
                target_frames: 4,
                retained_start: 2400,
                retained_end: 2404,
            })
            .unwrap();
        writer
            .append(&[f32::from_bits(0x8000_0000), f32::from_bits(0x7f80_0001)])
            .unwrap();
        assert_eq!(writer.sync().unwrap().wav.durable_frames, 1);
        writer.append(&[0.25, -0.5]).unwrap();
        // No destructors: emulate death after a later append but before the
        // next WAV/journal checkpoint.
        std::process::exit(0)
    }

    fn setup() -> (tempfile::TempDir, PathBuf, DurablePayloadDigest) {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        fs::create_dir(root.join("É")).unwrap();
        let (database, _) = paths(&root);
        let db = Connection::open(&database).unwrap();
        db.execute_batch("CREATE TABLE audio_data_table (audio_data_id TEXT PRIMARY KEY, file_path TEXT UNIQUE NOT NULL, product_model TEXT NOT NULL, sample_rate INTEGER NOT NULL, record_date TEXT NOT NULL, labels TEXT, label_source TEXT, barcode TEXT, analyse_config TEXT, config_content TEXT);").unwrap();
        drop(db);
        let status = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("capture_manifest::confirmed_prefix::tests::confirmed_prefix_v2_crash_and_guards")
            .arg("--test-threads=1")
            .env(CHILD_ROOT, &root)
            .status()
            .unwrap();
        assert!(status.success());
        let reservation = CaptureRegistryV2::lookup_read_only(&database, REQUEST)
            .unwrap()
            .unwrap();
        let (_, body) = ManifestStore::load_reserved_checkpoint(&reservation).unwrap();
        let digest = recoverable_digest(&body.manifest).unwrap();
        (temp, root, digest)
    }

    #[test]
    fn confirmed_prefix_v2_crash_and_guards() {
        if let Some(root) = std::env::var_os(CHILD_ROOT) {
            child_write(Path::new(&root));
        }
        let (_temp, root, digest) = setup();
        let (database, source) = paths(&root);
        let before = fs::read(&source).unwrap();
        assert!(before.len() > 58 + 8);
        let inspected = ManifestStore::lookup_reserved_read_only(&database, REQUEST, true)
            .unwrap()
            .unwrap();
        assert!(!inspected.wav_verified);
        assert!(inspected.prefix_wav_verified);
        assert_eq!(inspected.prefix_checkpoint, Some(digest));
        let target = root.join("RECOVER.WAV");
        let staged =
            ManifestStore::stage_confirmed_prefix(&database, REQUEST, digest, &target, || false)
                .unwrap();
        assert!(!target.exists());
        let result = staged.publish().unwrap();
        assert_eq!(
            (result.frames, result.sample_rate, result.sha256),
            (1, 48_000, digest.sha256)
        );
        let exported = fs::read(&result.target).unwrap();
        assert_eq!(&exported[58..], &[0, 0, 0, 0x80, 1, 0, 0x80, 0x7f]);
        assert_eq!(fs::read(&source).unwrap(), before);
        assert_eq!(
            Connection::open(&database)
                .unwrap()
                .query_row("SELECT count(*) FROM audio_data_table", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );

        // Neither the read-reservation snapshot nor the final SQL snapshot
        // remains open while the caller retains the pinned source and journal.
        let reservation = read_reservation(&database, REQUEST, || false).unwrap();
        let (anchor, checkpoint_path) =
            ManifestStore::reserved_checkpoint_location(&reservation).unwrap();
        let checkpoint = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&checkpoint_path)
            .unwrap();
        let body = parse_bound_manifest_file(&checkpoint_path, &checkpoint).unwrap();
        let source_pin = ManifestStore::open_reserved_checkpoint_audio(anchor, &body).unwrap();
        let other = root.join("OTHER.WAV");
        let other_anchor = AnchoredDirectory::open(&root).unwrap();
        let other_guid = other_anchor.resolved_guid_directory().join("OTHER.WAV");
        check_database_snapshot(
            &database,
            REQUEST,
            &reservation,
            &body,
            &other,
            &other_guid,
            || false,
        )
        .unwrap();
        let conn = Connection::open(&database).unwrap();
        conn.busy_timeout(Duration::from_millis(250)).unwrap();
        // A reserved lock alone is compatible with a reader; COMMIT after a
        // real write must succeed while both audio evidence pins remain held.
        conn.execute_batch("BEGIN IMMEDIATE; INSERT INTO audio_data_table(audio_data_id,file_path,product_model,sample_rate,record_date) VALUES ('lock-probe','probe.wav','M',48000,'2026-01-01'); COMMIT; DELETE FROM audio_data_table WHERE audio_data_id='lock-probe';").unwrap();
        drop(conn);
        drop(source_pin);
        drop(checkpoint);
        drop(other_anchor);

        // The existing V2 reservation is also protected when its directory
        // is spelled with a different Unicode case.
        let reserved_alias = root.join("é").join("BOUND01.WAV");
        assert!(matches!(
            ManifestStore::stage_confirmed_prefix(
                &database,
                REQUEST,
                digest,
                &reserved_alias,
                || false
            ),
            Err(ManifestError::Conflict(_))
        ));
        assert_eq!(fs::read(&source).unwrap(), before);

        // SQLite NOCASE alone does not fold É/é. The source's original drive
        // path and an absent target path must both reject a Unicode alias row.
        let insert_alias = |path: &Path| {
            let conn = Connection::open(&database).unwrap();
            conn.execute("INSERT INTO audio_data_table(audio_data_id,file_path,product_model,sample_rate,record_date) VALUES ('other',?1,'M',48000,'2026-01-01')", [path.to_str().unwrap()]).unwrap();
        };
        let remove_alias = || {
            Connection::open(&database)
                .unwrap()
                .execute(
                    "DELETE FROM audio_data_table WHERE audio_data_id='other'",
                    [],
                )
                .unwrap();
        };
        let source_alias_path = root.join("é").join("BOUND01.WAV");
        let source_alias_text = source_alias_path.to_str().unwrap();
        let source_alias_text = source_alias_text
            .strip_prefix(r"\\?\")
            .unwrap_or(source_alias_text)
            .replace('\\', "/");
        insert_alias(Path::new(&source_alias_text));
        let source_alias_export = root.join("SRCALIAS.WAV");
        assert!(matches!(
            ManifestStore::stage_confirmed_prefix(
                &database,
                REQUEST,
                digest,
                &source_alias_export,
                || false
            ),
            Err(ManifestError::Conflict(_))
        ));
        assert!(!source_alias_export.exists());
        remove_alias();
        insert_alias(&root.join("ÉCHO.WAV"));
        let target_alias_export = root.join("écho.wav");
        assert!(matches!(
            ManifestStore::stage_confirmed_prefix(
                &database,
                REQUEST,
                digest,
                &target_alias_export,
                || false
            ),
            Err(ManifestError::Conflict(_))
        ));
        assert!(!target_alias_export.exists());
        remove_alias();

        // Existing targets and cancellation never replace or alter data.
        let occupied = root.join("OCCUPIED.WAV");
        fs::write(&occupied, b"keep").unwrap();
        assert!(ManifestStore::stage_confirmed_prefix(
            &database,
            REQUEST,
            digest,
            &occupied,
            || false
        )
        .unwrap()
        .publish()
        .is_err());
        assert_eq!(fs::read(&occupied).unwrap(), b"keep");
        let cancelled = root.join("CANCEL.WAV");
        assert!(matches!(
            ManifestStore::stage_confirmed_prefix(&database, REQUEST, digest, &cancelled, || true),
            Err(ManifestError::Cancelled)
        ));
        assert!(!cancelled.exists());

        // The payload digest detects a one-byte modification; the source is
        // retained exactly as observed on failure.
        let mut damaged = before.clone();
        damaged[58] ^= 1;
        fs::write(&source, &damaged).unwrap();
        assert!(ManifestStore::lookup_reserved_read_only(&database, REQUEST, true).is_err());
        let bad = root.join("BAD.WAV");
        assert!(
            ManifestStore::stage_confirmed_prefix(&database, REQUEST, digest, &bad, || false)
                .is_err()
        );
        assert!(!bad.exists());
        assert_eq!(fs::read(&source).unwrap(), damaged);
    }
}
