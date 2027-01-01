//! 传输端点路径校验、命名生成、符号链接跟随范围与目录包含判定。
//!
//! 本机路径按当前平台组件语义规范化，远端路径严格按 POSIX `/` 组件边界处理，
//! 防止 Windows 宿主语义污染远端判断或 symlink 逃逸出用户所选源目录。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
};

use kerminal_application::{AppError, AppResult};
use kerminal_domain::{
    files::{FileEndpoint, FileEntryKind},
    identity::TransferId,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    endpoint_session::{EndpointSession, ObjectMetadata},
    errors::map_io_error,
};

pub(super) const MAX_SOURCE_DIRECTORY_DEPTH: usize = 128;

/// 合并目录时按目标平台校验单层名称，远端合法名称不能变成本机路径穿越或数据流。
///
/// @author kongweiguang
pub(super) fn sibling_child(parent: &FileEndpoint, name: &str) -> AppResult<FileEndpoint> {
    if matches!(parent, FileEndpoint::Container { .. }) {
        return Err(AppError::unsupported("SFTP 传输不接受容器端点"));
    }
    parent
        .join_name(name)
        .map_err(|_| AppError::invalid("文件名无法安全保存到目标文件系统，请重命名后重试"))
}

/// 暂存名不复用用户文件名，避免长 UTF-8 basename 再次突破远端组件长度限制；owner 与随机 nonce 固定恢复身份。
///
/// @author kongweiguang
pub(super) fn create_staging_sibling(
    destination: &FileEndpoint,
    owner: &TransferId,
) -> AppResult<FileEndpoint> {
    endpoint_name(destination)?;
    let owner = safe_owner(owner.as_str());
    let staging_name = format!(
        ".kerminal-transfer-{owner}-{}.partial",
        Uuid::new_v4().simple()
    );
    let parent = endpoint_parent(destination)?;
    sibling_child(&parent, &staging_name)
}

/// 为目录内部文件生成短随机 sibling，避免用户 basename 过长并保持每次写入独立。
///
/// @author kongweiguang
pub(super) fn temporary_sibling(destination: &FileEndpoint) -> AppResult<FileEndpoint> {
    endpoint_name(destination)?;
    let staging_name = format!(".kerminal-file-{}.partial", Uuid::new_v4().simple());
    sibling_child(&endpoint_parent(destination)?, &staging_name)
}

/// 用不可变 token 派生短 sidecar 名称，使 marker 与暂存数据同目录且不受源文件名长度影响。
///
/// @author kongweiguang
pub(super) fn staging_marker_sibling(
    endpoint: &FileEndpoint,
    token: &str,
) -> AppResult<FileEndpoint> {
    if !valid_staging_token(token) {
        return Err(AppError::invalid("暂存 token 格式无效"));
    }
    endpoint_name(endpoint)?;
    sibling_child(
        &endpoint_parent(endpoint)?,
        &format!(".kerminal-owner-{token}.marker"),
    )
}

/// 只接纳 32 位小写十六进制 nonce，阻止 checkpoint 字段注入路径片段。
pub(super) fn valid_staging_token(token: &str) -> bool {
    token.len() == 32
        && token
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// 从完整命名形状校验 staging owner 与随机 nonce，拒绝前缀相似或旧孤儿路径冒充当前检查点。
///
/// @author kongweiguang
pub(super) fn checkpoint_owner_matches(staging: &FileEndpoint, owner: &TransferId) -> bool {
    let prefix = format!(".kerminal-transfer-{}-", safe_owner(owner.as_str()));
    endpoint_name(staging).is_ok_and(|name| {
        name.strip_prefix(&prefix)
            .and_then(|nonce| nonce.strip_suffix(".partial"))
            .is_some_and(valid_staging_token)
    })
}

/// 将本机路径转换成 UTF-8 单段名称，不能安全传给远端协议的名称会明确拒绝。
pub(super) fn endpoint_name(endpoint: &FileEndpoint) -> AppResult<String> {
    match endpoint {
        FileEndpoint::Local { path } => path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
            .ok_or_else(|| AppError::invalid("文件路径缺少可表示的名称")),
        FileEndpoint::Remote { path, .. } => path
            .as_str()
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty() && *name != ".")
            .map(str::to_owned)
            .ok_or_else(|| AppError::invalid("远端文件路径缺少名称")),
        FileEndpoint::Container { .. } => Err(AppError::unsupported("SFTP 传输不接受容器端点")),
    }
}

