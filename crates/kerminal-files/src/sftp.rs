//! SSH/SFTP file system adapter; connection and authentication are handled by the SharedRemoteConnectionService.
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Weak},
    time::Duration,
};

use async_trait::async_trait;
use kerminal_core::model::files::{
    DeleteTargetKind, DirectoryListing, FileEndpoint, FileEntry, FileEntryKind, FilePreview,
    FileRevision, LineEnding, RemotePath, TextDocument, WriteTextRequest, WriteTextResult,
    WriteTextStrategy,
};
use kerminal_core::{
    AppError, AppResult,
    connections::{
        ChannelLane, ConnectionIntent, OpenSftpRequest, RemoteConnectionLease,
        RemoteConnectionService, SftpChannelHandle,
        management::{HostManagementService, HostSftpOptions},
    },
    files::FileAccessProvider,
};
use russh_sftp::{
    client::{Config as SftpClientConfig, RawSftpSession, SftpSession, error::Error as SftpError},
    protocol::{FileAttributes, FileType, OpenFlags, Packet, StatusCode},
};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{Mutex, OwnedMutexGuard},
    time::{Instant, timeout_at},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const POSIX_RENAME_EXTENSION: &str = "posix-rename@openssh.com";

/// Remote write locks are distinguished by host and path. Weak references allow locks that have no active writes to be reclaimed.
type SftpWriteLocks = HashMap<(String, String), Weak<Mutex<()>>>;

/// The SSH file access mechanism enables shared connections. When a single SFTP subsystem terminates, the SSH lease for the host still remains active.
#[derive(Clone)]
pub struct SftpFileProvider {
    connections: Arc<dyn RemoteConnectionService>,
    write_locks: Arc<Mutex<SftpWriteLocks>>,
    host_management: Option<HostManagementService>,
}

impl SftpFileProvider {
    /// Enter a unique SSH connection port. This prevents the file module from bypassing host capability, vault, or known_hosts rules.
    pub fn new(connections: Arc<dyn RemoteConnectionService>) -> Self {
        Self {
            connections,
            write_locks: Arc::new(Mutex::new(HashMap::new())),
            host_management: None,
        }
    }

    /// File browsing and MCP share the same host-level switches. Only new SFTP operations are
    /// restricted, while ongoing tasks or SSH terminals remain unaffected. Temporary external
    /// targets do not have their configurations saved, and continue to be subject to the original
    /// capability-based validation mechanisms used by the connected services.
    ///
    /// @author kongweiguang
    pub fn with_host_management(mut self, host_management: HostManagementService) -> Self {
        self.host_management = Some(host_management);
        self
    }

    /// Open a proprietary SFTP channel on the shared SSH lease, and isolate batch and interactive channels based on their purposes.
    pub(super) async fn open_session(
        &self,
        host_id: &kerminal_core::model::identity::HostId,
        lane: ChannelLane,
        cancellation: CancellationToken,
    ) -> AppResult<(SftpSession, RemoteConnectionLease)> {
        self.open_session_with_config(host_id, lane, cancellation, SftpClientConfig::default())
            .await
    }

    /// Before connecting, check the SFTP switch of the saved host. If the configuration reading
    /// fails, the restriction cannot be bypassed. The initialization handshake response should be
    /// canceled; after the future exits, it is necessary to confirm that the lease has been closed.
    /// Unknown cleanup status cannot be disguised as a successful cancellation.
    ///
    /// @author kongweiguang
    pub(super) async fn open_session_with_config(
        &self,
        host_id: &kerminal_core::model::identity::HostId,
        lane: ChannelLane,
        cancellation: CancellationToken,
        config: SftpClientConfig,
    ) -> AppResult<(SftpSession, RemoteConnectionLease)> {
        if let Some(hosts) = &self.host_management {
            let host = tokio::select! {
                biased;
                _ = cancellation.cancelled() => return Err(AppError::cancelled("SFTP 文件操作已取消")),
                host = hosts.load_host(host_id) => host?,
            };
            if host.is_some_and(|host| {
                !HostSftpOptions::enabled_for(host.protocol, host.sftp_options.enabled)
            }) {
                return Err(AppError::unsupported(
                    "此主机已关闭 SFTP，请在连接的传输设置中启用后重试",
                ));
            }
        }
        let lease = self
            .connections
            .connect(
                host_id.clone(),
                ConnectionIntent::Sftp,
                cancellation.clone(),
            )
            .await?;
        initialize_sftp_session_on_lease(lease, lane, cancellation, config).await
    }

    /// Serially storing the same remote path within the same process prevents overlap between the two editors. The weak reference table does not remain permanently in the history list.
    async fn write_lock(
        &self,
        host_id: &kerminal_core::model::identity::HostId,
        path: &RemotePath,
    ) -> OwnedMutexGuard<()> {
        let key = (host_id.as_str().to_owned(), path.as_str().to_owned());
        let lock = {
            let mut locks = self.write_locks.lock().await;
            locks.retain(|_, lock| lock.strong_count() > 0);
            match locks.get(&key).and_then(Weak::upgrade) {
                Some(lock) => lock,
                None => {
                    let lock = Arc::new(Mutex::new(()));
                    locks.insert(key, Arc::downgrade(&lock));
                    lock
                }
            }
        };
        lock.lock_owned().await
    }

