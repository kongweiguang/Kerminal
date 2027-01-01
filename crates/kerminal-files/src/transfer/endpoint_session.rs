//! Adapted for file access and submission via local and SFTP endpoints. Transmission orchestration is kept within the parent module to ensure a single lifecycle owner for all processes.
//!
//! @author kongweiguang

use std::{
    io,
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};

use kerminal_application::{
    AppError, AppResult,
    connections::{ChannelLane, OpenSftpRequest, RemoteConnectionLease},
};
use kerminal_domain::{
    files::{FileEndpoint, FileEntryKind, FileRevision, RemotePath},
    identity::HostId,
};
use kerminal_storage::storage::{CommitMode, commit_staged_file};
use russh_sftp::{
    client::{Config as SftpClientConfig, SftpSession, error::Error as SftpError},
    protocol::{FileAttributes, OpenFlags, StatusCode},
};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
    time::{Instant, timeout_at},
};
use tokio_util::sync::CancellationToken;

use super::super::sftp::{RemoteCommitError, RemoteCommitMode, SftpFileProvider};
use super::errors::{
    local_kind, local_permissions, map_atomic_commit, map_directory_rename_error, map_io_error,
    map_remote_stream_error, remote_kind,
};
use super::paths::absolute_path;
use super::staging::{STAGING_MARKER_MAX_BYTES, StagingArtifact, StagingDisposition, StagingKind};
use super::{BoxReader, BoxWriter};
/// Single endpoint file access channel; Local does not consume network resources, while Remote only holds the current SFTP subsystem.
#[derive(Clone)]
pub(super) enum EndpointSession {
    Local,
    Remote {
        host_id: HostId,
        session: Arc<SftpSession>,
        lease: RemoteConnectionLease,
    },
}

impl EndpointSession {
    /// Each endpoint attempts to hold the lease independently. When closing, the SFTP channel is first released, followed by the termination of the SSH route.
    pub(super) async fn open(
        files: &SftpFileProvider,
        endpoint: &FileEndpoint,
        cancellation: &CancellationToken,
        config: SftpClientConfig,
    ) -> AppResult<Self> {
        match endpoint {
            FileEndpoint::Local { .. } => Ok(Self::Local),
            FileEndpoint::Remote { host_id, .. } => {
                let (session, lease) = files
                    .open_session_with_config(
                        host_id,
                        ChannelLane::Bulk,
                        cancellation.clone(),
                        config,
                    )
                    .await?;
                Ok(Self::Remote {
                    host_id: host_id.clone(),
                    session: Arc::new(session),
                    lease,
                })
            }
            FileEndpoint::Container { .. } => Err(AppError::unsupported("SFTP 传输不处理容器路径")),
        }
    }

