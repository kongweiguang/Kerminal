//! 迁移子模块共用的无链接路径校验、受限读写、目录建链与摘要工具。
//!
//! 统一收口此前分散在 `journal`、`recovery`、`transaction`、`inspection`、`sqlite`、
//! `profile_import` 等文件中的重复实现，保证所有迁移路径遵循同一份符号链接防御与摘要规则。
//!
//! @author kongweiguang

use std::{
    fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
};

use kerminal_application::{AppError, AppResult};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::storage::{AtomicCommitError, CommitMode, commit_staged_file};

/// 计算字节切片的小写 SHA-256 十六进制摘要。
///
/// @author kongweiguang
pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    hex_digest(Sha256::digest(bytes))
}

/// 将任意摘要字节编码为小写十六进制字符串。
///
/// @author kongweiguang
pub(super) fn hex_digest(digest: impl AsRef<[u8]>) -> String {
    digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 校验字符串是否为 64 位小写十六进制 SHA-256 摘要，拒绝路径注入与大小写混用。
///
/// @author kongweiguang
pub(super) fn is_sha256_hex_lower(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

/// 将相对路径转换为稳定的正斜杠字符串，供跨平台 manifest、日志和去重键共用。
///
/// @author kongweiguang
pub(super) fn portable_relative(path: &Path) -> String {
    path.iter()
        .map(|part| part.to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// 只接受受控相对路径（拒绝绝对路径、父目录段、盘符、空字符与空段），返回正斜杠形式。
///
/// @author kongweiguang
pub(super) fn safe_relative_path(path: &str) -> Option<String> {
    let normalized = path.replace('\\', "/");
    if normalized.is_empty()
        || normalized.starts_with('/')
        || normalized.contains(':')
        || normalized.contains('\0')
    {
        return None;
    }
    let mut parts = Vec::new();
    for part in normalized.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
        parts.push(part);
    }
    if !Path::new(&normalized)
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
    {
        return None;
    }
    let candidate = parts.iter().collect::<PathBuf>();
    if candidate.is_absolute() {
        return None;
    }
    Some(parts.join("/"))
}

/// 校验并归一化隔离/恢复计划中的相对路径，拒绝越界段与非法分隔符。
///
/// @author kongweiguang
pub(super) fn normalize_plan_relative(relative: &Path) -> AppResult<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => {
                let text = part
                    .to_str()
                    .ok_or_else(|| AppError::conflict("隔离路径不是有效 UTF-8"))?;
                if text.is_empty()
                    || text == "."
                    || text == ".."
                    || text.contains('/')
                    || text.contains('\\')
                    || text.contains(':')
                {
                    return Err(AppError::conflict("隔离路径包含不安全字符"));
                }
                normalized.push(part);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(AppError::conflict("隔离路径越过数据根"));
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(AppError::conflict("隔离路径不能为空"));
    }
    Ok(normalized)
}

/// 将根内路径转换为受控正斜杠相对路径，供跨平台恢复元数据持久化与核对。
///
/// @author kongweiguang
pub(super) fn portable_relative_under(root: &Path, path: &Path) -> AppResult<String> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| AppError::conflict("暂存路径越过数据根"))?;
    Ok(portable_relative(&normalize_plan_relative(relative)?))
}

/// 校验路径本身是真实普通目录（非符号链接），用于隔离与恢复写入前的边界门禁。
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

/// 从受信根开始逐层创建普通目录链；仅拒绝根以下符号链接，避免误伤系统目录别名（如 macOS `/var`）。
///
/// 当 `secure = true` 时，对新建目录立即收紧权限，供 `.kerminal-recovery/` 等私有目录使用。
///
/// @author kongweiguang
pub(super) fn ensure_dir_chain(
    root: &Path,
    directory: &Path,
    secure: bool,
    boundary_error: &'static str,
    create_error: &'static str,
) -> AppResult<()> {
    let relative = directory
        .strip_prefix(root)
        .map_err(|_| AppError::conflict(boundary_error))?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(part) = component else {
            return Err(AppError::conflict(boundary_error));
        };
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if !metadata.file_type().is_symlink() && metadata.is_dir() => {}
            Ok(_) => return Err(AppError::conflict("目标目录包含链接或非目录项")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&current)
                    .map_err(|source| AppError::infrastructure_with_source(create_error, source))?;
                if secure {
                    crate::vault::profile_migration::secure_directory(&current).map_err(
                        |source| AppError::infrastructure_with_source("保护私有目录失败", source),
                    )?;
                }
            }
            Err(source) => {
                return Err(AppError::infrastructure_with_source(
                    "检查目录状态失败",
                    source,
                ));
            }
        }
    }
    Ok(())
}

