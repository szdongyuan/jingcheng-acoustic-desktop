//! Windows-only prototype for exclusive creation under a pinned directory.
//!
//! CaptureRegistry's existing 16-byte directory key is insufficient for this
//! API: the volume GUID and 128-bit file ID must be recorded at reservation
//! time, then supplied again when creating. Existing reservations must not be
//! silently upgraded by reading the current path. This module is not connected
//! to the actor, registry, WAV store, or production RPC.
//!
//! The caller must arbitrate with legacy processes and perform database/path
//! conflict checks separately. Filesystem identity, flushing, power-loss and
//! faulty-driver guarantees are bounded by the OS and filesystem. Creation can
//! block; never call it on an audio callback or while time-critical work runs.

#![cfg(windows)]

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::windows::{
    ffi::{OsStrExt, OsStringExt},
    fs::{MetadataExt, OpenOptionsExt},
    io::{AsRawHandle, FromRawHandle},
};
use std::path::{Component, Path, PathBuf, Prefix};
use std::ptr;

use serde::{Deserialize, Serialize};
use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    NtCreateFile, FILE_CREATE, FILE_NON_DIRECTORY_FILE, FILE_OPEN_REPARSE_POINT,
    FILE_SYNCHRONOUS_IO_NONALERT,
};
use windows_sys::Win32::Foundation::{
    RtlNtStatusToDosError, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
    OBJ_CASE_INSENSITIVE, STATUS_OBJECT_NAME_COLLISION, STATUS_PENDING, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    FileDispositionInfo, FileIdInfo, FileStandardInfo, GetDriveTypeW, GetFileInformationByHandleEx,
    GetFinalPathNameByHandleW, GetShortPathNameW, SetFileInformationByHandle, DELETE,
    FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_READ_ATTRIBUTES, FILE_STANDARD_INFO,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, SYNCHRONIZE, VOLUME_NAME_GUID,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

const MAX_PATH_UNITS: usize = 32768;
const MAX_ANCESTORS: usize = 128;
const FILE_CREATED: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectoryIdentity {
    volume_guid: String,
    volume_serial: u64,
    file_id: [u8; 16],
}
impl DirectoryIdentity {
    pub fn volume_guid(&self) -> &str {
        &self.volume_guid
    }
    pub fn volume_serial(&self) -> u64 {
        self.volume_serial
    }
    pub fn file_id(&self) -> &[u8; 16] {
        &self.file_id
    }
}

/// Filesystem identity observed from a verified file handle. Disjoint from
/// directory identity so a reservation cannot be compared to a file by
/// accident. Reopening still requires rechecking the identity on the new handle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AnchoredFileIdentity(DirectoryIdentity);

impl AnchoredFileIdentity {
    pub fn volume_guid(&self) -> &str {
        self.0.volume_guid()
    }
    pub fn volume_serial(&self) -> u64 {
        self.0.volume_serial()
    }
    pub fn file_id(&self) -> &[u8; 16] {
        self.0.file_id()
    }
}

/// In-memory stamp for an already verified WAV, not a persisted custody ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnchoredWavStamp {
    identity: AnchoredFileIdentity,
    len: u64,
    last_write_time: u64,
}

impl AnchoredWavStamp {
    /// Reopen the original ordinary leaf under pinned ancestors and compare
    /// handle metadata only. No WAV parsing, hashing, or decoding.
    pub fn revalidate(&self, path: &Path) -> Result<bool, AnchorError> {
        let (_, stamp) = AnchoredDirectory::open_selected_wav(path)?.wav_stamp()?;
        Ok(*self == stamp)
    }
}

/// Carries the original caller-facing error alongside the typed WAV absence.
#[derive(Debug)]
pub enum AudioOpenError<E> {
    AudioMissing(E),
    Other(E),
}

impl<E> From<E> for AudioOpenError<E> {
    fn from(error: E) -> Self {
        Self::Other(error)
    }
}

impl<E> AudioOpenError<E> {
    pub fn into_inner(self) -> E {
        match self {
            Self::AudioMissing(error) | Self::Other(error) => error,
        }
    }

    pub fn map<T>(self, convert: impl FnOnce(E) -> T) -> AudioOpenError<T> {
        match self {
            Self::AudioMissing(error) => AudioOpenError::AudioMissing(convert(error)),
            Self::Other(error) => AudioOpenError::Other(convert(error)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnchorErrorKind {
    InvalidPath,
    DirectoryChanged,
    AlreadyExists,
    WavNotFound,
    Unavailable,
    OutcomeUncertain,
    CreatedUnverified,
}

#[derive(Debug)]
pub struct AnchorError {
    pub kind: AnchorErrorKind,
    pub message: String,
    /// If present, a new empty file might have been created. Never retry with
    /// a different name or remove this path without inspecting recovery state.
    pub possible_file: Option<PathBuf>,
}
impl AnchorError {
    pub fn is_not_found(&self) -> bool {
        self.kind == AnchorErrorKind::WavNotFound
    }

    pub(crate) fn into_audio_open_error<E>(self, convert: impl FnOnce(Self) -> E) -> AudioOpenError<E> {
        if self.is_not_found() {
            AudioOpenError::AudioMissing(convert(self))
        } else {
            AudioOpenError::Other(convert(self))
        }
    }
}
impl std::fmt::Display for AnchorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for AnchorError {}
fn error(
    kind: AnchorErrorKind,
    message: impl Into<String>,
    possible_file: Option<PathBuf>,
) -> AnchorError {
    AnchorError {
        kind,
        message: message.into(),
        possible_file,
    }
}

fn final_path(file: &File) -> Result<PathBuf, AnchorError> {
    let mut buffer = vec![0u16; MAX_PATH_UNITS];
    let count = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle(),
            buffer.as_mut_ptr(),
            buffer.len() as u32,
            VOLUME_NAME_GUID,
        )
    } as usize;
    if count == 0 || count >= buffer.len() {
        return Err(error(
            AnchorErrorKind::Unavailable,
            format!(
                "cannot obtain volume GUID path: {}",
                io::Error::last_os_error()
            ),
            None,
        ));
    }
    Ok(PathBuf::from(std::ffi::OsString::from_wide(
        &buffer[..count],
    )))
}

fn volume_guid(path: &Path) -> Result<String, AnchorError> {
    let text = path.to_str().ok_or_else(|| {
        error(
            AnchorErrorKind::Unavailable,
            "volume GUID path is not Unicode",
            None,
        )
    })?;
    let rest = text.strip_prefix(r"\\?\Volume{").ok_or_else(|| {
        error(
            AnchorErrorKind::Unavailable,
            "path is not backed by a volume GUID",
            None,
        )
    })?;
    let (guid, _) = rest.split_once("}\\").ok_or_else(|| {
        error(
            AnchorErrorKind::Unavailable,
            "invalid volume GUID path",
            None,
        )
    })?;
    if guid.len() != 36
        || !guid.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
    {
        return Err(error(
            AnchorErrorKind::Unavailable,
            "invalid volume GUID",
            None,
        ));
    }
    Ok(format!(r"\\?\Volume{{{}}}\", guid.to_ascii_uppercase()))
}

fn file_identity(file: &File) -> Result<DirectoryIdentity, AnchorError> {
    let mut info = FILE_ID_INFO::default();
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if ok == 0 || info.FileId.Identifier.iter().all(|&byte| byte == 0) {
        return Err(error(
            AnchorErrorKind::Unavailable,
            format!(
                "cannot obtain stable 128-bit file identity: {}",
                io::Error::last_os_error()
            ),
            None,
        ));
    }
    Ok(DirectoryIdentity {
        volume_guid: volume_guid(&final_path(file)?)?,
        volume_serial: info.VolumeSerialNumber,
        file_id: info.FileId.Identifier,
    })
}

/// Check only the lexical form of a local volume GUID path. This accepts a
/// root, directory, or file path and does not prove that the volume exists or
/// that any component is safe to open. The caller must separately validate the
/// local volume, pinned ancestry, leaf identity and operation permissions.
pub fn is_canonical_volume_path(path: &Path) -> bool {
    let Some(text) = path.to_str().filter(|s| !s.is_empty() && s.len() <= MAX_PATH_UNITS) else {
        return false;
    };
    if !path.is_absolute() || text.trim() != text {
        return false;
    }
    let Some(rest) = text.strip_prefix(r"\\?\Volume{") else {
        return false;
    };
    let Some((guid, tail)) = rest.split_once("}\\") else {
        return false;
    };
    if guid.len() != 36 || !guid.bytes().enumerate().all(|(index, byte)| {
        if [8, 13, 18, 23].contains(&index) { byte == b'-' } else { byte.is_ascii_hexdigit() }
    }) {
        return false;
    }
    let mut components = path.components();
    if !matches!(components.next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Verbatim(_)))
        || !matches!(components.next(), Some(Component::RootDir))
    {
        return false;
    }
    if tail.is_empty() {
        return true;
    }
    !tail.contains('/') && tail.split('\\').all(|part| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && !part.ends_with([' ', '.'])
            && !part.chars().any(|ch| {
                ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*')
            })
    })
}

fn validate_directory(path: &Path) -> Result<(), AnchorError> {
    let text = path
        .to_str()
        .filter(|value| !value.is_empty() && value.len() <= MAX_PATH_UNITS)
        .ok_or_else(|| {
            error(
                AnchorErrorKind::InvalidPath,
                "directory path is empty, too long or not Unicode",
                None,
            )
        })?;
    if !path.is_absolute()
        || text.trim() != text
        || text
            .split(['/', '\\'])
            .any(|part| part == "." || part == "..")
    {
        return Err(error(
            AnchorErrorKind::InvalidPath,
            "directory must be an absolute normalized local path",
            None,
        ));
    }
    match path.components().next() {
        Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) => {}
        _ => {
            return Err(error(
                AnchorErrorKind::InvalidPath,
                "network and device paths are not supported",
                None,
            ))
        }
    }
    for component in path.components() {
        if let Component::Normal(name) = component {
            let name = name.to_str().ok_or_else(|| {
                error(
                    AnchorErrorKind::InvalidPath,
                    "directory component is not Unicode",
                    None,
                )
            })?;
            if name.ends_with([' ', '.'])
                || name.chars().any(|ch| {
                    ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*')
                })
            {
                return Err(error(
                    AnchorErrorKind::InvalidPath,
                    "ambiguous directory component",
                    None,
                ));
            }
        }
    }
    Ok(())
}

fn validate_leaf(name: &str, suffix: &str) -> Result<(), AnchorError> {
    let stem = name
        .strip_suffix(suffix)
        .filter(|stem| {
            (1..=8).contains(&stem.len())
                && stem
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        })
        .ok_or_else(|| {
            error(
                AnchorErrorKind::InvalidPath,
                format!("name must be 1–8 uppercase ASCII letters/digits plus {suffix}"),
                None,
            )
        })?;
    if matches!(
        stem,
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
        return Err(error(
            AnchorErrorKind::InvalidPath,
            "WAV name is reserved by Windows",
            None,
        ));
    }
    Ok(())
}

fn validate_existing_wav_leaf(name: &str) -> Result<(), AnchorError> {
    // Bound the UTF-16 count and all subsequent scans even for an untrusted
    // caller-supplied name. Existing recordings may use longer/Unicode names
    // than the deliberately narrow 8.3 names used for new reservations.
    const MAX_LEAF_UNITS: usize = 255;
    let valid = name.len() <= MAX_LEAF_UNITS * 4
        && name.encode_utf16().count() <= MAX_LEAF_UNITS
        && name.get(name.len().saturating_sub(4)..)
            .is_some_and(|extension| extension.eq_ignore_ascii_case(".wav"))
        && !name.chars().any(|ch| {
            ch.is_control() || matches!(ch, '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*')
        });
    if !valid {
        return Err(error(
            AnchorErrorKind::InvalidPath,
            "existing WAV name must be one unambiguous bounded .wav component",
            None,
        ));
    }
    Ok(())
}

/// An open, locked chain of local ordinary directories. Keep it alive until the
/// returned `AnchoredWav` is closed; it denies delete sharing on every ancestor.
pub struct AnchoredDirectory {
    path: PathBuf,
    resolved_guid_directory: PathBuf,
    identity: DirectoryIdentity,
    ancestors: Vec<File>,
    allow_create: bool,
}

impl AnchoredDirectory {
    pub fn open(path: &Path) -> Result<Self, AnchorError> {
        validate_directory(path)?;
        Self::open_inner(path, None, true)
    }