    /// Only those modifications related to the OpenSSH atomic replacement extension on the server side are allowed. This prevents situations where the original file is deleted and then renamed later.
    async fn replace_remote_file(
        &self,
        lease: &RemoteConnectionLease,
        temporary: &RemotePath,
        destination: &RemotePath,
        cancellation: CancellationToken,
    ) -> Result<(), RemoteCommitError> {
        let channel = lease
            .open_sftp(
                OpenSftpRequest {
                    lane: ChannelLane::Bulk,
                },
                cancellation.clone(),
            )
            .await
            .map_err(RemoteCommitError::Application)?;
        let session = RawSftpSession::new(channel);
        let version = initialize_raw_sftp_session(&session, &cancellation)
            .await
            .map_err(map_raw_sftp_initialization_error)?;
        if !version.extensions.contains_key(POSIX_RENAME_EXTENSION) {
            let _ = session.close_session();
            return Err(RemoteCommitError::Unsupported);
        }
        if cancellation.is_cancelled() {
            let _ = session.close_session();
            return Err(RemoteCommitError::Application(AppError::cancelled(
                "SFTP 文件提交已取消",
            )));
        }

        let payload = match encode_posix_rename(temporary.as_str(), destination.as_str()) {
            Ok(payload) => payload,
            Err(error) => {
                let _ = session.close_session();
                return Err(RemoteCommitError::Application(error));
            }
        };
        let result = session.extended(POSIX_RENAME_EXTENSION, payload).await;
        let close_result = session.close_session();
        match result {
            Ok(Packet::Status(status)) if status.status_code == StatusCode::Ok => {
                if let Err(error) = close_result {
                    tracing::warn!(error_kind = ?sftp_error_kind(&error), "SFTP 提交后关闭通道失败");
                }
                Ok(())
            }
            Ok(Packet::Status(status)) => {
                Err(RemoteCommitError::NotCommitted(SftpError::Status(status)))
            }
            Ok(_) => Err(RemoteCommitError::CommitUnknown(
                SftpError::UnexpectedPacket,
            )),
            Err(SftpError::Status(status)) => {
                Err(RemoteCommitError::NotCommitted(SftpError::Status(status)))
            }
            Err(error) => Err(RemoteCommitError::CommitUnknown(error)),
        }
    }

    /// Use SFTP hardlinks to create a new file without clobbering, and use OpenSSH to replace the atomic files. The INIT process can be canceled; after submitting the request, wait for the actual confirmation message.
    ///
    /// @author kongweiguang
    pub(super) async fn commit_staged_file(
        &self,
        lease: &RemoteConnectionLease,
        temporary: &RemotePath,
        destination: &RemotePath,
        mode: RemoteCommitMode,
        cancellation: CancellationToken,
    ) -> Result<(), RemoteCommitError> {
        match mode {
            RemoteCommitMode::CreateNew => {
                let channel = lease
                    .open_sftp(
                        OpenSftpRequest {
                            lane: ChannelLane::Bulk,
                        },
                        cancellation.clone(),
                    )
                    .await
                    .map_err(RemoteCommitError::Application)?;
                let session = match initialize_sftp_client(
                    channel,
                    &cancellation,
                    SftpClientConfig::default(),
                )
                .await
                {
                    Ok(session) => session,
                    Err(SftpClientInitializationError::Cancelled) => {
                        return Err(RemoteCommitError::Application(AppError::cancelled(
                            "SFTP 文件提交初始化已取消",
                        )));
                    }
                    Err(SftpClientInitializationError::Protocol(error)) => {
                        return Err(RemoteCommitError::NotCommitted(error));
                    }
                };
                if cancellation.is_cancelled() {
                    let _ = session.close().await;
                    return Err(RemoteCommitError::Application(AppError::cancelled(
                        "SFTP 文件提交已取消",
                    )));
                }
                let result = match session
                    .hardlink(temporary.as_str(), destination.as_str())
                    .await
                {
                    Ok(true) => {
                        cleanup_remote_temporary(&session, temporary.as_str()).await;
                        Ok(())
                    }
                    Ok(false) => Err(RemoteCommitError::Unsupported),
                    Err(SftpError::Status(status)) => {
                        Err(RemoteCommitError::NotCommitted(SftpError::Status(status)))
                    }
                    Err(error) => Err(RemoteCommitError::CommitUnknown(error)),
                };
                let close_result = session.close().await;
                if let Err(error) = close_result
                    && result.is_ok()
                {
                    tracing::warn!(error_kind = ?sftp_error_kind(&error), "SFTP 新建提交后关闭通道失败");
                }
                result
            }
            RemoteCommitMode::ReplaceExisting => {
                self.replace_remote_file(lease, temporary, destination, cancellation)
                    .await
            }
        }
    }
}

/// Establish an SFTP channel and protocol session on the authenticated lease. After the handshake
/// is canceled, release the reader first, and then terminate the lease. Verify that the reader
/// exits when the original connection is terminated by testing with a real SFTP client and
/// suspending the duplex stream.
///
/// @author kongweiguang
async fn initialize_sftp_session_on_lease(
    lease: RemoteConnectionLease,
    lane: ChannelLane,
    cancellation: CancellationToken,
    config: SftpClientConfig,
) -> AppResult<(SftpSession, RemoteConnectionLease)> {
    let channel = match lease
        .open_sftp(OpenSftpRequest { lane }, cancellation.clone())
        .await
    {
        Ok(channel) => channel,
        Err(error) => {
            if let Err(close_error) =
                close_sftp_initialization_lease(&lease, "SFTP channel open failed").await
            {
                tracing::warn!(
                    operation_error = ?error.public_code(),
                    close_error = ?close_error.public_code(),
                    "SFTP channel open failed and its lease could not be confirmed closed"
                );
                return Err(close_error);
            }
            return Err(error);
        }
    };

    match initialize_sftp_client(channel, &cancellation, config).await {
        Err(SftpClientInitializationError::Cancelled) => {
            close_sftp_initialization_lease(&lease, "SFTP session initialization cancelled")
                .await?;
            Err(AppError::cancelled("SFTP 文件会话初始化已取消"))
        }
        Ok(session) => Ok((session, lease)),
        Err(SftpClientInitializationError::Protocol(error)) => {
            if let Err(close_error) =
                close_sftp_initialization_lease(&lease, "SFTP session initialization failed").await
            {
                tracing::warn!(
                    operation_error = ?sftp_error_kind(&error),
                    close_error = ?close_error.public_code(),
                    "SFTP session initialization failed and its lease could not be confirmed closed"
                );
                return Err(close_error);
            }
            Err(map_sftp_error(error))
        }
    }
}

