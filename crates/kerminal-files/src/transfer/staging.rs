//! SFTP supports temporary storage of ownership records, marker encoding, permission restoration, and execution of cleanup operations with specified deadlines.
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, PoisonError},
};

use kerminal_application::{
    AppError, AppResult,
    transfers::{
        TransferCheckpoint, TransferExecutionContext, TransferProgressReporter,
        TransferResourceCleanup, TransferStagingOwnership,
    },
};
use kerminal_domain::{
    files::{FileEndpoint, FileEntryKind},
    identity::TransferId,
};
use serde::Serialize;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{
    endpoint_session::EndpointSession,
    errors::{await_unless_cancelled, sha256_hex},
    paths::{is_same_or_descendant, staging_marker_sibling, valid_staging_token},
};

pub(super) const STAGING_MARKER_MAX_BYTES: u64 = 1024;
const STAGING_MARKER_SCHEMA_VERSION: u8 = 2;

/// The temporary storage objects and protocol resources share the same cleanup owner. This ensures that incorrect paths are properly handled, preventing issues where SSH is closed but some data remains unprocessed.
pub(super) struct SftpTransferCleanup {
    pub(super) sessions: Vec<EndpointSession>,
    pub(super) staging: StagingCleanupTracker,
}

#[async_trait::async_trait]
impl TransferResourceCleanup for SftpTransferCleanup {
    /// All independent temporary storage objects have been cleared. Those that failed to be cleaned will still use the original endpoint lease. Other sessions that don’t need to be cleaned will continue to remain active for the same duration.
    async fn cleanup_until(&self, deadline: Instant) -> AppResult<()> {
        let mut first_error = self
            .staging
            .cleanup_until(&self.sessions, deadline)
            .await
            .err();
        let retained_sessions = self.staging.pending_session_indices(&self.sessions);
        for (index, session) in self.sessions.iter().enumerate() {
            if retained_sessions.contains(&index) {
                continue;
            }
            if let Err(error) = session.close_until(deadline).await {
                if first_error.is_none() {
                    first_error = Some(error);
                } else {
                    tracing::warn!(
                        error_code = error.public_code().as_str(),
                        "另一个独立 SFTP endpoint session 关闭仍待重试"
                    );
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

/// Each temporary storage item has its own unique sidecar marker; therefore, it’s impossible to determine deletion rights based solely on the random file name.
#[derive(Clone)]
pub(super) struct StagingCleanupTracker {
    pub(super) entries: Arc<Mutex<Vec<StagingArtifact>>>,
}

impl Default for StagingCleanupTracker {
    /// Each attempt to execute a task will generate a separate temporary object, thereby preventing interference between the cleanup processes of different tasks.
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            entries: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StagingDisposition {
    Remove,
    Preserve,
    Committed,
}

#[derive(Clone, Copy)]
pub(super) enum StagingKind {
    File,
    Tree,
}

#[derive(Clone)]
pub(super) struct StagingArtifact {
    pub(super) owner: TransferId,
    pub(super) token: String,
    pub(super) endpoint: FileEndpoint,
    pub(super) marker: FileEndpoint,
    pub(super) kind: StagingKind,
    pub(super) stage_owned: bool,
    pub(super) disposition: StagingDisposition,
    pub(super) recovery_ownership: Option<TransferStagingOwnership>,
}

/// When the directory is merged, the post-order directory frames are applied after the sub-items have been completed. The new directory permissions are applied only after the sub-items are finalized. Existing directories do not have any write permissions.
pub(super) struct DirectoryMergeFrame {
    pub(super) source: FileEndpoint,
    pub(super) destination: FileEndpoint,
    pub(super) created_permissions: Option<u32>,
    pub(super) created_modified_seconds: Option<u64>,
    pub(super) postorder: bool,
}

#[derive(Serialize)]
struct StagingMarker<'a> {
    schema_version: u8,
    owner: &'a str,
    token: &'a str,
    endpoint_sha256: String,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum StagingEndpoint<'a> {
    Local { path: Vec<u8> },
    Remote { host_id: &'a str, path: &'a str },
}

impl StagingArtifact {
    /// The directory marker is derived using a random token. The payload is associated with both the task owner and the full endpoint address.
    ///
    /// @author kongweiguang
    pub(super) fn new(
        endpoint: FileEndpoint,
        owner: TransferId,
        token: String,
        kind: StagingKind,
    ) -> AppResult<Self> {
        if !valid_staging_token(&token) {
            return Err(AppError::invalid("暂存 token 格式无效"));
        }
        let marker = staging_marker_sibling(&endpoint, &token)?;
        Ok(Self {
            owner,
            token,
            endpoint,
            marker,
            kind,
            stage_owned: false,
            disposition: StagingDisposition::Remove,
            recovery_ownership: None,
        })
    }

    /// The random path must be temporarily stored before a persistent confirmation message can be obtained, allowing for creation of objects. If the confirmation message is unknown, no new markers or data objects will be created.
    ///
    /// @author kongweiguang
    pub(super) async fn register_recovery(
        &mut self,
        context: &TransferExecutionContext,
        actual_destination: &FileEndpoint,
    ) -> AppResult<()> {
        let ownership = self.recovery_record(actual_destination);
        context.progress.register_staging(ownership.clone()).await?;
        self.recovery_ownership = Some(ownership);
        Ok(())
    }

    /// Restored the actual file targets that are bound to the facts, rather than just showing the directory roots where progress is displayed. This ensures that the merged items still adhere to the same directory submission constraints.
    ///
    /// @author kongweiguang
    pub(super) fn recovery_record(
        &self,
        actual_destination: &FileEndpoint,
    ) -> TransferStagingOwnership {
        TransferStagingOwnership {
            staging_destination: self.endpoint.clone(),
            actual_destination: actual_destination.clone(),
            staging_owner: self.owner.clone(),
            staging_token: self.token.clone(),
        }
    }

    /// First, summarize the entire native endpoint identity, then add a fixed-length marker. This helps prevent long paths from becoming unreadable.
    pub(super) fn marker_bytes(&self) -> AppResult<Vec<u8>> {
        let endpoint = marker_endpoint(&self.endpoint)?;
        let endpoint_bytes = serde_json::to_vec(&endpoint).map_err(|error| {
            AppError::infrastructure_with_source("暂存 endpoint 摘要失败", error)
        })?;
        serde_json::to_vec(&StagingMarker {
            schema_version: STAGING_MARKER_SCHEMA_VERSION,
            owner: self.owner.as_str(),
            token: &self.token,
            endpoint_sha256: sha256_hex(&endpoint_bytes),
        })
        .map_err(|error| AppError::infrastructure_with_source("暂存 marker 序列化失败", error))
    }
}

/// When encoding markers as lossless endpoints, it’s not possible to use lossy Unicode formats, as this would allow different local paths to share the same cleanup rights.
fn marker_endpoint(endpoint: &FileEndpoint) -> AppResult<StagingEndpoint<'_>> {
    match endpoint {
        FileEndpoint::Local { path } => Ok(StagingEndpoint::Local {
            path: local_path_identity(path),
        }),
        FileEndpoint::Remote { host_id, path } => Ok(StagingEndpoint::Remote {
            host_id: host_id.as_str(),
            path: path.as_str(),
        }),
        FileEndpoint::Container { .. } => Err(AppError::unsupported("SFTP marker 不接受容器端点")),
    }
}

/// Encode the local path as platform-native string units, ensuring that the marker verification covers the entire path identity.
fn local_path_identity(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str()
            .encode_wide()
            .flat_map(u16::to_le_bytes)
            .collect()
    }
    #[cfg(not(any(unix, windows)))]
    {
        path.to_string_lossy().as_bytes().to_vec()
    }
}

impl StagingCleanupTracker {
    /// After the cleanup, any registered entities will be “frozen” and cannot be released fully from the remaining objects. Therefore, it’s important to handle this situation carefully before proceeding with the cleanup.
    ///
    /// @author kongweiguang
    pub(super) fn recovery_ownerships(&self) -> Vec<TransferStagingOwnership> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter_map(|artifact| artifact.recovery_ownership.clone())
            .collect()
    }

    /// The verified and disappeared temporary facts are only released when the control receiver
    /// currently executing exists; subsequently, the cleanup owner no longer holds the channel.
    /// Evidence of failed journal receipts is retained in the storage, but the physically released
    /// resources are not pretended to still hold an SSH lease.
    ///
    /// @author kongweiguang
    pub(super) async fn release_cleaned_recovery_ownerships(
        &self,
        progress: &TransferProgressReporter,
        ownerships: &[TransferStagingOwnership],
        deadline: Instant,
    ) {
        for ownership in ownerships {
            if self.contains(&ownership.staging_destination) {
                continue;
            }
            let result =
                tokio::time::timeout_at(deadline, progress.release_staging(ownership.clone()))
                    .await;
            if !matches!(result, Ok(Ok(()))) {
                tracing::warn!("已清理暂存的持久化释放回执未确认，保留恢复事实供核对");
            }
        }
    }

    /// After registering the objects, create markers. This ensures that even if the marker data is incomplete, the paths still can be verified.
    pub(super) fn register(&self, artifact: StagingArtifact) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(artifact);
    }

    /// Determine whether the path has already been registered in this round. This ensures that the same path is not generated or overwritten again during the same attempt.
    pub(super) fn contains(&self, endpoint: &FileEndpoint) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|artifact| artifact.endpoint == *endpoint)
    }

    /// Only the accurately identified sidecar endpoints registered in this round are considered. This prevents directory merging from causing internal markers to be copied along with user files.
    ///
    /// @author kongweiguang
    pub(super) fn is_marker_endpoint(&self, endpoint: &FileEndpoint) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|artifact| artifact.marker == *endpoint)
    }

    /// The marked atom’s rename has been acknowledged. Cleaning up involves only the sidecar component; the actual target should not be touched.
    pub(super) fn mark_committed(&self, endpoint: &FileEndpoint) {
        if let Some(artifact) = self
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter_mut()
            .find(|artifact| artifact.endpoint == *endpoint)
        {
            artifact.disposition = StagingDisposition::Committed;
        }
    }

    /// The files merged from the source directory to the target directory will be removed from the
    /// sidecar system immediately after submitting the confirmation report. This prevents any
    /// potential issues caused by restricted directory permissions in the future. If the cleanup
    /// attempt fails, the already committed data will not be altered. The original owner of the
    /// files will still be retained, allowing for further attempts at cleanup if necessary.
    ///
    /// @author kongweiguang
    pub(super) async fn retire_committed_file_marker(
        &self,
        session: &EndpointSession,
        endpoint: &FileEndpoint,
        cancellation: &CancellationToken,
    ) -> AppResult<()> {
        let artifact = {
            let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            entries
                .iter()
                .find(|artifact| {
                    artifact.endpoint == *endpoint
                        && matches!(artifact.kind, StagingKind::File)
                        && artifact.stage_owned
                        && artifact.disposition == StagingDisposition::Committed
                })
                .cloned()
                .ok_or_else(|| AppError::conflict("合并文件暂存尚未确认提交"))
        }?;
        await_unless_cancelled(cancellation, session.cleanup_owned_artifact(&artifact))
            .await
            .ok_or_else(|| AppError::cancelled("合并文件暂存清理已取消"))??;
        self.remove_entry(&artifact.marker);
        Ok(())
    }

    /// Cancel the marker for submitted subfiles before the atomic release directory tree is
    /// published. The root marker continues to claim ownership of the entire staging area.
    /// Canceling this will interrupt the suspended endpoint operations, while unconfirmed records
    /// will remain in the possession of the original owner.
    ///
    /// @author kongweiguang
    pub(super) async fn retire_committed_file_markers_before_tree_publish(
        &self,
        session: &EndpointSession,
        tree_root: &FileEndpoint,
        cancellation: &CancellationToken,
    ) -> AppResult<()> {
        let (root_artifact, children) = {
            let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            let root_artifact = entries
                .iter()
                .find(|artifact| {
                    matches!(artifact.kind, StagingKind::Tree) && artifact.endpoint == *tree_root
                })
                .cloned()
                .ok_or_else(|| AppError::conflict("目录发布缺少 root 暂存 owner"))?;
            if !root_artifact.stage_owned || root_artifact.disposition != StagingDisposition::Remove
            {
                return Err(AppError::conflict("目录 root 暂存所有权尚未确认"));
            }

            let mut children = Vec::new();
            for artifact in entries.iter().filter(|artifact| {
                artifact.owner == root_artifact.owner && matches!(artifact.kind, StagingKind::File)
            }) {
                if !artifact.marker.same_filesystem(tree_root)
                    || !is_same_or_descendant(tree_root, &artifact.marker)
                {
                    return Err(AppError::conflict(
                        "目录子文件 owner 不属于待发布的 staging 树",
                    ));
                }
                if artifact.disposition != StagingDisposition::Committed || !artifact.stage_owned {
                    return Err(AppError::conflict(
                        "目录 staging 中存在未确认提交的文件暂存",
                    ));
                }
                children.push(artifact.clone());
            }
            (root_artifact, children)
        };

        // First, verify that the `owner` field uniquely identifies the entire tree. Only after this step can we remove those subfiles that are affected by directory renaming.
        await_unless_cancelled(cancellation, session.verify_staging_marker(&root_artifact))
            .await
            .ok_or_else(|| AppError::cancelled("目录暂存清理已取消"))??;
        let Some(root_metadata) = await_unless_cancelled(cancellation, session.metadata(tree_root))
            .await
            .ok_or_else(|| AppError::cancelled("目录暂存清理已取消"))??
        else {
            return Err(AppError::conflict("目录 staging 在发布前消失"));
        };
        if root_metadata.kind != FileEntryKind::Directory {
            return Err(AppError::conflict("目录 staging 在发布前改变了类型"));
        }

        for artifact in children {
            // The cleanup_owned_artifact function will verify the token/endpoint summary, and ensure that the submitted temporary entries no longer exist.
            await_unless_cancelled(cancellation, session.cleanup_owned_artifact(&artifact))
                .await
                .ok_or_else(|| AppError::cancelled("目录暂存清理已取消"))??;
            self.remove_entry(&artifact.marker);
        }
        Ok(())
    }

    /// Only when the “create-new” command is successful, or the “create-dir” command is executed successfully, can it be confirmed that the data path has been created successfully.
    pub(super) fn mark_stage_created(&self, endpoint: &FileEndpoint) {
        if let Some(artifact) = self
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter_mut()
            .find(|artifact| artifact.endpoint == *endpoint)
        {
            artifact.stage_owned = true;
        }
    }

    /// The trusted relay depends on the original storage object and the marker. Clearing the “owner” only releases the connection, without deleting those objects.
    pub(super) fn preserve_checkpoint(&self, checkpoint: &TransferCheckpoint) {
        if let Some(artifact) = self
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter_mut()
            .find(|artifact| artifact.endpoint == checkpoint.staging_destination)
        {
            artifact.disposition = StagingDisposition::Preserve;
        }
    }

    /// When the value is “commitUnknown”, the submission boundaries of each staging stage become uncertain. Therefore, no files related to those stages will be deleted.
    pub(super) fn preserve_all(&self) {
        for artifact in self
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter_mut()
        {
            if artifact.disposition != StagingDisposition::Committed {
                artifact.disposition = StagingDisposition::Preserve;
            }
        }
    }

    /// All objects that can be identified as belonging to this task have been cleaned up. Only
    /// after the verification process is completed will the physical owners be removed. Persistent
    /// records will be handled separately. Deletion is rejected if the markers are missing, but the
    /// objects still exist. If the physical receipts are unknown, the resource will be retained for
    /// retry purposes.
    ///
    /// @author kongweiguang
    pub(super) async fn cleanup_until(
        &self,
        sessions: &[EndpointSession],
        deadline: Instant,
    ) -> AppResult<()> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut first_error = None;

        // The directory permissions may become read-only due to the failure of the publication process. It’s necessary to verify the root owner first, and then restore the necessary write permissions from the root level down to the individual files.
        for artifact in entries.iter().filter(|artifact| {
            matches!(artifact.kind, StagingKind::Tree)
                && artifact.stage_owned
                && artifact.disposition == StagingDisposition::Remove
        }) {
            let result = match sessions
                .iter()
                .find(|session| session.owns(&artifact.endpoint))
            {
                Some(session) => tokio::time::timeout_at(
                    deadline,
                    make_owned_staging_tree_writable(session, artifact),
                )
                .await
                .map_err(|_| AppError::timeout("传输暂存权限恢复超过关闭期限"))
                .and_then(|result| result),
                None => Err(AppError::infrastructure("目录暂存权限恢复缺少匹配端点资源")),
            };
            if let Err(error) = result {
                if first_error.is_none() {
                    first_error = Some(error);
                } else {
                    tracing::warn!(
                        error_code = error.public_code().as_str(),
                        "另一个目录暂存权限恢复仍待重试"
                    );
                }
            }
        }

        for artifact in entries.into_iter().rev() {
            if artifact.disposition == StagingDisposition::Preserve {
                continue;
            }
            let result = match sessions
                .iter()
                .find(|session| session.owns(&artifact.endpoint))
            {
                Some(session) => {
                    tokio::time::timeout_at(deadline, session.cleanup_owned_artifact(&artifact))
                        .await
                        .map_err(|_| AppError::timeout("传输暂存清理超过关闭期限"))
                        .and_then(|result| result)
                }
                None => Err(AppError::infrastructure("暂存清理缺少匹配端点资源")),
            };
            match result {
                Ok(()) => self.remove_entry(&artifact.marker),
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(error);
                    } else {
                        tracing::warn!(
                            error_code = error.public_code().as_str(),
                            "另一个独立暂存对象清理仍待重试"
                        );
                    }
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Return the session that still requires the original remote route to be cleared. Reconnecting based on the possibly changed HostId is prohibited.
    pub(super) fn pending_session_indices(&self, sessions: &[EndpointSession]) -> Vec<usize> {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let mut indices = Vec::new();
        for artifact in entries
            .iter()
            .filter(|artifact| artifact.disposition != StagingDisposition::Preserve)
        {
            if let Some(index) = sessions
                .iter()
                .position(|session| session.owns(&artifact.endpoint))
                && !indices.contains(&index)
            {
                indices.push(index);
            }
        }
        indices
    }

    /// Only the journal entries corresponding to the same markers are removed. Other objects remain under the control of their owners during the retry process.
    fn remove_entry(&self, marker: &FileEndpoint) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|artifact| artifact.marker != *marker);
    }
}