    /// Open a directory for inspecting an existing persisted recording.
    /// Canonical volume GUID paths are supported in addition to drive paths;
    /// no directory obtained through this method authorizes creating files.
    pub(crate) fn open_persisted(path: &Path) -> Result<Self, AnchorError> {
        let expected_volume_root = if is_canonical_volume_path(path) {
            Some(volume_guid(path)?)
        } else {
            validate_directory(path)?;
            None
        };
        Self::open_inner(path, expected_volume_root.as_deref(), false)
    }

    fn open_inner(path: &Path, expected_volume_root: Option<&str>, allow_create: bool) -> Result<Self, AnchorError> {
        let mut current = PathBuf::new();
        let mut ancestors = Vec::new();
        let mut previous: Option<PathBuf> = None;
        for component in path.components() {
            match component {
                Component::Prefix(_) => current.push(component.as_os_str()),
                Component::RootDir | Component::Normal(_) => {
                    current.push(component.as_os_str());
                    if matches!(component, Component::RootDir) {
                        let root: Vec<u16> =
                            current.as_os_str().encode_wide().chain(Some(0)).collect();
                        if !matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3) {
                            return Err(error(
                                AnchorErrorKind::InvalidPath,
                                "directory is not on a confirmed local volume",
                                None,
                            ));
                        }
                    }
                    if ancestors.len() >= MAX_ANCESTORS {
                        return Err(error(
                            AnchorErrorKind::InvalidPath,
                            "directory nesting exceeds limit",
                            None,
                        ));
                    }
                    let dir = OpenOptions::new()
                        .read(true)
                        .access_mode(FILE_READ_ATTRIBUTES | FILE_TRAVERSE)
                        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                        .open(&current)
                        .map_err(|e| {
                            error(
                                AnchorErrorKind::Unavailable,
                                format!("cannot lock directory {}: {e}", current.display()),
                                None,
                            )
                        })?;
                    let metadata = dir.metadata().map_err(|e| {
                        error(
                            AnchorErrorKind::Unavailable,
                            format!("cannot inspect directory: {e}"),
                            None,
                        )
                    })?;
                    if !metadata.is_dir()
                        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                    {
                        return Err(error(
                            AnchorErrorKind::InvalidPath,
                            "directory chain contains a reparse point or non-directory",
                            None,
                        ));
                    }
                    let actual = final_path(&dir)?;
                    if matches!(component, Component::RootDir)
                        && expected_volume_root.is_some_and(|expected| {
                            actual.to_str().is_none_or(|observed| !observed.eq_ignore_ascii_case(expected))
                        })
                    {
                        return Err(error(
                            AnchorErrorKind::DirectoryChanged,
                            "opened volume root does not match the persisted GUID prefix",
                            None,
                        ));
                    }
                    if previous
                        .as_deref()
                        .is_some_and(|parent| actual.parent() != Some(parent))
                    {
                        return Err(error(
                            AnchorErrorKind::DirectoryChanged,
                            "directory chain changed during inspection",
                            None,
                        ));
                    }
                    // Refuse filesystems that cannot identify each ancestor.
                    file_identity(&dir)?;
                    previous = Some(actual);
                    ancestors.push(dir);
                }
                _ => {
                    return Err(error(
                        AnchorErrorKind::InvalidPath,
                        "invalid directory component",
                        None,
                    ))
                }
            }
        }
        let directory = ancestors.last().ok_or_else(|| {
            error(
                AnchorErrorKind::InvalidPath,
                "missing directory handle",
                None,
            )
        })?;
        let identity = file_identity(directory)?;
        let resolved_guid_directory = previous.ok_or_else(|| {
            error(
                AnchorErrorKind::InvalidPath,
                "missing resolved directory path",
                None,
            )
        })?;
        Ok(Self {
            path: path.to_owned(),
            resolved_guid_directory,
            identity,
            ancestors,
            allow_create,
        })
    }

    pub fn identity(&self) -> &DirectoryIdentity {
        &self.identity
    }

    /// GUID path obtained from the pinned directory handle during open. The
    /// reservation and recovery protocol must persist and verify it; this path
    /// alone does not prove identity or guarantee namespace durability.
    pub fn resolved_guid_directory(&self) -> &Path {
        &self.resolved_guid_directory
    }

    /// Consume a previously validated, inspection-only directory anchor and
    /// open one existing ordinary WAV without create, write, or delete access.
    /// The caller must first compare `identity()` with the persisted directory
    /// identity. The leaf's 128-bit ID must match its independently persisted
    /// identity; write/delete sharing remains denied for the reader lifetime.
    ///
    /// This preserves the parent chain while reading and verifies a handle-
    /// derived GUID path and volume identity. Namespace changes controlled by
    /// external/privileged actors, database rollback, cloned volumes and
    /// storage faults still require the higher-level recovery arbiter. Neither
    /// the handle nor its identity proves audio contents or durable capture.
    /// This method can block; never invoke it on a capture callback.
    pub(crate) fn open_existing_wav(
        self,
        name: &str,
        expected_file_id: &[u8; 16],
    ) -> Result<AnchoredReadWav, AnchorError> {
        if expected_file_id.iter().all(|&byte| byte == 0) {
            return Err(error(AnchorErrorKind::InvalidPath, "expected WAV file ID is empty", None));
        }
        self.open_read_wav(name, Some(expected_file_id))
    }