/// 返回端点同目录父路径，远端始终按 POSIX slash 规则而非宿主 Windows Path 解析。
pub(super) fn endpoint_parent(endpoint: &FileEndpoint) -> AppResult<FileEndpoint> {
    match endpoint {
        FileEndpoint::Local { path } => path
            .parent()
            .map(|parent| FileEndpoint::Local {
                path: parent.to_path_buf(),
            })
            .ok_or_else(|| AppError::invalid("本机目标没有可用父目录")),
        FileEndpoint::Remote { host_id, path } => path
            .parent()
            .map(|parent| FileEndpoint::Remote {
                host_id: host_id.clone(),
                path: parent,
            })
            .ok_or_else(|| AppError::invalid("远端目标没有可用父目录")),
        FileEndpoint::Container { .. } => Err(AppError::unsupported("SFTP 传输不接受容器端点")),
    }
}

/// 比较已规范化的源路径范围；远端按 POSIX 组件边界判断，避免 `/root/a` 错收 `/root/ab`。
/// 此判断只约束源端解引用；目标路径从不经过 canonicalize，避免写入或删除跟随目标链接。
///
/// @author kongweiguang
pub(super) fn endpoint_path_is_within(root: &FileEndpoint, candidate: &FileEndpoint) -> bool {
    match (root, candidate) {
        (FileEndpoint::Local { path: root }, FileEndpoint::Local { path: candidate }) => {
            candidate == root || candidate.starts_with(root)
        }
        (
            FileEndpoint::Remote {
                host_id: root_host,
                path: root,
            },
            FileEndpoint::Remote {
                host_id: candidate_host,
                path: candidate,
            },
        ) if root_host == candidate_host => {
            let root = root.as_str().trim_end_matches('/');
            let candidate = candidate.as_str();
            candidate == root
                || if root.is_empty() {
                    candidate.starts_with('/')
                } else {
                    candidate
                        .strip_prefix(root)
                        .is_some_and(|suffix| suffix.starts_with('/'))
                }
        }
        _ => false,
    }
}

/// 防止目录源的规范路径与目标父目录别名相交，并在任何 staging 所有权登记或写入前失败。
/// 只规范化已存在的目标父目录，再原样拼接最终 basename；目标叶始终不跟随，避免改变目标链接语义。
///
/// @author kongweiguang
pub(super) async fn ensure_directory_destination_outside_source(
    source_session: &EndpointSession,
    destination_session: &EndpointSession,
    source_root: &FileEndpoint,
    destination: &FileEndpoint,
) -> AppResult<()> {
    if !source_root.same_filesystem(destination) {
        return Ok(());
    }

    let canonical_source_root = source_session.canonicalize_source(source_root).await?;
    let destination_parent = endpoint_parent(destination)?;
    let canonical_destination_parent = destination_session
        .canonicalize_source(&destination_parent)
        .await?;
    let canonical_destination =
        sibling_child(&canonical_destination_parent, &endpoint_name(destination)?)?;
    if canonical_source_root.same_filesystem(&canonical_destination)
        && endpoint_path_is_within(&canonical_source_root, &canonical_destination)
    {
        return Err(AppError::invalid("目录不能复制到自身或其子目录"));
    }
    Ok(())
}

/// 统一处理源端 no-follow/canonicalize、类型复核和范围校验；目标 endpoint 不传入此函数。
/// 关闭跟随时保留原有 lstat 语义并拒绝链接，开启时使用解析后的同一 endpoint 做后续哈希与读取。
///
/// @author kongweiguang
pub(super) async fn resolve_source_object(
    session: &EndpointSession,
    source: &FileEndpoint,
    follow_symlinks: bool,
    allowed_root: Option<&FileEndpoint>,
) -> AppResult<(FileEndpoint, ObjectMetadata)> {
    let original = session
        .metadata(source)
        .await?
        .ok_or_else(|| AppError::not_found("传输源不存在"))?;
    if original.kind == FileEntryKind::Symlink && !follow_symlinks {
        return Err(AppError::unsupported(
            "源路径是符号链接，当前传输策略不跟随",
        ));
    }
    let resolved = if follow_symlinks {
        session.canonicalize_source(source).await?
    } else {
        source.clone()
    };
    let metadata = if follow_symlinks {
        session
            .metadata(&resolved)
            .await?
            .ok_or_else(|| AppError::not_found("符号链接目标不存在"))?
    } else {
        original
    };
    if metadata.kind == FileEntryKind::Symlink {
        return Err(AppError::conflict("规范源路径仍指向符号链接，拒绝递归解析"));
    }
    if let Some(root) = allowed_root
        && !endpoint_path_is_within(root, &resolved)
    {
        return Err(AppError::unsupported("符号链接目标超出所选源目录范围"));
    }
    Ok((resolved, metadata))
}

