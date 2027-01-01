//! List of bounded construction RDP files, and verify the names of remote files.
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use ironrdp_cliprdr::pdu::{
    ClipboardFileAttributes, FileContentsFlags, FileContentsRequest, FileContentsResponse,
    FileDescriptor,
};
use kerminal_application::{AppError, AppResult};
use tokio_util::sync::CancellationToken;

use super::cliprdr_cache::{ensure_existing_chain_under, is_link_path};

/// The list of files and individual request blocks are each limited in size, thereby preventing the potential consumption of unlimited resources due to single transfers.
pub const MAX_FILE_ENTRIES: usize = 2_000;
pub const MAX_FILE_RANGE: u32 = 4 * 1024 * 1024;
pub const MAX_FILE_BATCH: u64 = 512 * 1024 * 1024;

/// The original absolute path and normalized trust base directory corresponding to the saved protocol index must be retained. It is not possible to concatenate local paths from remote requests.
#[derive(Clone, Debug)]
pub struct LocalFileEntry {
    pub descriptor: FileDescriptor,
    pub path: PathBuf,
    pub trusted_parent: PathBuf,
    pub size: u64,
    pub directory: bool,
}

/// When traversing local directories, symbolic links, name resolution points, duplicate names, and
/// overly long protocol paths are ignored. The parent directories of the paths selected by the user
/// are normalized first, afin to avoid false rejects related to macOS `/var`/`/tmp` or Windows
/// OneDrive ancestor directories.
///
/// @author kongweiguang
pub fn collect_local_files(
    paths: &[PathBuf],
    cancel: &CancellationToken,
) -> AppResult<Vec<LocalFileEntry>> {
    if paths.is_empty() || paths.len() > MAX_FILE_ENTRIES {
        return Err(invalid());
    }
    let mut output = Vec::new();
    let mut names = HashSet::new();
    for path in paths {
        if !path.is_absolute() {
            return Err(invalid());
        }
        let name = path
            .file_name()
            .and_then(|part| part.to_str())
            .ok_or_else(invalid)?;
        validate_component(name)?;
        if !names.insert(name.to_lowercase()) {
            return Err(invalid());
        }
        let parent = path.parent().ok_or_else(invalid)?;
        let trusted_parent = fs::canonicalize(parent).map_err(|error| {
            AppError::infrastructure_with_source("读取 RDP 剪贴板父目录失败", error)
        })?;
        let resolved = trusted_parent.join(name);
        collect_one(&resolved, &trusted_parent, name, cancel, &mut output)?;
    }
    Ok(output)
}

/// Deeply prioritize maintaining the relative paths of wires, and recheck the cancel and link types for each level below the trusted root.
///
/// @author kongweiguang
fn collect_one(
    path: &Path,
    trusted_parent: &Path,
    wire: &str,
    cancel: &CancellationToken,
    output: &mut Vec<LocalFileEntry>,
) -> AppResult<()> {
    if cancel.is_cancelled() {
        return Err(AppError::cancelled("RDP 剪贴板文件扫描已取消"));
    }
    if output.len() >= MAX_FILE_ENTRIES || wire.encode_utf16().count() > 259 {
        return Err(invalid());
    }
    ensure_existing_chain_under(trusted_parent, path.parent().ok_or_else(invalid)?)?;
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| AppError::infrastructure_with_source("读取 RDP 剪贴板文件失败", error))?;
    if is_link_path(path, &metadata) || (!metadata.is_file() && !metadata.is_dir()) {
        return Err(invalid());
    }
    let (parent, name) = wire
        .rsplit_once('\\')
        .map_or((None, wire), |(parent, name)| (Some(parent), name));
    let mut descriptor = FileDescriptor::new(name).with_attributes(if metadata.is_dir() {
        ClipboardFileAttributes::DIRECTORY
    } else {
        ClipboardFileAttributes::NORMAL
    });
    if let Some(parent) = parent {
        descriptor = descriptor.with_relative_path(parent);
    }
    if metadata.is_file() {
        descriptor = descriptor.with_file_size(metadata.len());
    }
    output.push(LocalFileEntry {
        descriptor,
        path: path.to_path_buf(),
        trusted_parent: trusted_parent.to_path_buf(),
        size: metadata.len(),
        directory: metadata.is_dir(),
    });
    if metadata.is_dir() {
        let mut children = Vec::new();
        for child in fs::read_dir(path).map_err(|error| {
            AppError::infrastructure_with_source("读取 RDP 剪贴板目录失败", error)
        })? {
            if cancel.is_cancelled() {
                return Err(AppError::cancelled("RDP 剪贴板文件扫描已取消"));
            }
            if output.len() + children.len() >= MAX_FILE_ENTRIES {
                return Err(invalid());
            }
            children.push(child.map_err(|error| {
                AppError::infrastructure_with_source("读取 RDP 剪贴板目录失败", error)
            })?);
        }
        children.sort_by_key(|entry| entry.file_name());
        for child in children {
            let name = child.file_name();
            let name = name.to_str().ok_or_else(invalid)?;
            validate_component(name)?;
            collect_one(
                &child.path(),
                trusted_parent,
                &format!("{wire}\\{name}"),
                cancel,
                output,
            )?;
        }
    }
    Ok(())
}

