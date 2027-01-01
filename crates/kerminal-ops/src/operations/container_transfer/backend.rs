//! The container is responsible for routing messages, determining targets, and classifying errors that occur during transmission.
//!
//! @author kongweiguang

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use kerminal_core::model::files::{
    ConflictPolicy, FileEndpoint, TransferFailureKind, TransferKind,
};
use kerminal_core::model::identity::TransferId;
use kerminal_core::{
    AppError, AppResult, PublicErrorCode,
    operations::{
        CommandExecutionLimits, CommandExecutionResult, CommandExecutionTarget, CommandInvocation,
        ContainerStageCleanupCapability, OperationsCommandExecutor, OperationsCommandStream,
    },
    transfers::{
        TransferBackend, TransferCleanupState, TransferExecutionContext, TransferExecutionError,
        TransferExecutionFailure, TransferExecutionResult, TransferPhase, TransferProgressUpdate,
        TransferResourceCleanup,
    },
};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::{download::download, model::*, upload::upload};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
const CONTROL_OUTPUT_LIMIT: usize = 64 * 1024;
pub(super) const STREAM_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

pub(crate) const CREATE_STAGE_SCRIPT: &str = "set -eu; parent=$1; stage_name=$2; owner=$3; stage=\"${parent%/}/$stage_name\"; [ -d \"$parent\" ] && [ ! -L \"$parent\" ] || exit 40; [ ! -e \"$stage\" ] && [ ! -L \"$stage\" ] || exit 41; mkdir -m 700 -- \"$stage\" || exit 42; marker=\"$stage/.kerminal-owner\"; (set -C; printf '%s\\n' \"$owner\" > \"$marker\") || exit 43; [ -f \"$marker\" ] && [ ! -L \"$marker\" ] && [ \"$(cat -- \"$marker\")\" = \"$owner\" ] || exit 44";
pub(crate) const CLEANUP_STAGE_SCRIPT: &str = "set -eu; parent=$1; stage_name=$2; owner=$3; stage=\"${parent%/}/$stage_name\"; marker=\"$stage/.kerminal-owner\"; if [ ! -e \"$stage\" ] && [ ! -L \"$stage\" ]; then exit 0; fi; [ -d \"$stage\" ] && [ ! -L \"$stage\" ] || exit 44; [ -f \"$marker\" ] && [ ! -L \"$marker\" ] || exit 45; [ \"$(cat -- \"$marker\")\" = \"$owner\" ] || exit 46; rm -rf -- \"$stage\" || exit 47; [ ! -e \"$stage\" ] && [ ! -L \"$stage\" ] || exit 48";

/// Container file transfers are performed through the unique operation command port. Secrets, SSH routes, and task queues are all managed by existing services.
pub struct ContainerTransferBackend {
    pub(super) commands: Arc<dyn OperationsCommandExecutor>,
}

impl ContainerTransferBackend {
    /// During assembly, TransferService is injected along with the SFTP backend. No dedicated queue is created for containers.
    pub fn new(commands: Arc<dyn OperationsCommandExecutor>) -> Self {
        Self { commands }
    }
}

#[async_trait]
impl TransferBackend for ContainerTransferBackend {
    /// Only single-stage transfers between this device and containers are supported; remote SSH/SFTP connections are still handled by the unified SFTP backend.
    fn supports(&self, request: &kerminal_core::model::files::TransferRequest) -> bool {
        matches!(
            (&request.source, &request.destination),
            (FileEndpoint::Local { .. }, FileEndpoint::Container { .. })
                | (FileEndpoint::Container { .. }, FileEndpoint::Local { .. })
        )
    }