    /// Close the local stateless endpoint or remote route. If the route is not officially closed, a retry mechanism will be provided to the caller.
    pub(super) async fn close_until(&self, deadline: Instant) -> AppResult<()> {
        if let Self::Remote { session, lease, .. } = self {
            let channel_result = match timeout_at(deadline, session.close()).await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(error)) => Err(AppError::infrastructure_with_source(
                    "传输 SFTP 子通道关闭失败",
                    error,
                )),
                Err(_) => Err(AppError::timeout("传输 SFTP 子通道关闭")),
            };
            let lease_result = lease
                .close_until(deadline, "SFTP transfer endpoint completed")
                .await;
            match lease_result {
                // When the SSH route is disabled, all sub-channels involved in the underlying transmission are also disabled. In this case, the individual SFTP close receipts no longer determine the resource's availability.
                Ok(()) => {
                    if let Err(error) = channel_result {
                        tracing::debug!(
                            error_code = error.public_code().as_str(),
                            "SSH route 已关闭，忽略已失效子通道的关闭回执"
                        );
                    }
                    Ok(())
                }
                Err(error) => Err(error),
            }
        } else {
            Ok(())
        }
    }

    /// Exclusive creation of markers; the preparation phase also responds to cancellations.
    /// Streaming cannot get stuck on WRITE ACK due to request timeouts. The incomplete markers
    /// after cancellation are still verified by the original staging owner, and unknown writes are
    /// not considered cleared.
    ///
    /// @author kongweiguang
    pub(super) async fn create_staging_marker(
        &self,
        artifact: &StagingArtifact,
        cancellation: &CancellationToken,
    ) -> AppResult<()> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("传输暂存准备已取消"));
        }
        let bytes = artifact.marker_bytes()?;
        match (self, &artifact.marker) {
            (Self::Local, FileEndpoint::Local { path }) => {
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(path)
                    .await
                    .map_err(map_io_error)?;
                file.write_all(&bytes).await.map_err(map_io_error)?;
                file.sync_all().await.map_err(map_io_error)
            }
            (
                Self::Remote {
                    host_id, session, ..
                },
                FileEndpoint::Remote {
                    host_id: marker_host,
                    path,
                },
            ) if host_id == marker_host => {
                write_remote_staging_marker(session, path, &bytes, cancellation).await
            }
            _ => Err(AppError::unsupported("暂存 marker 与访问通道端点不匹配")),
        }
    }

    /// When there are any missing or replaced parts in the complete small-sidecar content, further transmission and cleanup will be refused.
    pub(super) async fn verify_staging_marker(&self, artifact: &StagingArtifact) -> AppResult<()> {
        let expected = artifact.marker_bytes()?;
        let actual = self.read_staging_marker(&artifact.marker).await?;
        if actual.as_deref() == Some(expected.as_slice()) {
            Ok(())
        } else {
            Err(AppError::conflict("传输暂存 marker 缺失或归属已变化"))
        }
    }

    /// Limit the read length of the marker, and confirm that the handle is closed by reading from the remote entry to return the client quota.
    ///
    /// @author kongweiguang
    async fn read_staging_marker(&self, marker: &FileEndpoint) -> AppResult<Option<Vec<u8>>> {
        match (self, marker) {
            (Self::Local, FileEndpoint::Local { path }) => {
                let file = match fs::File::open(path).await {
                    Ok(file) => file,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                    Err(error) => return Err(map_io_error(error)),
                };
                let mut bytes = Vec::new();
                file.take(STAGING_MARKER_MAX_BYTES + 1)
                    .read_to_end(&mut bytes)
                    .await
                    .map_err(map_io_error)?;
                if bytes.len() as u64 > STAGING_MARKER_MAX_BYTES {
                    return Err(AppError::conflict("传输暂存 marker 大小无效"));
                }
                Ok(Some(bytes))
            }
            (
                Self::Remote {
                    host_id, session, ..
                },
                FileEndpoint::Remote {
                    host_id: marker_host,
                    path,
                },
            ) if host_id == marker_host => read_remote_staging_marker(session, path).await,
            _ => Err(AppError::unsupported("暂存 marker 与访问通道端点不匹配")),
        }
    }

    /// Only the markers that serve to indicate ownership, as well as those temporary objects
    /// created during this process, should be deleted. Only after verifying that the original paths
    /// have been removed can the persistent owners be released. Markers and owners related to
    /// unknown creation or cleanup processes should remain intact. Resources cannot be forgotten
    /// simply by one removal notification.
    ///
    /// @author kongweiguang
    pub(super) async fn cleanup_owned_artifact(&self, artifact: &StagingArtifact) -> AppResult<()> {
        let expected = artifact.marker_bytes()?;
        let actual_marker = self.read_staging_marker(&artifact.marker).await?;
        let stage_metadata = self.metadata(&artifact.endpoint).await?;
        let Some(actual_marker) = actual_marker else {
            return if stage_metadata.is_none() {
                Ok(())
            } else {
                Err(AppError::conflict("暂存对象缺少 owner marker，拒绝删除"))
            };
        };
        if actual_marker != expected {
            return Err(AppError::conflict("暂存 owner marker 已被替换，拒绝删除"));
        }
        if artifact.disposition == StagingDisposition::Committed {
            if stage_metadata.is_some() {
                return Err(AppError::conflict("已提交暂存路径出现新对象，拒绝清理"));
            }
        } else if let Some(metadata) = stage_metadata {
            if !artifact.stage_owned {
                return Err(AppError::conflict(
                    "暂存对象创建结果未确认，保留 marker 以避免清理外部对象",
                ));
            }
            let expected_kind = match artifact.kind {
                StagingKind::File => FileEntryKind::File,
                StagingKind::Tree => FileEntryKind::Directory,
            };
            if metadata.kind != expected_kind {
                return Err(AppError::conflict("暂存对象类型已变化，拒绝删除"));
            }
            match artifact.kind {
                StagingKind::File => self.remove_staging_file(&artifact.endpoint).await?,
                StagingKind::Tree => self.remove_staging_tree(&artifact.endpoint).await?,
            }
        }
        self.remove_staging_file(&artifact.marker).await?;
        if self.metadata(&artifact.endpoint).await?.is_some()
            || self.metadata(&artifact.marker).await?.is_some()
        {
            return Err(AppError::conflict(
                "暂存清理后原路径仍存在，保留 owner 以待核对",
            ));
        }
        Ok(())
    }

    /// Deleting an ordinary file or symlink and treating the explicit absence as an idempotent success.
    async fn remove_staging_file(&self, endpoint: &FileEndpoint) -> AppResult<()> {
        match (self, endpoint) {
            (Self::Local, FileEndpoint::Local { path }) => match fs::remove_file(path).await {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(map_io_error(error)),
            },
            (
                Self::Remote {
                    host_id, session, ..
                },
                FileEndpoint::Remote {
                    host_id: endpoint_host,
                    path,
                },
            ) if host_id == endpoint_host => match session.remove_file(path.as_str()).await {
                Ok(()) => Ok(()),
                Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => {
                    Ok(())
                }
                Err(error) => Err(super::super::sftp::map_sftp_error(error)),
            },
            _ => Err(AppError::unsupported("暂存清理端点与访问通道不匹配")),
        }
    }

    /// It recursively deletes verified directory trees without following symbolic links. Directory operations use isolated channels to limit the lifetime of handles after interruptions.
    ///
    /// @author kongweiguang
    async fn remove_staging_tree(&self, root: &FileEndpoint) -> AppResult<()> {
        let mut pending = vec![(root.clone(), false)];
        while let Some((current, visited)) = pending.pop() {
            let Some(metadata) = self.metadata(&current).await? else {
                continue;
            };
            if metadata.kind != FileEntryKind::Directory {
                self.remove_staging_file(&current).await?;
            } else if visited {
                match (self, &current) {
                    (Self::Local, FileEndpoint::Local { path }) => {
                        fs::remove_dir(path).await.map_err(map_io_error)?
                    }
                    (
                        Self::Remote {
                            host_id, session, ..
                        },
                        FileEndpoint::Remote {
                            host_id: endpoint_host,
                            path,
                        },
                    ) if host_id == endpoint_host => session
                        .remove_dir(path.as_str())
                        .await
                        .map_err(super::super::sftp::map_sftp_error)?,
                    _ => return Err(AppError::unsupported("暂存目录端点与访问通道不匹配")),
                }
            } else {
                pending.push((current.clone(), true));
                for (child, _, _, _) in self.list_children_for_cleanup(&current).await? {
                    pending.push((child, false));
                }
            }
        }
        Ok(())
    }

    /// Verifies that the routes held by the cleaner indeed correspond to the artifact endpoints. This helps prevent accidental deletion of files with the same path across different hosts.
    pub(super) fn owns(&self, endpoint: &FileEndpoint) -> bool {
        match (self, endpoint) {
            (Self::Local, FileEndpoint::Local { .. }) => true,
            (
                Self::Remote { host_id, .. },
                FileEndpoint::Remote {
                    host_id: endpoint_host,
                    ..
                },
            ) => host_id == endpoint_host,
            _ => false,
        }
    }

    /// Returns whether the current endpoint holds any SSH/SFTP resources that require explicit termination.
    pub(super) fn has_remote_resources(&self) -> bool {
        matches!(self, Self::Remote { .. })
    }

    /// Returns metadata that does not follow symbolic links. The re-validation and recursive traversal processes use this distinction to differentiate between ordinary directory items.
    pub(super) async fn metadata(
        &self,
        endpoint: &FileEndpoint,
    ) -> AppResult<Option<ObjectMetadata>> {
        match (self, endpoint) {
            (Self::Local, FileEndpoint::Local { path }) => match fs::symlink_metadata(path).await {
                Ok(metadata) => Ok(Some(local_metadata(&metadata))),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(map_io_error(error)),
            },
            (Self::Remote { session, .. }, FileEndpoint::Remote { path, .. }) => match session
                .symlink_metadata(path.as_str())
                .await
            {
                Ok(metadata) => Ok(Some(remote_metadata(&metadata))),
                Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => {
                    Ok(None)
                }
                Err(error) => Err(super::super::sftp::map_sftp_error(error)),
            },
            _ => Err(AppError::unsupported("文件端点与已打开的访问通道不匹配")),
        }
    }

    /// Obtain the canonical path for the source object or existing target parent directory, so that
    /// the read range can be compared with the self-contained gate of the directory. The final
    /// basename of the target is not passed through this entry; writing and cleaning still
    /// reference the specific target leaf without referencing it directly.
    ///
    /// @author kongweiguang
    pub(super) async fn canonicalize_source(
        &self,
        endpoint: &FileEndpoint,
    ) -> AppResult<FileEndpoint> {
        match (self, endpoint) {
            (Self::Local, FileEndpoint::Local { path }) => Ok(FileEndpoint::Local {
                path: fs::canonicalize(path).await.map_err(map_io_error)?,
            }),
            (
                Self::Remote {
                    host_id, session, ..
                },
                FileEndpoint::Remote {
                    host_id: endpoint_host,
                    path,
                },
            ) if host_id == endpoint_host => {
                let canonical = session
                    .canonicalize(path.as_str())
                    .await
                    .map_err(super::super::sftp::map_sftp_error)?;
                let canonical = RemotePath::parse(&canonical)
                    .map_err(|_| AppError::invalid("SFTP 规范源路径无效"))?;
                Ok(FileEndpoint::Remote {
                    host_id: host_id.clone(),
                    path: canonical,
                })
            }
            _ => Err(AppError::unsupported("源路径与已打开的访问通道不匹配")),
        }
    }

    /// The directory of ordinary transmission multiplexing endpoints. Preserve the POSIX names and avoid rehandshaking for each directory.
    ///
    /// @author kongweiguang
    pub(super) async fn list_children(
        &self,
        endpoint: &FileEndpoint,
    ) -> AppResult<Vec<(FileEndpoint, String, FileEntryKind, u64)>> {
        match (self, endpoint) {
            (Self::Local, FileEndpoint::Local { path }) => {
                let mut reader = fs::read_dir(path).await.map_err(map_io_error)?;
                let mut output = Vec::new();
                while let Some(entry) = reader.next_entry().await.map_err(map_io_error)? {
                    let child_path = entry.path();
                    let metadata = fs::symlink_metadata(&child_path)
                        .await
                        .map_err(map_io_error)?;
                    let name = entry
                        .file_name()
                        .into_string()
                        .map_err(|_| AppError::unsupported("本机目录包含无法表示的文件名"))?;
                    output.push((
                        FileEndpoint::Local { path: child_path },
                        name,
                        local_kind(&metadata),
                        metadata.len(),
                    ));
                }
                Ok(output)
            }
            (Self::Remote { session, .. }, FileEndpoint::Remote { host_id, path }) => {
                read_remote_directory(session, host_id, path).await
            }
            _ => Err(AppError::unsupported("文件端点与已打开的访问通道不匹配")),
        }
    }

    /// Clean up the original lease that was used for read and reuse, but only occupy the child channels. Discard the session after the timeout, and only close the channel used for this directory read operation.
    ///
    /// @author kongweiguang
    pub(super) async fn list_children_for_cleanup(
        &self,
        endpoint: &FileEndpoint,
    ) -> AppResult<Vec<(FileEndpoint, String, FileEntryKind, u64)>> {
        match (self, endpoint) {
            (Self::Local, FileEndpoint::Local { .. }) => self.list_children(endpoint).await,
            (
                Self::Remote { host_id, lease, .. },
                FileEndpoint::Remote {
                    host_id: endpoint_host,
                    path,
                },
            ) if host_id == endpoint_host => {
                let channel = lease
                    .open_sftp(
                        OpenSftpRequest {
                            lane: ChannelLane::Bulk,
                        },
                        CancellationToken::new(),
                    )
                    .await?;
                let session = SftpSession::new(channel)
                    .await
                    .map_err(super::super::sftp::map_sftp_error)?;
                read_remote_directory_for_cleanup(session, host_id, path).await
            }
            _ => Err(AppError::unsupported("清理目录端点与原访问通道不匹配")),
        }
    }

    /// Unify the read streams for local and SFTP connections; when the process is successfully completed, the calling party must call shutdown to return the SFTP handle quota.
    ///
    /// @author kongweiguang
    pub(super) async fn open_reader(&self, endpoint: &FileEndpoint) -> AppResult<BoxReader> {
        match (self, endpoint) {
            (Self::Local, FileEndpoint::Local { path }) => {
                Ok(Box::new(fs::File::open(path).await.map_err(map_io_error)?))
            }
            (Self::Remote { session, .. }, FileEndpoint::Remote { path, .. }) => Ok(Box::new(
                session
                    .open(path.as_str())
                    .await
                    .map_err(super::super::sftp::map_sftp_error)?,
            )),
            _ => Err(AppError::unsupported("文件端点与已打开的读取通道不匹配")),
        }
    }

    /// Write to the prepared partial files. The “create-new” option prevents overwriting unverified
    /// files; resume operations only affects existing owner paths. In Unix systems, setting file
    /// permissions to 0600 for new files is handled by Tokio OpenOptions’ built-in functionality,
    /// without the need for any additional standard traits.
    pub(super) async fn open_writer(
        &self,
        endpoint: &FileEndpoint,
        create_new: bool,
    ) -> AppResult<BoxWriter> {
        match (self, endpoint) {
            (Self::Local, FileEndpoint::Local { path }) => {
                let mut options = fs::OpenOptions::new();
                options.write(true).create_new(create_new);
                #[cfg(unix)]
                if create_new {
                    options.mode(0o600);
                }
                Ok(Box::new(options.open(path).await.map_err(map_io_error)?))
            }
            (Self::Remote { session, .. }, FileEndpoint::Remote { path, .. }) => {
                let file = if create_new {
                    session
                        .open_with_flags(
                            path.as_str(),
                            OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
                        )
                        .await
                } else {
                    session
                        .open_with_flags(path.as_str(), OpenFlags::WRITE)
                        .await
                }
                .map_err(super::super::sftp::map_sftp_error)?;
                Ok(Box::new(file))
            }
            _ => Err(AppError::unsupported("文件端点与已打开的写入通道不匹配")),
        }
    }

    /// Setting file or directory permissions: The local Windows system only supports read-only mapping. POSIX mode is not represented as a complete ACL in the mapping process.
    pub(super) async fn set_permissions(
        &self,
        endpoint: &FileEndpoint,
        mode: Option<u32>,
    ) -> AppResult<()> {
        let Some(mode) = mode else { return Ok(()) };
        match (self, endpoint) {
            (Self::Local, FileEndpoint::Local { path }) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(path, std::fs::Permissions::from_mode(mode & 0o7777))
                        .await
                        .map_err(map_io_error)
                }
                #[cfg(not(unix))]
                {
                    let mut permissions = fs::metadata(path)
                        .await
                        .map_err(map_io_error)?
                        .permissions();
                    permissions.set_readonly(mode & 0o222 == 0);
                    fs::set_permissions(path, permissions)
                        .await
                        .map_err(map_io_error)
                }
            }
            (Self::Remote { session, .. }, FileEndpoint::Remote { path, .. }) => session
                .set_metadata(
                    path.as_str(),
                    FileAttributes {
                        permissions: Some(mode & 0o7777),
                        ..FileAttributes::empty()
                    },
                )
                .await
                .map_err(super::super::sftp::map_sftp_error),
            _ => Err(AppError::unsupported("文件权限设置端点与访问通道不匹配")),
        }
    }

    /// After the file data is completed, but before any final permissions are set, the modification
    /// time can be restored with millisecond accuracy. Any missing or out-of-bounds values must be
    /// explicitly handled by the caller. The local time is written into the blocking pool, while
    /// remote systems follow the 32-bit second field boundary specified in SFTP v3 protocol.
    ///
    /// @author kongweiguang
    pub(super) async fn set_modified_time(
        &self,
        endpoint: &FileEndpoint,
        seconds: u64,
    ) -> AppResult<()> {
        match (self, endpoint) {
            (Self::Local, FileEndpoint::Local { path }) => {
                let path = path.to_path_buf();
                tokio::task::spawn_blocking(move || Self::set_local_modified_time(&path, seconds))
                    .await
                    .map_err(|error| {
                        AppError::infrastructure_with_source("本机修改时间设置任务异常", error)
                    })?
                    .map_err(map_io_error)
            }
            (Self::Remote { session, .. }, FileEndpoint::Remote { path, .. }) => {
                let mtime = u32::try_from(seconds)
                    .map_err(|_| AppError::invalid("源文件修改时间超出 SFTP 协议范围"))?;
                session
                    .set_metadata(
                        path.as_str(),
                        FileAttributes {
                            mtime: Some(mtime),
                            ..FileAttributes::empty()
                        },
                    )
                    .await
                    .map_err(super::super::sftp::map_sftp_error)
            }
            _ => Err(AppError::unsupported("修改时间端点与访问通道不匹配")),
        }
    }

    /// Synchronize partial file data. The resend of checkpoints is only performed after the flush/sync operation is completed. If the attempt fails, the corresponding endpoint will be closed.
    ///
    /// @author kongweiguang
    pub(super) async fn sync_file(&self, endpoint: &FileEndpoint) -> AppResult<()> {
        match (self, endpoint) {
            (Self::Local, FileEndpoint::Local { path }) => fs::OpenOptions::new()
                .write(true)
                .open(path)
                .await
                .map_err(map_io_error)?
                .sync_all()
                .await
                .map_err(map_io_error),
            (Self::Remote { session, .. }, FileEndpoint::Remote { path, .. }) => {
                let mut file = session
                    .open_with_flags(path.as_str(), OpenFlags::WRITE)
                    .await
                    .map_err(super::super::sftp::map_sftp_error)?;
                file.sync_all()
                    .await
                    .map_err(super::super::sftp::map_sftp_error)?;
                file.shutdown().await.map_err(map_remote_stream_error)
            }
            _ => Err(AppError::unsupported("文件端点与同步通道不匹配")),
        }
    }

    /// Windows sets the write permissions based on minimal attributes and supports directory
    /// handles; it does not reuse template HANDS, avoiding mixed use of SDK handle types. File I/O
    /// is placed in the caller's blocking pool. The epoch offset between Windows FILETIME and Unix
    /// seconds is converted within the boundary. Win32 path reuse uses pure lexical extension
    /// prefix conversion without canonicalization, preventing active dereferencing of targets
    /// during conversion. Path-based operations are still subject to race conditions governed by
    /// the "check-then-use" mechanism. No atomic no-follow guarantee is provided for handle-related
    /// I/O operations.
    ///
    /// @author kongweiguang
    fn set_local_modified_time(path: &std::path::Path, seconds: u64) -> io::Result<()> {
        #[cfg(windows)]
        {
            use std::ffi::OsString;
            use std::os::windows::{ffi::OsStringExt, fs::OpenOptionsExt};
            use std::path::PathBuf;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
                FILE_WRITE_ATTRIBUTES,
            };

            let modified = UNIX_EPOCH
                .checked_add(Duration::from_secs(seconds))
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "修改时间越界"))?;
            // Reusing `windows_api_path` ensures that the long-pathed path `\\?\` is maintained.
            // This approach also avoids issues related to invalidations and embedded NULs.
            // Additionally, using the standard library functions `OpenOptionsExt` and
            // `File::set_modified` instead of manually calling CreateFileW/SetFileTime/CloseHandle
            // improves performance.
            let path_wide = kerminal_storage::storage::windows_api_path(path)?;
            let wide_no_nul = path_wide.strip_suffix(&[0u16][..]).unwrap_or(&path_wide);
            let extended_path = PathBuf::from(OsString::from_wide(wide_no_nul));
            std::fs::OpenOptions::new()
                .access_mode(FILE_WRITE_ATTRIBUTES)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(extended_path)?
                .set_modified(modified)
        }
        #[cfg(not(windows))]
        {
            let modified = UNIX_EPOCH
                .checked_add(Duration::from_secs(seconds))
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "修改时间越界"))?;
            std::fs::File::open(path)?.set_modified(modified)
        }
    }

    /// Only after the digest with the “staging” prefix passes the verification, will the unconfirmed parts be removed. This prevents the need to infer the transfer offset based on the file length.
    pub(super) async fn truncate_file(&self, endpoint: &FileEndpoint, size: u64) -> AppResult<()> {
        match (self, endpoint) {
            (Self::Local, FileEndpoint::Local { path }) => {
                let file = fs::OpenOptions::new()
                    .write(true)
                    .open(path)
                    .await
                    .map_err(map_io_error)?;
                file.set_len(size).await.map_err(map_io_error)
            }
            (Self::Remote { session, .. }, FileEndpoint::Remote { path, .. }) => session
                .set_metadata(
                    path.as_str(),
                    FileAttributes {
                        size: Some(size),
                        ..FileAttributes::empty()
                    },
                )
                .await
                .map_err(super::super::sftp::map_sftp_error),
            _ => Err(AppError::unsupported("文件端点与截断通道不匹配")),
        }
    }

    /// A clear result will be returned if a private staging directory needs to be created on the target file system, or if the parent directory already exists.
    pub(super) async fn create_directory(&self, endpoint: &FileEndpoint) -> AppResult<()> {
        match (self, endpoint) {
            (Self::Local, FileEndpoint::Local { path }) => {
                fs::create_dir(path).await.map_err(map_io_error)
            }
            (Self::Remote { session, .. }, FileEndpoint::Remote { path, .. }) => session
                .create_dir(path.as_str())
                .await
                .map_err(super::super::sftp::map_sftp_error),
            _ => Err(AppError::unsupported("文件端点与已打开的写入通道不匹配")),
        }
    }

    /// It’s important to distinguish between a clear refusal and the situation where the SFTP receipt is lost. During the submission process, only the latter scenario should be reported as unknown.
    pub(super) async fn create_directory_for_commit(
        &self,
        endpoint: &FileEndpoint,
    ) -> Result<(), CommitFailure> {
        match (self, endpoint) {
            (Self::Local, FileEndpoint::Local { path }) => fs::create_dir(path)
                .await
                .map_err(|error| CommitFailure::Known(map_io_error(error))),
            (Self::Remote { session, .. }, FileEndpoint::Remote { path, .. }) => {
                match session.create_dir(path.as_str()).await {
                    Ok(()) => Ok(()),
                    Err(SftpError::Status(status)) => Err(CommitFailure::Known(
                        super::super::sftp::map_sftp_error(SftpError::Status(status)),
                    )),
                    Err(error) => Err(CommitFailure::Unknown(
                        AppError::outcome_unknown_with_source("SFTP 目录创建结果未知", error),
                    )),
                }
            }
            _ => Err(CommitFailure::Known(AppError::unsupported(
                "目录创建端点与文件传输通道不匹配",
            ))),
        }
    }

    /// Use the local shared atomic helper tool, or remote SFTP hardlinks/posix-renames, to complete the final file submission process.
    pub(super) async fn commit_file(
        &self,
        files: &SftpFileProvider,
        staging: &FileEndpoint,
        destination: &FileEndpoint,
        mode: FileCommitMode,
        cancellation: CancellationToken,
    ) -> Result<(), CommitFailure> {
        match (self, staging, destination) {
            (
                Self::Local,
                FileEndpoint::Local { path: source },
                FileEndpoint::Local { path: target },
            ) => {
                let source = absolute_path(source).map_err(CommitFailure::Known)?;
                let target = absolute_path(target).map_err(CommitFailure::Known)?;
                let commit_mode = match mode {
                    FileCommitMode::CreateNew => CommitMode::CreateNew,
                    FileCommitMode::ReplaceExisting => CommitMode::ReplaceExisting,
                };
                tokio::task::spawn_blocking(move || {
                    commit_staged_file(&source, &target, commit_mode)
                })
                .await
                .map_err(|error| {
                    CommitFailure::Unknown(AppError::outcome_unknown_with_source(
                        "本机文件提交任务结果未知",
                        error,
                    ))
                })?
                .map_err(map_atomic_commit)
            }
            (
                Self::Remote { lease, .. },
                FileEndpoint::Remote {
                    host_id,
                    path: source,
                },
                FileEndpoint::Remote {
                    host_id: target_host,
                    path: target,
                },
            ) if host_id == target_host => {
                let mode = match mode {
                    FileCommitMode::CreateNew => RemoteCommitMode::CreateNew,
                    FileCommitMode::ReplaceExisting => RemoteCommitMode::ReplaceExisting,
                };
                files
                    .commit_staged_file(lease, source, target, mode, cancellation)
                    .await
                    .map_err(|error| match error {
                        RemoteCommitError::CommitUnknown(error) => CommitFailure::Unknown(
                            AppError::outcome_unknown_with_source("SFTP 提交结果未知", error),
                        ),
                        RemoteCommitError::NotCommitted(error) => {
                            CommitFailure::Known(super::super::sftp::map_sftp_error(error))
                        }
                        RemoteCommitError::Unsupported => CommitFailure::Known(
                            AppError::unsupported("服务器不支持安全的文件提交"),
                        ),
                        RemoteCommitError::Application(error) => CommitFailure::Known(error),
                    })
            }
            _ => Err(CommitFailure::Known(AppError::unsupported(
                "原子文件提交必须留在同一文件系统",
            ))),
        }
    }

    /// When submitting the entire directory, use the “no-clobber” option for movement; SFTP’s standard rename operation results in a refusal from the server when attempting to rename existing targets.
    pub(super) async fn commit_directory(
        &self,
        staging: &FileEndpoint,
        destination: &FileEndpoint,
    ) -> Result<(), CommitFailure> {
        match (self, staging, destination) {
            (
                Self::Local,
                FileEndpoint::Local { path: source },
                FileEndpoint::Local { path: target },
            ) => {
                let source = absolute_path(source).map_err(CommitFailure::Known)?;
                let target = absolute_path(target).map_err(CommitFailure::Known)?;
                tokio::task::spawn_blocking(move || {
                    commit_staged_file(&source, &target, CommitMode::MoveNoReplace)
                })
                .await
                .map_err(|error| {
                    CommitFailure::Unknown(AppError::outcome_unknown_with_source(
                        "本机目录提交任务结果未知",
                        error,
                    ))
                })?
                .map_err(map_atomic_commit)
            }
            (
                Self::Remote { session, .. },
                FileEndpoint::Remote { path: source, .. },
                FileEndpoint::Remote { path: target, .. },
            ) => session
                .rename(source.as_str(), target.as_str())
                .await
                .map_err(map_directory_rename_error),
            _ => Err(CommitFailure::Known(AppError::unsupported(
                "目录提交必须留在同一文件系统",
            ))),
        }
    }
}

