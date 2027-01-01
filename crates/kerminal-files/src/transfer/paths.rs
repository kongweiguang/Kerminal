//! Transmission endpoint path verification, naming generation, symbolic link tracking, and directory inclusion determination.
//!
//! The local path is normalized according to the semantics of current platform components, while
//! the remote path is strictly processed according to POSIX `/` component boundaries. This prevents
//! Windows host-specific semantics from contaminating remote judgments or causing symlinks to
//! escape out of the user-specified source directory.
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

/// When merging directories, ensure that the single-level names match those of the target platform. Valid names from the remote side must not become local paths or part of data streams.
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

/// The temporary name is not reused for storing user files, thereby avoiding issues where long UTF-8 basenames exceed the maximum length limit of remote components. The identity is recovered using the owner information and a randomly generated nonce.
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

/// Generate short, random filenames for files within the directory. This helps to prevent the basename from becoming too long, and ensures that each write operation results in a unique filename.
///
/// @author kongweiguang
pub(super) fn temporary_sibling(destination: &FileEndpoint) -> AppResult<FileEndpoint> {
    endpoint_name(destination)?;
    let staging_name = format!(".kerminal-file-{}.partial", Uuid::new_v4().simple());
    sibling_child(&endpoint_parent(destination)?, &staging_name)
}

/// Use immutable tokens to generate short sidecar names. This ensures that the marker files are located in the same directory as the temporary data files, and it is not affected by the length of the source file names.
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

/// Only 32-bit, lowercase hexadecimal nonce values are allowed. This prevents the injection of path segments into the checkpoint field.
pub(super) fn valid_staging_token(token: &str) -> bool {
    token.len() == 32
        && token
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// By verifying the staging owner and random nonce using a comprehensive naming scheme, it’s possible to prevent situations where paths with similar prefixes or outdated orphan paths attempt to impersonate the current checkpoint.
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

/// Convert the local path to a UTF-8 encoded name. Names that cannot be safely transmitted over remote protocols will be rejected.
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

/// Return the parent directory of the endpoint. The remote system always uses POSIX slashes for path resolution, rather than the host Windows path.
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

/// Comparing the standardized range of source paths; the remote side uses POSIX component
/// boundaries to ensure that `/root/a` is not mistakenly identified as `/root/ab`. This check only
/// applies to the source side’s references; the target path never goes through any canonicalization
/// steps, thereby avoiding any writes or deletions related to the target links.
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

/// Ensures that the canonical path of the directory source does not overlap with the alias of the
/// target parent directory. This prevents any attempts to register or write data to the target
/// directory before it has been properly standardized. Only existing target parent directories are
/// standardized, and the final basename is concatenated directly to them. Target leaf nodes are
/// never modified, thereby maintaining the semantic consistency of the target links.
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

/// It handles the processing of no-follow/canonicalization tags, type validation, and range checks
/// at the source end. The target endpoint does not need to pass any parameters to this function.
/// When follow is disabled, the original lstat semantics are retained, and links are rejected. When
/// follow is enabled, the same endpoint used for parsing is still utilized for subsequent hashing
/// and retrieval operations.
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

/// The range of directories that can be accessed via this file source is determined by the parent directory of the selected file. It’s not possible to use symlinks to access files from any external paths.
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

/// The SFTP protocol only provides millisecond-level mtime information. When the default policy is enabled, failures due to lack of source time must be reported explicitly, and no silent failure mechanisms are available for such cases.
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

/// The directory only accepts standard paths that have not been accessed yet. The depth of the stack is also limited to prevent circular dependencies and overly complex tree structures from forming.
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

/// Compare the paths of the source directory and the target directory. Organize the directory
/// `.`/`..` on this machine to prevent the directory from being copied into it. The remote path
/// will continue to be compared according to POSIX semantics. The path interpretation of the
/// Windows host is not considered during the comparison.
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

/// By checking the local directory target through the real file system path, it is possible to
/// intercept symbolic links or junction points and redirect the target aliases back to the source
/// directory. Any missing target segments will be appended to the nearest canonical ancestor. This
/// verification occurs before staging creation, but the standard path API cannot prevent external
/// processes from replacing the resolution points later on. Therefore, there still exists a race
/// condition between "check-then-use". For complete protection, it is necessary to use a no-follow
/// creation method for handles.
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

/// For targets that may not have been created yet, the longest existing ancestor is used as the base. Then, the final segment of the target path is added back to maintain the semantic meaning of link aliases.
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
                    // The target of the dangling symlink/junction cannot be verified. It must be treated as a missing directory, not as an ordinary directory error.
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

/// Use the Path components of the current platform to collapse the local path, including the current directory and any parent directories that can be eliminated.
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

/// Use the component boundaries to determine the local parent path. In the Windows file system, path names are case-insensitive.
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

/// When comparing constraints within the same directory named “staging”, use “Path” for local paths and “RemotePath” for remote paths. Cross-platform path semantics should not be used together.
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

/// The renaming process involves inserting a serial number before the last non-hidden extension name. The name is only selected once during the initial allocation process.
pub(super) fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(index) if index > 0 => (&name[..index], &name[index + 1..]),
        _ => (name, ""),
    }
}

/// The owner value comes from a randomly generated internal TransferId. The file name is formatted in a way that avoids using opaque IDs as path segments.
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

/// The submission helper requires an absolute path. Path resolution only occurs at the local endpoint boundaries.
pub(super) fn absolute_path(path: &Path) -> AppResult<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        std::env::current_dir()
            .map(|current| current.join(path))
            .map_err(map_io_error)
    }
}
