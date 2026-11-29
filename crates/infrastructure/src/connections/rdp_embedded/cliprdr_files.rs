//! 有界构造 RDP 文件列表及验证远端文件名。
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

/// 文件清单和请求块分别受限，避免一次复制占用无界资源。
pub const MAX_FILE_ENTRIES: usize = 2_000;
pub const MAX_FILE_RANGE: u32 = 4 * 1024 * 1024;
pub const MAX_FILE_BATCH: u64 = 512 * 1024 * 1024;

/// 保存协议索引对应的原始绝对路径与规范化信任基目录，不能从远端请求中拼接本地路径。
#[derive(Clone, Debug)]
pub struct LocalFileEntry {
    pub descriptor: FileDescriptor,
    pub path: PathBuf,
    pub trusted_parent: PathBuf,
    pub size: u64,
    pub directory: bool,
}

/// 遍历本地树时拒绝符号链接、名称代理重解析点、重复名称与过长协议路径；
/// 用户显式选定路径的父目录先规范化，避免 macOS `/var`/`/tmp` 与 Windows OneDrive 祖先目录被误拒。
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

/// 深度优先维护 wire 相对路径，并对信任根之下的每层重新检查取消与链接类型。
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

/// 所有外部读请求都按快照索引取文件，限制范围并在 I/O 前后检查取消。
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
        // 对普通文件加 FILE_FLAG_OPEN_REPARSE_POINT 防 TOCTOU 替换成链接；
        // 对已验证非名称代理的 OneDrive 云文件不加该标志，允许系统按需水合并读取内容。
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

/// 把协议相对路径逐段验证后再交给文件系统，禁止跨平台路径语义绕过。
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

/// 拒绝设备名、相对路径和 Windows 会折叠或重新解释的字符。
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
    // Windows 会忽略设备名与扩展名之间的尾随空格。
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

/// 对外使用固定错误文案，不泄露远端或本机文件名。
fn invalid() -> AppError {
    AppError::invalid("RDP 剪贴板文件列表或请求无效")
}