/// All external read requests retrieve files based on the snapshot index. The scope of the operation is limited, and cancel operations are checked before and after I/O.
pub fn read_local_file(
    entries: &[LocalFileEntry],
    request: &FileContentsRequest,
    cancel: &CancellationToken,
) -> AppResult<FileContentsResponse<'static>> {
    if cancel.is_cancelled() {
        return Err(AppError::cancelled("RDP 剪贴板读取已取消"));
    }
    let index = usize::try_from(request.index).map_err(|_| invalid())?;
    let entry = entries.get(index).ok_or_else(invalid)?;
    if entry.directory || request.flags.validate().is_err() {
        return Err(invalid());
    }
    ensure_existing_chain_under(
        &entry.trusted_parent,
        entry.path.parent().ok_or_else(invalid)?,
    )?;
    if request.flags == FileContentsFlags::SIZE {
        if request.position != 0 || request.requested_size != 8 {
            return Err(invalid());
        }
        let metadata = fs::symlink_metadata(&entry.path).map_err(|error| {
            AppError::infrastructure_with_source("读取 RDP 剪贴板文件失败", error)
        })?;
        if is_link_path(&entry.path, &metadata)
            || !metadata.is_file()
            || metadata.len() != entry.size
        {
            return Err(invalid());
        }
        return Ok(FileContentsResponse::new_size_response(
            request.stream_id,
            entry.size,
        ));
    }
    if request.flags != FileContentsFlags::RANGE
        || request.requested_size > MAX_FILE_RANGE
        || request.position > entry.size
    {
        return Err(invalid());
    }
    let metadata = fs::symlink_metadata(&entry.path)
        .map_err(|error| AppError::infrastructure_with_source("读取 RDP 剪贴板文件失败", error))?;
    if is_link_path(&entry.path, &metadata) || !metadata.is_file() || metadata.len() != entry.size {
        return Err(invalid());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        // For ordinary files, add the FILE_FLAG_OPEN_REPARSE_POINT flag to prevent TOCTOU attacks
        // by replacing the original link with a pointer. For OneDrive cloud files that are
        // confirmed not to be name-based proxies, this flag should not be applied, allowing the
        // system to merge and read the content as needed.
        if metadata.file_attributes() & 0x0400 == 0 {
            options.custom_flags(0x0020_0000);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options
        .open(&entry.path)
        .map_err(|error| AppError::infrastructure_with_source("打开 RDP 剪贴板文件失败", error))?;
    let opened = file.metadata().map_err(|error| {
        AppError::infrastructure_with_source("读取 RDP 剪贴板文件状态失败", error)
    })?;
    if is_link_path(&entry.path, &opened) || !opened.is_file() || opened.len() != entry.size {
        return Err(invalid());
    }
    file.seek(SeekFrom::Start(request.position))
        .map_err(|error| AppError::infrastructure_with_source("定位 RDP 剪贴板文件失败", error))?;
    let length = u64::from(request.requested_size).min(entry.size - request.position) as usize;
    let mut data = vec![0; length];
    file.read_exact(&mut data)
        .map_err(|error| AppError::infrastructure_with_source("读取 RDP 剪贴板文件失败", error))?;
    if cancel.is_cancelled() {
        return Err(AppError::cancelled("RDP 剪贴板读取已取消"));
    }
    Ok(FileContentsResponse::new_data_response(
        request.stream_id,
        data,
    ))
}

/// Verify the relative paths of the protocols segment by segment before passing them to the file system. Cross-platform path semantics should be avoided at all costs.
pub fn validate_remote_name(name: &str) -> AppResult<PathBuf> {
    if name.is_empty()
        || name.starts_with(['/', '\\'])
        || name.contains('\0')
        || name.encode_utf16().count() > 259
    {
        return Err(invalid());
    }
    let mut path = PathBuf::new();
    for component in name.split(['/', '\\']) {
        validate_component(component)?;
        path.push(component);
    }
    Ok(path)
}

/// Reject device names, relative paths, and those characters that Windows considers to be ambiguous or potentially misleading.
fn validate_component(name: &str) -> AppResult<()> {
    if name.is_empty()
        || matches!(name, "." | "..")
        || name.ends_with([' ', '.'])
        || name.chars().any(|ch| {
            ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        })
    {
        return Err(invalid());
    }
    // Windows ignores any trailing spaces between the device name and the file extension.
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || matches!(
        stem.as_str(),
        "COM1"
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
            | "COM¹"
            | "COM²"
            | "COM³"
            | "LPT¹"
            | "LPT²"
            | "LPT³"
    ) {
        return Err(invalid());
    }
    Ok(())
}

/// Use fixed error messages when communicating with external parties, and do not reveal the names of files on either the remote or local system.
fn invalid() -> AppError {
    AppError::invalid("RDP 剪贴板文件列表或请求无效")
}
