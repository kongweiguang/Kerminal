//! 统一的带版本 TOML/字节文档原子仓储原语。
//!
//! 收敛 `configuration`、`workspace`、`configuration_sync` 与事务日志中重复的
//! 「限量安全读取 + 符号链接门禁 + `0o600` 暂存 + `sync_all` + CAS 提交 + 未知结果回读」样板，
//! 单一定义源保证崩溃一致性与错误分类一致。
//!
//! @author kongweiguang

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};

use kerminal_application::{AppError, AppResult, PublicErrorCode};
use kerminal_domain::preferences::ConfigRevision;
use sha2::{Digest, Sha256};

use crate::storage::{
    AtomicCommitError, CommitMode, commit_staged_file, commit_staged_file_with_replace_retry,
};

/// 计算原始字节的 SHA-256 十六进制 revision；用于保留注释和未知字段的精确字节 CAS。
///
/// @author kongweiguang
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 由文件内容字节构造 `ConfigRevision`，避免重新序列化 TOML 导致误判并发冲突。
///
/// @author kongweiguang
pub(crate) fn revision_for_bytes(bytes: &[u8]) -> ConfigRevision {
    ConfigRevision::from_sha256(sha256_hex(bytes))
}

/// 仅识别最终路径段上的符号链接，保留父目录链接在现有工作区中的兼容读取/写入语义。
///
/// @author kongweiguang
pub(crate) fn final_path_is_symlink(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.file_type().is_symlink()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// 按现有配置路径语义读取普通文件（跟随最终链接），`max_bytes` 为 `Some` 时在打开和读取两阶段限量。
///
/// @author kongweiguang
pub(crate) fn read_regular_file_bytes(
    path: &Path,
    max_bytes: Option<u64>,
    follow_symlink: bool,
) -> io::Result<Option<Vec<u8>>> {
    let link_metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = if link_metadata.file_type().is_symlink() {
        if !follow_symlink {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "target must not be a symbolic link",
            ));
        }
        fs::metadata(path)?
    } else {
        link_metadata
    };
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "target must be a regular file",
        ));
    }
    if let Some(limit) = max_bytes
        && metadata.len() > limit
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file exceeds configured size limit",
        ));
    }
    match max_bytes {
        Some(limit) => {
            let file = OpenOptions::new().read(true).open(path)?;
            let mut bytes = Vec::with_capacity(metadata.len().min(limit) as usize);
            file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "file exceeds configured size limit",
                ));
            }
            Ok(Some(bytes))
        }
        None => fs::read(path).map(Some),
    }
}

/// 原子提交策略：控制是否启用 Windows 1175 窄重试、提交前权限收敛及未知结果回读确认。
///
/// @author kongweiguang
#[derive(Clone, Copy)]
pub(crate) struct AtomicWriteOptions {
    /// 启用 `ReplaceFileW` 1175 的单次窄重试（仍要求重新通过 CAS 闭包）。
    pub(crate) replace_retry: bool,
    /// `CommitUnknown` 时立即只读回读目标字节确认是否已完整落盘；
    /// 对配置编辑器等需要保留 `.tmp` 供人工核对的写入应设为 `false`。
    pub(crate) verify_unknown_by_readback: bool,
    /// 在暂存和（确定成功时）目标文件上应用 Unix `0o600` 所有者权限。
    pub(crate) owner_only_permissions: bool,
}

impl Default for AtomicWriteOptions {
    /// 默认配置保留 `.tmp` 供未知提交回读核对，不自动重放也不静默吞错。
    fn default() -> Self {
        Self {
            replace_retry: false,
            verify_unknown_by_readback: false,
            owner_only_permissions: true,
        }
    }
}