    /// Fixed the retry behavior across queues; for non-seekable tar streams, no fake “trusted breakpoints” were created.
    ///
    /// @author kongweiguang
    async fn execute(
        &self,
        context: TransferExecutionContext,
    ) -> Result<TransferExecutionResult, TransferExecutionError> {
        if context.cancellation.is_cancelled() {
            return Err(TransferExecutionError::Cancelled {
                checkpoint: None,
                actual_destination: context.actual_destination,
            });
        }
        if context.resume_from.is_some() {
            return Err(failed(
                TransferFailureKind::Unsupported,
                false,
                context.actual_destination,
            ));
        }
        if !self.supports(&context.request) {
            return Err(failed(
                TransferFailureKind::Unsupported,
                false,
                context.actual_destination,
            ));
        }
        match (&context.request.source, &context.request.destination) {
            (FileEndpoint::Local { path }, FileEndpoint::Container { .. }) => {
                upload(self.commands.as_ref(), &context, path)
                    .await
                    .map_err(|error| *error)
            }
            (FileEndpoint::Container { .. }, FileEndpoint::Local { path }) => {
                download(self.commands.as_ref(), &context, path)
                    .await
                    .map_err(|error| *error)
            }
            _ => Err(failed(
                TransferFailureKind::Unsupported,
                false,
                context.actual_destination,
            )),
        }
    }
}

/// Failed to create the backend without breakpoints. The container’s tar pipeline cannot be verified for its ability to handle continuous updates.
fn failed(
    kind: TransferFailureKind,
    retryable: bool,
    destination: Option<FileEndpoint>,
) -> TransferExecutionError {
    TransferExecutionError::Failed(TransferExecutionFailure::new(
        kind,
        retryable,
        false,
        None,
        destination,
        TransferCleanupState::Released,
    ))
}

/// The `sh-c` command is used to execute fixed scripts within the container. Paths, identifiers, and policies always occupy separate slots in the argv array.
pub(super) fn container_invocation(
    endpoint: &FileEndpoint,
    script: &'static str,
    arguments: Vec<String>,
) -> AppResult<(CommandExecutionTarget, CommandInvocation)> {
    let target = container_endpoint(endpoint)?;
    let mut command_arguments = vec![
        "exec".to_owned(),
        "--interactive".to_owned(),
        target.container_id.to_owned(),
        "sh".to_owned(),
        "-c".to_owned(),
        script.to_owned(),
        "kerminal".to_owned(),
    ];
    command_arguments.extend(arguments);
    Ok((
        command_target(target.host_id),
        CommandInvocation::new(runtime_program(target.runtime), command_arguments),
    ))
}

/// Map the transfer ID to a fixed-length “owner marker” to prevent opaque IDs from being used in path or script syntax.
pub(crate) fn stage_owner_marker(transfer_id: &TransferId) -> String {
    let digest = Sha256::digest(transfer_id.as_str().as_bytes());
    let compact = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("kerminal-transfer-{compact}")
}

/// Use the same container endpoint to create a custom staging command. All dynamic values remain as independent argv parameters.
pub(crate) fn stage_cleanup_invocation(
    endpoint: &FileEndpoint,
    owner: &str,
    script: &'static str,
) -> AppResult<(CommandExecutionTarget, CommandInvocation)> {
    let (parent, stage_name) = remote_parent_name(endpoint)?;
    container_invocation(
        endpoint,
        script,
        vec![parent.as_str().to_owned(), stage_name, owner.to_owned()],
    )
}

/// Using a fixed small budget to read metadata or submit receipts; if the output is truncated, it is not considered a successful operation.
pub(super) async fn execute_control(
    commands: &dyn OperationsCommandExecutor,
    endpoint: &FileEndpoint,
    script: &'static str,
    arguments: Vec<String>,
    cancellation: CancellationToken,
) -> AppResult<CommandExecutionResult> {
    let (target, invocation) = container_invocation(endpoint, script, arguments)?;
    let result = commands
        .execute(
            target,
            invocation,
            CommandExecutionLimits {
                timeout: CONTROL_TIMEOUT,
                max_output_bytes: CONTROL_OUTPUT_LIMIT,
            },
            cancellation,
        )
        .await?;
    if result.truncated {
        return Err(AppError::infrastructure("容器传输控制命令输出超过安全上限"));
    }
    Ok(result)
}

/// Start a bounded bidirectional worker for the file stream. Long transfers rely on the queue’s idle deadline to cancel, rather than buffering the entire file.
pub(super) async fn open_stream(
    commands: &dyn OperationsCommandExecutor,
    endpoint: &FileEndpoint,
    script: &'static str,
    arguments: Vec<String>,
    cancellation: CancellationToken,
) -> AppResult<kerminal_core::operations::OperationsCommandStream> {
    let (target, invocation) = container_invocation(endpoint, script, arguments)?;
    commands
        .execute_stream(
            target,
            invocation,
            CommandExecutionLimits {
                timeout: STREAM_TIMEOUT,
                max_output_bytes: CONTROL_OUTPUT_LIMIT,
            },
            cancellation,
        )
        .await
}