/// 逐段检查根内相对路径：任何已存在组件为链接即拒绝；缺失返回 `Ok(None)`。
///
/// @author kongweiguang
pub(super) fn checked_relative_no_follow(
    root: &Path,
    relative: &Path,
    allow_dir_leaf: bool,
    invalid_error: &'static str,
) -> AppResult<Option<PathBuf>> {
    let mut current = root.to_path_buf();
    let components = relative.components().collect::<Vec<_>>();
    for (index, component) in components.iter().enumerate() {
        let Component::Normal(part) = component else {
            return Err(AppError::conflict(invalid_error));
        };
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(AppError::conflict("路径包含符号链接"));
                }
                let is_last = index + 1 == components.len();
                if !is_last {
                    if !metadata.is_dir() {
                        return Ok(None);
                    }
                } else if !metadata.is_file() && !(allow_dir_leaf && metadata.is_dir()) {
                    return Err(AppError::conflict("目标条目不是受支持的普通文件或目录"));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(AppError::infrastructure_with_source(
                    "检查路径状态失败",
                    source,
                ));
            }
        }
    }
    Ok(Some(current))
}

/// 只在不跟随符号链接的前提下检查路径是否存在。
///
/// @author kongweiguang
pub(super) fn path_exists_no_follow(path: &Path) -> AppResult<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(AppError::infrastructure_with_source(
            "检查路径状态失败",
            source,
        )),
    }
}

/// 哈希普通文件并拒绝符号链接；缺失末端返回 `Ok(None)`，供事务 CAS 与回读复用。
///
/// @author kongweiguang
pub(super) fn file_hash_or_missing(path: &Path) -> AppResult<Option<String>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            Err(AppError::conflict("迁移文件路径不是普通文件"))
        }
        Ok(_) => {
            let bytes = fs::read(path).map_err(|source| {
                AppError::infrastructure_with_source("读取迁移文件失败", source)
            })?;
            Ok(Some(sha256_hex(&bytes)))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(AppError::infrastructure_with_source(
            "读取迁移文件状态失败",
            source,
        )),
    }
}

/// 流式计算普通文件 SHA-256 与字节数，避免大文件完整载入内存。
///
/// @author kongweiguang
pub(super) fn hash_file_streaming(
    path: &Path,
    buffer_bytes: usize,
    read_error: &'static str,
) -> AppResult<(String, u64)> {
    let mut file = fs::File::open(path)
        .map_err(|source| AppError::infrastructure_with_source(read_error, source))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; buffer_bytes];
    let mut size = 0u64;
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|source| AppError::infrastructure_with_source(read_error, source))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size = size
            .checked_add(read as u64)
            .ok_or_else(|| AppError::conflict("文件大小溢出"))?;
    }
    Ok((hex_digest(hasher.finalize()), size))
}

/// 仅删除由本次流程 `CreateNew` 生成且明确未提交成功的普通临时文件。
///
/// @author kongweiguang
pub(super) fn remove_owned_stage(stage: &Path) {
    if let Ok(metadata) = fs::symlink_metadata(stage)
        && !metadata.file_type().is_symlink()
        && metadata.is_file()
    {
        let _ = fs::remove_file(stage);
    }
}

/// 读取有界普通 JSON；链接、目录及超限文件统一 fail closed。
///
/// @author kongweiguang
pub(super) fn read_bounded_json<T: DeserializeOwned>(
    path: &Path,
    max_bytes: u64,
    io_context: &'static str,
    parse_context: &'static str,
) -> AppResult<T> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|source| AppError::infrastructure_with_source(io_context, source))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > max_bytes {
        return Err(AppError::conflict("目标 JSON 不是有界普通文件"));
    }
    let bytes = fs::read(path)
        .map_err(|source| AppError::infrastructure_with_source(io_context, source))?;
    serde_json::from_slice(&bytes)
        .map_err(|source| AppError::infrastructure_with_source(parse_context, source))
}

/// 通过同目录 staging + `CreateNew` 原子发布 JSON，提交结果未知时以原文回读裁决。
///
/// @author kongweiguang
pub(super) fn write_json_create_new<T: Serialize>(
    root: &Path,
    directory: &Path,
    file_name: &str,
    value: &T,
    write_file: impl FnOnce(&Path, &Path, &[u8]) -> AppResult<()>,
) -> AppResult<()> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|_| AppError::infrastructure("编码恢复清单失败"))?;
    let stage = directory.join(format!(".{file_name}-{}.tmp", Uuid::new_v4().simple()));
    write_file(root, &stage, &bytes)?;
    let target = directory.join(file_name);
    match commit_staged_file(&stage, &target, CommitMode::CreateNew) {
        Ok(()) => Ok(()),
        Err(AtomicCommitError::CommitUnknown(source)) => {
            if fs::read(&target).ok().as_deref() == Some(bytes.as_slice()) {
                Ok(())
            } else {
                Err(AppError::outcome_unknown_with_source(
                    "恢复清单提交结果未知",
                    source,
                ))
            }
        }
        Err(AtomicCommitError::NotCommitted(source)) => {
            remove_owned_stage(&stage);
            Err(AppError::infrastructure_with_source(
                "发布恢复清单失败",
                source,
            ))
        }
    }
}