enum SftpClientInitializationError {
    Cancelled,
    Protocol(SftpError),
}

/// When the SFTP client INIT is canceled, the handshake future is discarded. The internal
/// RawSftpSession Drop will notify the reader to close the channel. The lease in use may still be
/// used for other operations, so this helper only holds the current channel and does not close the
/// entire connection.
///
/// @author kongweiguang
async fn initialize_sftp_client(
    channel: SftpChannelHandle,
    cancellation: &CancellationToken,
    config: SftpClientConfig,
) -> Result<SftpSession, SftpClientInitializationError> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(SftpClientInitializationError::Cancelled),
        result = SftpSession::new_with_config(channel, config) => {
            result.map_err(SftpClientInitializationError::Protocol)
        }
    }
}

enum RawSftpInitializationError {
    Cancelled,
    Protocol(SftpError),
    ChannelClose {
        initialization: Option<SftpError>,
        error: SftpError,
    },
}

/// The raw INIT only occurs before submission. When canceling, the channel is explicitly closed.
/// Once the submission extension is sent, this helper is no longer used. If the initialization
/// fails, the channel close receipt must also be checked to avoid leaving invalid resources on the
/// shared lease without reporting them.
///
/// @author kongweiguang
async fn initialize_raw_sftp_session(
    session: &RawSftpSession,
    cancellation: &CancellationToken,
) -> Result<russh_sftp::protocol::Version, RawSftpInitializationError> {
    let initialization = tokio::select! {
        biased;
        _ = cancellation.cancelled() => None,
        result = session.init() => Some(result),
    };
    match initialization {
        None => match session.close_session() {
            Ok(()) => Err(RawSftpInitializationError::Cancelled),
            Err(error) => Err(RawSftpInitializationError::ChannelClose {
                initialization: None,
                error,
            }),
        },
        Some(Ok(version)) => Ok(version),
        Some(Err(initialization)) => match session.close_session() {
            Ok(()) => Err(RawSftpInitializationError::Protocol(initialization)),
            Err(error) => Err(RawSftpInitializationError::ChannelClose {
                initialization: Some(initialization),
                error,
            }),
        },
    }
}

/// Keep the PRESUBMITTED INIT failure category; report resource issues when the channel is closed without confirmation, and do not disguise it as a submitted result with unknown status.
///
/// @author kongweiguang
fn map_raw_sftp_initialization_error(error: RawSftpInitializationError) -> RemoteCommitError {
    match error {
        RawSftpInitializationError::Cancelled => {
            RemoteCommitError::Application(AppError::cancelled("SFTP 文件提交初始化已取消"))
        }
        RawSftpInitializationError::Protocol(error) => RemoteCommitError::NotCommitted(error),
        RawSftpInitializationError::ChannelClose {
            initialization,
            error,
        } => {
            tracing::warn!(
                initialization_error = ?initialization.as_ref().map(sftp_error_kind),
                close_error = ?sftp_error_kind(&error),
                "SFTP 初始化后子通道关闭未确认"
            );
            RemoteCommitError::Application(AppError::infrastructure_with_source(
                "SFTP 初始化后子通道关闭未确认",
                error,
            ))
        }
    }
}

/// The submission strategy for storing files remotely; overwriting is only allowed using the atomic replacement extension, which is explicitly supported by the system.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RemoteCommitMode {
    CreateNew,
    ReplaceExisting,
}

/// For cases where the connection fails before submission, insufficient capabilities, explicit rejection, or no acknowledgment for sent requests, these should be handled separately.
pub(super) enum RemoteCommitError {
    Application(AppError),
    Unsupported,
    NotCommitted(SftpError),
    CommitUnknown(SftpError),
}

#[async_trait]
impl FileAccessProvider for SftpFileProvider {
    /// It only accepts remote endpoints that serve as storage targets for hosts. Container file systems are processed independently by the operations adapter.
    fn supports(&self, endpoint: &FileEndpoint) -> bool {
        matches!(endpoint, FileEndpoint::Remote { .. })
    }

    /// List the remote directory and send the cancel request to the running SFTP request. After canceling, close the current subsystem channel.
    async fn list_directory(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
    ) -> AppResult<DirectoryListing> {
        let (host_id, path) = remote_endpoint(&endpoint)?;
        let (session, lease) = self
            .open_session(host_id, ChannelLane::Interactive, cancellation.clone())
            .await?;
        let result = cancellable_read(&cancellation, async {
            let entries = session
                .read_dir(path.as_str())
                .await
                .map_err(map_sftp_error)?;
            project_sftp_directory(
                endpoint.clone(),
                entries.map(|entry| (entry.file_name(), entry.metadata())),
            )
        })
        .await;
        finish_session(session, lease, result).await
    }

    /// Read the preview through a bounded reader; cancel and immediately close the SFTP sub-channel, then return with the cancel result.
    async fn preview_file(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
        max_bytes: usize,
    ) -> AppResult<FilePreview> {
        let (host_id, path) = remote_endpoint(&endpoint)?;
        let (session, lease) = self
            .open_session(host_id, ChannelLane::Interactive, cancellation.clone())
            .await?;
        let result = cancellable_read(&cancellation, async {
            let metadata = session
                .metadata(path.as_str())
                .await
                .map_err(map_sftp_error)?;
            if !metadata.file_type().is_file() {
                return Err(AppError::conflict("预览目标不是普通文件"));
            }
            let mut file = session.open(path.as_str()).await.map_err(map_sftp_error)?;
            let mut limited = (&mut file).take(max_bytes.saturating_add(1) as u64);
            let mut bytes = Vec::with_capacity(max_bytes.min(64 * 1024));
            limited
                .read_to_end(&mut bytes)
                .await
                .map_err(map_io_error)?;
            let truncated = bytes.len() > max_bytes;
            bytes.truncate(max_bytes);
            let total_size = metadata.size;
            Ok(FilePreview {
                endpoint: endpoint.clone(),
                binary: is_binary_preview(&bytes, truncated),
                truncated: truncated || total_size.is_some_and(|size| size > max_bytes as u64),
                revision: Some(sftp_revision(&metadata, None)),
                bytes,
                total_size,
            })
        })
        .await;
        finish_session(session, lease, result).await
    }