/// Based on the clear exit code classification, container-side script failures can be asserted only when fixed pre-checking failures occur.
pub(super) fn ensure_success(result: &CommandExecutionResult) -> AppResult<()> {
    if result.truncated {
        return Err(AppError::infrastructure("容器传输控制输出不完整"));
    }
    match result.exit_code {
        Some(0) => Ok(()),
        Some(40) => Err(AppError::not_found("容器传输源或目标不存在")),
        Some(41) => Err(AppError::conflict("容器传输目标发生冲突")),
        Some(42) => Err(AppError::conflict("容器传输路径类型无效")),
        Some(127) => Err(AppError::unsupported(
            "容器需要 POSIX sh、tar 与 GNU fileutils",
        )),
        code => Err(AppError::remote_exit(code)),
    }
}

/// Reads the container path as a basic type. Does not follow any links; the file size is used as the accurate total transfer amount.
pub(super) async fn probe_container(
    commands: &dyn OperationsCommandExecutor,
    endpoint: &FileEndpoint,
    path: &str,
    cancellation: CancellationToken,
) -> AppResult<RemoteObject> {
    const SCRIPT: &str = "set -eu; p=$1; if [ -L \"$p\" ]; then printf 'link\\n'; elif [ -f \"$p\" ]; then printf 'file\\n'; stat -c '%s' -- \"$p\"; elif [ -d \"$p\" ]; then printf 'directory\\n'; elif [ -e \"$p\" ]; then printf 'other\\n'; else printf 'missing\\n'; fi";
    let result = execute_control(
        commands,
        endpoint,
        SCRIPT,
        vec![path.to_owned()],
        cancellation,
    )
    .await?;
    ensure_success(&result)?;
    let mut lines = result.stdout.split(|byte| *byte == b'\n');
    let kind = match lines.next().unwrap_or_default() {
        b"file" => RemoteObjectKind::File,
        b"directory" => RemoteObjectKind::Directory,
        b"link" => RemoteObjectKind::Symlink,
        b"missing" => RemoteObjectKind::Missing,
        _ => RemoteObjectKind::Other,
    };
    let size = if kind == RemoteObjectKind::File {
        Some(
            std::str::from_utf8(lines.next().unwrap_or_default())
                .ok()
                .and_then(|value| value.trim().parse().ok())
                .ok_or_else(|| AppError::infrastructure("容器文件长度回执无效"))?,
        )
    } else {
        None
    };
    Ok(RemoteObject { kind, size })
}

/// Target detection only compares ordinary files/directories. Links and special objects cannot be overwritten or used in escape paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RemoteObjectKind {
    Missing,
    File,
    Directory,
    Symlink,
    Other,
}

/// The basic metadata of container targets is not cached, including permissions and credentials. This information is used solely for making decisions regarding conflicts during transmission.
#[derive(Debug, Clone, Copy)]
pub(super) struct RemoteObject {
    pub kind: RemoteObjectKind,
    pub size: Option<u64>,
}

