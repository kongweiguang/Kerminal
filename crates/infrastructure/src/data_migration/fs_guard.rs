//! 数据根守卫与安全恢复共用的无链接路径校验、受限读写与目录建链工具。
//!
//! 只保留当前格式根守卫和 `.kerminal-recovery/` 备份恢复真正需要的最小原语，
//! 保证所有操作遵循同一套符号链接防御与原子落盘语义。
//!
//! @author kongweiguang

use std::{
    fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
};

use kerminal_application::{AppError, AppResult};
use serde::{Serialize, de::DeserializeOwned};
use uuid::Uuid;

use crate::storage::{
    AtomicCommitError, CommitMode, commit_staged_file, remove_file_with_parent_sync,
};

/// 将绝对路径拆分为父目录与单一末段文件名；拒绝文件系统根与非法名称。
///
/// @author kongweiguang
pub(super) fn parent_and_basename<'a>(
    path: &'a Path,
    missing_parent: &'static str,
    invalid_name: &'static str,
) -> AppResult<(&'a Path, &'a str)> {
    let parent = path
        .parent()
        .ok_or_else(|| AppError::invalid(missing_parent))?;
    let basename = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| AppError::invalid(invalid_name))?;
    Ok((parent, basename))
}

/// 枚举目录并按文件名排序，消除不同文件系统目录遍历顺序导致的不确定性。
///
/// @author kongweiguang
pub(super) fn read_dir_sorted(
    directory: &Path,
    context: &'static str,
) -> AppResult<Vec<fs::DirEntry>> {
    let mut entries = fs::read_dir(directory)
        .map_err(|source| AppError::infrastructure_with_source(context, source))?
        .collect::<io::Result<Vec<_>>>()
        .map_err(|source| AppError::infrastructure_with_source(context, source))?;
    entries.sort_by_key(fs::DirEntry::file_name);
    Ok(entries)
}

/// 逐段检查相对路径且绝不跟随符号链接；不存在或中间段不是目录时返回 `Ok(None)`。
///
/// @author kongweiguang
pub(super) fn checked_relative_no_follow(
    root: &Path,
    relative: &Path,
    error_context: &'static str,
) -> AppResult<Option<PathBuf>> {
    let mut current = root.to_path_buf();
    let components = relative.components().collect::<Vec<_>>();
    if components.is_empty()
        || components
            .iter()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(AppError::conflict(error_context));
    }
    for (index, component) in components.iter().enumerate() {
        current.push(component.as_os_str());
        let metadata = match fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(AppError::infrastructure_with_source(error_context, source)),
        };
        if metadata.file_type().is_symlink() {
            return Err(AppError::conflict(error_context));
        }
        let is_last = index + 1 == components.len();
        if !is_last && !metadata.is_dir() {
            return Ok(None);
        }
    }
    Ok(Some(current))
}

/// 在真实目录根下逐级创建私有目录，任何已存在的符号链接都会立即中止。
///
/// @author kongweiguang
pub(super) fn ensure_dir_chain(
    root: &Path,
    directory: &Path,
    escape_context: &'static str,
    io_context: &'static str,
) -> AppResult<()> {
    let relative = directory
        .strip_prefix(root)
        .map_err(|_| AppError::conflict(escape_context))?;
    ensure_real_dir(root, io_context)?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        if !matches!(component, Component::Normal(_)) {
            return Err(AppError::conflict(escape_context));
        }
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(AppError::conflict(escape_context));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&current)
                    .map_err(|source| AppError::infrastructure_with_source(io_context, source))?;
                crate::vault::secure_directory(&current)
                    .map_err(|source| AppError::infrastructure_with_source(io_context, source))?;
            }
            Err(source) => {
                return Err(AppError::infrastructure_with_source(io_context, source));
            }
        }
    }
    Ok(())
}