    /// Pin a WAV selected by the trusted desktop file picker. It has no
    /// previous file ID, so only the identity of the file opened now is used.
    pub(crate) fn open_selected_wav(path: &Path) -> Result<AnchoredReadWav, AnchorError> {
        let invalid = || error(AnchorErrorKind::InvalidPath, "expected an absolute WAV path", None);
        if !path.is_absolute() {
            return Err(invalid());
        }
        let directory = path.parent().ok_or_else(invalid)?;
        let name = path.file_name().and_then(|value| value.to_str()).ok_or_else(invalid)?;
        Self::open_persisted(directory)?.open_read_wav(name, None)
    }

    /// Pin a legacy reference by its managed pathname. Old configurations do
    /// not carry a file ID, so this establishes the opened asset's current
    /// identity and prevents changes until the caller finishes using it.
    pub(crate) fn open_managed_golden_wav(
        root: &Path,
        path: &Path,
    ) -> Result<AnchoredReadWav, AnchorError> {
        let invalid_path = || error(
            AnchorErrorKind::InvalidPath,
            "reference WAV must be in the managed committed directory",
            None,
        );
        if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
            return Err(invalid_path());
        }
        let parent_path = path.parent().ok_or_else(invalid_path)?;
        let name = path.file_name().and_then(|value| value.to_str()).ok_or_else(invalid_path)?;
        validate_existing_wav_leaf(name)?;
        let root = std::path::absolute(root)
            .map_err(|cause| error(AnchorErrorKind::Unavailable, cause.to_string(), None))?;
        let root = Self::open_persisted(&root)?;
        let parent = Self::open_persisted(parent_path)?;
        let relative = parent.resolved_guid_directory()
            .strip_prefix(root.resolved_guid_directory()).map_err(|_| invalid_path())?;
        if relative.components().next()
            .and_then(|part| part.as_os_str().to_str())
            .is_some_and(|part| part.eq_ignore_ascii_case("staged"))
        {
            return Err(invalid_path());
        }
        parent.open_read_wav(name, None)
    }

    pub(crate) fn open_read_wav(
        self,
        name: &str,
        expected_file_id: Option<&[u8; 16]>,
    ) -> Result<AnchoredReadWav, AnchorError> {
        validate_existing_wav_leaf(name)?;
        self.open_read_file(name, expected_file_id, true)
    }

    /// Open a previously saved recovery file by its original handle-derived
    /// volume GUID path and separately persisted directory and file identities.
    /// A caller must still verify the JCR checksum and compare its digest and
    /// descriptor with independently persisted recovery records. Identity and
    /// an unkeyed checksum do not establish physical recording authenticity.
    /// This can block and must not run on a capture callback.
    pub fn open_existing_recovery(
        path: &Path,
        expected_directory: &DirectoryIdentity,
        expected_file: &AnchoredFileIdentity,
    ) -> Result<AnchoredReadRecovery, AnchorError> {
        let invalid = || error(AnchorErrorKind::InvalidPath,
            "expected the original canonical recovery GUID path", None);
        if !is_canonical_volume_path(path) {
            return Err(invalid());
        }
        let parent = path.parent().ok_or_else(invalid)?;
        let name = path.file_name().and_then(|value| value.to_str()).ok_or_else(invalid)?;
        validate_leaf(name, ".JCR")?;
        if expected_file.file_id().iter().all(|&byte| byte == 0)
            || expected_file.volume_guid() != expected_directory.volume_guid()
            || expected_file.volume_serial() != expected_directory.volume_serial()
        {
            return Err(invalid());
        }
        let directory = Self::open_persisted(parent)?;
        if directory.identity() != expected_directory
            || directory.resolved_guid_directory() != parent
        {
            return Err(error(AnchorErrorKind::DirectoryChanged,
                "recovery parent path or identity differs from the saved anchor", None));
        }
        let read = directory.open_read_file(name, Some(expected_file.file_id()), false)?;
        let mut standard = FILE_STANDARD_INFO::default();
        let standard_ok = unsafe {
            GetFileInformationByHandleEx(
                read.file.as_raw_handle(),
                FileStandardInfo,
                (&mut standard as *mut FILE_STANDARD_INFO).cast(),
                std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
            )
        };
        if standard_ok == 0 || standard.NumberOfLinks != 1 || standard.DeletePending || standard.Directory {
            return Err(error(AnchorErrorKind::Unavailable,
                "recovery file link count or deletion state cannot be confirmed", None));
        }
        if read.resolved_guid_path != path
            || AnchoredFileIdentity(file_identity(&read.file)?) != *expected_file
        {
            return Err(error(AnchorErrorKind::DirectoryChanged,
                "recovery path or identity differs from the saved file", None));
        }
        Ok(AnchoredReadRecovery {
            file: read,
            directory_identity: expected_directory.clone(),
            file_identity: expected_file.clone(),
        })
    }

    fn open_read_file(
        self,
        name: &str,
        expected_file_id: Option<&[u8; 16]>,
        is_wav: bool,
    ) -> Result<AnchoredReadWav, AnchorError> {
        if self.allow_create {
            return Err(error(
                AnchorErrorKind::InvalidPath,
                "existing WAV reads require an inspection-only directory anchor",
                None,
            ));
        }
        let directory = self.ancestors.last().ok_or_else(|| {
            error(AnchorErrorKind::Unavailable, "pinned recording directory is missing", None)
        })?;
        if file_identity(directory)? != self.identity
            || final_path(directory)? != self.resolved_guid_directory
        {
            return Err(error(
                AnchorErrorKind::DirectoryChanged,
                "pinned recording directory identity changed",
                None,
            ));
        }
        let canonical_path = self.resolved_guid_directory.join(name);
        if !is_canonical_volume_path(&canonical_path) {
            return Err(error(
                AnchorErrorKind::InvalidPath,
                "recording path is not a canonical local volume GUID path",
                None,
            ));
        }
        let file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&canonical_path)
            .map_err(|e| error(
                if is_wav && e.kind() == io::ErrorKind::NotFound {
                    AnchorErrorKind::WavNotFound
                } else {
                    AnchorErrorKind::Unavailable
                },
                format!("cannot open existing WAV for exclusive reading: {e}"),
                None,
            ))?;
        let metadata = file.metadata().map_err(|e| error(
            AnchorErrorKind::Unavailable,
            format!("cannot inspect existing WAV: {e}"),
            None,
        ))?;
        if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(error(
                AnchorErrorKind::InvalidPath,
                "existing WAV is not an ordinary non-reparse file",
                None,
            ));
        }
        let observed_path = final_path(&file)?;
        let observed_identity = file_identity(&file)?;
        if observed_path.parent() != Some(self.resolved_guid_directory.as_path())
            || observed_identity.volume_guid != self.identity.volume_guid
            || observed_identity.volume_serial != self.identity.volume_serial
            || expected_file_id.is_some_and(|expected| observed_identity.file_id != *expected)
            || (expected_file_id.is_none()
                && observed_path.file_name().and_then(|actual| actual.to_str())
                    .is_none_or(|actual| !actual.eq_ignore_ascii_case(name)))
        {
            return Err(error(
                AnchorErrorKind::DirectoryChanged,
                "existing WAV differs from its pinned parent, volume, or expected file ID",
                None,
            ));
        }
        Ok(AnchoredReadWav {
            file,
            resolved_guid_path: observed_path,
            ancestors: self.ancestors.into(),
            len: metadata.len(),
            last_write_time: metadata.last_write_time(),
        })
    }

    /// Consume this directory anchor and exclusively create one empty WAV.
    /// The previously persisted identity must match before the native call.
    pub fn create_wav(
        self,
        name: &str,
        expected: &DirectoryIdentity,
    ) -> Result<AnchoredWav, AnchorError> {
        self.create_native(name, expected, ".WAV", 0)
    }

    /// Create a package-owned asset with authority to discard it by handle
    /// while it is still unbound.
    pub(crate) fn create_package_wav(
        self,
        name: &str,
        expected: &DirectoryIdentity,
    ) -> Result<AnchoredPackageWav, AnchorError> {
        self.create_native(name, expected, ".WAV", DELETE)
            .map(AnchoredPackageWav)
    }

    /// Create an independently named recovery container. The pinned ancestor
    /// handles and no-write/no-delete-sharing policy remain held by the file.
    pub fn create_recovery(
        self,
        name: &str,
        expected: &DirectoryIdentity,
    ) -> Result<AnchoredRecovery, AnchorError> {
        self.create_native(name, expected, ".JCR", 0)
            .map(AnchoredRecovery)
    }

    fn create_native(
        self,
        name: &str,
        expected: &DirectoryIdentity,
        suffix: &str,
        additional_access: u32,
    ) -> Result<AnchoredWav, AnchorError> {
        if !self.allow_create {
            return Err(error(
                AnchorErrorKind::InvalidPath,
                "a persisted-recording directory cannot create new files",
                None,
            ));
        }
        self.create_inner(name, expected, suffix, |out, attributes, status| unsafe {
            NtCreateFile(
                out,
                GENERIC_READ | GENERIC_WRITE | SYNCHRONIZE | additional_access,
                attributes,
                status,
                ptr::null(),
                FILE_ATTRIBUTE_NORMAL,
                FILE_SHARE_READ,
                FILE_CREATE,
                FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT,
                ptr::null(),
                0,
            )
        })
    }

    fn create_inner<F>(
        self,
        name: &str,
        expected: &DirectoryIdentity,
        suffix: &str,
        issue: F,
    ) -> Result<AnchoredWav, AnchorError>
    where
        F: FnOnce(*mut HANDLE, *const OBJECT_ATTRIBUTES, *mut IO_STATUS_BLOCK) -> i32,
    {
        validate_leaf(name, suffix)?;
        let path = self.path.join(name);
        let directory = self.ancestors.last().expect("anchor contains a directory");
        if &self.identity != expected || file_identity(directory)? != self.identity {
            return Err(error(
                AnchorErrorKind::DirectoryChanged,
                "recording directory differs from its persisted reservation",
                None,
            ));
        }
        // This path is derived from the pinned directory handle, not from a
        // drive mapping that may later be changed by another process.
        let recovery_path = final_path(directory)?.join(name);
        let mut wide: Box<[u16]> = name.encode_utf16().collect::<Vec<_>>().into_boxed_slice();
        let name_bytes = u16::try_from(
            wide.len()
                .checked_mul(2)
                .ok_or_else(|| error(AnchorErrorKind::InvalidPath, "WAV name too long", None))?,
        )
        .map_err(|_| error(AnchorErrorKind::InvalidPath, "WAV name too long", None))?;
        let unicode = Box::new(UNICODE_STRING {
            Length: name_bytes,
            MaximumLength: name_bytes,
            Buffer: wide.as_mut_ptr(),
        });
        let attributes = Box::new(OBJECT_ATTRIBUTES {
            Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: directory.as_raw_handle(),
            ObjectName: &*unicode,
            Attributes: OBJ_CASE_INSENSITIVE,
            SecurityDescriptor: ptr::null(),
            SecurityQualityOfService: ptr::null(),
        });
        let mut output = Box::new(ptr::null_mut());
        let mut status_block = Box::new(IO_STATUS_BLOCK::default());
        let status = issue(&mut *output, &*attributes, &mut *status_block);
        // Never inspect an I/O status block or output handle while pending.
        if status == STATUS_PENDING || status > 0 {
            std::mem::forget(output);
            std::mem::forget(status_block);
            std::mem::forget(attributes);
            std::mem::forget(unicode);
            std::mem::forget(wide);
            std::mem::forget(self);
            return Err(error(
                AnchorErrorKind::OutcomeUncertain,
                "native create is pending or informational; close the process and inspect recovery",
                Some(recovery_path),
            ));
        }
        if status < 0 {
            let kind = if status == STATUS_OBJECT_NAME_COLLISION {
                AnchorErrorKind::AlreadyExists
            } else {
                AnchorErrorKind::OutcomeUncertain
            };
            let os_error =
                io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) } as i32);
            let possible_file = (kind != AnchorErrorKind::AlreadyExists).then_some(recovery_path);
            return Err(error(
                kind,
                format!("native exclusive create failed: {os_error}"),
                possible_file,
            ));
        }
        let completion = unsafe { status_block.Anonymous.Status };
        if completion == STATUS_PENDING {
            std::mem::forget(output);
            std::mem::forget(status_block);
            std::mem::forget(attributes);
            std::mem::forget(unicode);
            std::mem::forget(wide);
            std::mem::forget(self);
            return Err(error(
                AnchorErrorKind::OutcomeUncertain,
                "native create completion is pending; inspect recovery after closing",
                Some(recovery_path),
            ));
        }
        let handle = *output;
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(error(
                AnchorErrorKind::OutcomeUncertain,
                "native create returned no usable handle",
                Some(recovery_path),
            ));
        }
        let file = unsafe { File::from_raw_handle(handle) };
        if completion != 0 || status_block.Information != FILE_CREATED {
            return Err(error(
                AnchorErrorKind::CreatedUnverified,
                "native create did not confirm a new file; retained for inspection",
                Some(final_path(&file).unwrap_or(recovery_path)),
            ));
        }
        let (resolved_guid_path, file_identity) =
            match verify_created(&file, directory, name, &self.identity) {
                Ok(location) => location,
                Err(reason) => {
                    return Err(error(
                        AnchorErrorKind::CreatedUnverified,
                        format!("created file could not be verified and was retained: {reason}"),
                        Some(final_path(&file).unwrap_or(recovery_path)),
                    ))
                }
            };
        Ok(AnchoredWav {
            file,
            path,
            resolved_guid_path,
            file_identity,
            directory_identity: self.identity,
            ancestors: self.ancestors,
        })
    }
}