/// Choose one option to fix the conflict resolution strategy. “Skip” means not processing the stream at all. “Rename” means searching for an empty destination directory within the original directory.
pub(super) async fn select_remote_destination(
    commands: &dyn OperationsCommandExecutor,
    requested: &FileEndpoint,
    requested_kind: TransferKind,
    policy: ConflictPolicy,
    cancellation: CancellationToken,
    pinned: Option<&FileEndpoint>,
) -> AppResult<Option<FileEndpoint>> {
    let endpoint = pinned.unwrap_or(requested);
    let target = container_endpoint(endpoint)?;
    let existing = probe_container(
        commands,
        endpoint,
        target.path.as_str(),
        cancellation.clone(),
    )
    .await?;
    if pinned.is_some() {
        if existing.kind != RemoteObjectKind::Missing && policy != ConflictPolicy::Overwrite {
            return Err(AppError::conflict("固定的传输目标在重试前已出现冲突"));
        }
        validate_existing_kind(existing, requested_kind, policy)?;
        return Ok(Some(endpoint.clone()));
    }
    if existing.kind == RemoteObjectKind::Symlink || existing.kind == RemoteObjectKind::Other {
        return Err(AppError::conflict("容器目标不是可安全复制的普通对象"));
    }
    if existing.kind == RemoteObjectKind::Missing {
        return Ok(Some(endpoint.clone()));
    }
    match policy {
        ConflictPolicy::Skip => Ok(None),
        ConflictPolicy::Overwrite => {
            validate_existing_kind(existing, requested_kind, policy)?;
            Ok(Some(endpoint.clone()))
        }
        ConflictPolicy::Rename => {
            for index in 1..=10_000_u32 {
                let candidate_path = renamed_remote_candidate(target.path, index)?;
                let candidate = FileEndpoint::Container {
                    host_id: target.host_id.cloned(),
                    runtime: target.runtime,
                    container_id: target.container_id.to_owned(),
                    path: candidate_path,
                };
                let candidate_target = container_endpoint(&candidate)?;
                let candidate_probe = probe_container(
                    commands,
                    &candidate,
                    candidate_target.path.as_str(),
                    cancellation.clone(),
                )
                .await?;
                if candidate_probe.kind == RemoteObjectKind::Missing {
                    return Ok(Some(candidate));
                }
            }
            Err(AppError::conflict("无法为容器传输选择稳定的新名称"))
        }
    }
}

/// Standardize the parent directory for this local target, and ensure that the top-level directory configuration matches that of the remote server.
///
/// @author kongweiguang
pub(super) fn select_local_destination(
    requested: &Path,
    requested_kind: TransferKind,
    policy: ConflictPolicy,
    pinned: Option<&FileEndpoint>,
) -> AppResult<Option<PathBuf>> {
    let normalized = canonical_local_target(match pinned {
        Some(FileEndpoint::Local { path }) => path,
        Some(_) => return Err(AppError::invalid("重试目标端点类型发生变化")),
        None => requested,
    })?;
    let existing = fs::symlink_metadata(&normalized);
    let exists = match existing {
        Ok(metadata) => Some(if metadata.file_type().is_symlink() {
            RemoteObjectKind::Symlink
        } else if metadata.is_file() {
            RemoteObjectKind::File
        } else if metadata.is_dir() {
            RemoteObjectKind::Directory
        } else {
            RemoteObjectKind::Other
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(io_failure("检查本机传输目标失败", error)),
    };
    if pinned.is_some() {
        let object = exists.unwrap_or(RemoteObjectKind::Missing);
        if object != RemoteObjectKind::Missing && policy != ConflictPolicy::Overwrite {
            return Err(AppError::conflict("固定的本机传输目标在重试前已出现冲突"));
        }
        validate_existing_kind(
            RemoteObject {
                kind: object,
                size: None,
            },
            requested_kind,
            policy,
        )?;
        return Ok(Some(normalized));
    }
    let Some(kind) = exists else {
        return Ok(Some(normalized));
    };
    if kind == RemoteObjectKind::Symlink || kind == RemoteObjectKind::Other {
        return Err(AppError::conflict("本机目标不是可安全复制的普通对象"));
    }
    match policy {
        ConflictPolicy::Skip => Ok(None),
        ConflictPolicy::Overwrite => {
            validate_existing_kind(RemoteObject { kind, size: None }, requested_kind, policy)?;
            Ok(Some(normalized))
        }
        ConflictPolicy::Rename => {
            for index in 1..=10_000_u32 {
                let candidate = renamed_local_candidate(&normalized, index)?;
                match fs::symlink_metadata(&candidate) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        return Ok(Some(candidate));
                    }
                    Ok(_) => continue,
                    Err(error) => return Err(io_failure("检查本机重命名目标失败", error)),
                }
            }
            Err(AppError::conflict("无法为本机传输选择稳定的新名称"))
        }
    }
}