/// After verifying the root marker, the permissions for the staging directory will be reset, in a manner that respects the order of parent to child. This ensures that the cleanup owner can retry the process safely.
///
/// @author kongweiguang
pub(super) async fn make_owned_staging_tree_writable(
    session: &EndpointSession,
    artifact: &StagingArtifact,
) -> AppResult<()> {
    session.verify_staging_marker(artifact).await?;
    let Some(root_metadata) = session.metadata(&artifact.endpoint).await? else {
        return Ok(());
    };
    if root_metadata.kind != FileEntryKind::Directory {
        return Err(AppError::conflict("目录暂存对象类型已变化，拒绝恢复权限"));
    }

    let mut pending = vec![artifact.endpoint.clone()];
    while let Some(directory) = pending.pop() {
        let Some(metadata) = session.metadata(&directory).await? else {
            continue;
        };
        if metadata.kind != FileEntryKind::Directory {
            continue;
        }
        session.set_permissions(&directory, Some(0o700)).await?;
        for (child, _, kind, _) in session.list_children_for_cleanup(&directory).await? {
            if kind == FileEntryKind::Directory {
                pending.push(child);
            }
        }
    }
    Ok(())
}

/// Before publishing, restore the directory’s mtime and permissions according to the order of parent-child relationships. The permissions for the root directory are temporarily stored in the “publish” state before being applied ultimately.
///
/// @author kongweiguang
pub(super) async fn apply_staging_directory_modes(
    session: &EndpointSession,
    postorder: &[FileEndpoint],
    root: &FileEndpoint,
    source_modes: &HashMap<FileEndpoint, Option<u32>>,
    source_mtimes: &HashMap<FileEndpoint, Option<u64>>,
    preserve_mtime: bool,
) -> AppResult<Option<u32>> {
    let mut deferred_root_mode = None;
    for directory in postorder {
        let mode = source_modes
            .get(directory)
            .copied()
            .ok_or_else(|| AppError::conflict("目录权限快照缺少已遍历的暂存目录"))?;
        if preserve_mtime {
            let modified_seconds = source_mtimes
                .get(directory)
                .copied()
                .flatten()
                .ok_or_else(|| AppError::unsupported("源目录未提供可保留的修改时间"))?;
            session
                .set_modified_time(directory, modified_seconds)
                .await?;
        }
        if directory == root {
            deferred_root_mode = mode;
            continue;
        }
        session.set_permissions(directory, mode).await?;
    }
    Ok(deferred_root_mode)
}

/// When the release fails, restore the write permissions from the root to the leaf level in the staging area. This ensures that the cleanup owner can still recursively reclaim the temporary storage tree.
///
/// @author kongweiguang
pub(super) async fn restore_staging_directory_modes(
    session: &EndpointSession,
    postorder: &[FileEndpoint],
) -> AppResult<()> {
    let mut first_error = None;
    for directory in postorder.iter().rev() {
        if let Err(error) = session.set_permissions(directory, Some(0o700)).await {
            if first_error.is_none() {
                first_error = Some(error);
            } else {
                tracing::warn!(
                    error_code = error.public_code().as_str(),
                    "目录暂存的另一个权限恢复仍待重试"
                );
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}