    /// Rejected to read the text editor, the link and non-UTF-8 content; canceled the reading and closed the sub-channel while retaining the original session state.
    async fn read_text_file(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
        max_bytes: usize,
    ) -> AppResult<TextDocument> {
        let (host_id, path) = remote_endpoint(&endpoint)?;
        let (session, lease) = self
            .open_session(host_id, ChannelLane::Interactive, cancellation.clone())
            .await?;
        let result = cancellable_read(&cancellation, async {
            let metadata = session
                .symlink_metadata(path.as_str())
                .await
                .map_err(map_sftp_error)?;
            if metadata.file_type().is_symlink() {
                return Err(AppError::unsupported(
                    "符号链接可预览，但文本编辑需打开其真实文件路径",
                ));
            }
            if !metadata.file_type().is_file() {
                return Err(AppError::conflict("编辑目标不是普通文件"));
            }
            let mut file = session.open(path.as_str()).await.map_err(map_sftp_error)?;
            let mut limited = (&mut file).take(max_bytes.saturating_add(1) as u64);
            let mut bytes = Vec::with_capacity(max_bytes.min(64 * 1024));
            limited
                .read_to_end(&mut bytes)
                .await
                .map_err(map_io_error)?;
            let truncated = bytes.len() > max_bytes;
            bytes.truncate(max_bytes);
            let content = String::from_utf8(bytes.clone())
                .map_err(|_| AppError::unsupported("文件不是 UTF-8 文本，不能作为文本编辑"))?;
            Ok(TextDocument {
                endpoint: endpoint.clone(),
                line_ending: line_ending(&bytes),
                revision: sftp_revision(&metadata, Some(&bytes)),
                readonly: truncated || metadata.permissions.is_some_and(|mode| mode & 0o222 == 0),
                truncated,
                content,
            })
        })
        .await;
        finish_session(session, lease, result).await
    }