/// 文件源的跟随范围以用户选中文件的父目录为根，不能借单文件 symlink 读取任意外部路径。
///
/// @author kongweiguang
pub(super) async fn source_file_scope(
    session: &EndpointSession,
    source: &FileEndpoint,
    follow_symlinks: bool,
) -> AppResult<Option<FileEndpoint>> {
    if !follow_symlinks {
        return Ok(None);
    }
    session
        .canonicalize_source(&endpoint_parent(source)?)
        .await
        .map(Some)
}

/// SFTP 协议只提供秒级 mtime；默认策略开启时缺少源时间必须显式失败，不能静默伪称保留。
///
/// @author kongweiguang
pub(super) async fn apply_source_modified_time(
    session: &EndpointSession,
    destination: &FileEndpoint,
    source_metadata: &ObjectMetadata,
    preserve: bool,
) -> AppResult<()> {
    if !preserve {
        return Ok(());
    }
    let seconds = source_metadata
        .modified_seconds
        .ok_or_else(|| AppError::unsupported("源文件系统未提供可保留的修改时间"))?;
    session.set_modified_time(destination, seconds).await
}

/// 目录只接受范围内尚未访问的规范路径，并在入栈前限制深度以截断循环和极端树结构。
///
/// @author kongweiguang
pub(super) fn register_source_directory(
    visited: &mut HashSet<FileEndpoint>,
    directory: &FileEndpoint,
    depth: usize,
) -> AppResult<()> {
    if depth > MAX_SOURCE_DIRECTORY_DEPTH {
        return Err(AppError::unsupported("目录传输超过最大源目录深度"));
    }
    if !visited.insert(directory.clone()) {
        return Err(AppError::conflict("源目录中存在循环或重复的符号链接目标"));
    }
    Ok(())
}

/// 比较来源目录和目标目录的路径身份，规整本机 `.`/`..` 后阻止把目录复制进自身。
/// 远端路径继续按 POSIX 语义比较，不借用 Windows 宿主机的路径解释。
///
/// @author kongweiguang
pub(super) fn is_same_or_descendant(source: &FileEndpoint, destination: &FileEndpoint) -> bool {
    match (source, destination) {
        (FileEndpoint::Local { path: source }, FileEndpoint::Local { path: destination }) => {
            let source = normalize_local_path(source);
            let destination = normalize_local_path(destination);
            local_path_starts_with(&destination, &source)
        }
        (
            FileEndpoint::Remote { path: source, .. },
            FileEndpoint::Remote {
                path: destination, ..
            },
        ) => {
            let source = source.as_str().trim_end_matches('/');
            let destination = destination.as_str().trim_end_matches('/');
            destination == source
                || destination
                    .strip_prefix(source)
                    .is_some_and(|suffix| suffix.starts_with('/'))
        }
        _ => false,
    }
}

/// 通过真实文件系统路径再检查本机目录目标，拦截符号链接或 junction 将目标别名导回源目录。
/// 缺失的目标尾段会追加到最近的 canonical 祖先；验证发生在 staging 创建前，但标准路径 API
/// 无法阻止外部进程随后替换重解析点，因此仍存在 check-then-use 竞态，完整防护需要句柄相对的 no-follow 创建。
///
/// @author kongweiguang
pub(super) async fn local_destination_resolves_within_source(
    source: &Path,
    destination: &Path,
    cancellation: &CancellationToken,
) -> AppResult<bool> {
    let canonical_source = canonical_local_path_for_containment(source, cancellation).await?;
    let canonical_destination =
        canonical_local_path_for_containment(destination, cancellation).await?;
    Ok(local_path_starts_with(
        &canonical_destination,
        &canonical_source,
    ))
}