/// When projecting the remote directory as an endpoint, it is necessary to retain the original name used on the server side. Additionally, the same verification rules should be applied for both remote and local transmissions.
///
/// @author kongweiguang
async fn read_remote_directory(
    session: &SftpSession,
    host_id: &HostId,
    path: &RemotePath,
) -> AppResult<Vec<(FileEndpoint, String, FileEntryKind, u64)>> {
    let entries = session
        .read_dir(path.as_str())
        .await
        .map_err(super::super::sftp::map_sftp_error)?;
    let mut output = Vec::new();
    for entry in entries {
        let name = entry.file_name();
        let child_path = super::super::sftp::directory_child_path(path, &name)?;
        let metadata = entry.metadata();
        output.push((
            FileEndpoint::Remote {
                host_id: host_id.clone(),
                path: child_path,
            },
            name,
            remote_kind(metadata.file_type()),
            metadata.size.unwrap_or_default(),
        ));
    }
    Ok(output)
}

/// Cleaning up exclusive sessions requires requests to close them both when they succeed and fail. When the future is interrupted, releasing the session also triggers the closure of the channel.
///
/// @author kongweiguang
async fn read_remote_directory_for_cleanup(
    session: SftpSession,
    host_id: &HostId,
    path: &RemotePath,
) -> AppResult<Vec<(FileEndpoint, String, FileEntryKind, u64)>> {
    let result = read_remote_directory(&session, host_id, path).await;
    if let Err(error) = session.close().await {
        let close_error = AppError::infrastructure_with_source("清理目录 SFTP 通道关闭失败", error);
        if result.is_ok() {
            return Err(close_error);
        }
        tracing::warn!(
            error_code = close_error.public_code().as_str(),
            "读取清理目录失败后关闭子通道也失败"
        );
    }
    result
}