/// 在目标同目录创建唯一 staging 文件、刷盘、执行调用方暂存后钩子与 CAS/备份门禁并原子提交。
///
/// - `on_staged` 在暂存文件写完刷盘后、提交前执行（例如施加 Windows SID DACL 权限）；
/// - 确定未提交时自动清理 staging 文件；
/// - `CommitUnknown` 且未确认回读一致时保留 staging 文件（若仍存在），供恢复流程核对。
/// - 所有错误上下文均使用 `&'static str`，遵循 `AppError` 禁止动态拼接敏感路径/内容的契约。
///
/// @author kongweiguang
pub(crate) fn atomic_write_bytes_with_hook<F, H>(
    destination: &Path,
    bytes: &[u8],
    options: AtomicWriteOptions,
    on_staged: H,
    before_commit: F,
    label: &'static str,
) -> AppResult<()>
where
    F: Fn() -> AppResult<CommitMode>,
    H: FnOnce(&Path),
{
    let parent = destination
        .parent()
        .ok_or_else(|| AppError::invalid(label))?;
    fs::create_dir_all(parent)
        .map_err(|source| AppError::infrastructure_with_source(label, source))?;

    let mut temp_name = destination
        .file_name()
        .ok_or_else(|| AppError::invalid(label))?
        .to_os_string();
    temp_name.push(format!(".{}.tmp", uuid::Uuid::new_v4()));
    let temp_path = parent.join(temp_name);

    let write_result = (|| -> AppResult<()> {
        create_and_sync_staging(&temp_path, bytes, options.owner_only_permissions, label)?;
        on_staged(&temp_path);
        let mode = before_commit()?;
        let commit_result = if options.replace_retry {
            commit_staged_file_with_replace_retry(&temp_path, destination, mode, bytes, || {
                before_commit().is_ok_and(|retried| retried == mode)
            })
        } else {
            commit_staged_file(&temp_path, destination, mode)
        };
        match commit_result {
            Ok(()) => {
                if options.owner_only_permissions {
                    apply_owner_only_if_unix(destination);
                }
                Ok(())
            }
            Err(AtomicCommitError::NotCommitted(source)) => {
                if final_path_is_symlink(destination).unwrap_or(false) {
                    Err(AppError::conflict("符号链接文件可以读取，但不能覆盖").with_source(source))
                } else if matches!(
                    source.kind(),
                    io::ErrorKind::AlreadyExists | io::ErrorKind::NotFound
                ) {
                    Err(AppError::conflict("文件状态已变化，请重新读取后保存").with_source(source))
                } else {
                    Err(AppError::infrastructure_with_source(label, source))
                }
            }
            Err(AtomicCommitError::CommitUnknown(source)) => {
                if options.verify_unknown_by_readback
                    && fs::read(destination).is_ok_and(|actual| actual == bytes)
                {
                    if options.owner_only_permissions {
                        apply_owner_only_if_unix(destination);
                    }
                    return Ok(());
                }
                Err(AppError::outcome_unknown_with_source(
                    "保存结果未知，请重新读取后确认",
                    source,
                ))
            }
        }
    })();

    if write_result
        .as_ref()
        .is_err_and(|error| error.public_code() != PublicErrorCode::OutcomeUnknown)
    {
        let _ = fs::remove_file(&temp_path);
    }
    write_result
}

/// 在目标同目录创建唯一 staging 文件、刷盘、执行调用方 CAS/备份门禁并原子提交。
///
/// @author kongweiguang
pub(crate) fn atomic_write_bytes<F>(
    destination: &Path,
    bytes: &[u8],
    options: AtomicWriteOptions,
    before_commit: F,
    label: &'static str,
) -> AppResult<()>
where
    F: Fn() -> AppResult<CommitMode>,
{
    atomic_write_bytes_with_hook(destination, bytes, options, |_| {}, before_commit, label)
}

/// 在已确定文件存在/缺失且无符号链接的前提下执行简单原子写入，适用于 sync 元数据/凭据文件。
///
/// @author kongweiguang
pub(crate) fn atomic_write_simple(
    destination: &Path,
    bytes: &[u8],
    owner_only_permissions: bool,
    verify_unknown_by_readback: bool,
    label: &'static str,
) -> AppResult<()> {
    let options = AtomicWriteOptions {
        replace_retry: false,
        verify_unknown_by_readback,
        owner_only_permissions,
    };
    atomic_write_bytes(
        destination,
        bytes,
        options,
        || match fs::symlink_metadata(destination) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                Err(AppError::conflict("目标路径不是普通文件"))
            }
            Ok(_) => Ok(CommitMode::ReplaceExisting),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(CommitMode::CreateNew),
            Err(source) => Err(AppError::infrastructure_with_source(label, source)),
        },
        label,
    )
}

/// 在 staging 文件写入完整字节并执行 `sync_all`；Unix 默认以 `0o600` 创建。
fn create_and_sync_staging(
    temp_path: &Path,
    bytes: &[u8],
    owner_only: bool,
    label: &'static str,
) -> AppResult<()> {
    #[cfg(unix)]
    let mut temp_file = {
        use std::os::unix::fs::OpenOptionsExt;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        if owner_only {
            options.mode(0o600);
        }
        options.open(temp_path)
    }
    .map_err(|source| AppError::infrastructure_with_source(label, source))?;
    #[cfg(not(unix))]
    let mut temp_file = {
        let _ = owner_only;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(temp_path)
    }
    .map_err(|source| AppError::infrastructure_with_source(label, source))?;

    temp_file
        .write_all(bytes)
        .map_err(|source| AppError::infrastructure_with_source(label, source))?;
    temp_file
        .sync_all()
        .map_err(|source| AppError::infrastructure_with_source(label, source))?;
    Ok(())
}