/// In the top-level settings, both “Skip/Overwrite” and “Directory Merge” functions prevent files and directories from replacing each other. These functions also do not take into account symbolic links.
fn validate_existing_kind(
    existing: RemoteObject,
    requested: TransferKind,
    policy: ConflictPolicy,
) -> AppResult<()> {
    if existing.kind == RemoteObjectKind::Missing {
        return Ok(());
    }
    if existing.kind == RemoteObjectKind::Other || existing.kind == RemoteObjectKind::Symlink {
        return Err(AppError::conflict("传输目标类型不受支持"));
    }
    if policy == ConflictPolicy::Rename {
        return Ok(());
    }
    let matches = matches!(
        (requested, existing.kind),
        (TransferKind::File, RemoteObjectKind::File)
            | (TransferKind::Directory, RemoteObjectKind::Directory)
    );
    if matches {
        Ok(())
    } else {
        Err(AppError::conflict("传输目标类型与源类型不匹配"))
    }
}

/// The reliable progress metric only includes the number of bytes of data that have actually been copied; the number of bytes of entries that have been submitted is calculated separately, based on the queue receipt status.
pub(super) fn report_progress(
    context: &TransferExecutionContext,
    bytes: u64,
    total_bytes: Option<u64>,
    destination: &FileEndpoint,
    phase: TransferPhase,
) {
    context.progress.report(TransferProgressUpdate {
        confirmed_bytes: bytes,
        total_bytes,
        phase,
        actual_destination: Some(destination.clone()),
        checkpoint: None,
        ..TransferProgressUpdate::default()
    });
}

/// Failed to establish a secure connection for projection; some connections that were partially established now cannot be automatically replayed as a whole.
pub(super) fn app_failure(
    error: AppError,
    destination: Option<FileEndpoint>,
    retryable: bool,
) -> TransferExecutionError {
    app_failure_with_cleanup(
        error,
        destination,
        retryable,
        TransferCleanupState::Released,
    )
}

/// Cancel is only marked as “Cancelled” after the resource release is confirmed. Otherwise, it
/// remains in the “Pending owner” failed state. Only the fixed security codes and descriptions are
/// recorded, which helps in diagnosing faults during the diagnostic phase without exposing details
/// about paths, commands, or source errors.
///
/// @author kongweiguang
pub(super) fn app_failure_with_cleanup(
    error: AppError,
    destination: Option<FileEndpoint>,
    retryable: bool,
    cleanup: TransferCleanupState,
) -> TransferExecutionError {
    tracing::warn!(
        error_code = error.public_code().as_str(),
        reason = error.public_message(),
        "容器传输失败"
    );
    if error.public_code() == PublicErrorCode::Cancelled && cleanup.is_released() {
        return TransferExecutionError::Cancelled {
            checkpoint: None,
            actual_destination: destination,
        };
    }
    let kind = match error.public_code() {
        PublicErrorCode::Invalid | PublicErrorCode::NotFound => TransferFailureKind::InvalidSource,
        PublicErrorCode::Conflict => TransferFailureKind::Conflict,
        PublicErrorCode::Unsupported | PublicErrorCode::CapabilityNotSupported => {
            TransferFailureKind::Unsupported
        }
        PublicErrorCode::AuthenticationFailed | PublicErrorCode::Infrastructure => {
            TransferFailureKind::Connection
        }
        PublicErrorCode::Timeout => TransferFailureKind::IdleTimeout,
        PublicErrorCode::OutcomeUnknown => TransferFailureKind::CommitUnknown,
        _ => TransferFailureKind::Internal,
    };
    let retryable = retryable
        && cleanup.is_released()
        && matches!(
            kind,
            TransferFailureKind::Connection | TransferFailureKind::IdleTimeout
        );
    TransferExecutionError::Failed(TransferExecutionFailure::new(
        kind,
        retryable,
        false,
        None,
        destination,
        cleanup,
    ))
}

/// The staging capability is kept separate, so that the TransferService can attempt to clean up again after normal command intake stops.
pub(super) struct ContainerStageCleanupOwner {
    capability: Arc<dyn ContainerStageCleanupCapability>,
}

impl ContainerStageCleanupOwner {
    /// Only those pre-signed and bound to an endpoint are saved. Paths and command parameters that can be modified by callers are not saved.
    pub(super) fn new(capability: Arc<dyn ContainerStageCleanupCapability>) -> Self {
        Self { capability }
    }
}

#[async_trait]
impl ContainerPostStreamCleanup for ContainerStageCleanupOwner {
    /// The stream worker must be confirmed to have been shut down before the remote staging environment associated with that worker can be deleted.
    async fn cleanup_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        self.capability.cleanup_until(deadline).await
    }
}