fn verify_created(
    file: &File,
    directory: &File,
    name: &str,
    directory_id: &DirectoryIdentity,
) -> Result<(PathBuf, AnchoredFileIdentity), AnchorError> {
    let metadata = file.metadata().map_err(|e| {
        error(
            AnchorErrorKind::Unavailable,
            format!("cannot inspect created file: {e}"),
            None,
        )
    })?;
    if !metadata.is_file()
        || metadata.len() != 0
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        return Err(error(
            AnchorErrorKind::Unavailable,
            "created target is not an empty ordinary file",
            None,
        ));
    }
    let file_id = file_identity(file)?;
    if file_id.volume_guid != directory_id.volume_guid
        || file_id.volume_serial != directory_id.volume_serial
    {
        return Err(error(
            AnchorErrorKind::DirectoryChanged,
            "created file is on a different volume",
            None,
        ));
    }
    let actual = final_path(file)?;
    let parent = final_path(directory)?;
    if actual.parent() != Some(parent.as_path())
        || actual
            .file_name()
            .and_then(|v| v.to_str())
            .is_none_or(|v| !v.eq_ignore_ascii_case(name))
    {
        return Err(error(
            AnchorErrorKind::DirectoryChanged,
            "created file does not belong to the locked parent/name",
            None,
        ));
    }
    // Verify that the filesystem's resolved 8.3 name is not a different alias.
    let input: Vec<u16> = actual.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut output = vec![0u16; MAX_PATH_UNITS];
    let count =
        unsafe { GetShortPathNameW(input.as_ptr(), output.as_mut_ptr(), output.len() as u32) }
            as usize;
    if count == 0 || count >= output.len() {
        return Err(error(
            AnchorErrorKind::Unavailable,
            format!("cannot verify short path: {}", io::Error::last_os_error()),
            None,
        ));
    }
    let short = PathBuf::from(std::ffi::OsString::from_wide(&output[..count]));
    if short
        .file_name()
        .and_then(|v| v.to_str())
        .is_none_or(|v| !v.eq_ignore_ascii_case(name))
    {
        return Err(error(
            AnchorErrorKind::Unavailable,
            "filesystem assigned a different short name",
            None,
        ));
    }
    let probe = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&short)
        .map_err(|e| {
            error(
                AnchorErrorKind::Unavailable,
                format!("cannot verify resolved short path: {e}"),
                None,
            )
        })?;
    let probe_meta = probe.metadata().map_err(|e| {
        error(
            AnchorErrorKind::Unavailable,
            format!("cannot inspect short path: {e}"),
            None,
        )
    })?;
    if !probe_meta.is_file()
        || probe_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || file_identity(&probe)? != file_id
        || final_path(&probe)? != actual
    {
        return Err(error(
            AnchorErrorKind::DirectoryChanged,
            "short path does not resolve to the created file",
            None,
        ));
    }
    Ok((actual, AnchoredFileIdentity(file_id)))
}

/// The file is dropped before the pinned directory handles. Do not clone the
/// underlying file into a separate lifetime; the parent locks must outlive it.
#[derive(Debug)]
pub struct AnchoredWav {
    file: File,
    path: PathBuf,
    resolved_guid_path: PathBuf,
    file_identity: AnchoredFileIdentity,
    directory_identity: DirectoryIdentity,
    ancestors: Vec<File>,
}
impl AnchoredWav {
    pub fn path(&self) -> &Path {
        &self.path
    }
    /// Resolved path derived from the held file handle; the original drive
    /// letter can later be remapped. Persisting/validating this path still needs
    /// integration with the reservation and manifest schemas.
    pub fn resolved_guid_path(&self) -> &Path {
        &self.resolved_guid_path
    }
    pub fn directory_identity(&self) -> &DirectoryIdentity {
        &self.directory_identity
    }
    pub fn file_identity(&self) -> &AnchoredFileIdentity {
        &self.file_identity
    }
    /// Check that the original logical path currently names this same open
    /// ordinary file beneath the same pinned directory. The check opens only
    /// read-attributes handles and does not read or modify waveform bytes.
    ///
    /// This is a point-in-time observation, not a persistent path binding or
    /// publication authority. Drive mappings may change again immediately;
    /// callers must retain this owner and perform their own arbitration and
    /// final identity checks. It does not prove content or disk durability.
    /// Directory traversal and filesystem calls may block; never invoke it on
    /// an audio callback or another time-critical capture path.
    pub fn verify_logical_location(&self) -> Result<(), AnchorError> {
        self.verify_location(&self.path)
    }