/// Retain the original errors related to read operations or size verification, and confirm the CLOSE operation. When canceling, the connection will be reclaimed by the outer endpoint owner.
///
/// @author kongweiguang
async fn read_remote_staging_marker(
    session: &SftpSession,
    path: &RemotePath,
) -> AppResult<Option<Vec<u8>>> {
    let mut file = match session.open(path.as_str()).await {
        Ok(file) => file,
        Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => {
            return Ok(None);
        }
        Err(error) => return Err(super::super::sftp::map_sftp_error(error)),
    };
    let mut bytes = Vec::new();
    let read_result = async {
        (&mut file)
            .take(STAGING_MARKER_MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(map_remote_stream_error)?;
        if bytes.len() as u64 > STAGING_MARKER_MAX_BYTES {
            return Err(AppError::conflict("传输暂存 marker 大小无效"));
        }
        Ok(Some(bytes))
    }
    .await;
    let close_result = file.shutdown().await.map_err(map_remote_stream_error);
    match (read_result, close_result) {
        (Err(error), Err(close_error)) => {
            tracing::warn!(
                error_code = close_error.public_code().as_str(),
                "读取暂存 marker 失败后关闭句柄也失败，由 endpoint owner 回收"
            );
            Err(error)
        }
        (Err(error), _) | (Ok(_), Err(error)) => Err(error),
        (Ok(bytes), Ok(())) => Ok(bytes),
    }
}

/// For the locked version of SFTP, WRITE operations do not require waiting for requests, and ACK
/// operations do not have a request timeout. The interruption is handled by the queue cancellation
/// mechanism. First, collect all WRITE operations and generate ACKs, then perform fsync when the
/// server supports it. Finally, confirm the CLOSE operation to maintain the original durability
/// boundaries.
///
/// @author kongweiguang
async fn write_remote_staging_marker(
    session: &SftpSession,
    path: &RemotePath,
    bytes: &[u8],
    cancellation: &CancellationToken,
) -> AppResult<()> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(AppError::cancelled("传输暂存准备已取消")),
        result = async {
            let mut file = session
                .open_with_flags(
                    path.as_str(),
                    OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
                )
                .await
                .map_err(super::super::sftp::map_sftp_error)?;
            file.write_all(bytes).await.map_err(map_remote_stream_error)?;
            file.flush().await.map_err(map_remote_stream_error)?;
            file.shutdown().await.map_err(map_remote_stream_error)
        } => result,
    }
}