    /// The writing of temporary files and the recheck for revision can be canceled. Once an atomic commit request is issued, it waits for a receipt or an unknown result.
    async fn write_text_file(
        &self,
        cancellation: CancellationToken,
        request: WriteTextRequest,
    ) -> AppResult<WriteTextResult> {
        let (host_id, path) = remote_endpoint(&request.endpoint)?;
        let _write_guard = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(AppError::cancelled("SFTP 文件写入已取消")),
            guard = self.write_lock(host_id, path) => guard,
        };
        let (session, lease) = self
            .open_session(host_id, ChannelLane::Interactive, cancellation.clone())
            .await?;
        let result = async {
            let current = tokio::select! {
                biased;
                _ = cancellation.cancelled() => return Err(AppError::cancelled("SFTP 文件写入已取消")),
                result = session.symlink_metadata(path.as_str()) => result,
            };
            let (expected, existing_metadata) = match (&request.strategy, current) {
                (WriteTextStrategy::CreateNew, Ok(_)) => return Err(AppError::conflict("新建目标已经存在")),
                (WriteTextStrategy::CreateNew, Err(SftpError::Status(status)))
                    if status.status_code == StatusCode::NoSuchFile => (None, None),
                (WriteTextStrategy::CreateNew, Err(error)) => return Err(map_sftp_error(error)),
                (WriteTextStrategy::CompareRevision(expected), Ok(metadata))
                    if metadata.file_type().is_symlink() => {
                    return Err(AppError::unsupported("符号链接可预览，但文本编辑需打开其真实文件路径"));
                }
                (WriteTextStrategy::CompareRevision(expected), Ok(metadata))
                    if metadata.file_type().is_file() => (Some(expected), Some(metadata)),
                (WriteTextStrategy::CompareRevision(_), Ok(_)) => {
                    return Err(AppError::conflict("编辑目标不是普通文件"));
                }
                (WriteTextStrategy::CompareRevision(_), Err(error)) => return Err(map_sftp_error(error)),
                (WriteTextStrategy::ExplicitOverwrite, Ok(metadata))
                    if metadata.file_type().is_symlink() => {
                    return Err(AppError::unsupported("符号链接可预览，但文本编辑需打开其真实文件路径"));
                }
                (WriteTextStrategy::ExplicitOverwrite, Ok(metadata))
                    if metadata.file_type().is_file() => (None, Some(metadata)),
                (WriteTextStrategy::ExplicitOverwrite, Ok(_)) => {
                    return Err(AppError::conflict("覆盖目标不是普通文件"));
                }
                (WriteTextStrategy::ExplicitOverwrite, Err(error)) => return Err(map_sftp_error(error)),
            };
            if let (Some(expected), Some(metadata)) = (expected, existing_metadata.as_ref()) {
                let digest = if expected.content_digest.is_some() {
                    Some(read_file_bounded(&session, path.as_str(), expected.size, &cancellation).await?)
                } else {
                    None
                };
                if sftp_revision(metadata, digest.as_deref()) != *expected {
                    return Err(AppError::conflict("文件在编辑期间已被其它操作修改"));
                }
            }

            let temporary = temporary_remote_sibling(path)?;
            let mut file = session
                .open_with_flags(
                    temporary.as_str(),
                    OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
                )
                .await
                .map_err(map_sftp_error)?;
            if cancellation.is_cancelled() {
                drop(file);
                cleanup_remote_temporary(&session, temporary.as_str()).await;
                return Err(AppError::cancelled("SFTP 文件写入已取消"));
            }
            let write_result = tokio::select! {
                biased;
                _ = cancellation.cancelled() => Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "cancelled")),
                result = file.write_all(request.content.as_bytes()) => result,
            };
            if let Err(error) = write_result {
                drop(file);
                cleanup_remote_temporary(&session, temporary.as_str()).await;
                return Err(if cancellation.is_cancelled() { AppError::cancelled("SFTP 文件写入已取消") } else { map_io_error(error) });
            }
            if let Err(error) = file.sync_all().await {
                drop(file);
                cleanup_remote_temporary(&session, temporary.as_str()).await;
                return Err(map_sftp_error(error));
            }
            if let Err(error) = file.shutdown().await {
                drop(file);
                cleanup_remote_temporary(&session, temporary.as_str()).await;
                return Err(map_io_error(error));
            }
            drop(file);
            if cancellation.is_cancelled() {
                cleanup_remote_temporary(&session, temporary.as_str()).await;
                return Err(AppError::cancelled("SFTP 文件写入已取消"));
            }

            if let Some(permissions) = existing_metadata.as_ref().and_then(|metadata| metadata.permissions) {
                if let Err(error) = session
                    .set_metadata(
                        temporary.as_str(),
                        FileAttributes { permissions: Some(permissions), ..FileAttributes::empty() },
                    )
                    .await
                {
                    cleanup_remote_temporary(&session, temporary.as_str()).await;
                    return Err(map_sftp_error(error));
                }
                if cancellation.is_cancelled() {
                    cleanup_remote_temporary(&session, temporary.as_str()).await;
                    return Err(AppError::cancelled("SFTP 文件写入已取消"));
                }
            }

            if let Some(expected) = expected {
                let metadata = tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => {
                        cleanup_remote_temporary(&session, temporary.as_str()).await;
                        return Err(AppError::cancelled("SFTP 文件写入已取消"));
                    }
                    result = session.symlink_metadata(path.as_str()) => result.map_err(map_sftp_error)?,
                };
                if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
                    cleanup_remote_temporary(&session, temporary.as_str()).await;
                    return Err(AppError::conflict("编辑目标类型在保存期间发生变化"));
                }
                let digest = if expected.content_digest.is_some() {
                    match read_file_bounded(&session, path.as_str(), expected.size, &cancellation).await {
                        Ok(bytes) => Some(bytes),
                        Err(error) => {
                            cleanup_remote_temporary(&session, temporary.as_str()).await;
                            return Err(error);
                        }
                    }
                } else {
                    None
                };
                if sftp_revision(&metadata, digest.as_deref()) != *expected {
                    cleanup_remote_temporary(&session, temporary.as_str()).await;
                    return Err(AppError::conflict("文件在保存提交前已被其它操作修改"));
                }
            }
            if cancellation.is_cancelled() {
                cleanup_remote_temporary(&session, temporary.as_str()).await;
                return Err(AppError::cancelled("SFTP 文件写入已取消"));
            }

            let strategy = match request.strategy {
                WriteTextStrategy::CreateNew => RemoteCommitMode::CreateNew,
                WriteTextStrategy::CompareRevision(_) | WriteTextStrategy::ExplicitOverwrite => {
                    RemoteCommitMode::ReplaceExisting
                }
            };
            match self
                .commit_staged_file(
                    &lease,
                    &temporary,
                    path,
                    strategy,
                    cancellation.clone(),
                )
                .await
            {
                Ok(()) => {}
                Err(error) => {
                    if !matches!(error, RemoteCommitError::CommitUnknown(_)) {
                        cleanup_remote_temporary(&session, temporary.as_str()).await;
                    }
                    return Err(map_remote_commit_error(error));
                }
            }
            let metadata = session.metadata(path.as_str()).await.map_err(|error| {
                AppError::outcome_unknown_with_source("SFTP 文件已提交但 revision 回读失败", error)
            })?;
            let bytes = request.content.as_bytes();
            Ok(WriteTextResult {
                bytes_written: bytes.len() as u64,
                revision: sftp_revision(&metadata, Some(bytes)),
            })
        }
        .await;
        finish_session(session, lease, result).await
    }

    /// Created a single-level directory. After the request is sent, wait for the response. If the connection is interrupted, the submission results will be retained. The classification of this submission is unknown.
    async fn create_directory(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
    ) -> AppResult<()> {
        let (host_id, path) = remote_endpoint(&endpoint)?;
        let (session, lease) = self
            .open_session(host_id, ChannelLane::Interactive, cancellation.clone())
            .await?;
        let result = if cancellation.is_cancelled() {
            Err(AppError::cancelled("SFTP 文件操作已取消"))
        } else {
            session
                .create_dir(path.as_str())
                .await
                .map_err(|error| map_sftp_mutation_error(error, "远端目录创建结果未知"))
        };
        finish_session(session, lease, result).await
    }

    /// Rename is only allowed within the same SFTP host. If the response is lost, the final state of both the source and target will not be determined.
    async fn rename(
        &self,
        cancellation: CancellationToken,
        source: FileEndpoint,
        destination: FileEndpoint,
    ) -> AppResult<()> {
        let (host_id, source_path) = remote_endpoint(&source)?;
        let (destination_host, destination_path) = remote_endpoint(&destination)?;
        if host_id != destination_host {
            return Err(AppError::unsupported("SFTP 重命名必须留在同一主机"));
        }
        let (session, lease) = self
            .open_session(host_id, ChannelLane::Interactive, cancellation.clone())
            .await?;
        let result = if cancellation.is_cancelled() {
            Err(AppError::cancelled("SFTP 文件操作已取消"))
        } else {
            session
                .rename(source_path.as_str(), destination_path.as_str())
                .await
                .map_err(|error| map_sftp_mutation_error(error, "SFTP 重命名结果未知"))
        };
        finish_session(session, lease, result).await
    }

    /// Set the Unix mode using SETSTAT. When responses are lost, it’s necessary to retain the results to avoid duplicate errors.
    async fn chmod(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
        mode: u32,
    ) -> AppResult<()> {
        let (host_id, path) = remote_endpoint(&endpoint)?;
        let (session, lease) = self
            .open_session(host_id, ChannelLane::Interactive, cancellation.clone())
            .await?;
        let result = if cancellation.is_cancelled() {
            Err(AppError::cancelled("SFTP 文件操作已取消"))
        } else {
            session
                .set_metadata(
                    path.as_str(),
                    FileAttributes {
                        permissions: Some(mode),
                        ..FileAttributes::empty()
                    },
                )
                .await
                .map_err(|error| map_sftp_mutation_error(error, "SFTP 权限修改结果未知"))
        };
        finish_session(session, lease, result).await
    }

    /// To delete a directory, only rmdir is called. After the request is sent, we simply wait for the result without attempting to recursively delete the remote directory.
    async fn delete(
        &self,
        cancellation: CancellationToken,
        endpoint: FileEndpoint,
        kind: DeleteTargetKind,
    ) -> AppResult<()> {
        let (host_id, path) = remote_endpoint(&endpoint)?;
        let (session, lease) = self
            .open_session(host_id, ChannelLane::Interactive, cancellation.clone())
            .await?;
        let result = if cancellation.is_cancelled() {
            Err(AppError::cancelled("SFTP 文件操作已取消"))
        } else {
            match kind {
                DeleteTargetKind::File => session.remove_file(path.as_str()).await,
                DeleteTargetKind::Directory => session.remove_dir(path.as_str()).await,
            }
            .map_err(|error| map_sftp_mutation_error(error, "SFTP 删除结果未知"))
        };
        finish_session(session, lease, result).await
    }
}

