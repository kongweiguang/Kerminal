//! Boundary mapping from MCP SFTP transfer tools to the unified TransferService.
//!
//! @author kongweiguang

use std::path::PathBuf;

use kerminal_core::model::{
    files::{
        ConflictPolicy, ContainerRuntime, FileEndpoint, FileEntryKind, RemotePath, TransferKind,
        TransferRequest, TransferStatus, TransferSummary,
    },
    identity::{HostId, TransferId},
};
use kerminal_core::{AppError, AppResult, PublicErrorCode};
use rmcp::model::CallToolResult;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    McpServices,
    helpers::{failure, parse_args, structured_error, success_with_hints},
};

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum TransferEndpointArgs {
    Local {
        path: String,
    },
    Remote {
        #[serde(rename = "hostId")]
        host_id: String,
        path: String,
    },
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum TransferKindArgs {
    File,
    Directory,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ConflictPolicyArgs {
    Overwrite,
    Skip,
    Rename,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum TransferDirectionArgs {
    Upload,
    Download,
}

const DEFAULT_SFTP_LIST_LIMIT: usize = 100;
const MAX_SFTP_LIST_LIMIT: usize = 500;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SftpListArgs {
    host_id: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CanonicalTransferArgs {
    source: TransferEndpointArgs,
    destination: TransferEndpointArgs,
    #[serde(default)]
    kind: Option<TransferKindArgs>,
    #[serde(default)]
    conflict_policy: Option<ConflictPolicyArgs>,
    #[serde(default)]
    idle_timeout_seconds: Option<u16>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LegacyTransferArgs {
    host_id: String,
    local_path: String,
    remote_path: String,
    direction: TransferDirectionArgs,
    #[serde(default)]
    kind: Option<TransferKindArgs>,
    #[serde(default)]
    conflict_policy: Option<ConflictPolicyArgs>,
    #[serde(default)]
    idle_timeout_seconds: Option<u16>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TransferIdArgs {
    transfer_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OptionalTransferIdArgs {
    #[serde(default)]
    transfer_id: Option<String>,
}

/// Route only the retained transfer tools to the application queue; this layer keeps no
/// second copy of connection or queue state.
///
/// @author kongweiguang
pub(crate) async fn dispatch(
    tool_id: &str,
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    if cancellation.is_cancelled() {
        return failure(AppError::cancelled("SFTP MCP 请求已取消"));
    }
    match tool_id {
        crate::protocol::tool_names::SFTP_LIST => {
            list_directory(services, arguments, cancellation).await
        }
        crate::protocol::tool_names::SFTP_TRANSFER_ENQUEUE => {
            enqueue_transfer(services, arguments, cancellation).await
        }
        crate::protocol::tool_names::SFTP_TRANSFER_LIST => {
            list_transfers(services, arguments, cancellation).await
        }
        crate::protocol::tool_names::SFTP_TRANSFER_CANCEL => {
            cancel_transfer(services, arguments, cancellation).await
        }
        crate::protocol::tool_names::SFTP_TRANSFER_RETRY => {
            retry_transfer(services, arguments, cancellation).await
        }
        _ => failure(AppError::unsupported("SFTP tool id is not supported")),
    }
}

/// List a single level of a remote SFTP directory read-only, serving SFTP-only host browsing
/// and remote-path confirmation before transfers.
///
/// @author kongweiguang
async fn list_directory(
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    let args = match parse_args::<SftpListArgs>(arguments) {
        Ok(args) => args,
        Err(error) => return failure(error),
    };
    let limit = args.limit.unwrap_or(DEFAULT_SFTP_LIST_LIMIT);
    if limit == 0 || limit > MAX_SFTP_LIST_LIMIT {
        return failure(AppError::invalid("limit must be between 1 and 500"));
    }
    let host_id = match HostId::parse(args.host_id.trim()) {
        Ok(id) => id,
        Err(_) => return failure(AppError::invalid("host id")),
    };
    let raw_path = args
        .path
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(".");
    let normalized_path = raw_path.replace('\\', "/");
    let remote_path = match RemotePath::parse(&normalized_path) {
        Ok(path) => path,
        Err(_) => return failure(AppError::invalid("remote path")),
    };
    let endpoint = FileEndpoint::Remote {
        host_id: host_id.clone(),
        path: remote_path,
    };
    if cancellation.is_cancelled() {
        return failure(AppError::cancelled("SFTP directory listing was cancelled"));
    }
    let files = match services.require_files() {
        Ok(files) => files,
        Err(error) => return failure(error),
    };
    let listing = match files.list_directory(cancellation, endpoint).await {
        Ok(listing) => listing,
        Err(error) => return failure(error),
    };
    let total_count = listing.entries.len();
    let truncated = total_count > limit;
    let directory_path = match &listing.directory {
        FileEndpoint::Remote { path, .. } => path.as_str().to_owned(),
        FileEndpoint::Local { path } => path.to_string_lossy().into_owned(),
        FileEndpoint::Container { path, .. } => path.as_str().to_owned(),
    };
    let entries: Vec<Value> = listing
        .entries
        .into_iter()
        .take(limit)
        .map(|entry| {
            let entry_path = match &entry.endpoint {
                FileEndpoint::Remote { path, .. } => path.as_str().to_owned(),
                FileEndpoint::Local { path } => path.to_string_lossy().into_owned(),
                FileEndpoint::Container { path, .. } => path.as_str().to_owned(),
            };
            let kind = match entry.kind {
                FileEntryKind::File => "file",
                FileEntryKind::Directory => "directory",
                FileEntryKind::Symlink => "symlink",
                FileEntryKind::Other => "other",
            };
            json!({
                "name": entry.name,
                "path": entry_path,
                "kind": kind,
                "size": entry.size,
                "modifiedAt": entry.modified,
                "permissions": entry.permissions,
                "isHidden": entry.is_hidden,
            })
        })
        .collect();
    let summary = if entries.is_empty() {
        format!("远端目录 {directory_path} 为空。")
    } else if truncated {
        format!(
            "远端目录 {directory_path} 共有 {total_count} 项（当前返回前 {} 项）。",
            entries.len()
        )
    } else {
        format!("远端目录 {directory_path} 共有 {} 项。", entries.len())
    };
    success_with_hints(
        summary,
        json!({
            "hostId": host_id.as_str(),
            "directory": directory_path,
            "entries": entries,
            "count": entries.len(),
            "totalCount": total_count,
            "truncated": truncated,
        }),
        Vec::new(),
        Vec::new(),
    )
}

/// Convert a new canonical endpoint request or a compatible legacy flat upload/download
/// request into an application queue request in one shot.
///
/// @author kongweiguang
async fn enqueue_transfer(
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    let request = match transfer_request(arguments) {
        Ok(request) => request,
        Err(error) => return failure(error),
    };
    if cancellation.is_cancelled() {
        return failure(AppError::cancelled("SFTP transfer enqueue was cancelled"));
    }
    let transfers = match services.require_transfers() {
        Ok(transfers) => transfers,
        Err(error) => return failure(error),
    };
    match transfers.enqueue(request).await {
        Ok(summary) => success_with_hints(
            "SFTP 传输任务已入队；这只表示受理，不代表文件已提交。".to_owned(),
            json!({ "transfer": transfer_projection(&summary) }),
            vec![transfer_entity(&summary)],
            vec!["使用 sftp_transfer_list 并传入 transferId 查询终态；只有 retryable=true 时才按用户意图调用 sftp_transfer_retry。".to_owned()],
        ),
        Err(error) => failure(error),
    }
}

/// Query the authoritative snapshot of the whole queue or a single SFTP task, without relying
/// on lossy broadcast events.
///
/// @author kongweiguang
async fn list_transfers(
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    let args = match parse_args::<OptionalTransferIdArgs>(arguments) {
        Ok(args) => args,
        Err(error) => return failure(error),
    };
    if cancellation.is_cancelled() {
        return failure(AppError::cancelled("SFTP transfer query was cancelled"));
    }
    let transfer_id = match args.transfer_id.as_deref() {
        Some(value) if value.trim().is_empty() => {
            return failure(AppError::invalid("transferId cannot be empty"));
        }
        Some(value) => match TransferId::parse(value.trim()) {
            Ok(id) => Some(id),
            Err(_) => return failure(AppError::invalid("transfer id")),
        },
        None => None,
    };
    let transfers = match services.require_transfers() {
        Ok(transfers) => transfers,
        Err(error) => return failure(error),
    };
    let all = transfers.list().await;
    let selected = all
        .into_iter()
        .filter(|summary| transfer_id.as_ref().is_none_or(|id| &summary.id == id))
        .collect::<Vec<_>>();
    let projections = selected.iter().map(transfer_projection).collect::<Vec<_>>();
    let entities = selected.iter().map(transfer_entity).collect::<Vec<_>>();
    let count = selected.len();
    let summary = match transfer_id.as_ref() {
        Some(id) if count == 0 => format!("未找到 SFTP 传输任务：{id}。"),
        Some(id) => format!("已找到 SFTP 传输任务：{id}。"),
        None if count == 0 => "当前没有 SFTP 传输任务。".to_owned(),
        None => format!("当前共有 {count} 个 SFTP 传输任务。"),
    };
    let next_hints = transfer_list_hints(&selected);
    success_with_hints(
        summary,
        json!({ "transfers": projections, "count": count, "transferId": transfer_id.as_ref().map(TransferId::as_str) }),
        entities,
        next_hints,
    )
}

/// Request cancellation and return the current state; during the commit phase TransferService
/// explicitly rejects cancellation.
///
/// @author kongweiguang
async fn cancel_transfer(
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    let args = match parse_args::<TransferIdArgs>(arguments) {
        Ok(args) => args,
        Err(error) => return failure(error),
    };
    if cancellation.is_cancelled() {
        return failure(AppError::cancelled(
            "SFTP transfer cancellation was cancelled",
        ));
    }
    let id = match TransferId::parse(&args.transfer_id) {
        Ok(id) => id,
        Err(_) => return failure(AppError::invalid("transfer id")),
    };
    let transfers = match services.require_transfers() {
        Ok(transfers) => transfers,
        Err(error) => return failure(error),
    };
    match transfers.cancel(&id).await {
        Ok(summary) => {
            let projection = transfer_projection(&summary);
            success_with_hints(
                format!("已处理 SFTP 传输任务取消请求：{}。", summary.id),
                json!({ "transfer": projection }),
                vec![transfer_entity(&summary)],
                vec!["取消请求只表示队列已处理该请求；请继续使用 sftp_transfer_list 查询最终状态。提交中的任务不能取消。".to_owned()],
            )
        }
        Err(error) => failure(error),
    }
}

/// Create a unique successor task under the original task identity; retry requests do not
/// accept new paths or a different conflict policy.
///
/// @author kongweiguang
async fn retry_transfer(
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    let args = match parse_args::<TransferIdArgs>(arguments) {
        Ok(args) => args,
        Err(error) => return failure(error),
    };
    if cancellation.is_cancelled() {
        return failure(AppError::cancelled("SFTP transfer retry was cancelled"));
    }
    let id = match TransferId::parse(&args.transfer_id) {
        Ok(id) => id,
        Err(_) => return failure(AppError::invalid("transfer id")),
    };
    let transfers = match services.require_transfers() {
        Ok(transfers) => transfers,
        Err(error) => return failure(error),
    };
    // Retry rebuilds the enqueued task from the original request, so it must reuse the same
    // target gating as enqueue before calling the queue; otherwise retry could bypass the
    // protocol check performed on first enqueue when SSH is disabled.
    match transfers.retry(&id).await {
        Ok(summary) => {
            let completed = matches!(
                summary.status,
                TransferStatus::Succeeded | TransferStatus::Unchanged
            );
            success_with_hints(
                format!("SFTP 重试请求已接受：{}。", summary.id),
                json!({
                    "transfer": transfer_projection(&summary),
                    "retry": {
                        "sourceTransferId": id.as_str(),
                        "transferId": summary.id.as_str(),
                        "accepted": true,
                        "completed": completed,
                        "resumeMode": if summary.resumable { "pendingValidation" } else { "fromStart" }
                    }
                }),
                vec![transfer_entity(&summary)],
                vec![
                    "使用 retry.transferId 调用 sftp_transfer_list 跟踪后继任务，直到观察到终态。"
                        .to_owned(),
                ],
            )
        }
        Err(error) => retry_failure(error),
    }
}

/// Map the legacy dedicated error family only when a retry rejection is due to an unknown
/// commit outcome; other unknown-outcome errors remain unchanged.
///
/// @author kongweiguang
fn retry_failure(error: AppError) -> CallToolResult {
    if error.public_code() != PublicErrorCode::OutcomeUnknown {
        return failure(error);
    }
    let message =
        "该传输任务暂不能继续；请按 transferId 查询最新状态，核对 retryable 和 successorId。";
    structured_error(
        message,
        "sftpTransferRetryUnavailable",
        false,
        json!({}),
        Vec::new(),
        vec![
            "调用 sftp_transfer_list({transferId}) 查询权威任务状态；提交结果未确认时先核对目标文件，不能直接重试。",
        ],
    )
}

/// Support canonical endpoints and the already-deployed flat upload/download requests under
/// the legacy tool contract.
///
/// @author kongweiguang
fn transfer_request(arguments: Map<String, Value>) -> AppResult<TransferRequest> {
    let has_canonical = arguments.contains_key("source") || arguments.contains_key("destination");
    let has_legacy = ["hostId", "localPath", "remotePath", "direction"]
        .iter()
        .any(|key| arguments.contains_key(*key));
    if has_canonical && has_legacy {
        return Err(AppError::invalid(
            "sftp_transfer_enqueue cannot mix canonical endpoints and legacy fields",
        ));
    }
    let (source, destination, kind_arg, policy_arg, idle_timeout_seconds) = if has_canonical {
        let args = parse_args::<CanonicalTransferArgs>(arguments)?;
        (
            transfer_endpoint(args.source, "source")?,
            transfer_endpoint(args.destination, "destination")?,
            args.kind,
            args.conflict_policy,
            args.idle_timeout_seconds,
        )
    } else {
        let args = parse_args::<LegacyTransferArgs>(arguments)?;
        let local = local_endpoint(&args.local_path, "localPath")?;
        let remote = remote_endpoint(&args.host_id, &args.remote_path)?;
        let (source, destination) = match args.direction {
            TransferDirectionArgs::Upload => (local, remote),
            TransferDirectionArgs::Download => (remote, local),
        };
        (
            source,
            destination,
            args.kind,
            args.conflict_policy,
            args.idle_timeout_seconds,
        )
    };
    validate_idle_timeout(idle_timeout_seconds)?;
    let kind = transfer_kind(kind_arg.unwrap_or(TransferKindArgs::File));
    let conflict_policy = conflict_policy(policy_arg.unwrap_or(ConflictPolicyArgs::Overwrite));
    validate_directory_transfer(&source, &destination, kind)?;
    Ok(TransferRequest {
        source,
        destination,
        kind,
        conflict_policy,
        idle_timeout_seconds,
    })
}

/// Convert an external endpoint into a credential-free domain target, and prevent the remote
/// root directory from being used as a copy endpoint.
///
/// @author kongweiguang
fn transfer_endpoint(args: TransferEndpointArgs, label: &str) -> AppResult<FileEndpoint> {
    match args {
        TransferEndpointArgs::Local { path } => local_endpoint(&path, label),
        TransferEndpointArgs::Remote { host_id, path } => remote_endpoint(&host_id, &path),
    }
}

/// Validate a local path string while preserving its native Windows/Unix separator semantics.
///
/// @author kongweiguang
fn local_endpoint(path: &str, label: &str) -> AppResult<FileEndpoint> {
    let path = path.trim();
    if path.is_empty() || path.chars().any(char::is_control) {
        tracing::debug!(label, "invalid local path in SFTP transfer request");
        return Err(AppError::invalid("local path is invalid"));
    }
    Ok(FileEndpoint::Local {
        path: PathBuf::from(path),
    })
}

/// Parse an opaque host id and a POSIX path into a restricted transfer endpoint, forbidding the
/// remote root directory as a copy target.
///
/// @author kongweiguang
fn remote_endpoint(host_id: &str, path: &str) -> AppResult<FileEndpoint> {
    let host_id = HostId::parse(host_id).map_err(|_| AppError::invalid("host id"))?;
    let normalized_path = path.replace('\\', "/");
    let path = RemotePath::parse(&normalized_path).map_err(|_| AppError::invalid("remote path"))?;
    if path.as_str() == "/" {
        return Err(AppError::invalid("remote root is not a file target"));
    }
    Ok(FileEndpoint::Remote { host_id, path })
}

/// Reject directory transfers whose source and destination are ancestors of each other, so a
/// recursive copy cannot fold one side into the other again.
///
/// @author kongweiguang
fn validate_directory_transfer(
    source: &FileEndpoint,
    destination: &FileEndpoint,
    kind: TransferKind,
) -> AppResult<()> {
    if kind != TransferKind::Directory {
        return Ok(());
    }
    match (source, destination) {
        (
            FileEndpoint::Remote {
                host_id: source_host,
                path: source_path,
            },
            FileEndpoint::Remote {
                host_id: target_host,
                path: target_path,
            },
        ) if source_host == target_host => {
            let source = source_path.as_str();
            let destination = target_path.as_str();
            if remote_path_contains(source, destination)
                || remote_path_contains(destination, source)
            {
                return Err(AppError::invalid(
                    "same-host directory transfer cannot nest source and destination",
                ));
            }
        }
        (FileEndpoint::Local { path: source }, FileEndpoint::Local { path: destination })
            if source.starts_with(destination) || destination.starts_with(source) =>
        {
            return Err(AppError::invalid(
                "local directory transfer cannot nest source and destination",
            ));
        }
        _ => {}
    }
    Ok(())
}

/// Compare remote directory ancestry using POSIX path separator boundaries; Windows drive
/// semantics are not interpreted.
///
/// @author kongweiguang
fn remote_path_contains(parent: &str, candidate: &str) -> bool {
    if parent == candidate {
        return true;
    }
    if parent == "." {
        return !candidate.starts_with('/') && !candidate.starts_with("../");
    }
    let parent = parent.trim_end_matches('/');
    if parent.is_empty() {
        return candidate.starts_with('/') && candidate != "/";
    }
    candidate
        .strip_prefix(parent)
        .is_some_and(|suffix| suffix.starts_with('/'))
}

/// Map the user's conflict policy to the domain queue; MCP does not pick rename targets or
/// implement skip itself.
///
/// @author kongweiguang
fn conflict_policy(policy: ConflictPolicyArgs) -> ConflictPolicy {
    match policy {
        ConflictPolicyArgs::Overwrite => ConflictPolicy::Overwrite,
        ConflictPolicyArgs::Skip => ConflictPolicy::Skip,
        ConflictPolicyArgs::Rename => ConflictPolicy::Rename,
    }
}

/// Map the external file/directory marker to the queue domain type.
///
/// @author kongweiguang
fn transfer_kind(kind: TransferKindArgs) -> TransferKind {
    match kind {
        TransferKindArgs::File => TransferKind::File,
        TransferKindArgs::Directory => TransferKind::Directory,
    }
}

/// Cap the overridable idle threshold at enqueue, preventing tool input from spawning
/// unbounded background tasks.
///
/// @author kongweiguang
fn validate_idle_timeout(seconds: Option<u16>) -> AppResult<()> {
    if seconds.is_some_and(|value| !(30..=3_600).contains(&value)) {
        return Err(AppError::invalid(
            "idleTimeoutSeconds must be between 30 and 3600",
        ));
    }
    Ok(())
}

/// Project a transfer summary for external queries, without leaking backend errors, staging
/// paths, or host configuration labels.
///
/// @author kongweiguang
fn transfer_projection(summary: &TransferSummary) -> Value {
    let request = &summary.request;
    let destination = summary
        .actual_destination
        .as_ref()
        .unwrap_or(&request.destination);
    let operation = transfer_operation(&request.source, destination);
    let failure_kind = summary.failure_kind.map(transfer_failure_kind_value);
    let mut projection = json!({
        "id": summary.id.as_str(),
        "status": transfer_status_value(summary.status),
        "operation": operation,
        "source": transfer_endpoint_value(&request.source),
        "destination": transfer_endpoint_value(destination),
        "kind": match request.kind { TransferKind::File => "file", TransferKind::Directory => "directory" },
        "conflictPolicy": conflict_policy_value(request.conflict_policy),
        "progress": {
            "bytesTransferred": summary.bytes_transferred,
            "totalBytes": summary.total_bytes,
            "speedBytesPerSecond": summary.speed_bytes_per_second
        },
        "idleTimeoutSeconds": summary.effective_idle_timeout_seconds,
        "cancelRequested": matches!(summary.status, TransferStatus::Cancelling | TransferStatus::Cancelled),
        "lastProgressAt": summary.last_progress_at,
        "recoveryAttempt": u8::from(summary.automatic_recovery_used),
        "retryable": summary.retryable,
        "resumable": summary.resumable,
        "successorId": summary.retry_successor.as_ref().map(TransferId::as_str),
        "failureKind": failure_kind,
        "failure": summary.failure_kind.map(|kind| json!({
            "kind": transfer_failure_kind_value(kind),
            "idleTimeoutSeconds": summary.effective_idle_timeout_seconds,
            "bytesTransferred": summary.bytes_transferred,
            "retryable": summary.retryable,
            "resumable": summary.resumable
        })),
        "transportMode": transfer_transport_mode(&request.source, destination),
        "phase": transfer_phase_value(summary.status),
        "error": summary.safe_error
    });
    if summary.cleanup_pending {
        projection["cleanupPending"] = json!(true);
    }
    if summary.status == TransferStatus::Unchanged {
        projection["commitSummary"] = json!({
            "outcome": "unchanged",
            "committedEntries": summary.commit_summary.committed_entries(),
            "committedBytes": summary.commit_summary.committed_bytes()
        });
    } else if summary.partial_commit {
        projection["commitSummary"] = json!({
            "outcome": "partial",
            "committedEntries": summary.commit_summary.committed_entries(),
            "committedBytes": summary.commit_summary.committed_bytes()
        });
    }
    projection
}

/// Produce the unified sftpTransfer entity so callers can merge queue state by task id.
///
/// @author kongweiguang
fn transfer_entity(summary: &TransferSummary) -> Value {
    json!({
        "type": "sftpTransfer",
        "id": summary.id.as_str(),
        "transfer": transfer_projection(summary)
    })
}

/// The queue also carries container archive transfers, so a readable target identity must be
/// preserved; an accepted container task must not be marked unsupported.
///
/// @author kongweiguang
fn transfer_endpoint_value(endpoint: &FileEndpoint) -> Value {
    match endpoint {
        FileEndpoint::Local { path } => json!({
            "type": "local",
            "path": path.to_string_lossy()
        }),
        FileEndpoint::Remote { host_id, path } => json!({
            "type": "remote",
            "hostId": host_id.as_str(),
            "path": path.as_str()
        }),
        FileEndpoint::Container {
            host_id,
            runtime,
            container_id,
            path,
        } => json!({
            "type": "container",
            "hostId": host_id.as_ref().map(HostId::as_str),
            "runtime": if *runtime == ContainerRuntime::Docker { "docker" } else { "podman" },
            "containerId": container_id,
            "path": path.as_str()
        }),
    }
}

/// Report the transfer direction precisely by source and destination endpoint type, avoiding
/// mislabeling a local-to-local copy as remoteCopy.
///
/// @author kongweiguang
fn transfer_operation(source: &FileEndpoint, destination: &FileEndpoint) -> &'static str {
    match (source, destination) {
        (FileEndpoint::Local { .. }, FileEndpoint::Local { .. }) => "localCopy",
        (
            FileEndpoint::Local { .. },
            FileEndpoint::Remote { .. } | FileEndpoint::Container { .. },
        ) => "upload",
        (
            FileEndpoint::Remote { .. } | FileEndpoint::Container { .. },
            FileEndpoint::Local { .. },
        ) => "download",
        _ => "remoteCopy",
    }
}

/// Report the underlying transport mode by real transfer path, so a local copy is not
/// mislabeled as SFTP.
///
/// @author kongweiguang
fn transfer_transport_mode(source: &FileEndpoint, destination: &FileEndpoint) -> &'static str {
    match (source, destination) {
        (FileEndpoint::Local { .. }, FileEndpoint::Local { .. }) => "localCopy",
        (FileEndpoint::Container { .. }, _) | (_, FileEndpoint::Container { .. }) => {
            "containerArchive"
        }
        (FileEndpoint::Remote { .. }, FileEndpoint::Remote { .. }) => "clientBridge",
        _ => "singleHostSftp",
    }
}

/// Map the domain task lifecycle to stable MCP status text, preserving the explicit meaning of
/// internal Skipped.
///
/// @author kongweiguang
fn transfer_status_value(status: TransferStatus) -> &'static str {
    match status {
        TransferStatus::Queued => "queued",
        TransferStatus::Connecting
        | TransferStatus::Transferring
        | TransferStatus::WaitingForRecovery
        | TransferStatus::Committing
        | TransferStatus::Cancelling => "running",
        TransferStatus::Succeeded => "succeeded",
        TransferStatus::Unchanged => "succeeded",
        TransferStatus::Skipped => "skipped",
        TransferStatus::Failed => "failed",
        TransferStatus::Cancelled => "canceled",
    }
}

/// Compress the internal commit, recovery, and cancel phases into stable short labels for
/// legacy protocol compatibility.
///
/// @author kongweiguang
fn transfer_phase_value(status: TransferStatus) -> &'static str {
    match status {
        TransferStatus::Queued => "queued",
        TransferStatus::Connecting => "connecting",
        TransferStatus::Transferring => "transferring",
        TransferStatus::WaitingForRecovery => "waiting",
        TransferStatus::Committing => "committing",
        TransferStatus::Cancelling => "cancelling",
        TransferStatus::Succeeded => "succeeded",
        TransferStatus::Unchanged => "succeeded",
        TransferStatus::Skipped => "skipped",
        TransferStatus::Failed => "failed",
        TransferStatus::Cancelled => "canceled",
    }
}

/// Keep failure-recovery categories stable; do not write volatile underlying error text into
/// MCP return values.
///
/// @author kongweiguang
fn transfer_failure_kind_value(
    kind: kerminal_core::model::files::TransferFailureKind,
) -> &'static str {
    use kerminal_core::model::files::TransferFailureKind;
    match kind {
        TransferFailureKind::IdleTimeout => "idleTimeout",
        TransferFailureKind::CommitUnknown => "commitUnknown",
        TransferFailureKind::Connection
        | TransferFailureKind::Permission
        | TransferFailureKind::Conflict
        | TransferFailureKind::InvalidSource
        | TransferFailureKind::Unsupported
        | TransferFailureKind::Internal => "other",
    }
}

/// Map the conflict policy to the lowercase legacy wire value.
///
/// @author kongweiguang
fn conflict_policy_value(policy: ConflictPolicy) -> &'static str {
    match policy {
        ConflictPolicy::Overwrite => "overwrite",
        ConflictPolicy::Skip => "skip",
        ConflictPolicy::Rename => "rename",
    }
}

/// Return actionable next-step hints based on failure category, retryability, and successor
/// relationships.
///
/// @author kongweiguang
fn transfer_list_hints(transfers: &[TransferSummary]) -> Vec<String> {
    if transfers.iter().any(|task| {
        task.failure_kind == Some(kerminal_core::model::files::TransferFailureKind::CommitUnknown)
    }) {
        return vec!["提交结果未确认：先检查目标文件，不要自动重试或再次上传。".to_owned()];
    }
    if transfers
        .iter()
        .any(|task| task.retryable && task.retry_successor.is_none())
    {
        return vec![
            "任务可安全重试时，使用 sftp_transfer_retry 并继续查询其返回的后继 id。".to_owned(),
        ];
    }
    if transfers.iter().any(|task| {
        matches!(
            task.status,
            TransferStatus::Queued
                | TransferStatus::Connecting
                | TransferStatus::Transferring
                | TransferStatus::WaitingForRecovery
                | TransferStatus::Committing
                | TransferStatus::Cancelling
        )
    }) {
        return vec![
            "传输仍在后台运行；稍后按 transferId 再次查询，按用户要求决定是否取消。".to_owned(),
        ];
    }
    if transfers
        .iter()
        .any(|task| task.status == TransferStatus::Skipped)
    {
        return vec!["冲突策略已跳过目标；该任务没有写入目标文件。".to_owned()];
    }
    Vec::new()
}

#[cfg(test)]
#[path = "../tests/support/files_tools_unit.rs"]
mod tests;
