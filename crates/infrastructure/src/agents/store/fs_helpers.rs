//! Agent 会话文件系统安全校验、哈希摘要、同步写入与错误映射辅助。
//!
//! @author kongweiguang

use std::{
    fs::{self as sync_fs, OpenOptions},
    io::Write,
    path::{Component, Path, PathBuf},
};

#[cfg(not(windows))]
use std::fs::File;

use kerminal_application::{AppError, AppResult, PublicErrorCode, agents::AgentWorkspaceRevision};
use kerminal_domain::identity::AgentSessionId;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{JOURNAL_FILE, RESUME_CHECKPOINT_FILE, SessionEntryLoad};

/// 只允许安全单路径组件，opaque domain ID 本身仍保留其兼容语义。
pub(super) fn validate_path_id(id: &AgentSessionId) -> AppResult<()> {
    let value = id.as_str();
    let mut components = Path::new(value).components();
    if value.trim().is_empty()
        || value.contains('/')
        || value.contains('\\')
        || value.contains(':')
        || value.chars().any(char::is_control)
        || !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
    {
        return Err(AppError::invalid(
            "Agent session id is not a safe path component",
        ));
    }
    Ok(())
}

/// 逐段检查 `session_root` 到 `path.parent()` 的目录，可选创建缺失段并拒绝任何软链或越界。
///
/// @author kongweiguang
fn traverse_parent_sync(
    root: &Path,
    session_root: &Path,
    path: &Path,
    create_missing: bool,
) -> AppResult<bool> {
    let parent = path
        .parent()
        .ok_or_else(|| AppError::invalid("Agent document has no parent"))?;
    let relative = parent
        .strip_prefix(session_root)
        .map_err(|_| AppError::invalid("Agent document path escapes its session"))?;
    let canonical_session = sync_fs::canonicalize(session_root)
        .map_err(|error| io_error_with_context("Agent session path inspection failed", error))?;
    let mut current = session_root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(AppError::invalid("Agent document path is not normalized"));
        };
        current.push(name);
        let created = match sync_fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(AppError::configuration_corrupt("Agent document path"));
            }
            Ok(_) => false,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && create_missing => {
                sync_fs::create_dir(&current).map_err(|error| {
                    io_error_with_context("Agent document directory creation failed", error)
                })?;
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => {
                return Err(io_error_with_context(
                    "Agent document path inspection failed",
                    error,
                ));
            }
        };
        if created && let Some(parent) = current.parent() {
            sync_directory(parent).map_err(|error| {
                io_error_with_context("Agent document directory durability failed", error)
            })?;
        }
        let canonical = sync_fs::canonicalize(&current).map_err(|error| {
            io_error_with_context("Agent document path inspection failed", error)
        })?;
        if !canonical.starts_with(root) || !canonical.starts_with(&canonical_session) {
            return Err(AppError::invalid("Agent document path escapes its session"));
        }
    }
    Ok(true)
}

/// 读取受管会话内可选文件，发现缺失父目录或文件时返回 `Ok(None)`，拒绝符号链接和越界路径。
pub(super) fn read_optional_file(
    root: &Path,
    session_root: &Path,
    path: &Path,
) -> AppResult<Option<Vec<u8>>> {
    if !ensure_existing_parent_sync(root, session_root, path)? {
        return Ok(None);
    }
    let metadata = match sync_fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(io_error_with_context(
                "Agent document inspection failed",
                error,
            ));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(AppError::configuration_corrupt("Agent document"));
    }
    let canonical = sync_fs::canonicalize(path)
        .map_err(|error| io_error_with_context("Agent document path inspection failed", error))?;
    let canonical_session = sync_fs::canonicalize(session_root)
        .map_err(|error| io_error_with_context("Agent session path inspection failed", error))?;
    if !canonical.starts_with(root) || !canonical.starts_with(canonical_session) {
        return Err(AppError::invalid("Agent document path escapes its session"));
    }
    sync_fs::read(path)
        .map(Some)
        .map_err(|error| io_error_with_context("Agent document read failed", error))
}

/// 缺失的 session.toml 与损坏文件区分处理，读取 revision 与正文始终来自同一字节快照。
pub(super) fn read_required_file(
    root: &Path,
    session_root: &Path,
    path: &Path,
) -> AppResult<Vec<u8>> {
    read_optional_file(root, session_root, path)?
        .ok_or_else(|| AppError::not_found("Agent session not found"))
}