/// Extract the connection ID and POSIX path from the remote endpoint, and prevent containers or local paths from accessing SFTP.
fn remote_endpoint(
    endpoint: &FileEndpoint,
) -> AppResult<(&kerminal_core::model::identity::HostId, &RemotePath)> {
    match endpoint {
        FileEndpoint::Remote { host_id, path } => Ok((host_id, path)),
        _ => Err(AppError::unsupported("SFTP 文件适配器仅处理远端主机路径")),
    }
}

/// SFTP uses slashes as the delimiter. It will explicitly report any control characters that are not supported. Control characters may not be output at all, or directory items may be omitted without any warning.
///
/// @author kongweiguang
pub(super) fn directory_child_path(path: &RemotePath, name: &str) -> AppResult<RemotePath> {
    path.join_posix_name(name).map_err(|error| match error {
        kerminal_core::model::files::FilePathError::ControlCharacter => {
            AppError::unsupported("目录含当前不支持的控制字符名称，请通过其他工具重命名后刷新")
        }
        _ => AppError::infrastructure("SFTP 目录项名称无效"),
    })
}

/// The release of the complete list of projection servers will only occur after all details have been processed. Names, identities, and other attributes will be retained. If there are any conflicts, a silent failure will be reported instead of a successful outcome.
///
/// @author kongweiguang
fn project_sftp_directory(
    endpoint: FileEndpoint,
    entries: impl Iterator<Item = (String, FileAttributes)>,
) -> AppResult<DirectoryListing> {
    let (host_id, path) = remote_endpoint(&endpoint)?;
    let mut output = Vec::new();
    for (name, metadata) in entries {
        let child = directory_child_path(path, &name)?;
        let kind = sftp_entry_kind(metadata.file_type());
        let raw = sftp_attribute_line(&name, kind, &metadata);
        let is_hidden = name.starts_with('.');
        output.push(FileEntry {
            endpoint: FileEndpoint::Remote {
                host_id: host_id.clone(),
                path: child,
            },
            name,
            kind,
            size: metadata.size,
            modified: metadata
                .mtime
                .map(|seconds| (u64::from(seconds) * 1_000_000_000).to_string()),
            permissions: metadata.permissions.map(|mode| mode & 0o7777),
            is_hidden,
            raw: Some(raw),
        });
    }
    output.sort_by(|left, right| {
        let left_directory = left.kind == FileEntryKind::Directory;
        let right_directory = right.kind == FileEntryKind::Directory;
        right_directory
            .cmp(&left_directory)
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
    });
    Ok(DirectoryListing {
        directory: endpoint,
        entries: output,
    })
}

/// Map SFTP file types while retaining the symlink markers. This prevents recursive file operations from inadvertently creating additional links.
fn sftp_entry_kind(file_type: FileType) -> FileEntryKind {
    match file_type {
        FileType::Dir => FileEntryKind::Directory,
        FileType::File => FileEntryKind::File,
        FileType::Symlink => FileEntryKind::Symlink,
        FileType::Other => FileEntryKind::Other,
    }
}

/// The stable ls-style output is generated based on the SFTP attributes actually returned by the server. This approach prevents the use of longnames that aren’t provided by the server.
///
/// @author kongweiguang
fn sftp_attribute_line(name: &str, kind: FileEntryKind, attributes: &FileAttributes) -> String {
    let mode = attributes
        .permissions
        .map(|value| sftp_permission_string(kind, value & 0o7777))
        .unwrap_or_else(|| format!("{}?????????", file_type_mark(kind)));
    let owner = attributes
        .user
        .clone()
        .or_else(|| attributes.uid.map(|uid| uid.to_string()))
        .unwrap_or_else(|| "?".to_owned());
    let group = attributes
        .group
        .clone()
        .or_else(|| attributes.gid.map(|gid| gid.to_string()))
        .unwrap_or_else(|| "?".to_owned());
    let size = attributes
        .size
        .map(|size| size.to_string())
        .unwrap_or_else(|| "?".to_owned());
    let modified = attributes
        .mtime
        .map(|seconds| format!("@{seconds}"))
        .unwrap_or_else(|| "?".to_owned());
    format!("{mode} ? {owner} {group} {size} {modified} {name}")
}