#[cfg(test)]
#[path = "../../tests/unit/sftp_staging_marker.rs"]
mod marker_tests;

#[derive(Clone)]
pub(super) struct ObjectMetadata {
    pub(super) kind: FileEntryKind,
    pub(super) size: u64,
    pub(super) modified: Option<String>,
    pub(super) modified_seconds: Option<u64>,
    pub(super) permissions: Option<u32>,
}

impl ObjectMetadata {
    /// Creating a base revision without any content; the complete summary is filled in after reading the file stream.
    pub(super) fn revision(&self) -> FileRevision {
        FileRevision {
            size: self.size,
            modified: self.modified.clone(),
            permissions: self.permissions,
            content_digest: None,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum FileCommitMode {
    CreateNew,
    ReplaceExisting,
}

pub(super) enum CommitFailure {
    Known(AppError),
    Unknown(AppError),
}

/// Statistically analyze the metadata of local machines that do not follow the link, while maintaining both the precision of revisions and the seconds-level time at which changes can be made.
///
/// @author kongweiguang
fn local_metadata(metadata: &std::fs::Metadata) -> ObjectMetadata {
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok());
    ObjectMetadata {
        kind: local_kind(metadata),
        size: metadata.len(),
        modified: modified.map(|duration| duration.as_nanos().to_string()),
        modified_seconds: modified.map(|duration| duration.as_secs()),
        permissions: local_permissions(metadata),
    }
}

/// Convert SFTP metadata into pure domain attributes. The protocol type is not displayed during transmission or in the user interface.
///
/// @author kongweiguang
fn remote_metadata(metadata: &FileAttributes) -> ObjectMetadata {
    ObjectMetadata {
        kind: remote_kind(metadata.file_type()),
        size: metadata.size.unwrap_or_default(),
        modified: metadata
            .mtime
            .map(|seconds| (u64::from(seconds) * 1_000_000_000).to_string()),
        modified_seconds: metadata.mtime.map(u64::from),
        permissions: metadata.permissions.map(|mode| mode & 0o7777),
    }
}