/// 为可能尚未创建的目标解析最长存在祖先，再按路径组件补回目标尾段以保留链接别名语义。
///
/// @author kongweiguang
pub(super) async fn canonical_local_path_for_containment(
    path: &Path,
    cancellation: &CancellationToken,
) -> AppResult<PathBuf> {
    let mut probe = absolute_path(path)?;
    let mut missing_tail = Vec::new();
    loop {
        let canonicalized = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                return Err(AppError::cancelled("目录目标路径检查已取消"));
            }
            result = tokio::fs::canonicalize(&probe) => result,
        };
        match canonicalized {
            Ok(mut canonical) => {
                for component in missing_tail.iter().rev() {
                    canonical.push(component);
                }
                if cancellation.is_cancelled() {
                    return Err(AppError::cancelled("目录目标路径检查已取消"));
                }
                return Ok(canonical);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let entry = tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => {
                        return Err(AppError::cancelled("目录目标路径检查已取消"));
                    }
                    result = tokio::fs::symlink_metadata(&probe) => result,
                };
                match entry {
                    // dangling symlink/junction 的目标无法验证，必须 fail closed，不能把它当普通缺失目录。
                    Ok(_) => return Err(AppError::invalid("目录目标包含无法解析的链接")),
                    Err(metadata_error) if metadata_error.kind() == io::ErrorKind::NotFound => {}
                    Err(metadata_error) => return Err(map_io_error(metadata_error)),
                }

                let Some(name) = probe.file_name() else {
                    return Err(map_io_error(error));
                };
                if name == "." || name == ".." {
                    return Err(AppError::invalid("目录目标路径包含无法安全解析的父目录段"));
                }
                missing_tail.push(name.to_os_string());
                let Some(parent) = probe.parent() else {
                    return Err(map_io_error(error));
                };
                probe = parent.to_path_buf();
            }
            Err(error) => return Err(map_io_error(error)),
        }
    }
}

/// 以当前平台的 Path components 折叠本机路径中的当前目录和可抵消的父目录段。
///
/// @author kongweiguang
pub(super) fn normalize_local_path(path: &Path) -> PathBuf {
    use std::path::Component;

    let mut normalized = PathBuf::new();
    let rooted = path.has_root();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if normalized.file_name().is_some() {
                    normalized.pop();
                } else if !rooted {
                    normalized.push("..");
                }
            }
        }
    }
    normalized
}

/// 使用组件边界判断本机父路径；Windows 文件系统的路径大小写按不敏感语义处理。
///
/// @author kongweiguang
pub(super) fn local_path_starts_with(candidate: &Path, parent: &Path) -> bool {
    #[cfg(windows)]
    {
        let candidate = candidate.to_string_lossy().to_lowercase();
        let parent = parent.to_string_lossy().to_lowercase();
        candidate == parent
            || candidate
                .strip_prefix(&parent)
                .is_some_and(|suffix| suffix.starts_with('\\') || suffix.starts_with('/'))
    }
    #[cfg(not(windows))]
    {
        candidate.starts_with(parent)
    }
}

/// 比较同目录 staging 约束时本机用 Path、远端用 RemotePath，禁止跨平台路径语义混用。
pub(super) fn same_parent_directory(left: &FileEndpoint, right: &FileEndpoint) -> bool {
    match (left, right) {
        (FileEndpoint::Local { path: left }, FileEndpoint::Local { path: right }) => {
            left.parent() == right.parent()
        }
        (
            FileEndpoint::Remote {
                host_id: left_host,
                path: left,
            },
            FileEndpoint::Remote {
                host_id: right_host,
                path: right,
            },
        ) => left_host == right_host && left.parent() == right.parent(),
        _ => false,
    }
}

/// Rename 候选在最后一个非隐藏扩展名前插入序号，名称只在初次入队时选择一次。
pub(super) fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(index) if index > 0 => (&name[..index], &name[index + 1..]),
        _ => (name, ""),
    }
}

/// owner 仅来自内部随机 TransferId；转成文件名允许字符以避免 opaque ID 被误作路径段。
pub(super) fn safe_owner(owner: &str) -> String {
    owner
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect()
}

/// 暂存提交 helper 要求绝对路径，且路径解析只发生在本机端点边界。
pub(super) fn absolute_path(path: &Path) -> AppResult<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        std::env::current_dir()
            .map(|current| current.join(path))
            .map_err(map_io_error)
    }
}