/// Present the actual SFTP modes in a ten-digit POSIX format. Unknown modes should not be fabricated here.
///
/// @author kongweiguang
fn sftp_permission_string(kind: FileEntryKind, mode: u32) -> String {
    let mut output = String::with_capacity(10);
    output.push(file_type_mark(kind));
    for (read, write, execute, special) in [
        (0o400, 0o200, 0o100, 0o4000),
        (0o040, 0o020, 0o010, 0o2000),
        (0o004, 0o002, 0o001, 0o1000),
    ] {
        output.push(if mode & read != 0 { 'r' } else { '-' });
        output.push(if mode & write != 0 { 'w' } else { '-' });
        let execute_mark = if mode & special != 0 {
            if mode & execute != 0 {
                if special == 0o1000 { 't' } else { 's' }
            } else if special == 0o1000 {
                'T'
            } else {
                'S'
            }
        } else if mode & execute != 0 {
            'x'
        } else {
            '-'
        };
        output.push(execute_mark);
    }
    output
}

/// Returns the file type symbol used for the POSIX list permission prefix.
///
/// @author kongweiguang
fn file_type_mark(kind: FileEntryKind) -> char {
    match kind {
        FileEntryKind::File => '-',
        FileEntryKind::Directory => 'd',
        FileEntryKind::Symlink => 'l',
        FileEntryKind::Other => '?',
    }
}

/// Convert the SFTP attributes to a stable revision status. Only when the editor is open will a content summary be generated additionally.
fn sftp_revision(attributes: &FileAttributes, content: Option<&[u8]>) -> FileRevision {
    FileRevision {
        size: attributes.size.unwrap_or_default(),
        modified: attributes
            .mtime
            .map(|seconds| (u64::from(seconds) * 1_000_000_000).to_string()),
        permissions: attributes.permissions.map(|mode| mode & 0o7777),
        content_digest: content.map(sha256_hex),
    }
}

/// The maximum amount of data required to read the revision is expected_size+1 bytes. This ensures that the remote file does not grow beyond the specified upper limit.
async fn read_file_bounded(
    session: &SftpSession,
    path: &str,
    expected_size: u64,
    cancellation: &CancellationToken,
) -> AppResult<Vec<u8>> {
    if expected_size > kerminal_core::files::MAX_TEXT_FILE_READ_BYTES as u64 {
        return Err(AppError::unsupported(
            "大于编辑上限的文件不能做内容级 revision 比对",
        ));
    }
    cancellable_read(cancellation, async {
        let mut file = session.open(path).await.map_err(map_sftp_error)?;
        let mut limited = (&mut file).take(expected_size.saturating_add(1));
        let mut bytes = Vec::with_capacity(expected_size as usize);
        limited
            .read_to_end(&mut bytes)
            .await
            .map_err(map_io_error)?;
        if bytes.len() as u64 != expected_size {
            return Err(AppError::conflict("文件在 revision 校验期间已变化"));
        }
        Ok(bytes)
    })
    .await
}

/// Random names of fixed length are used for temporary storage purposes. This ensures that atomic
/// commits within the same directory are preserved, while preventing legitimate requests with long
/// basenames from exceeding the component’s maximum limit. Write operations to directories without
/// a parent directory are explicitly denied.
///
/// @author kongweiguang
fn temporary_remote_sibling(path: &RemotePath) -> AppResult<RemotePath> {
    // The temporary storage identity should be a unique random value. There is no need to add the user’s basename, to prevent legitimate long names from exceeding the maximum length allowed by the server components.
    let suffix = format!(".kerminal-edit-{}.partial", Uuid::new_v4());
    path.parent()
        .and_then(|parent| parent.join_name(&suffix).ok())
        .ok_or_else(|| AppError::invalid("远端文件路径无法创建同目录暂存文件"))
}

/// Encode the two SSH strings required by the OpenSSH posix-rename extension. This prevents reliance on higher-level frameworks that do not support this extension.
///
/// @author kongweiguang
fn encode_posix_rename(source: &str, destination: &str) -> AppResult<Vec<u8>> {
    let mut payload = Vec::with_capacity(source.len() + destination.len() + 8);
    for value in [source, destination] {
        let length = u32::try_from(value.len())
            .map_err(|_| AppError::invalid("远端路径超过协议长度限制"))?;
        payload.extend_from_slice(&length.to_be_bytes());
        payload.extend_from_slice(value.as_bytes());
    }
    Ok(payload)
}

/// Whether the request for mapping submission has been sent via SFTP. If there is a failure, the receipt will be lost, and this situation cannot be retried.
///
/// @author kongweiguang
fn map_remote_commit_error(error: RemoteCommitError) -> AppError {
    match error {
        RemoteCommitError::Application(error) => error,
        RemoteCommitError::Unsupported => AppError::unsupported("服务器不支持安全的原子 SFTP 提交"),
        RemoteCommitError::NotCommitted(error) => map_sftp_error(error),
        RemoteCommitError::CommitUnknown(error) => {
            AppError::outcome_unknown_with_source("SFTP 提交结果未知，请重新读取目标确认", error)
        }
    }
}

/// Attempted to clean up the uncommitted remote partial files. If the cleanup fails, only the type of security error will be recorded, without overwriting the original failed files.
async fn cleanup_remote_temporary(session: &SftpSession, path: &str) {
    if let Err(error) = session.remove_file(path).await {
        tracing::warn!(error_kind = ?sftp_error_kind(&error), "SFTP 临时文件清理失败");
    }
}