    fn verify_location(&self, logical_path: &Path) -> Result<(), AnchorError> {
        let expected_parent = self.resolved_guid_path.parent().ok_or_else(|| {
            error(AnchorErrorKind::Unavailable, "recording GUID parent is missing", None)
        })?;
        let held_directory = self.ancestors.last().ok_or_else(|| {
            error(AnchorErrorKind::Unavailable, "pinned recording directory is missing", None)
        })?;
        if file_identity(held_directory)? != self.directory_identity
            || final_path(held_directory)? != expected_parent
            || AnchoredFileIdentity(file_identity(&self.file)?) != self.file_identity
            || final_path(&self.file)? != self.resolved_guid_path
        {
            return Err(error(
                AnchorErrorKind::DirectoryChanged,
                "held recording or pinned directory identity changed",
                None,
            ));
        }

        let parent = logical_path.parent().ok_or_else(|| {
            error(AnchorErrorKind::InvalidPath, "logical recording parent is missing", None)
        })?;
        // Retain this independently checked chain through the leaf probe.
        // This also rejects network paths and every ancestor reparse point.
        let observed_directory = AnchoredDirectory::open(parent)?;
        if observed_directory.identity() != &self.directory_identity
            || observed_directory.resolved_guid_directory() != expected_parent
        {
            return Err(error(
                AnchorErrorKind::DirectoryChanged,
                "logical recording path resolves to a different directory",
                None,
            ));
        }
        let probe = OpenOptions::new()
            .read(true)
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(logical_path)
            .map_err(|e| error(
                AnchorErrorKind::Unavailable,
                format!("cannot inspect logical recording path: {e}"),
                None,
            ))?;
        let metadata = probe.metadata().map_err(|e| error(
            AnchorErrorKind::Unavailable,
            format!("cannot inspect logical recording file: {e}"),
            None,
        ))?;
        if !metadata.is_file()
            || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || AnchoredFileIdentity(file_identity(&probe)?) != self.file_identity
            || final_path(&probe)? != self.resolved_guid_path
        {
            return Err(error(
                AnchorErrorKind::DirectoryChanged,
                "logical recording path does not name the held ordinary file",
                None,
            ));
        }
        Ok(())
    }

    pub fn sync_all(&self) -> io::Result<()> {
        self.file.sync_all()
    }
    pub fn set_len(&self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }
    pub fn locked_ancestor_count(&self) -> usize {
        self.ancestors.len()
    }
}
impl Read for AnchoredWav {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        self.file.read(output)
    }
}
impl Write for AnchoredWav {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.file.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}
impl Seek for AnchoredWav {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.file.seek(position)
    }
}

/// Holds delete access obtained at exclusive creation, while withholding
/// write and delete sharing for the file and rename sharing for its parents.
pub(crate) struct AnchoredPackageWav(AnchoredWav);

impl AnchoredPackageWav {
    pub(crate) fn wav(&self) -> &AnchoredWav {
        &self.0
    }

    pub(crate) fn write_chunk(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.0.write_all(bytes)
    }

    pub(crate) fn sync_all(&self) -> io::Result<()> {
        self.0.sync_all()
    }

    pub(crate) fn discard_unbound(self) -> io::Result<()> {
        let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
        // This handle identifies exactly the file created by NtCreateFile.
        // No lookup or reopen by pathname can change the deletion target.
        let ok = unsafe {
            SetFileInformationByHandle(
                self.0.file.as_raw_handle(),
                FileDispositionInfo,
                (&disposition as *const FILE_DISPOSITION_INFO).cast(),
                std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // The delete disposition takes effect when the last handle closes.
        Ok(())
    }
}

/// A read-only WAV handle with the original pinned ancestor chain. The file
/// field drops before its parents; this type deliberately does not expose a
/// writable or clonable underlying handle.
#[derive(Debug)]
pub(crate) struct AnchoredReadWav {
    file: File,
    resolved_guid_path: PathBuf,
    ancestors: std::sync::Arc<[File]>,
    // Observed on the validated handle, which denies write/delete sharing.
    len: u64,
    last_write_time: u64,
}
impl AnchoredReadWav {
    pub(crate) fn wav_stamp(&self) -> Result<(PathBuf, AnchoredWavStamp), AnchorError> {
        let metadata = self.file.metadata().map_err(|e| error(
            AnchorErrorKind::Unavailable, format!("cannot inspect existing WAV: {e}"), None,
        ))?;
        Ok((self.resolved_guid_path.clone(), AnchoredWavStamp {
            identity: AnchoredFileIdentity(file_identity(&self.file)?),
            len: metadata.len(),
            last_write_time: metadata.last_write_time(),
        }))
    }

    /// Retain the exact read-only file object for a process worker. This
    /// duplicate is only a pin: the worker must reopen its own read cursor.
    pub(crate) fn retain_for_offline_worker(&self) -> io::Result<OfflineWavPin> {
        Ok(OfflineWavPin {
            file: self.file.try_clone()?.into(),
            _ancestors: self.ancestors.clone(),
        })
    }

    pub(crate) fn resolved_guid_path(&self) -> &Path {
        &self.resolved_guid_path
    }

    /// Open a second read cursor for this pinned file. Cloning a Windows file
    /// handle would share the cursor with the analysis reader.
    pub(crate) fn reopen(&self) -> Result<Self, AnchorError> {
        let invalid = || error(AnchorErrorKind::InvalidPath, "pinned WAV path is invalid", None);
        let expected = file_identity(&self.file)?;
        let parent = self.resolved_guid_path.parent().ok_or_else(invalid)?;
        let name = self
            .resolved_guid_path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(invalid)?;
        let directory = AnchoredDirectory::open_persisted(parent)?;
        if directory.identity.volume_guid != expected.volume_guid
            || directory.identity.volume_serial != expected.volume_serial
        {
            return Err(error(
                AnchorErrorKind::DirectoryChanged,
                "pinned WAV volume changed",
                None,
            ));
        }
        directory.open_existing_wav(name, &expected.file_id)
    }
}
impl Read for AnchoredReadWav {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        self.file.read(output)
    }
}
impl Seek for AnchoredReadWav {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.file.seek(position)
    }
}

#[derive(Clone)]
pub(crate) struct OfflineWavPin {
    file: std::sync::Arc<File>,
    _ancestors: std::sync::Arc<[File]>,
}

impl OfflineWavPin {
    pub(crate) fn file_bytes(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }
}

impl AsRawHandle for OfflineWavPin {
    fn as_raw_handle(&self) -> std::os::windows::io::RawHandle {
        self.file.as_raw_handle()
    }
}

/// Same pinned-directory and exclusive-create guarantees as `AnchoredWav`,
/// but with a distinct extension so raw recovery containers are not WAVs.
#[derive(Debug)]
pub struct AnchoredRecovery(AnchoredWav);
impl AnchoredRecovery {
    pub fn path(&self) -> &Path {
        self.0.path()
    }
    pub fn resolved_guid_path(&self) -> &Path {
        self.0.resolved_guid_path()
    }
    pub fn directory_identity(&self) -> &DirectoryIdentity {
        self.0.directory_identity()
    }
    pub fn file_identity(&self) -> &AnchoredFileIdentity {
        self.0.file_identity()
    }
    pub fn sync_all(&self) -> io::Result<()> {
        self.0.sync_all()
    }
}
impl Read for AnchoredRecovery {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        self.0.read(output)
    }
}
impl Write for AnchoredRecovery {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}
impl Seek for AnchoredRecovery {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.0.seek(position)
    }
}

/// In-memory identity and metadata of a verified journal. Reopening checks
/// them on the pinned handle without scanning journal contents.
#[derive(Clone)]
pub struct AnchoredJournalStamp {
    path: PathBuf,
    directory: DirectoryIdentity,
    file: AnchoredFileIdentity,
    len: u64,
    last_write_time: u64,
}

impl AnchoredJournalStamp {
    pub fn revalidate(&self) -> Result<(), AnchorError> {
        let journal =
            AnchoredDirectory::open_existing_recovery(&self.path, &self.directory, &self.file)?;
        if journal.file.len != self.len || journal.file.last_write_time != self.last_write_time {
            return Err(error(
                AnchorErrorKind::Unavailable,
                "recovery file length or last-write time differs from the verified journal",
                None,
            ));
        }
        Ok(())
    }
}