/// 只把确认属于元数据阶段的错误降级为可跳过分类，意外错误和事务错误仍显式传播。
///
/// @author kongweiguang
pub(super) fn classify_metadata_error(error: AppError) -> AppResult<SessionEntryLoad> {
    match error.public_code() {
        PublicErrorCode::ConfigurationCorrupt | PublicErrorCode::Unsupported => {
            Ok(SessionEntryLoad::CorruptMetadata(error))
        }
        PublicErrorCode::Infrastructure | PublicErrorCode::Timeout => {
            Ok(SessionEntryLoad::TemporarilyUnavailable(error))
        }
        PublicErrorCode::Conflict | PublicErrorCode::OutcomeUnknown => {
            Ok(SessionEntryLoad::TransactionProtected(error))
        }
        _ => Err(error),
    }
}

/// 缺少元数据时必须先确认目录内容：真正空目录可跳过，事务残留必须继续保护。
///
/// @author kongweiguang
pub(super) fn classify_missing_session_directory(session_root: &Path) -> SessionEntryLoad {
    match inspect_missing_session_directory(session_root) {
        Ok((_, true)) => SessionEntryLoad::TransactionProtected(AppError::configuration_corrupt(
            "Agent workspace transaction journal",
        )),
        Ok((false, false)) => SessionEntryLoad::EmptyOrUnpublished,
        Ok((true, false)) => {
            SessionEntryLoad::CorruptMetadata(AppError::configuration_corrupt("Agent session"))
        }
        Err(error) => SessionEntryLoad::TemporarilyUnavailable(io_error_with_context(
            "Agent session directory classification failed",
            error,
        )),
    }
}

/// 不跟随符号链接递归检查缺失元数据目录，返回“有任意目录项”和“有事务残留”两个事实。
///
/// @author kongweiguang
fn inspect_missing_session_directory(directory: &Path) -> std::io::Result<(bool, bool)> {
    let mut has_entries = false;
    for entry in sync_fs::read_dir(directory)? {
        let entry = entry?;
        has_entries = true;
        let name = entry.file_name();
        if name == std::ffi::OsStr::new(JOURNAL_FILE)
            || name == std::ffi::OsStr::new(RESUME_CHECKPOINT_FILE)
            || name.to_string_lossy().ends_with(".agent-stage")
        {
            return Ok((true, true));
        }
        let file_type = entry.file_type()?;
        if file_type.is_dir() && !file_type.is_symlink() {
            let (nested_entries, nested_transaction) =
                inspect_missing_session_directory(&entry.path())?;
            has_entries |= nested_entries;
            if nested_transaction {
                return Ok((true, true));
            }
        }
    }
    Ok((has_entries, false))
}

/// 读取 session 根时逐段拒绝链接或非目录，并确认 canonical path 留在用户数据根内。
pub(super) fn ensure_existing_session_directory(root: &Path, session_root: &Path) -> AppResult<()> {
    let metadata = sync_fs::symlink_metadata(session_root).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            AppError::not_found("Agent session directory not found")
        } else {
            io_error_with_context("Agent session directory inspection failed", error)
        }
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(AppError::configuration_corrupt("Agent session directory"));
    }
    let canonical = sync_fs::canonicalize(session_root).map_err(|error| {
        io_error_with_context("Agent session directory inspection failed", error)
    })?;
    if !canonical.starts_with(root) {
        return Err(AppError::invalid(
            "Agent session directory escapes workspace",
        ));
    }
    Ok(())
}

/// 在读取时验证每一级既有父目录，发现缺失时不创建用户数据目录。
pub(super) fn ensure_existing_parent_sync(
    root: &Path,
    session_root: &Path,
    path: &Path,
) -> AppResult<bool> {
    traverse_parent_sync(root, session_root, path, false)
}

/// 为待写固定文档逐段创建父目录并拒绝符号链接，不使用会跟随链接的 create_dir_all。
pub(super) fn ensure_parent_sync(root: &Path, session_root: &Path, path: &Path) -> AppResult<()> {
    let _ = traverse_parent_sync(root, session_root, path, true)?;
    Ok(())
}

