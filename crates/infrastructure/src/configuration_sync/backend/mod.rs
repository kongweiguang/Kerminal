//! Unified abstraction for zero-server synchronization storage backend: Only 5 atomic object operations are required.
//!
//! Any storage medium that supports reading and writing bytes using relative keys, as well as
//! writing ETags based on optimistic concurrency control mechanisms, can serve as the backend. This
//! approach completely decouples the synchronization and merging logic from the underlying
//! transmission protocols.
//!
//! @author kongweiguang

pub(crate) mod folder;
pub(crate) mod s3;
pub(crate) mod webdav;

use std::time::Duration;

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    configuration_sync::{SyncBackendConfig, SyncBackendCredentials},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::secrets::StoredSyncSecrets;

/// A unified timeout budget for each individual network request, to prevent network blackouts from permanently causing synchronization to fail and the gate to operate independently.
pub(crate) const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// The timeout for cleaning up the temporary object used for writing permission detection is set. This prevents additional blocking for 30 seconds in case of request cancellation or remote errors.
const WRITE_PROBE_CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

/// The object bytes retrieved from the remote server, along with any optional version tags (ETag or SHA-256).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RemoteObject {
    pub bytes: Vec<u8>,
    pub etag: Option<String>,
}

/// Optimize the expectations for optimistic concurrency conditions during writing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PutPrecondition<'a> {
    /// Without any conditions (used for addressing immutable content or for forced overwriting).
    Unconditional,
    /// Writing is only allowed if the object does not already exist (used for initializing `key-envelope.json` or `manifest.enc`).
    IfNoneMatch,
    /// Writing is only allowed if the current ETag on the remote side matches the expected value (used for lock-free updates `manifest.enc`).
    IfMatch(&'a str),
}

/// Write back to the receipt: Separate concurrent conflicts (412 Precondition Failed) from actual errors, so that the engine can merge them automatically and retry the operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PutOutcome {
    Written { etag: Option<String> },
    PreconditionFailed,
}

/// It indicates the minimum port number for the synchronization storage backend. All implementations must ensure that no paths are allowed to traverse through this port, and all actions must follow the `CancellationToken` rules.
#[async_trait]
pub(crate) trait SyncBackend: Send + Sync {
    /// Check the connectivity, validity of credentials, and path settings. Do not create `blobs/` subdirectories or modify any remote business objects.
    async fn probe(&self, cancellation: CancellationToken) -> AppResult<()>;

    /// Verified the actual write permissions; no `blobs/` business subdirectories were created, and no temporary detection objects remained.
    ///
    /// By default, it is handled as a flat object storage system, and temporary objects are written
    /// to or deleted directly. However, if you need to ensure that the underlying directory exists
    /// in advance, then the backend services responsible for handling these operations (such as
    /// WebDAV or Folder services) should overwrite this method accordingly.
    async fn verify_write_access(&self, cancellation: CancellationToken) -> AppResult<()> {
        verify_object_write_access(self, cancellation).await
    }

    /// Called only when synchronization is enabled (`setup_and_enable`). It is used to create a complete directory structure that includes `blobs/`.
    async fn ensure_namespace(&self, cancellation: CancellationToken) -> AppResult<()>;

    /// Reading the value of the relative key object; if it does not exist, `Ok(None)` will be returned.
    async fn get(
        &self,
        key: &str,
        cancellation: CancellationToken,
    ) -> AppResult<Option<RemoteObject>>;

    /// Writes to relative key objects. Supports conditional write operations for optimistic concurrency control.
    async fn put(
        &self,
        key: &str,
        bytes: Vec<u8>,
        precondition: PutPrecondition<'_>,
        cancellation: CancellationToken,
    ) -> AppResult<PutOutcome>;

    /// Idempotent deletion of the relative key object; if the object no longer exists, it is considered a success.
    async fn delete(&self, key: &str, cancellation: CancellationToken) -> AppResult<()>;
}