/// 校验路径本身存在且仍是普通目录，避免恢复写入被符号链接重定向。
///
/// @author kongweiguang
pub(super) fn ensure_real_dir(path: &Path, context: &'static str) -> AppResult<()> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|source| AppError::infrastructure_with_source(context, source))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(AppError::conflict(context));
    }
    Ok(())
}

/// 限量安全读取普通 JSON 文件，拒绝符号链接、目录与超大内容。
///
/// @author kongweiguang
pub(super) fn read_bounded_json<T: DeserializeOwned>(
    path: &Path,
    max_bytes: u64,
    error_context: &'static str,
) -> AppResult<T> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|source| AppError::infrastructure_with_source(error_context, source))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > max_bytes {
        return Err(AppError::conflict(error_context));
    }
    let file = fs::File::open(path)
        .map_err(|source| AppError::infrastructure_with_source(error_context, source))?;
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|source| AppError::infrastructure_with_source(error_context, source))?;
    if bytes.len() as u64 > max_bytes {
        return Err(AppError::conflict(error_context));
    }
    serde_json::from_slice(&bytes)
        .map_err(|source| AppError::infrastructure_with_source(error_context, source))
}

/// 同目录暂存并同步 JSON 后原子创建（no-clobber），避免覆盖已有恢复证据。
///
/// @author kongweiguang
pub(super) fn write_json_no_replace<T: Serialize>(
    directory: &Path,
    file_name: &str,
    value: &T,
    error_context: &'static str,
) -> AppResult<()> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|source| AppError::infrastructure_with_source(error_context, source))?;
    commit_bytes_no_replace(&directory.join(file_name), &bytes, error_context)
}

/// 以同目录唯一 `.tmp` 写入并同步内容，再用 `CommitMode::CreateNew` 原子发布。
///
/// @author kongweiguang
pub(super) fn commit_bytes_no_replace(
    destination: &Path,
    bytes: &[u8],
    error_context: &'static str,
) -> AppResult<()> {
    let parent = destination
        .parent()
        .ok_or_else(|| AppError::invalid(error_context))?;
    let mut temp_name = destination
        .file_name()
        .ok_or_else(|| AppError::invalid(error_context))?
        .to_os_string();
    temp_name.push(format!(".{}.tmp", Uuid::new_v4()));
    let temp_path = parent.join(temp_name);
    let result = (|| -> AppResult<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .map_err(|source| AppError::infrastructure_with_source(error_context, source))?;
        io::Write::write_all(&mut file, bytes)
            .map_err(|source| AppError::infrastructure_with_source(error_context, source))?;
        file.sync_all()
            .map_err(|source| AppError::infrastructure_with_source(error_context, source))?;
        drop(file);
        commit_staged_file(&temp_path, destination, CommitMode::CreateNew).map_err(|error| {
            match error {
                AtomicCommitError::NotCommitted(source) => {
                    AppError::conflict(error_context).with_source(source)
                }
                AtomicCommitError::CommitUnknown(source) => {
                    AppError::outcome_unknown_with_source(error_context, source)
                }
            }
        })
    })();
    if result.is_err()
        && !result.as_ref().is_err_and(|err| {
            err.public_code() == kerminal_application::PublicErrorCode::OutcomeUnknown
        })
    {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

/// 删除已确认非链接的普通文件并同步父目录，将提交不确定性映射为 `OutcomeUnknown`。
///
/// @author kongweiguang
pub(super) fn remove_file_synced(
    path: &Path,
    not_committed_context: &'static str,
    unknown_context: &'static str,
) -> AppResult<()> {
    match remove_file_with_parent_sync(path) {
        Ok(()) => Ok(()),
        Err(AtomicCommitError::NotCommitted(source))
            if source.kind() == io::ErrorKind::NotFound =>
        {
            Ok(())
        }
        Err(AtomicCommitError::NotCommitted(source)) => Err(AppError::infrastructure_with_source(
            not_committed_context,
            source,
        )),
        Err(AtomicCommitError::CommitUnknown(source)) => Err(
            AppError::outcome_unknown_with_source(unknown_context, source),
        ),
    }
}