/// During the initialization phase, there is no file write result. If the close operation fails or
/// exceeds the timeout limit, it should be reported as a resource failure. It is not possible to
/// only record the cancel operation after the event has occurred. The same absolute deadline should
/// also limit the cleanup of the lease owner and local waiting time, to prevent the cancel path
/// from hanging indefinitely.
///
/// @author kongweiguang
async fn close_sftp_initialization_lease(
    lease: &RemoteConnectionLease,
    reason: &str,
) -> AppResult<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    match timeout_at(deadline, lease.close_until(deadline, reason)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(AppError::infrastructure_with_source(
            "SFTP 初始化后连接关闭未确认",
            error,
        )),
        Err(error) => Err(AppError::infrastructure_with_source(
            "SFTP 初始化后连接关闭未确认",
            error,
        )),
    }
}

/// It is necessary to distinguish between server rejection, timeout, and quota limits, so as not to present connection failure as simply a handle exhaustion. The original protocol messages are only kept in the source.
///
/// @author kongweiguang
pub(super) fn map_sftp_error(error: SftpError) -> AppError {
    match &error {
        SftpError::Status(status) if status.status_code == StatusCode::NoSuchFile => {
            AppError::not_found("远端文件或目录不存在")
        }
        SftpError::Status(status) if status.status_code == StatusCode::PermissionDenied => {
            AppError::conflict("远端文件权限不足")
        }
        SftpError::Timeout => AppError::timeout("SFTP 请求"),
        SftpError::Limited(_) => {
            AppError::infrastructure_with_source("SFTP 资源配额不足或请求超过限制", error)
        }
        _ => AppError::infrastructure_with_source("SFTP 文件操作失败", error),
    }
}

/// Keep channel IO errors within the infrastructure error chain. Do not disclose the path or host information in the public documentation.
fn map_io_error(error: std::io::Error) -> AppError {
    AppError::infrastructure_with_source("SFTP 文件数据流失败", error)
}

/// Closed the current SFTP subsystem channel. Any operation errors will be returned first. The closure of the channel is only explicitly reported during successful operations.
async fn finish_session<T>(
    session: SftpSession,
    lease: RemoteConnectionLease,
    result: AppResult<T>,
) -> AppResult<T> {
    let deadline = Instant::now() + Duration::from_secs(5);
    match timeout_at(deadline, session.close()).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::warn!(error_kind = ?sftp_error_kind(&error), "关闭 SFTP 子通道失败")
        }
        Err(_) => tracing::warn!("关闭 SFTP 子通道超过资源回收时限"),
    }
    if lease
        .close_until(deadline, "SFTP operation completed")
        .await
        .is_err()
    {
        tracing::warn!("关闭 SFTP 连接超过资源回收时限");
    }
    result
}

/// Cancel the SFTP query response without any side effects, and allow the caller to close this exclusive channel later.
///
/// @author kongweiguang
async fn cancellable_read<T>(
    cancellation: &CancellationToken,
    operation: impl Future<Output = AppResult<T>>,
) -> AppResult<T> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(AppError::cancelled("SFTP 文件读取已取消")),
        result = operation => result,
    }
}

/// The clear status code for SFTP mutations indicates a server-side refusal. Transport layer errors may occur if the response message is lost after the transfer is completed.
///
/// @author kongweiguang
fn map_sftp_mutation_error(error: SftpError, unknown_context: &'static str) -> AppError {
    match &error {
        SftpError::Status(_) => map_sftp_error(error),
        _ => AppError::outcome_unknown_with_source(unknown_context, error),
    }
}

/// The preview truncation point only applies when there are incomplete UTF-8 sequences at the end of the text. In such cases, the text is still treated as normal, but the preview is not sent to the editor for further processing.
///
/// @author kongweiguang
fn is_binary_preview(bytes: &[u8], truncated: bool) -> bool {
    if bytes.contains(&0) {
        return true;
    }
    match std::str::from_utf8(bytes) {
        Ok(_) => false,
        Err(error) => !truncated || error.error_len().is_some(),
    }
}

/// Fixed categories are extracted from SFTP errors for use in diagnostic purposes, thereby avoiding the need to record the original remote messages.
pub(super) fn sftp_error_kind(error: &SftpError) -> &'static str {
    match error {
        SftpError::Status(status) => match status.status_code {
            StatusCode::NoSuchFile => "not_found",
            StatusCode::PermissionDenied => "permission_denied",
            _ => "status",
        },
        SftpError::Timeout => "timeout",
        SftpError::IO(_) => "io",
        SftpError::Limited(_) => "limit",
        SftpError::UnexpectedPacket => "unexpected_packet",
        SftpError::UnexpectedBehavior(_) => "unexpected_behavior",
    }
}

/// Converts SFTP mtimes to a second-level format, allowing editors to maintain the same attribute granularity for revisions.
fn line_ending(bytes: &[u8]) -> LineEnding {
    let crlf = bytes.windows(2).filter(|pair| *pair == b"\r\n").count();
    let lf = bytes
        .iter()
        .filter(|byte| **byte == b'\n')
        .count()
        .saturating_sub(crlf);
    match (crlf > 0, lf > 0) {
        (true, true) => LineEnding::Mixed,
        (true, false) => LineEnding::Crlf,
        _ => LineEnding::Lf,
    }
}

/// SHA-256 is used only for local version/checkpoint comparisons, and does not reveal the content of remote files.
fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
#[path = "../tests/files/sftp_preview.rs"]
mod preview_tests;

#[cfg(test)]
#[path = "../tests/unit/sftp_directory_names.rs"]
mod directory_name_tests;

#[cfg(test)]
#[path = "../tests/unit/sftp_initialization_cancellation.rs"]
mod initialization_cancellation_tests;

#[cfg(test)]
#[path = "../tests/unit/sftp_error_mapping.rs"]
mod error_mapping_tests;