/// Write data and clean up any temporary objects that do not have a leading point, to ensure proper remote write permissions.
///
/// Do not call `ensure_namespace` to avoid creating `blobs/` sub-directories during connectivity
/// tests. Attempt to clean up within a short timeout only when the data has been persisted to disk
/// or the result is uncertain (timeout/cancelation/`OutcomeUnknown`). This prevents excessive
/// `DELETE` responses for clear denials such as 401/403, and avoids long-term blocking after
/// cancellations.
pub(super) async fn verify_object_write_access<B: SyncBackend + ?Sized>(
    backend: &B,
    cancellation: CancellationToken,
) -> AppResult<()> {
    let key = format!("kerminal-write-probe-{}.tmp", Uuid::new_v4());
    let written = backend
        .put(
            &key,
            b"kerminal".to_vec(),
            PutPrecondition::Unconditional,
            cancellation,
        )
        .await;
    let should_cleanup = matches!(&written, Ok(PutOutcome::Written { .. }))
        || matches!(
            &written,
            Err(error)
                if matches!(
                    error.public_code(),
                    PublicErrorCode::OutcomeUnknown
                        | PublicErrorCode::Cancelled
                        | PublicErrorCode::Timeout
                )
        );
    if should_cleanup {
        let _ = tokio::time::timeout(
            WRITE_PROBE_CLEANUP_TIMEOUT,
            backend.delete(&key, CancellationToken::new()),
        )
        .await;
    }
    match written? {
        PutOutcome::Written { .. } => Ok(()),
        PutOutcome::PreconditionFailed => Err(AppError::infrastructure("远端拒绝写入连接测试对象")),
    }
}

/// Verify and standardize the relative paths of remote objects, preventing absolute paths, backslashes, or `..`-based paths from being used.
pub(crate) fn validate_object_key(key: &str) -> AppResult<Vec<&str>> {
    let trimmed = key.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return Err(AppError::invalid("远端同步对象路径无效"));
    }
    let segments: Vec<&str> = trimmed.split('/').collect();
    if segments
        .iter()
        .any(|segment| segment.is_empty() || *segment == "." || *segment == "..")
    {
        return Err(AppError::invalid("远端同步对象路径包含非法段"));
    }
    Ok(segments)
}

/// The new credentials explicitly provided in the merge request are combined with the credentials already stored locally, to form the corresponding runtime `SyncBackend` value.
///
/// @author kongweiguang
pub(crate) fn build_backend(
    config: &SyncBackendConfig,
    override_credentials: Option<&SyncBackendCredentials>,
    stored_secrets: Option<&StoredSyncSecrets>,
) -> AppResult<Box<dyn SyncBackend>> {
    match config {
        SyncBackendConfig::Folder(folder_cfg) => Ok(Box::new(folder::FolderBackend::new(
            &folder_cfg.directory_path,
        )?)),
        SyncBackendConfig::WebDav(dav_cfg) => {
            let password = match override_credentials {
                Some(SyncBackendCredentials::WebDav {
                    password: Some(pwd),
                }) => pwd.clone(),
                _ => stored_secrets
                    .and_then(|s| s.webdav_password.clone())
                    .ok_or_else(|| AppError::invalid("请输入 WebDAV 密码或应用专用密码"))?,
            };
            Ok(Box::new(webdav::WebDavBackend::new(
                dav_cfg.clone(),
                password,
            )?))
        }
        SyncBackendConfig::S3(s3_cfg) => {
            let secret_key = match override_credentials {
                Some(SyncBackendCredentials::S3 {
                    secret_access_key: Some(secret),
                }) => secret.clone(),
                _ => stored_secrets
                    .and_then(|s| s.s3_secret_access_key.clone())
                    .ok_or_else(|| AppError::invalid("请输入 S3 Secret Access Key"))?,
            };
            Ok(Box::new(s3::S3Backend::new(s3_cfg.clone(), secret_key)?))
        }
    }
}

/// Unify the cancellation signal for asynchronous network calls. When canceling, immediately terminate the process and return to `AppError::cancelled`.
pub(crate) async fn run_cancellable<T, F>(
    cancellation: &CancellationToken,
    future: F,
) -> AppResult<T>
where
    F: std::future::Future<Output = AppResult<T>>,
{
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(AppError::cancelled("已取消同步网络操作")),
        result = future => result,
    }
}