/// Unix 上收敛目标文件权限到所有者可读写；Windows 依赖目标 ACL 与父目录权限。
fn apply_owner_only_if_unix(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/// 带 revision 的已解码文档快照；保留原始字节哈希供并发编辑做精确 CAS。
#[derive(Clone, Debug)]
pub(crate) struct VersionedDocument<T> {
    pub(crate) value: T,
    pub(crate) revision: ConfigRevision,
}

/// `VersionedTomlStore<T>` 使用的编解码与校验策略。
pub(crate) trait TomlDocumentCodec<T> {
    /// 读取并校验原始 TOML 文本，返回领域/DTO 值。
    fn decode(&self, relative: &Path, source: &str) -> AppResult<T>;
    /// 将新值编码为 TOML 文本；传入现有原文便于实现保留未知字段与注释的 patch。
    fn encode(&self, relative: &Path, existing: Option<&str>, value: &T) -> AppResult<String>;
}

/// 面向任意 TOML 文档类型的泛型原子存储；统一处理 revision CAS、可选备份与未知结果回读。
///
/// @author kongweiguang
pub(crate) struct VersionedTomlStore<T, C> {
    root: PathBuf,
    codec: C,
    options: AtomicWriteOptions,
    label: &'static str,
    _marker: PhantomData<T>,
}

impl<T, C> VersionedTomlStore<T, C>
where
    C: TomlDocumentCodec<T>,
{
    /// 绑定数据根目录与文档编解码器；调用方应在共享 `StorageCoordinator` 锁内调用读写方法。
    pub(crate) fn new(
        root: impl Into<PathBuf>,
        codec: C,
        options: AtomicWriteOptions,
        label: &'static str,
    ) -> Self {
        Self {
            root: root.into(),
            codec,
            options,
            label,
            _marker: PhantomData,
        }
    }

    /// 读取并解码单份相对路径文档，缺失返回 `Ok(None)`，损坏或非法 UTF-8 显式报错。
    pub(crate) fn load(&self, relative: &Path) -> AppResult<Option<VersionedDocument<T>>> {
        let path = self.root.join(relative);
        let Some(bytes) = read_regular_file_bytes(&path, None, true)
            .map_err(|source| AppError::infrastructure_with_source("读取配置文档失败", source))?
        else {
            return Ok(None);
        };
        let source = String::from_utf8(bytes)
            .map_err(|source| AppError::configuration_corrupt(self.label).with_source(source))?;
        let revision = revision_for_bytes(source.as_bytes());
        let value = self.codec.decode(relative, &source)?;
        Ok(Some(VersionedDocument { value, revision }))
    }

    /// 按精确 revision CAS 原子保存文档；写入前先复核目标非符号链接与磁盘原文 revision。
    ///
    /// 返回的新 `ConfigRevision` 绑定实际落盘字节；若平台提交返回 `OutcomeUnknown`，
    /// 会按 `AtomicWriteOptions` 选择立即回读确认或保留 `.tmp` 供上层核对。
    pub(crate) fn save(
        &self,
        relative: &Path,
        value: &T,
        expected_revision: Option<&ConfigRevision>,
    ) -> AppResult<ConfigRevision> {
        let path = self.root.join(relative);
        if final_path_is_symlink(&path)
            .map_err(|source| AppError::infrastructure_with_source("检查配置目标失败", source))?
        {
            return Err(AppError::conflict(
                "符号链接配置可以读取，但不能通过编辑器覆盖",
            ));
        }
        let existing_bytes = read_regular_file_bytes(&path, None, true)
            .map_err(|source| AppError::infrastructure_with_source("读取配置文档失败", source))?;
        let existing_source = existing_bytes
            .map(String::from_utf8)
            .transpose()
            .map_err(|source| AppError::configuration_corrupt(self.label).with_source(source))?;
        match (expected_revision, existing_source.as_deref()) {
            (None, None) => {}
            (Some(expected), Some(current))
                if expected.as_str() == revision_for_bytes(current.as_bytes()).as_str() => {}
            _ => {
                return Err(AppError::conflict("配置已被其它操作修改，请重新读取后保存"));
            }
        }
        let next_source = self
            .codec
            .encode(relative, existing_source.as_deref(), value)?;
        // 写入前再以同一 decoder 复核编码结果，防止 encode 生成不符合 schema 的文档。
        let _ = self.codec.decode(relative, &next_source)?;
        atomic_write_bytes(
            &path,
            next_source.as_bytes(),
            self.options,
            || {
                if final_path_is_symlink(&path).map_err(|source| {
                    AppError::infrastructure_with_source("检查配置目标失败", source)
                })? {
                    return Err(AppError::conflict(
                        "符号链接配置可以读取，但不能通过编辑器覆盖",
                    ));
                }
                let latest = read_regular_file_bytes(&path, None, true).map_err(|source| {
                    AppError::infrastructure_with_source("重新读取配置文档失败", source)
                })?;
                match (expected_revision, latest.as_deref()) {
                    (None, None) => Ok(CommitMode::CreateNew),
                    (Some(expected), Some(current))
                        if expected.as_str() == revision_for_bytes(current).as_str() =>
                    {
                        Ok(CommitMode::ReplaceExisting)
                    }
                    _ => Err(AppError::conflict("配置已被其它操作修改，请重新读取后保存")),
                }
            },
            self.label,
        )?;
        Ok(revision_for_bytes(next_source.as_bytes()))
    }
}
