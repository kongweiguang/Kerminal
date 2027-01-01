//! SFTP 传输暂存所有权记账、marker 编码、权限恢复与带截止时间的清理执行器。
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

/// 暂存对象和协议资源共用一个清理 owner，避免错误路径只关闭 SSH 却遗失 partial。
pub(super) struct SftpTransferCleanup {
    pub(super) sessions: Vec<EndpointSession>,
    pub(super) staging: StagingCleanupTracker,
}

#[async_trait::async_trait]
impl TransferResourceCleanup for SftpTransferCleanup {
    /// 清理所有独立暂存项；失败项保留原 endpoint lease，其他无待清理对象的 session 仍按同一期限关闭。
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

/// 每个暂存项都有独立 sidecar marker；不能仅凭随机文件名推断删除权限。
#[derive(Clone)]
pub(super) struct StagingCleanupTracker {
    pub(super) entries: Arc<Mutex<Vec<StagingArtifact>>>,
}

impl Default for StagingCleanupTracker {
    /// 每次执行尝试独立记录暂存对象，避免不同任务的失败清理互相影响。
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

/// 目录合并使用后序目录帧，在子项完成后才应用新目录权限；已有目录不带权限写入。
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
    /// 通过随机 token 派生同目录 marker，payload 同时绑定任务 owner 和完整端点。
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

    /// 暂存随机路径先取得持久化回执才允许创建；回执未知时不制造新的 marker 或数据对象。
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

    /// 恢复事实绑定真实文件目标而非展示进度的目录根，确保 merge 子项仍满足同目录提交约束。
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

    /// 将完整原生 endpoint 身份先摘要，再写固定长度 marker，避免长路径制造不可读的 sidecar。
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

/// 以无损端点身份编码 marker，不能使用 lossy Unicode 让不同本机路径共用清理权。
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

/// 将本机路径编码为平台原生字符串单元，确保 marker 校验覆盖完整路径身份。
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
    /// 清理前冻结已登记事实；清理后内存项可能退役，不能再从剩余对象倒推完整释放集合。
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

    /// 仅当前 execute 的控制 receiver 存活时释放已核验消失的暂存事实；后续 cleanup owner 不持通道。
    /// journal 回执失败保留仓储证据，但不把已物理释放的资源伪装为仍持有 SSH lease。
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

    /// 登记对象后再创建 marker，使 marker 写入不完整时也不会遗失待核查路径。
    pub(super) fn register(&self, artifact: StagingArtifact) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(artifact);
    }

    /// 判断本轮是否已经登记该路径，确保一次尝试不会重复生成或覆盖 marker。
    pub(super) fn contains(&self, endpoint: &FileEndpoint) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|artifact| artifact.endpoint == *endpoint)
    }

    /// 仅识别本轮登记的精确 sidecar endpoint，避免目录 merge 把内部 marker 当用户文件复制。
    ///
    /// @author kongweiguang
    pub(super) fn is_marker_endpoint(&self, endpoint: &FileEndpoint) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|artifact| artifact.marker == *endpoint)
    }

    /// 标记原子 rename 已收到明确回执；清理只能移除 sidecar，不能触碰正式目标。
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

    /// 目录合并写入目标目录的文件在提交回执后立即退役 sidecar，避免随后收紧目录权限后无法删除。
    /// 清理失败不改写已提交的数据结果，保留原 owner 供关闭清理重试。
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

    /// 在原子发布目录树前退役已提交子文件 marker；root marker 持续证明整棵 staging 的所有权。
    /// 取消可中断挂起的端点操作，未确认清理的记录继续由原 owner 持有。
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

        // 先验证唯一覆盖整树的 owner，随后才可移除会随目录 rename 的子文件 marker。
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
            // cleanup_owned_artifact 会校验 token/endpoint 摘要，并确认已提交的 temporary 不存在。
            await_unless_cancelled(cancellation, session.cleanup_owned_artifact(&artifact))
                .await
                .ok_or_else(|| AppError::cancelled("目录暂存清理已取消"))??;
            self.remove_entry(&artifact.marker);
        }
        Ok(())
    }

    /// 只有文件 create-new 或目录 create-dir 的成功回执能确认本次尝试拥有数据路径。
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

    /// 可信续传依赖原暂存对象与 marker，清理 owner 只释放连接而不删除它们。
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

    /// commitUnknown 时各 staging 的提交边界不确定，因此不删除任何关联文件。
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

    /// 清理所有可确认属于本任务的对象；消失核验成功后才退役物理 owner，持久事实单独处理。
    /// marker 缺失但对象仍在时拒绝删除，物理回执未知时保留同一资源供重试。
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

        // 目录权限可能因发布失败而已变成只读；先验证根 owner，再从根到叶恢复清理所需的写权限。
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

    /// 返回仍需要原始远端 route 才能清理的 session，禁止按可能已变更的 HostId 重连。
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

    /// 仅移除相同 marker 对应的 journal 项，重试期间其它对象仍由 owner 保持。
    fn remove_entry(&self, marker: &FileEndpoint) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|artifact| artifact.marker != *marker);
    }
}

/// 验证树根 marker 后按父先子后重置已拥有 staging 目录权限，供 cleanup owner 安全重试。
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

/// 发布前按后序（先子后父）恢复目录 mtime 与权限；根目录权限暂存到 publish 后应用。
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

/// 发布前失败时从根到叶恢复 staging 的写权限，确保清理 owner 仍能递归回收暂存树。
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