/// Read-only JCR pinned together with the exact previously saved identities.
/// It grants no acknowledgement authority and cannot be cloned or written.
pub struct AnchoredReadRecovery {
    file: AnchoredReadWav,
    directory_identity: DirectoryIdentity,
    file_identity: AnchoredFileIdentity,
}
impl AnchoredReadRecovery {
    pub(crate) fn stamp(&self) -> AnchoredJournalStamp {
        AnchoredJournalStamp {
            path: self.resolved_guid_path().to_owned(),
            directory: self.directory_identity.clone(),
            file: self.file_identity.clone(),
            len: self.file.len,
            last_write_time: self.file.last_write_time,
        }
    }

    pub fn resolved_guid_path(&self) -> &Path {
        self.file.resolved_guid_path()
    }
    pub fn directory_identity(&self) -> &DirectoryIdentity {
        &self.directory_identity
    }
    pub fn file_identity(&self) -> &AnchoredFileIdentity {
        &self.file_identity
    }
}
impl Read for AnchoredReadRecovery {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        self.file.read(output)
    }
}
impl Seek for AnchoredReadRecovery {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.file.seek(position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_creation_is_exclusive_and_uses_a_distinct_extension() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let anchor = AnchoredDirectory::open(&directory).unwrap();
        let identity = anchor.identity().clone();
        let mut recovery = anchor.create_recovery("RECOV001.JCR", &identity).unwrap();
        recovery.write_all(b"recovery").unwrap();
        recovery.sync_all().unwrap();
        assert!(recovery
            .resolved_guid_path()
            .to_string_lossy()
            .starts_with(r"\\?\Volume{"));
        assert!(AnchoredDirectory::open(&directory)
            .unwrap()
            .create_recovery("RECOV001.JCR", &identity)
            .is_err());
        assert!(AnchoredDirectory::open(&directory)
            .unwrap()
            .create_recovery("RECOV002.WAV", &identity)
            .is_err());
        assert!(AnchoredDirectory::open(&directory)
            .unwrap()
            .create_wav("RECOV002.JCR", &identity)
            .is_err());
        assert!(!directory.join("RECOV002.JCR").exists());
    }
    use std::fs;