#[async_trait]
impl TransferResourceCleanup for ContainerStageCleanupOwner {
    /// It provides the TransferService with information about the resource owner, allowing it to attempt the operation again with a new absolute deadline.
    async fn cleanup_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        self.capability.cleanup_until(deadline).await
    }
}

/// First, try cleaning up the staging environment. If it fails, return to the queue owner who still has the same capabilities available for handling tasks.
pub(super) async fn cleanup_stage_capability(
    capability: Arc<dyn ContainerStageCleanupCapability>,
    deadline: tokio::time::Instant,
) -> (AppResult<()>, TransferCleanupState) {
    match capability.cleanup_until(deadline).await {
        Ok(()) => (Ok(()), TransferCleanupState::Released),
        Err(error) => (
            Err(error),
            TransferCleanupState::pending(Arc::new(ContainerStageCleanupOwner::new(capability))),
        ),
    }
}

/// When the transmission worker still holds the resources, let the queue retain the actual OperationsCommandStream owner, enabling retry operations for cleanup.
pub(super) struct ContainerStreamCleanupOwner {
    stream: Arc<Mutex<OperationsCommandStream>>,
    after_close: Option<Arc<dyn ContainerPostStreamCleanup>>,
}

impl ContainerStreamCleanupOwner {
    /// Clone the same stream Arc. This ensures that both failed results and subsequent cleanup attempts utilize the same real worker.
    pub(super) fn new(stream: Arc<Mutex<OperationsCommandStream>>) -> Self {
        Self {
            stream,
            after_close: None,
        }
    }

    /// Perform the necessary cleanup operations after shutting down the stream. This ensures that the cleanup processes do not interfere with any still-running commands.
    pub(super) fn with_after_close(
        stream: Arc<Mutex<OperationsCommandStream>>,
        after_close: Arc<dyn ContainerPostStreamCleanup>,
    ) -> Self {
        Self {
            stream,
            after_close: Some(after_close),
        }
    }
}

/// The resource owner performs a single, idempotent staging cleanup action after the original command is terminated.
#[async_trait]
pub(super) trait ContainerPostStreamCleanup: Send + Sync {
    /// Use the absolute deadline provided by the queue cleanup mechanism. If the timeout occurs, the same owner will try again.
    async fn cleanup_until(&self, deadline: tokio::time::Instant) -> AppResult<()>;
}

#[async_trait]
impl TransferResourceCleanup for ContainerStreamCleanupOwner {
    /// Retry with the absolute deadline specified by the queue; retain the stream and worker completion owner even after a timeout occurs.
    async fn cleanup_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        let mut stream = self.stream.lock().await;
        stream.close_until(deadline).await?;
        drop(stream);
        if let Some(after_close) = &self.after_close {
            after_close.cleanup_until(deadline).await?;
        }
        Ok(())
    }
}

/// Streaming operations errors should carry cleanup notifications to avoid mistaking the timeout of closing operations for a release of resources.
pub(super) struct ContainerStreamFailure {
    pub error: AppError,
    pub cleanup: TransferCleanupState,
    /// It indicates that the input has not been confirmed yet, and the target submission barrier has not been crossed yet. The queue will first attempt to clean up the “owner” information, and then allow for an explicit retry.
    pub retryable_after_cleanup: bool,
}

impl ContainerStreamFailure {
    /// Failures in obtaining stream resources are explicitly marked as “Released”. This prevents the creation of empty owners for workers that actually do not exist.
    pub(super) fn released(error: AppError) -> Self {
        Self {
            error,
            cleanup: TransferCleanupState::Released,
            retryable_after_cleanup: false,
        }
    }

    /// The feedback form before submitting the target is missing. It can be resubmitted after the issue is resolved by the owner.
    pub(super) fn retryable_after_cleanup(mut self) -> Self {
        self.retryable_after_cleanup = true;
        self
    }
}