/// 固定 kind 名称和经验证的 UUID 共同限制 journal staging 文件名。
pub(super) fn stage_path_for(target: &Path, nonce: &Uuid) -> AppResult<PathBuf> {
    let name = target
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| AppError::invalid("Agent document filename is invalid"))?;
    Ok(target.with_file_name(format!("{name}.{nonce}.agent-stage")))
}

/// Journal 本身也只使用固定目标名和受限随机兄弟文件名。
pub(super) fn journal_stage_path(session_root: &Path, nonce: &Uuid) -> PathBuf {
    session_root.join(format!("{JOURNAL_FILE}.{nonce}.agent-stage"))
}

/// 仅接受不含绝对、父目录或当前目录组件的相对 journal 路径。
pub(super) fn validate_normal_relative_path(path: &Path) -> AppResult<()> {
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(AppError::configuration_corrupt(
            "Agent workspace transaction journal",
        ));
    }
    Ok(())
}

/// 生成受限制 staging 文件，并在 Linux/macOS 上使用仅 owner 可读写的默认权限。
pub(super) fn write_new_synced_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(contents)?;
    file.sync_all()
}

/// 把路径转为受控 session 相对名，拒绝非 UTF-8 或越界路径进入恢复 journal。
pub(super) fn relative_to_session(session_root: &Path, path: &Path) -> AppResult<String> {
    let relative = path
        .strip_prefix(session_root)
        .map_err(|_| AppError::invalid("Agent staging path escapes its session"))?;
    validate_normal_relative_path(relative)?;
    relative
        .components()
        .map(|component| match component {
            Component::Normal(value) => value
                .to_str()
                .map(str::to_owned)
                .ok_or_else(|| AppError::invalid("Agent staging path is not UTF-8")),
            _ => Err(AppError::invalid("Agent staging path is not normalized")),
        })
        .collect::<AppResult<Vec<_>>>()
        .map(|parts| parts.join("/"))
}

/// 原始字节 SHA-256 用于 CAS 与恢复判定，不能按 TOML/JSON 重新序列化后比较。
pub(super) fn revision_for_bytes(bytes: &[u8]) -> AgentWorkspaceRevision {
    AgentWorkspaceRevision::Sha256(sha256_hex(bytes))
}

/// 提取 revision 中的哈希表示，调用处保证输入来自同一原始字节快照。
pub(super) fn sha256_revision(bytes: &[u8]) -> AgentWorkspaceRevision {
    revision_for_bytes(bytes)
}

/// 生成固定小写十六进制摘要，避免新增 hash 编码依赖。
pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Journal 哈希字段只接受 64 位小写 SHA-256 字符串。
pub(super) fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// 让首次 journal 安装和中间目录同步使用同一平台策略。
pub(super) fn sync_directory(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        File::open(path)?.sync_all()
    }
    #[cfg(windows)]
    {
        let _ = path;
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        File::open(path)?.sync_all()
    }
}

/// 提交后再次持久化目标；Windows 必须取写句柄且不改原文件权限，失败时保留恢复 journal。
pub(super) fn sync_committed_file(path: &Path) -> AppResult<()> {
    #[cfg(windows)]
    let file = OpenOptions::new().write(true).open(path);
    #[cfg(not(windows))]
    let file = File::open(path);

    file.and_then(|file| file.sync_all())
        .and_then(|()| path.parent().map(sync_directory).unwrap_or_else(|| Ok(())))
        .map_err(|error| {
            AppError::outcome_unknown_with_source(
                "Agent workspace commit durability is unresolved",
                error,
            )
        })
}

/// 把共享数据根的锁错误压到安全 application 错误，并保留 typed 原因供诊断。
pub(super) fn storage_lock_error(error: crate::storage::StorageLockError) -> AppError {
    AppError::infrastructure_with_source("Agent workspace storage lock failed", error)
}

/// 后台阻塞任务 panic/取消时不伪装成磁盘提交成功。
pub(super) fn join_error(error: tokio::task::JoinError) -> AppError {
    AppError::infrastructure_with_source("Agent workspace storage task failed", error)
}

/// 将操作系统文件错误收敛到稳定的 application error，不外泄用户路径。
pub(super) fn io_error_with_context(context: &'static str, error: std::io::Error) -> AppError {
    AppError::infrastructure_with_source(context, error)
}

/// 将操作系统文件错误收敛到稳定的 application error，不外泄用户路径。
pub(super) fn io_error(error: std::io::Error) -> AppError {
    io_error_with_context("Agent workspace file operation failed", error)
}
