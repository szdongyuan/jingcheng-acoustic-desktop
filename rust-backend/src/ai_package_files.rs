//! Windows storage for `.dy` program bundles. A staged tree has a fresh name
//! and is never edited in place after it has been bound in the database.

use crate::ai_runtime::{command_line, executable_path, split_entrypoint};
use jingchen_backend::anchored_wav::AnchoredDirectory;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::mem::size_of;
use std::os::windows::{
    ffi::OsStrExt,
    fs::{MetadataExt, OpenOptionsExt},
    io::{AsRawHandle, FromRawHandle},
};
use std::path::{Component, Path, PathBuf, Prefix};
use std::ptr::{null, null_mut};
use std::sync::Arc;
use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    NtCreateFile, FILE_CREATE, FILE_DIRECTORY_FILE, FILE_OPEN_REPARSE_POINT,
    FILE_SYNCHRONOUS_IO_NONALERT,
};
use windows_sys::Win32::Foundation::{
    RtlNtStatusToDosError, HANDLE, INVALID_HANDLE_VALUE, OBJ_CASE_INSENSITIVE, UNICODE_STRING,
};
use windows_sys::Win32::Globalization::{CompareStringOrdinal, CSTR_EQUAL, CSTR_LESS_THAN};
use windows_sys::Win32::Storage::FileSystem::{
    FileBasicInfo, FileDispositionInfo, FileIdInfo, GetFileInformationByHandleEx,
    GetFinalPathNameByHandleW, SetFileInformationByHandle, DELETE, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_BASIC_INFO, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, SYNCHRONIZE, VOLUME_NAME_DOS,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

// Match the v1 ZIP's limits. The ZIP layer also accounts for the non-program entries.
const MAX_ENTRIES: usize = 50_000;
const MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_RELATIVE_UNITS: usize = 240 - "ai/package/".len();

pub(crate) struct StagedPackage {
    directory: Directory,
    path: PathBuf,
    owned: RefCell<OwnedEntries>,
    retained: bool,
    _root: AnchoredDirectory,
}

#[derive(Default)]
struct OwnedEntries {
    paths: BTreeMap<String, (FileId, bool)>,
    ids: HashSet<FileId>,
}

impl OwnedEntries {
    fn insert(&mut self, relative: String, file: &File, directory: bool) -> io::Result<()> {
        let id = file_id(file)?;
        self.ids.insert(id);
        self.paths.insert(relative, (id, directory));
        Ok(())
    }
}

impl StagedPackage {
    pub(crate) fn create(root: &Path) -> io::Result<Self> {
        let root = ensure_root(root)?;
        let root_directory = Directory::from_anchor(&root)?;
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(|error| io::Error::other(error.to_string()))?;
        let name = format!("v1-{:032x}", u128::from_le_bytes(random));
        let directory = root_directory.create_child(&name)?;
        let path = match dos_path(&directory.handle) {
            Ok(path) => path,
            Err(error) => {
                let _ = mark_delete(&directory.handle);
                return Err(error);
            }
        };
        Ok(Self {
            directory,
            path,
            owned: RefCell::new(OwnedEntries::default()),
            retained: false,
            _root: root,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn create_file(&self, relative: &str) -> io::Result<File> {
        let (parents, name) = split_relative(relative)?;
        let mut owned = self.owned.borrow_mut();
        let mut chain = Vec::new();
        let mut prefix = String::new();
        for part in parents.split('/').filter(|part| !part.is_empty()) {
            append_component(&mut prefix, part);
            let parent = chain.last().unwrap_or(&self.directory);
            let child = if let Some(&(id, true)) = owned.paths.get(&prefix) {
                let child = parent.open_child(part)?;
                if file_id(&child.handle)? != id {
                    return Err(invalid("AI 暂存目录在解包期间发生变化"));
                }
                child
            } else {
                let child = parent.create_child(part)?;
                owned.insert(prefix.clone(), &child.handle, true)?;
                child
            };
            chain.push(child);
        }
        let parent = chain.last().unwrap_or(&self.directory);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(parent.path.join(name))?;
        check_kind(&file, false)?;
        owned.insert(relative.to_owned(), &file, false)?;
        Ok(file)
    }

    pub(crate) fn relocate_entrypoint(
        &self,
        entrypoint: &str,
        source_package_dir: &str,
    ) -> io::Result<String> {
        let mut argv = split_entrypoint(entrypoint)?;
        let source = AbsolutePath::parse(source_package_dir);
        let program = executable_path(&argv[0])?;
        if let Some(relative) = in_package(&source, program.as_os_str()) {
            self.check_member(&relative, true)?;
            argv[0] = member_path(&self.path, &relative).into_os_string();
        } else if !program.is_absolute() {
            // A bare interpreter name remains external when the bundle has
            // no matching executable. A relative path explicitly names a
            // bundle file, so a missing member has no portable fallback.
            let (relative, explicit) = relative_executable(&program)?;
            match self.check_member(&relative, true) {
                Ok(()) => argv[0] = member_path(&self.path, &relative).into_os_string(),
                Err(error) if error.kind() == io::ErrorKind::NotFound && !explicit => {}
                Err(error) => return Err(error),
            }
        }
        for argument in &mut argv[1..] {
            if let Some(relative) = in_package(&source, argument) {
                self.check_member(&relative, false)?;
                *argument = member_path(&self.path, &relative).into_os_string();
            } else if let Some((key, value)) = argument.to_str().and_then(path_option) {
                if let Some(relative) = in_package(&source, OsStr::new(value)) {
                    self.check_member(&relative, false)?;
                    let mut relocated = OsString::from(key);
                    relocated.push("=");
                    relocated.push(member_path(&self.path, &relative));
                    *argument = relocated;
                }
            }
        }
        let command = command_line(&argv)?;
        String::from_utf16(&command[..command.len() - 1])
            .map_err(|_| invalid("AI 启动命令包含无法保存的 Unicode 字符"))
    }

    fn check_member(&self, relative: &str, executable: bool) -> io::Result<()> {
        if relative.is_empty() && !executable {
            return Ok(());
        }
        let (parents, name) = split_relative(relative)?;
        let chain = lock_parents(&self.directory, parents)?;
        let parent = chain.last().unwrap_or(&self.directory);
        let file = open_attributes(&parent.path.join(name), false)?;
        let metadata = file.metadata()?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || (executable && !metadata.is_file())
            || !self.owned.borrow().ids.contains(&file_id(&file)?)
        {
            return Err(invalid("AI 启动命令引用了不属于程序包的文件或目录"));
        }
        Ok(())
    }

    pub(crate) fn retain(mut self) {
        self.retained = true;
    }
}

impl Drop for StagedPackage {
    fn drop(&mut self) {
        if self.retained {
            return;
        }
        for (relative, &(expected, directory)) in self.owned.get_mut().paths.iter().rev() {
            let Some((parents, name)) = split_relative(relative).ok() else {
                continue;
            };
            let Ok(chain) = lock_parents(&self.directory, parents) else {
                continue;
            };
            let parent = chain.last().unwrap_or(&self.directory);
            let Ok(file) = open_attributes(&parent.path.join(name), true) else {
                continue;
            };
            if check_kind(&file, directory).is_ok() && file_id(&file).ok() == Some(expected) {
                let _ = mark_delete(&file);
            }
        }
        // Native removal fails if anything we did not create remains here.
        let _ = mark_delete(&self.directory.handle);
    }
}

pub(crate) struct ProgramSources {
    directory: Directory,
    path: PathBuf,
    files: Vec<(String, u64)>,
    stamps: Vec<FileStamp>,
    _root: AnchoredDirectory,
}

impl ProgramSources {
    pub(crate) fn inspect(package_dir: &Path, cancelled: &dyn Fn() -> bool) -> io::Result<Self> {
        check_cancelled(cancelled)?;
        let root = open_anchor(package_dir)?;
        let directory = Directory::from_anchor(&root)?;
        Self::catalog(root, directory, None, cancelled)
    }

    pub(crate) fn collect(
        package_dir: &Path,
        target: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> io::Result<Self> {
        check_cancelled(cancelled)?;
        let root = open_anchor(package_dir)?;
        let directory = Directory::from_anchor(&root)?;
        let target_parent = target
            .parent()
            .ok_or_else(|| invalid("AI 归档没有目标目录"))?;
        let target_name = target
            .file_name()
            .and_then(OsStr::to_str)
            .filter(|name| valid_component(name))
            .ok_or_else(|| invalid("AI 归档目标文件名无效"))?;
        let target_anchor = open_anchor(target_parent)?;
        let target_directory = target_anchor.resolved_guid_directory();
        if is_same_or_child(target_directory, &directory.path) {
            return Err(invalid("请选择 AI 程序目录以外的导出位置"));
        }
        let existing_target = match open_attributes(&target_directory.join(target_name), false) {
            Ok(file) => {
                check_kind(&file, false)?;
                Some(file_id(&file)?)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        Self::catalog(root, directory, existing_target, cancelled)
    }

    fn catalog(
        root: AnchoredDirectory,
        directory: Directory,
        existing_target: Option<FileId>,
        cancelled: &dyn Fn() -> bool,
    ) -> io::Result<Self> {
        let path = dos_path(&directory.handle)?;
        let mut catalog = Catalog::default();
        catalog.visit(&directory, "", existing_target, cancelled)?;
        if catalog.files.is_empty() {
            return Err(invalid("AI 程序目录没有可打包的文件"));
        }
        catalog
            .files
            .sort_unstable_by(|left, right| left.0.cmp(&right.0));
        let (files, stamps) = catalog
            .files
            .into_iter()
            .map(|(relative, stamp)| ((relative, stamp.bytes), stamp))
            .unzip();
        Ok(Self {
            directory,
            path,
            files,
            stamps,
            _root: root,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn files(&self) -> &[(String, u64)] {
        &self.files
    }

    pub(crate) fn open(&self, relative: &str) -> io::Result<File> {
        let index = self
            .files
            .binary_search_by(|(name, _)| name.as_str().cmp(relative))
            .map_err(|_| invalid("AI 程序文件不在已核对的导出清单中"))?;
        let (parents, name) = split_relative(relative)?;
        let chain = lock_parents(&self.directory, parents)?;
        let parent = chain.last().unwrap_or(&self.directory);
        let file = open_read(parent, name)?;
        if FileStamp::read(&file)? != self.stamps[index] {
            return Err(invalid("AI 程序文件在导出期间发生变化"));
        }
        Ok(file)
    }
}

#[derive(Default)]
struct Catalog {
    nodes: usize,
    bytes: u64,
    files: Vec<(String, FileStamp)>,
}

impl Catalog {
    fn visit(
        &mut self,
        directory: &Directory,
        prefix: &str,
        existing_target: Option<FileId>,
        cancelled: &dyn Fn() -> bool,
    ) -> io::Result<()> {
        let mut children = Vec::new();
        for item in fs::read_dir(&directory.path)? {
            check_cancelled(cancelled)?;
            if self.nodes >= MAX_ENTRIES {
                return Err(invalid("AI 程序文件和目录数量超出配置包限制"));
            }
            self.nodes += 1;
            let item = item?;
            let name = item
                .file_name()
                .into_string()
                .map_err(|_| invalid("AI 程序文件名不是有效 Unicode"))?;
            let mut relative = prefix.to_owned();
            append_component(&mut relative, &name);
            split_relative(&relative)?;
            let name_wide: Vec<u16> = name.encode_utf16().collect();
            children.push((name_wide, name, relative, item.file_type()?.is_dir()));
        }
        children.sort_unstable_by(|a, b| windows_order(&a.0, &b.0));
        if children
            .windows(2)
            .any(|pair| windows_order(&pair[0].0, &pair[1].0) == Ordering::Equal)
        {
            return Err(invalid("AI 程序目录包含 Windows 同名路径"));
        }
        for (_, name, relative, is_directory) in children {
            check_cancelled(cancelled)?;
            if is_directory {
                let child = directory.open_child(&name)?;
                self.visit(&child, &relative, existing_target, cancelled)?;
            } else {
                let file = open_read(directory, &name)?;
                let stamp = FileStamp::read(&file)?;
                if Some(stamp.id) == existing_target {
                    return Err(invalid("导出目标引用了 AI 程序源文件"));
                }
                self.bytes = self
                    .bytes
                    .checked_add(stamp.bytes)
                    .filter(|&bytes| bytes <= MAX_BYTES)
                    .ok_or_else(|| invalid("AI 程序大小超出配置包限制"))?;
                self.files.push((relative, stamp));
            }
        }
        Ok(())
    }
}

struct Directory {
    handle: Arc<File>,
    // This path is reachable through the held local-volume anchor and parent locks.
    path: PathBuf,
}

impl Directory {
    fn from_anchor(anchor: &AnchoredDirectory) -> io::Result<Self> {
        let directory = Self::open(anchor.resolved_guid_directory().to_owned())?;
        let id = file_id(&directory.handle)?;
        if id.volume != anchor.identity().volume_serial() || &id.file != anchor.identity().file_id()
        {
            return Err(invalid("AI 程序目录身份发生变化"));
        }
        Ok(directory)
    }

    fn open(path: PathBuf) -> io::Result<Self> {
        let handle = OpenOptions::new()
            .access_mode(FILE_TRAVERSE | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)?;
        check_kind(&handle, true)?;
        Ok(Self {
            handle: Arc::new(handle),
            path,
        })
    }

    fn open_child(&self, name: &str) -> io::Result<Self> {
        Self::open(self.path.join(name))
    }

    fn create_child(&self, name: &str) -> io::Result<Self> {
        // Create and lock the exact new directory in one call. FILE_CREATE
        // cannot select an existing name, short-name alias or reparse point.
        let mut wide: Vec<u16> = name.encode_utf16().collect();
        let length = u16::try_from(wide.len() * 2).map_err(|_| invalid("AI 目录名过长"))?;
        let mut request = Box::new(DirectoryCreate {
            _parent: Arc::clone(&self.handle),
            name: UNICODE_STRING {
                Length: length,
                MaximumLength: length,
                Buffer: wide.as_mut_ptr(),
            },
            wide,
            attributes: OBJECT_ATTRIBUTES::default(),
            status: IO_STATUS_BLOCK::default(),
            output: null_mut(),
        });
        request.attributes = OBJECT_ATTRIBUTES {
            Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: self.handle.as_raw_handle(),
            ObjectName: &request.name,
            Attributes: OBJ_CASE_INSENSITIVE,
            SecurityDescriptor: null(),
            SecurityQualityOfService: null(),
        };
        let status = unsafe {
            NtCreateFile(
                &mut request.output,
                FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE | DELETE,
                &request.attributes,
                &mut request.status,
                null(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                FILE_CREATE,
                FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
                null(),
                0,
            )
        };
        if status < 0 {
            return Err(io::Error::from_raw_os_error(
                unsafe { RtlNtStatusToDosError(status) } as i32,
            ));
        }
        if status != 0 || unsafe { request.status.Anonymous.Status } > 0 {
            // Synchronous creation should never be pending. If a filesystem
            // cannot vouch for completion, retain its arguments and any directory.
            std::mem::forget(request);
            return Err(io::Error::other("AI 暂存目录创建结果待核对"));
        }
        let output = request.output;
        if output.is_null() || output == INVALID_HANDLE_VALUE {
            return Err(io::Error::other("AI 暂存目录没有有效的创建句柄"));
        }
        let handle = unsafe { File::from_raw_handle(output) };
        const FILE_CREATED: usize = 2;
        if unsafe { request.status.Anonymous.Status } != 0
            || request.status.Information != FILE_CREATED
        {
            return Err(io::Error::other("AI 暂存目录未确认独占创建"));
        }
        check_kind(&handle, true)?;
        Ok(Self {
            handle: Arc::new(handle),
            path: self.path.join(name),
        })
    }
}

struct DirectoryCreate {
    _parent: Arc<File>,
    name: UNICODE_STRING,
    #[allow(dead_code)] // Owns the memory referenced by `name` through completion.
    wide: Vec<u16>,
    attributes: OBJECT_ATTRIBUTES,
    status: IO_STATUS_BLOCK,
    output: HANDLE,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
struct FileId {
    volume: u64,
    file: [u8; 16],
}

fn file_id(file: &File) -> io::Result<FileId> {
    let mut id = FILE_ID_INFO::default();
    checked(unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&mut id as *mut FILE_ID_INFO).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    })?;
    Ok(FileId {
        volume: id.VolumeSerialNumber,
        file: id.FileId.Identifier,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileStamp {
    id: FileId,
    bytes: u64,
    changed: i64,
    written: i64,
}

impl FileStamp {
    fn read(file: &File) -> io::Result<Self> {
        let mut info = FILE_BASIC_INFO::default();
        checked(unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileBasicInfo,
                (&mut info as *mut FILE_BASIC_INFO).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            )
        })?;
        Ok(Self {
            id: file_id(file)?,
            bytes: file.metadata()?.len(),
            changed: info.ChangeTime,
            written: info.LastWriteTime,
        })
    }
}

fn open_anchor(path: &Path) -> io::Result<AnchoredDirectory> {
    AnchoredDirectory::open(path).map_err(io::Error::other)
}

fn ensure_root(path: &Path) -> io::Result<AnchoredDirectory> {
    match fs::symlink_metadata(path) {
        Ok(_) => open_anchor(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound && path.is_absolute() => {
            let name = path
                .file_name()
                .and_then(OsStr::to_str)
                .filter(|name| valid_component(name))
                .ok_or_else(|| invalid("AI 程序存储目录名无效"))?;
            let parent = path
                .parent()
                .ok_or_else(|| invalid("AI 程序存储没有上级目录"))?;
            let anchor = ensure_root(parent)?;
            match fs::create_dir(anchor.resolved_guid_directory().join(name)) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
            open_anchor(path)
        }
        Err(error) => Err(error),
    }
}

fn lock_parents(root: &Directory, relative: &str) -> io::Result<Vec<Directory>> {
    let mut chain = Vec::new();
    for part in relative.split('/').filter(|part| !part.is_empty()) {
        let directory = chain.last().unwrap_or(root).open_child(part)?;
        chain.push(directory);
    }
    Ok(chain)
}

fn open_read(parent: &Directory, name: &str) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(parent.path.join(name))?;
    check_kind(&file, false)?;
    Ok(file)
}

fn open_attributes(path: &Path, delete: bool) -> io::Result<File> {
    let access = FILE_READ_ATTRIBUTES | if delete { DELETE } else { 0 };
    let mut share = FILE_SHARE_READ | FILE_SHARE_WRITE;
    if !delete {
        share |= FILE_SHARE_DELETE;
    }
    OpenOptions::new()
        .access_mode(access)
        .share_mode(share)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

fn check_kind(file: &File, directory: bool) -> io::Result<()> {
    let metadata = file.metadata()?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (directory && !metadata.is_dir())
        || (!directory && !metadata.is_file())
    {
        return Err(invalid("AI 程序包包含链接或特殊文件"));
    }
    Ok(())
}

fn mark_delete(file: &File) -> io::Result<()> {
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    checked(unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            (&disposition as *const FILE_DISPOSITION_INFO).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    })
}

fn dos_path(file: &File) -> io::Result<PathBuf> {
    let mut buffer = vec![0u16; 512];
    loop {
        let units = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                VOLUME_NAME_DOS,
            )
        } as usize;
        if units == 0 {
            return Err(io::Error::last_os_error());
        }
        if units < buffer.len() {
            let path = String::from_utf16(&buffer[..units])
                .map_err(|_| invalid("AI 目录路径不是有效 Unicode"))?;
            if units < 260 {
                if let Some(plain) = path.strip_prefix(r"\\?\") {
                    if matches!(Path::new(plain).components().next(),
                        Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_)))
                    {
                        return Ok(PathBuf::from(plain));
                    }
                }
            }
            return Ok(PathBuf::from(path));
        }
        if units >= 32_768 {
            return Err(invalid("AI 程序目录路径过长"));
        }
        buffer.resize(units + 1, 0);
    }
}

fn split_relative(path: &str) -> io::Result<(&str, &str)> {
    if path.encode_utf16().count() > MAX_RELATIVE_UNITS
        || path.split('/').any(|part| !valid_component(part))
    {
        return Err(invalid("AI 程序包路径无效或过长"));
    }
    Ok(path.rsplit_once('/').unwrap_or(("", path)))
}

fn valid_component(name: &str) -> bool {
    if name.is_empty()
        || name.ends_with(['.', ' '])
        || name.chars().any(|value| {
            value.is_control()
                || matches!(value, '\\' | '/' | '<' | '>' | ':' | '"' | '|' | '?' | '*')
        })
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end()
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|number| {
            matches!(
                number,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

fn append_component(relative: &mut String, part: &str) {
    if !relative.is_empty() {
        relative.push('/');
    }
    relative.push_str(part);
}

fn member_path(root: &Path, relative: &str) -> PathBuf {
    let mut path = root.to_owned();
    for part in relative.split('/').filter(|part| !part.is_empty()) {
        path.push(part);
    }
    path
}

fn windows_order(left: &[u16], right: &[u16]) -> Ordering {
    let order = unsafe {
        CompareStringOrdinal(
            left.as_ptr(),
            left.len() as i32,
            right.as_ptr(),
            right.len() as i32,
            1,
        )
    };
    match order {
        CSTR_LESS_THAN => Ordering::Less,
        CSTR_EQUAL => Ordering::Equal,
        // All inputs are validated UTF-16 paths of bounded length.
        0 => left.cmp(right),
        _ => Ordering::Greater,
    }
}

fn windows_eq(left: &OsStr, right: &OsStr) -> bool {
    let left: Vec<u16> = left.encode_wide().collect();
    let right: Vec<u16> = right.encode_wide().collect();
    windows_order(&left, &right) == Ordering::Equal
}

fn is_same_or_child(path: &Path, ancestor: &Path) -> bool {
    let mut path = path.components();
    ancestor.components().all(|parent| {
        path.next()
            .is_some_and(|child| windows_eq(parent.as_os_str(), child.as_os_str()))
    })
}

struct AbsolutePath {
    volume: OsString,
    parts: Vec<OsString>,
}

impl AbsolutePath {
    fn parse(path: &str) -> Option<Self> {
        let path = path.replace('/', "\\");
        let mut components = Path::new(&path).components();
        let Component::Prefix(prefix) = components.next()? else {
            return None;
        };
        let (volume, verbatim) = match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => (
                OsString::from(format!("{}:", char::from(letter))),
                matches!(prefix.kind(), Prefix::VerbatimDisk(_)),
            ),
            Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                let mut volume = OsString::from(r"\\");
                volume.push(server);
                volume.push("\\");
                volume.push(share);
                (volume, matches!(prefix.kind(), Prefix::VerbatimUNC(_, _)))
            }
            _ => return None,
        };
        if components.next()? != Component::RootDir {
            return None;
        }
        let mut parts = Vec::new();
        for component in components {
            match component {
                Component::Normal(part) => parts.push(part.to_owned()),
                Component::CurDir if !verbatim => {}
                Component::ParentDir if !verbatim => {
                    parts.pop()?;
                }
                _ => return None,
            }
        }
        Some(Self { volume, parts })
    }
}

fn in_package(source: &Option<AbsolutePath>, path: &OsStr) -> Option<String> {
    let source = source.as_ref()?;
    let path = AbsolutePath::parse(path.to_str()?)?;
    let relative = path.parts.get(source.parts.len()..)?;
    if !windows_eq(&path.volume, &source.volume)
        || !path
            .parts
            .iter()
            .zip(&source.parts)
            .all(|(a, b)| windows_eq(a, b))
    {
        return None;
    }
    relative
        .iter()
        .map(|part| part.to_str())
        .collect::<Option<Vec<_>>>()
        .map(|parts| parts.join("/"))
}

fn relative_executable(program: &Path) -> io::Result<(String, bool)> {
    let mut relative = String::new();
    let mut explicit = false;
    for component in program.components() {
        match component {
            Component::CurDir => explicit = true,
            Component::Normal(part) => {
                explicit |= !relative.is_empty();
                append_component(
                    &mut relative,
                    part.to_str().ok_or_else(|| invalid("AI 入口程序名无效"))?,
                );
            }
            _ => return Err(invalid("AI 相对入口程序须位于随包目录内")),
        }
    }
    split_relative(&relative)?;
    Ok((relative, explicit))
}

fn path_option(argument: &str) -> Option<(&str, &str)> {
    let (key, value) = argument.split_once('=')?;
    let name = key.strip_prefix("--")?;
    (name
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_')))
    .then_some((key, value))
}

fn checked(value: i32) -> io::Result<()> {
    if value == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn check_cancelled(cancelled: &dyn Fn() -> bool) -> io::Result<()> {
    if cancelled() {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "AI 程序包导出已取消",
        ))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn write(stage: &StagedPackage, path: &str) {
        stage
            .create_file(path)
            .unwrap()
            .write_all(b"fixture")
            .unwrap();
    }

    #[test]
    fn staged_programs_use_owned_paths_and_discard_only_exact_entries() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().join("data").join("ai_toolchains");
        let stage = StagedPackage::create(&root).unwrap();
        let directory = stage.path().to_owned();
        write(&stage, "models/data.bin");
        write(&stage, "models/second.bin");
        for path in [
            "../other.bin",
            "models/data.bin:stream",
            "AUX.txt",
            "models/dir./model",
        ] {
            assert!(stage.create_file(path).is_err(), "{path}");
        }
        assert!(stage.create_file("models/data.bin").is_err());
        drop(stage);
        assert!(!directory.exists());

        let stage = StagedPackage::create(&root).unwrap();
        let directory = stage.path().to_owned();
        write(&stage, "engine.exe");
        fs::rename(directory.join("engine.exe"), directory.join("moved.exe")).unwrap();
        fs::write(directory.join("engine.exe"), b"different file").unwrap();
        drop(stage);
        assert_eq!(
            fs::read(directory.join("engine.exe")).unwrap(),
            b"different file"
        );
        assert_eq!(fs::read(directory.join("moved.exe")).unwrap(), b"fixture");
    }

    #[test]
    fn relocated_argv_preserves_literals_and_requires_actual_bundled_members() {
        let folder = tempfile::tempdir().unwrap();
        let managed = folder.path().join("受管 目录");
        let stage = StagedPackage::create(&managed).unwrap();
        write(&stage, "bin/engine.exe");
        write(&stage, "models/规格.json");
        let original_root = r"D:\发布 包";
        let original = r#""d:/发布 包/bin/engine.exe" "D:\发布 包" "--model=D:\发布 包\models\规格.json" "C:\external setup\other.json" "D:\发布 包2\file" """#;
        let mut expected = vec![
            stage.path().join(r"bin\engine.exe").into_os_string(),
            stage.path().as_os_str().to_owned(),
            OsString::from(format!(
                "--model={}",
                stage.path().join(r"models\规格.json").display()
            )),
            OsString::from(r"C:\external setup\other.json"),
            OsString::from(r"D:\发布 包2\file"),
            OsString::new(),
        ];
        let command = stage.relocate_entrypoint(original, original_root).unwrap();
        assert_eq!(split_entrypoint(&command).unwrap(), expected);

        let command = stage
            .relocate_entrypoint(r".\bin\engine.exe", original_root)
            .unwrap();
        assert_eq!(
            split_entrypoint(&command).unwrap(),
            expected.drain(..1).collect::<Vec<_>>()
        );

        let command = stage
            .relocate_entrypoint(
                r#""C:\Trusted Python\python.exe" -u "D:\发布 包\models\规格.json""#,
                original_root,
            )
            .unwrap();
        let argv = split_entrypoint(&command).unwrap();
        assert_eq!(argv[0], r"C:\Trusted Python\python.exe");
        assert_eq!(argv[2], stage.path().join(r"models\规格.json").as_os_str());
        assert!(stage
            .relocate_entrypoint(r"python --silent", original_root)
            .is_ok());
        assert!(stage
            .relocate_entrypoint(r#"python "D:\发布 包\models\missing.json""#, original_root)
            .is_err());
        assert!(stage
            .relocate_entrypoint(r"..\other\engine.exe", original_root)
            .is_err());

        let directory = stage.path().to_owned();
        stage.retain();
        assert_eq!(
            fs::read(directory.join(r"bin\engine.exe")).unwrap(),
            b"fixture"
        );
    }

    #[test]
    fn program_export_protects_the_target_and_rechecks_file_identity() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().join("source");
        let nested = root.join("subdir");
        fs::create_dir_all(&nested).unwrap();
        let program = nested.join("fixture.txt");
        fs::write(&program, b"fixture").unwrap();
        let target = folder.path().join("result.dy");
        let under_source = nested.join("result.dy");
        assert!(ProgramSources::collect(&root, &under_source, &|| false).is_err());
        assert_eq!(
            ProgramSources::collect(&root, &target, &|| true)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::Interrupted
        );
        fs::hard_link(&program, &target).unwrap();
        assert!(ProgramSources::collect(&root, &target, &|| false).is_err());
        fs::remove_file(&target).unwrap();

        let source = ProgramSources::collect(&root, &target, &|| false).unwrap();
        assert_eq!(source.files(), &[("subdir/fixture.txt".to_owned(), 7)]);
        let mut file = source.open("subdir/fixture.txt").unwrap();
        assert!(OpenOptions::new().write(true).open(&program).is_err());
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"fixture");
        drop(file);
        fs::rename(&program, nested.join("original.txt")).unwrap();
        fs::write(&program, b"replaced").unwrap();
        assert!(source.open("subdir/fixture.txt").is_err());
        assert!(source.open("subdir/original.txt").is_err());
    }
}