/// First, release the stream, then perform cleanup operations on its private staging environment. If any step fails, the owner can be reallocated to the queue so that it can still be tried again.
pub(super) async fn close_failed_stream_with_cleanup(
    stream: Arc<Mutex<OperationsCommandStream>>,
    error: AppError,
    deadline: tokio::time::Instant,
    after_close: Option<Arc<dyn ContainerPostStreamCleanup>>,
) -> ContainerStreamFailure {
    let owner = match after_close {
        Some(after_close) => ContainerStreamCleanupOwner::with_after_close(stream, after_close),
        None => ContainerStreamCleanupOwner::new(stream),
    };
    match owner.cleanup_until(deadline).await {
        Ok(()) => ContainerStreamFailure::released(error),
        Err(cleanup_error) => ContainerStreamFailure {
            error: error.with_source(cleanup_error),
            cleanup: TransferCleanupState::pending(Arc::new(owner)),
            retryable_after_cleanup: false,
        },
    }
}

/// Keep the main operation category intact. Mark any failures in cleaning up streams, processes, or local workers as diagnostic sources for further analysis.
pub(super) fn with_cleanup_error(primary: AppError, cleanup: AppResult<()>) -> AppError {
    match cleanup {
        Ok(()) => primary,
        Err(cleanup_error) => {
            tracing::warn!(
                operation_error_code = primary.public_code().as_str(),
                cleanup_error_code = cleanup_error.public_code().as_str(),
                "容器传输收尾未完整确认"
            );
            primary.with_source(cleanup_error)
        }
    }
}

/// After obtaining permission to submit a queue, any command errors that result in no successful acknowledgment must be marked as “CommitUnknown”.
pub(super) fn unknown_commit(destination: Option<FileEndpoint>) -> TransferExecutionError {
    TransferExecutionError::Failed(TransferExecutionFailure::new(
        TransferFailureKind::CommitUnknown,
        false,
        false,
        None,
        destination,
        TransferCleanupState::Released,
    ))
}

/// It was checked that the remote source matches the requested type exactly. Symbolic links and other objects are properly closed before tar is executed.
pub(super) fn validate_remote_source(
    object: RemoteObject,
    requested: TransferKind,
) -> AppResult<Option<u64>> {
    match (requested, object.kind) {
        (TransferKind::File, RemoteObjectKind::File) => Ok(object.size),
        (TransferKind::Directory, RemoteObjectKind::Directory) => Ok(None),
        (_, RemoteObjectKind::Symlink) => Err(AppError::unsupported("容器传输暂不跟随符号链接")),
        _ => Err(AppError::conflict("容器传输源类型与请求不匹配")),
    }
}

/// Return the basename and parent of the final operation target, without parsing the container path according to the host platform.
pub(super) fn remote_parent_name(
    endpoint: &FileEndpoint,
) -> AppResult<(kerminal_core::model::files::RemotePath, String)> {
    let target = container_endpoint(endpoint)?;
    let path = target.path.as_str();
    let name = path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AppError::invalid("容器传输目标必须是普通路径"))?
        .to_owned();
    validate_archive_name(&name)?;
    let parent = target
        .path
        .parent()
        .ok_or_else(|| AppError::invalid("容器传输目标缺少父目录"))?;
    Ok((parent, name))
}

/// Returns the top-level specifications of the same path endpoint. Retrying to switch the local target to SSH or another container is not allowed.
pub(super) fn ensure_same_destination_kind(
    requested: &FileEndpoint,
    actual: &FileEndpoint,
) -> AppResult<()> {
    match (requested, actual) {
        (
            FileEndpoint::Container {
                host_id: left_host,
                runtime: left_runtime,
                container_id: left_id,
                ..
            },
            FileEndpoint::Container {
                host_id: right_host,
                runtime: right_runtime,
                container_id: right_id,
                ..
            },
        ) if left_host == right_host && left_runtime == right_runtime && left_id == right_id => {
            Ok(())
        }
        (FileEndpoint::Local { .. }, FileEndpoint::Local { .. }) => Ok(()),
        _ => Err(AppError::invalid("传输重试目标端点身份发生变化")),
    }
}

/// Map pre-checked errors related to the local target device to secure categories. At the same time, operating system-related errors are retained for internal diagnosis purposes.
fn io_failure(context: &'static str, error: io::Error) -> AppError {
    match error.kind() {
        io::ErrorKind::NotFound => AppError::not_found(context),
        io::ErrorKind::AlreadyExists => AppError::conflict(context),
        _ => AppError::infrastructure_with_source(context, error),
    }
}