    #[test]
    fn only_final_wav_not_found_is_typed_and_revalidation_checks_the_handle() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let wav = root.join("audio.wav");
        let open_error = |path: &Path| AnchoredDirectory::open_selected_wav(path).err().unwrap();
        let missing = open_error(&wav);
        assert!(missing.is_not_found());
        assert!(missing.to_string().starts_with("cannot open existing WAV for exclusive reading:"));
        assert!(!open_error(&root.join("missing").join("audio.wav")).is_not_found());
        fs::write(&wav, b"old").unwrap();
        let pinned = AnchoredDirectory::open_selected_wav(&wav).unwrap();
        let (path, identity) = pinned.wav_stamp().unwrap();
        drop(pinned);
        assert!(identity.revalidate(&path).unwrap());
        fs::write(&wav, b"changed in place").unwrap();
        assert!(!identity.revalidate(&path).unwrap());
        fs::rename(&wav, root.join("old.wav")).unwrap();
        fs::write(&wav, b"old").unwrap();
        assert!(!identity.revalidate(&path).unwrap());
        fs::remove_file(&wav).unwrap();
        assert!(identity.revalidate(&path).unwrap_err().is_not_found());
        fs::create_dir(&wav).unwrap();
        assert!(!identity.revalidate(&path).unwrap_err().is_not_found());
    }

    #[test]
    fn canonical_volume_path_accepts_only_the_strict_local_guid_namespace() {
        const ROOT: &str = r"\\?\Volume{01234567-89ab-CDEF-0123-456789abcdef}\";
        for text in [
            ROOT,
            r"\\?\Volume{01234567-89ab-CDEF-0123-456789abcdef}\recordings",
            r"\\?\Volume{01234567-89ab-CDEF-0123-456789abcdef}\录音\A.WAV",
        ] {
            assert!(is_canonical_volume_path(Path::new(text)), "{text}");
        }
        for text in [
            r"\\?\Volume{01234567-89ab-CDEF-0123-456789abcdef}",
            r"\\?\volume{01234567-89ab-CDEF-0123-456789abcdef}\a.wav",
            r"\\?\Volume{01234567-89ab-CDEF-0123-456789abcdeg}\a.wav",
            r"\\?\Volume{01234567-89ab-CDEF-01234567-89abcdef}\a.wav",
            r"\\?\Volume{01234567-89ab-CDEF-0123-456789abcdef}\\a.wav",
            r"\\?\Volume{01234567-89ab-CDEF-0123-456789abcdef}\a.wav\",
            r"\\?\Volume{01234567-89ab-CDEF-0123-456789abcdef}\dir\\a.wav",
            r"\\?\Volume{01234567-89ab-CDEF-0123-456789abcdef}\dir\.\a.wav",
            r"\\?\Volume{01234567-89ab-CDEF-0123-456789abcdef}\dir\..\a.wav",
            r"\\?\Volume{01234567-89ab-CDEF-0123-456789abcdef}\dir/a.wav",
            r"\\?\Volume{01234567-89ab-CDEF-0123-456789abcdef}\a.wav.",
            r"\\?\Volume{01234567-89ab-CDEF-0123-456789abcdef}\a.wav ",
            r"\\?\Volume{01234567-89ab-CDEF-0123-456789abcdef}\a.wav::$DATA",
            r"\\?\Volume{01234567-89ab-CDEF-0123-456789abcdef}\a?.wav",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\a.wav",
            r"\\?\UNC\server\share\a.wav",
            r"\\server\share\a.wav",
            r"\\.\C:\a.wav",
        ] {
            assert!(!is_canonical_volume_path(Path::new(text)), "{text}");
            assert!(AnchoredDirectory::open_persisted(Path::new(text)).is_err(), "{text}");
        }
        assert!(!is_canonical_volume_path(Path::new(r"C:\recordings\a.wav")));
        let too_long = format!("{ROOT}{}", "x".repeat(MAX_PATH_UNITS));
        assert!(!is_canonical_volume_path(Path::new(&too_long)));
        let mut non_unicode: Vec<u16> = ROOT.encode_utf16().collect();
        non_unicode.push(0xd800);
        let non_unicode = PathBuf::from(std::ffi::OsString::from_wide(&non_unicode));
        assert!(!is_canonical_volume_path(&non_unicode));
    }

    #[test]
    fn persisted_guid_directory_matches_real_anchor_but_cannot_create_files() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap().join("recordings");
        fs::create_dir(&directory).unwrap();
        let original = AnchoredDirectory::open(&directory).unwrap();
        let expected = original.identity().clone();
        let guid_directory = original.resolved_guid_directory().to_owned();
        assert!(is_canonical_volume_path(&guid_directory));
        assert!(is_canonical_volume_path(&guid_directory.join("EXIST001.WAV")));
        assert!(AnchoredDirectory::open(&guid_directory).is_err());

        let from_guid = AnchoredDirectory::open_persisted(&guid_directory).unwrap();
        assert_eq!(from_guid.identity(), &expected);
        assert_eq!(from_guid.resolved_guid_directory(), guid_directory.as_path());
        assert_eq!(
            from_guid.create_wav("NEW00001.WAV", &expected).unwrap_err().kind,
            AnchorErrorKind::InvalidPath
        );
        assert!(!directory.join("NEW00001.WAV").exists());
        let from_guid = AnchoredDirectory::open_persisted(&guid_directory).unwrap();
        assert_eq!(
            from_guid.create_recovery("NEW00002.JCR", &expected).unwrap_err().kind,
            AnchorErrorKind::InvalidPath
        );
        assert!(!directory.join("NEW00002.JCR").exists());
        let from_drive = AnchoredDirectory::open_persisted(&directory).unwrap();
        assert_eq!(from_drive.identity(), &expected);
        assert_eq!(
            from_drive.create_wav("NEW00003.WAV", &expected).unwrap_err().kind,
            AnchorErrorKind::InvalidPath
        );
        assert!(!directory.join("NEW00003.WAV").exists());

        let volume_root = Path::new(expected.volume_guid());
        let root = AnchoredDirectory::open_persisted(volume_root).unwrap();
        assert_eq!(root.identity().volume_guid(), expected.volume_guid());
        assert_eq!(root.resolved_guid_directory().to_string_lossy().to_ascii_uppercase(),
            expected.volume_guid().to_ascii_uppercase());
    }

    #[test]
    fn persisted_guid_directory_rejects_reparse_ancestry_if_available() {
        use std::os::windows::fs::symlink_dir;

        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let target = directory.join("target");
        let alias = directory.join("alias");
        fs::create_dir(&target).unwrap();
        if let Err(error) = symlink_dir(&target, &alias) {
            eprintln!("symlink creation unavailable on this host; test skipped: {error}");
            return;
        }
        let original = AnchoredDirectory::open(&directory).unwrap();
        let guid_alias = original.resolved_guid_directory().join("alias");
        assert!(is_canonical_volume_path(&guid_alias));
        assert_eq!(AnchoredDirectory::open_persisted(&guid_alias).err().unwrap().kind,
            AnchorErrorKind::InvalidPath);
    }

    #[test]
    fn anchored_existing_wav_pins_identity_and_denies_write_delete_and_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap().join("recordings");
        fs::create_dir(&directory).unwrap();
        let create_anchor = AnchoredDirectory::open(&directory).unwrap();
        let expected_directory = create_anchor.identity().clone();
        let mut writer = create_anchor.create_wav("TOKEN123.WAV", &expected_directory).unwrap();
        writer.write_all(b"original WAV samples").unwrap();
        writer.sync_all().unwrap();
        let guid_path = writer.resolved_guid_path().to_owned();
        let guid_directory = guid_path.parent().unwrap().to_owned();
        let original_identity = writer.file_identity().clone();
        let file_id = *original_identity.file_id();
        let logical_path = directory.join("TOKEN123.WAV");

        // A read that denies write sharing cannot begin while the writer owns
        // the same file, and a creation-capable anchor is not a read permit.
        let inspecting = AnchoredDirectory::open_persisted(&guid_directory).unwrap();
        assert_eq!(inspecting.identity(), &expected_directory);
        assert!(inspecting.open_existing_wav("TOKEN123.WAV", &file_id).is_err());
        let creation_anchor = AnchoredDirectory::open(&directory).unwrap();
        assert_eq!(creation_anchor.open_existing_wav("TOKEN123.WAV", &file_id).unwrap_err().kind,
            AnchorErrorKind::InvalidPath);
        drop(writer);

        let inspecting = AnchoredDirectory::open_persisted(&guid_directory).unwrap();
        assert_eq!(inspecting.identity(), &expected_directory);
        let mut reader = inspecting.open_existing_wav("TOKEN123.WAV", &file_id).unwrap();
        assert_eq!(reader.resolved_guid_path(), guid_path.as_path());
        assert!(OpenOptions::new().write(true).open(&logical_path).is_err());
        assert!(fs::rename(&logical_path, directory.join("MOVED.WAV")).is_err());
        assert!(fs::rename(&directory, directory.with_file_name("moved")).is_err());
        reader.seek(SeekFrom::Start(1)).unwrap();
        let mut independent = reader.reopen().unwrap();
        assert_eq!(independent.resolved_guid_path(), guid_path.as_path());
        let mut prefix = [0; 3];
        independent.read_exact(&mut prefix).unwrap();
        assert_eq!(&prefix, b"ori");
        assert_eq!(reader.stream_position().unwrap(), 1);
        drop(independent);
        reader.seek(SeekFrom::Start(0)).unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"original WAV samples");
        reader.seek(SeekFrom::Start(9)).unwrap();
        let mut middle = [0; 3];
        reader.read_exact(&mut middle).unwrap();
        assert_eq!(&middle, b"WAV");
        drop(reader);

        // Keep the old inode allocated so a replacement must have a different
        // ID; a stale saved ID must never authorize the replacement.
        let preserved = directory.join("PRESERVE.WAV");
        fs::rename(&logical_path, &preserved).unwrap();
        fs::write(&logical_path, b"replacement").unwrap();
        let inspecting = AnchoredDirectory::open_persisted(&guid_directory).unwrap();
        let error = inspecting.open_existing_wav("TOKEN123.WAV", &file_id).unwrap_err();
        assert_eq!(error.kind, AnchorErrorKind::DirectoryChanged);
        assert_eq!(fs::read(&preserved).unwrap(), b"original WAV samples");
        assert_eq!(fs::read(&logical_path).unwrap(), b"replacement");
    }

    #[test]
    fn anchored_existing_wav_supports_safe_legacy_leaf_names_and_rejects_unsafe_ones() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let name = "旧版录音_2026-11-20.wav";
        let path = directory.join(name);
        fs::write(&path, b"legacy WAV samples").unwrap();
        let ordinary = File::open(&path).unwrap();
        let file_id = file_identity(&ordinary).unwrap().file_id;
        drop(ordinary);
        let anchor = AnchoredDirectory::open(&directory).unwrap();
        let expected_directory = anchor.identity().clone();
        let guid_directory = anchor.resolved_guid_directory().to_owned();
        drop(anchor);

        let inspecting = AnchoredDirectory::open_persisted(&guid_directory).unwrap();
        assert_eq!(inspecting.identity(), &expected_directory);
        let mut reader = inspecting.open_existing_wav(name, &file_id).unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"legacy WAV samples");
        drop(reader);

        let too_long = format!("{}.wav", "A".repeat(252));
        for name in [
            "", ".", "..", "../TOKEN.WAV", "DIR\\TOKEN.WAV", "TOKEN.WAV::$DATA",
            "TOKEN.WAV.", "TOKEN.WAV ", "TOKEN?.WAV", "TOKEN.WAV\\", "TOKEN.txt", &too_long,
        ] {
            let inspecting = AnchoredDirectory::open_persisted(&guid_directory).unwrap();
            assert_eq!(inspecting.open_existing_wav(name, &file_id).unwrap_err().kind,
                AnchorErrorKind::InvalidPath, "{name}");
        }
        let inspecting = AnchoredDirectory::open_persisted(&guid_directory).unwrap();
        assert_eq!(inspecting.open_existing_wav(name, &[0; 16]).unwrap_err().kind,
            AnchorErrorKind::InvalidPath);
        let mut inspecting = AnchoredDirectory::open_persisted(&guid_directory).unwrap();
        inspecting.identity.file_id[0] ^= 1;
        assert_eq!(inspecting.open_existing_wav(name, &file_id).unwrap_err().kind,
            AnchorErrorKind::DirectoryChanged);
        assert_eq!(fs::read(path).unwrap(), b"legacy WAV samples");
    }

    #[test]
    fn anchored_existing_wav_does_not_follow_a_leaf_symlink_if_available() {
        use std::os::windows::fs::symlink_file;

        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let original = directory.join("TOKEN123.WAV");
        let alias = directory.join("ALIAS001.WAV");
        fs::write(&original, b"original samples").unwrap();
        if let Err(error) = symlink_file(&original, &alias) {
            eprintln!("symlink creation unavailable on this host; test skipped: {error}");
            return;
        }
        let file = File::open(&original).unwrap();
        let file_id = file_identity(&file).unwrap().file_id;
        drop(file);
        let anchor = AnchoredDirectory::open_persisted(&directory).unwrap();
        assert!(anchor.open_existing_wav("ALIAS001.WAV", &file_id).is_err());
        assert_eq!(fs::read(original).unwrap(), b"original samples");
    }

    #[test]
    fn creates_only_one_empty_file_and_holds_ancestor_locks() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap().join("recordings");
        fs::create_dir(&directory).unwrap();
        let anchor = AnchoredDirectory::open(&directory).unwrap();
        let identity = anchor.identity().clone();
        assert!(anchor
            .resolved_guid_directory()
            .to_string_lossy()
            .starts_with(r"\\?\Volume{"));
        let moved = directory.with_file_name("moved");
        assert!(fs::rename(&directory, &moved).is_err());
        let mut file = anchor.create_wav("TOKEN123.WAV", &identity).unwrap();
        assert!(file.locked_ancestor_count() > 1);
        assert_eq!(file.directory_identity(), &identity);
        assert!(file
            .resolved_guid_path()
            .to_string_lossy()
            .starts_with(r"\\?\Volume{"));
        file.write_all(b"test WAV bytes").unwrap();
        file.sync_all().unwrap();
        let original_id = file.file_identity().clone();
        assert_eq!(
            original_id,
            AnchoredFileIdentity(file_identity(&file.file).unwrap())
        );
        assert!(fs::rename(&directory, &moved).is_err());
        drop(file);
        assert_eq!(
            fs::read(directory.join("TOKEN123.WAV")).unwrap(),
            b"test WAV bytes"
        );
        let other = AnchoredDirectory::open(&directory)
            .unwrap()
            .create_wav("TOKEN124.WAV", &identity)
            .unwrap();
        assert_ne!(other.file_identity(), &original_id);
        drop(other);
        let second = AnchoredDirectory::open(&directory).unwrap();
        assert_eq!(
            second
                .create_wav("TOKEN123.WAV", &identity)
                .unwrap_err()
                .kind,
            AnchorErrorKind::AlreadyExists
        );
        assert_eq!(
            fs::read(directory.join("TOKEN123.WAV")).unwrap(),
            b"test WAV bytes"
        );
    }

    #[test]
    fn logical_location_matches_held_file_without_moving_or_reopening_for_write() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let directory = root.join("recordings");
        let other_directory = root.join("other");
        fs::create_dir(&directory).unwrap();
        fs::create_dir(&other_directory).unwrap();
        let anchor = AnchoredDirectory::open(&directory).unwrap();
        let directory_id = anchor.identity().clone();
        let mut owner = anchor.create_wav("TOKEN123.WAV", &directory_id).unwrap();
        owner.write_all(b"original samples").unwrap();
        owner.sync_all().unwrap();
        owner.seek(SeekFrom::Start(4)).unwrap();

        // The exclusive owner denies new write access. Verification must
        // still work with a read-attributes probe and leave its cursor alone.
        assert!(OpenOptions::new().write(true).open(owner.path()).is_err());
        owner.verify_logical_location().unwrap();
        assert_eq!(owner.stream_position().unwrap(), 4);
        assert_eq!(fs::read(owner.path()).unwrap(), b"original samples");
        assert_eq!(owner.file_identity().volume_guid(), owner.directory_identity().volume_guid());
        assert_eq!(owner.file_identity().volume_serial(), owner.directory_identity().volume_serial());
        assert!(owner.file_identity().file_id().iter().any(|&byte| byte != 0));

        let different_directory_file = other_directory.join("TOKEN123.WAV");
        fs::write(&different_directory_file, b"different directory").unwrap();
        let error = owner.verify_location(&different_directory_file).unwrap_err();
        assert_eq!(error.kind, AnchorErrorKind::DirectoryChanged);
        assert_eq!(fs::read(&different_directory_file).unwrap(), b"different directory");

        let different_leaf = directory.join("TOKEN124.WAV");
        fs::write(&different_leaf, b"different file").unwrap();
        let error = owner.verify_location(&different_leaf).unwrap_err();
        assert_eq!(error.kind, AnchorErrorKind::DirectoryChanged);
        assert_eq!(fs::read(&different_leaf).unwrap(), b"different file");

        // Simulate an incompatible durable identity without changing or
        // replacing either file. The live owner must reject it.
        let saved_identity = owner.file_identity.clone();
        owner.file_identity.0.file_id[0] ^= 1;
        assert_eq!(
            owner.verify_logical_location().unwrap_err().kind,
            AnchorErrorKind::DirectoryChanged
        );
        owner.file_identity = saved_identity;
        owner.verify_logical_location().unwrap();
        assert_eq!(owner.stream_position().unwrap(), 4);
        assert_eq!(fs::read(owner.path()).unwrap(), b"original samples");
        owner.write_all(b"A").unwrap();
        owner.sync_all().unwrap();
        assert_eq!(fs::read(owner.path()).unwrap(), b"origAnal samples");
    }

    #[test]
    fn logical_location_rejects_a_leaf_reparse_point_if_available() {
        use std::os::windows::fs::symlink_file;

        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let anchor = AnchoredDirectory::open(&directory).unwrap();
        let identity = anchor.identity().clone();
        let owner = anchor.create_wav("TOKEN123.WAV", &identity).unwrap();
        let alias = directory.join("ALIAS001.WAV");
        if let Err(error) = symlink_file(owner.path(), &alias) {
            eprintln!("symlink creation unavailable on this host; test skipped: {error}");
            return;
        }
        assert_eq!(owner.verify_location(&alias).unwrap_err().kind, AnchorErrorKind::DirectoryChanged);
        owner.verify_logical_location().unwrap();
    }

    #[test]
    fn changed_directory_or_cloned_volume_identity_is_rejected_before_create() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap().join("original");
        fs::create_dir(&directory).unwrap();
        let anchor = AnchoredDirectory::open(&directory).unwrap();
        let identity = anchor.identity().clone();
        let mut other_volume = identity.clone();
        other_volume.volume_guid = r"\\?\Volume{00000000-0000-0000-0000-000000000001}\".into();
        assert_eq!(
            anchor
                .create_wav("TOKEN123.WAV", &other_volume)
                .unwrap_err()
                .kind,
            AnchorErrorKind::DirectoryChanged
        );
        assert!(!directory.join("TOKEN123.WAV").exists());

        let moved = directory.with_file_name("previous");
        fs::rename(&directory, &moved).unwrap();
        fs::create_dir(&directory).unwrap();
        let replacement = AnchoredDirectory::open(&directory).unwrap();
        assert_eq!(
            replacement
                .create_wav("TOKEN123.WAV", &identity)
                .unwrap_err()
                .kind,
            AnchorErrorKind::DirectoryChanged
        );
        assert!(!directory.join("TOKEN123.WAV").exists());
        assert!(!moved.join("TOKEN123.WAV").exists());
    }

    #[test]
    fn rejects_ambiguous_names_before_any_create() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        for name in [
            "longrecording.wav",
            "token.wav",
            "ABC~1.WAV",
            "A.WAV.",
            "CON.WAV",
            "A.WAV:DATA",
            "../A.WAV",
        ] {
            let anchor = AnchoredDirectory::open(&directory).unwrap();
            let identity = anchor.identity().clone();
            assert_eq!(
                anchor.create_wav(name, &identity).unwrap_err().kind,
                AnchorErrorKind::InvalidPath,
                "{name}"
            );
        }
        assert_eq!(fs::read_dir(directory).unwrap().count(), 0);
    }

    #[test]
    fn post_create_verification_failure_keeps_file_and_reports_handle_path() {
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let anchor = AnchoredDirectory::open(&directory).unwrap();
        let identity = anchor.identity().clone();
        let result = anchor
            .create_inner(
                "TOKEN123.WAV",
                &identity,
                ".WAV",
                |out, attributes, status| unsafe {
                    let result = NtCreateFile(
                        out,
                        GENERIC_READ | GENERIC_WRITE | SYNCHRONIZE,
                        attributes,
                        status,
                        ptr::null(),
                        FILE_ATTRIBUTE_NORMAL,
                        FILE_SHARE_READ,
                        FILE_CREATE,
                        FILE_NON_DIRECTORY_FILE
                            | FILE_SYNCHRONOUS_IO_NONALERT
                            | FILE_OPEN_REPARSE_POINT,
                        ptr::null(),
                        0,
                    );
                    if result == 0 {
                        (*status).Information = 1;
                    } // inject unconfirmed create disposition
                    result
                },
            )
            .unwrap_err();
        assert_eq!(result.kind, AnchorErrorKind::CreatedUnverified);
        assert!(result
            .possible_file
            .unwrap()
            .to_string_lossy()
            .starts_with(r"\\?\Volume{"));
        assert_eq!(
            fs::metadata(directory.join("TOKEN123.WAV")).unwrap().len(),
            0
        );
    }

    #[test]
    fn rejects_directory_reparse_points() {
        use std::os::windows::fs::symlink_dir;
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let real = root.join("real");
        let alias = root.join("alias");
        fs::create_dir(&real).unwrap();
        if let Err(error) = symlink_dir(&real, &alias) {
            eprintln!("symlink creation unavailable on this host; test skipped: {error}");
            return;
        }
        assert_eq!(
            AnchoredDirectory::open(&alias).err().unwrap().kind,
            AnchorErrorKind::InvalidPath
        );
        assert_eq!(fs::read_dir(real).unwrap().count(), 0);
    }

    #[test]
    fn pending_native_create_preserves_all_inputs_until_process_exit() {
        const FLAG: &str = "JINGCHEN_ANCHOR_PENDING_FIXTURE";
        if let Some(root) = std::env::var_os(FLAG) {
            let directory = PathBuf::from(root);
            let anchor = AnchoredDirectory::open(&directory).unwrap();
            let identity = anchor.identity().clone();
            let (send, receive) = std::sync::mpsc::channel();
            let result = anchor.create_inner(
                "TOKEN123.WAV",
                &identity,
                ".WAV",
                move |output, attrs, status| {
                    let output = output as usize;
                    let attrs = attrs as usize;
                    let status = status as usize;
                    std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        unsafe {
                            let attributes = &*(attrs as *const OBJECT_ATTRIBUTES);
                            let unicode = &*attributes.ObjectName;
                            let name = std::slice::from_raw_parts(
                                unicode.Buffer,
                                usize::from(unicode.Length) / 2,
                            );
                            let mut info = FILE_ID_INFO::default();
                            let ok = GetFileInformationByHandleEx(
                                attributes.RootDirectory,
                                FileIdInfo,
                                (&mut info as *mut FILE_ID_INFO).cast(),
                                std::mem::size_of::<FILE_ID_INFO>() as u32,
                            );
                            (*(status as *mut IO_STATUS_BLOCK)).Anonymous.Status = 0;
                            *(output as *mut HANDLE) = ptr::null_mut();
                            send.send((String::from_utf16(name).unwrap(), ok != 0))
                                .unwrap();
                        }
                    });
                    STATUS_PENDING
                },
            );
            assert_eq!(result.unwrap_err().kind, AnchorErrorKind::OutcomeUncertain);
            assert_eq!(
                receive
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .unwrap(),
                ("TOKEN123.WAV".into(), true)
            );
            assert!(!directory.join("TOKEN123.WAV").exists());
            std::process::exit(88);
        }
        let temp = tempfile::tempdir().unwrap();
        let directory = fs::canonicalize(temp.path()).unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact").arg("anchored_wav::tests::pending_native_create_preserves_all_inputs_until_process_exit")
            .env(FLAG, &directory).output().unwrap();
        assert_eq!(
            result.status.code(),
            Some(88),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(!directory.join("TOKEN123.WAV").exists());
    }
}
