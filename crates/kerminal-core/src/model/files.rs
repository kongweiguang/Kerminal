// @author kongweiguang

use crate::model::identity::{HostId, TransferId};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub mod editor;
pub mod transfer_commit_protocol;
pub mod transfer_outcome;

use self::transfer_commit_protocol::{TransferCommitProtocol, TransferCommitTransitionError};
pub use self::transfer_outcome::TransferCommitSummary;

/// The container runtime identifier reuses the product enum already validated by the infrastructure layer, avoiding accepting arbitrary command text in file targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContainerRuntime {
    Docker,
    Podman,
}

/// Normalized POSIX remote path; does not store usernames, authentication material, or SSH connection options.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RemotePath(String);

/// File path rejection reason, keeping the domain layer independent of application-layer errors or protocol SDKs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilePathError {
    Empty,
    ControlCharacter,
    InvalidName,
}

impl RemotePath {
    /// Unifies separators and removes meaningless slashes and current-directory segments; preserves relative paths and parent-directory semantics for SFTP server compatibility.
    pub fn parse(value: &str) -> Result<Self, FilePathError> {
        if value.is_empty() {
            return Err(FilePathError::Empty);
        }
        if value.chars().any(char::is_control) {
            return Err(FilePathError::ControlCharacter);
        }

        let absolute = value.starts_with('/');
        let mut segments = Vec::new();
        for segment in value.split('/') {
            match segment {
                "" | "." => {}
                _ => segments.push(segment),
            }
        }

        let joined = segments.join("/");
        let normalized = if absolute {
            if joined.is_empty() {
                "/".to_owned()
            } else {
                format!("/{joined}")
            }
        } else if joined.is_empty() {
            ".".to_owned()
        } else {
            joined
        };
        Ok(Self(normalized))
    }

    /// Anchors a container user path to the container root and collapses internal parent segments; generic SFTP paths still keep their original relative semantics.
    ///
    /// @author kongweiguang
    pub fn parse_container(value: &str) -> Result<Self, FilePathError> {
        if value.is_empty() {
            return Err(FilePathError::Empty);
        }
        if value.chars().any(char::is_control) {
            return Err(FilePathError::ControlCharacter);
        }

        let normalized_input = value.replace('\\', "/");
        let mut segments = Vec::new();
        for segment in normalized_input.split('/') {
            match segment {
                "" | "." => {}
                ".." => {
                    if segments.pop().is_none() {
                        return Err(FilePathError::InvalidName);
                    }
                }
                value => segments.push(value),
            }
        }

        let normalized = if segments.is_empty() {
            "/".to_owned()
        } else {
            format!("/{}", segments.join("/"))
        };
        Self::parse(&normalized)
    }

    /// Returns the canonical path text, for the protocol adapter to encode at the call boundary.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Computes the parent directory by POSIX slash; the parent of a single relative segment is the current directory, not borrowing the host system's path rules.
    pub fn parent(&self) -> Option<Self> {
        if self.0 == "/" || self.0 == "." {
            return None;
        }
        let path = self.0.trim_end_matches('/');
        let Some(separator) = path.rfind('/') else {
            return Self::parse(".").ok();
        };
        if separator == 0 {
            return Self::parse("/").ok();
        }
        Self::parse(&path[..separator]).ok()
    }

    /// The cross-platform name entry point keeps rejecting both separators; raw SFTP directory entries use the explicit POSIX entry point.
    pub fn join_name(&self, name: &str) -> Result<Self, FilePathError> {
        if name.contains('\\') {
            return Err(FilePathError::InvalidName);
        }
        self.join_posix_name(name)
    }

    /// POSIX treats only the slash as a separator and preserves a legal backslash; the result cannot be used directly as a local file name.
    ///
    /// @author kongweiguang
    pub fn join_posix_name(&self, name: &str) -> Result<Self, FilePathError> {
        if name.is_empty() {
            return Err(FilePathError::Empty);
        }
        if name == "." || name == ".." || name.contains('/') {
            return Err(FilePathError::InvalidName);
        }
        if name.chars().any(char::is_control) {
            return Err(FilePathError::ControlCharacter);
        }
        let base = self.as_str().trim_end_matches('/');
        let combined = if base.is_empty() {
            format!("/{name}")
        } else if base == "." {
            name.to_owned()
        } else {
            format!("{base}/{name}")
        };
        Self::parse(&combined)
    }
}

impl std::fmt::Display for RemotePath {
    /// Displays the normalized path, avoiding each UI and log caller re-cleaning the string.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// File operation targets uniformly express local, SSH/SFTP, and container filesystems; connection credentials are resolved only by the connection domain.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum FileEndpoint {
    Local {
        path: PathBuf,
    },
    Remote {
        host_id: HostId,
        path: RemotePath,
    },
    Container {
        /// None means the local container CLI; Some means the container runtime on a saved host.
        host_id: Option<HostId>,
        runtime: ContainerRuntime,
        container_id: String,
        path: RemotePath,
    },
}

impl FileEndpoint {
    /// Builds a connection reference for a remote target; accepts only a saved host ID, keeping secrets out of file use cases.
    pub fn remote(host_id: HostId, path: &str) -> Result<Self, FilePathError> {
        Ok(Self::Remote {
            host_id,
            path: RemotePath::parse(path)?,
        })
    }

    /// Validates a single name against the target filesystem, avoiding interpreting a remote backslash or Windows data stream as a local path.
    /// Containers still follow the strict name contract, not changing the normalization rules for their user-input paths.
    ///
    /// @author kongweiguang
    pub fn join_name(&self, name: &str) -> Result<Self, FilePathError> {
        match self {
            Self::Local { path } => {
                if name.is_empty() {
                    return Err(FilePathError::Empty);
                }
                if name.chars().any(char::is_control) {
                    return Err(FilePathError::ControlCharacter);
                }
                let mut components = std::path::Path::new(name).components();
                if !matches!(components.next(), Some(std::path::Component::Normal(_)))
                    || components.next().is_some()
                    || name.contains('/')
                    || (cfg!(windows) && !windows_file_name_is_safe(name))
                {
                    return Err(FilePathError::InvalidName);
                }
                Ok(Self::Local {
                    path: path.join(name),
                })
            }
            Self::Remote { host_id, path } => Ok(Self::Remote {
                host_id: host_id.clone(),
                path: path.join_posix_name(name)?,
            }),
            Self::Container {
                host_id,
                runtime,
                container_id,
                path,
            } => Ok(Self::Container {
                host_id: host_id.clone(),
                runtime: *runtime,
                container_id: container_id.clone(),
                path: path.join_name(name)?,
            }),
        }
    }

    /// Returns the remote path text; local endpoints are handled separately by PathBuf.
    pub fn remote_path(&self) -> Option<&RemotePath> {
        match self {
            Self::Remote { path, .. } | Self::Container { path, .. } => Some(path),
            Self::Local { .. } => None,
        }
    }

    /// Returns the host identity needed for connection concurrency grouping, so cross-target copies can request connection quotas in stable order.
    pub fn host_id(&self) -> Option<&HostId> {
        match self {
            Self::Remote { host_id, .. } => Some(host_id),
            Self::Container { host_id, .. } => host_id.as_ref(),
            Self::Local { .. } => None,
        }
    }

    /// Determines whether two endpoints point to the same logical object, used to reject self-overwrite and no-op copies.
    pub fn same_object(&self, other: &Self) -> bool {
        self == other
    }

    /// Rename must stay on the same physical filesystem; a container and an SSH host cannot be interchanged even if they share a connection.
    pub fn same_filesystem(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Local { .. }, Self::Local { .. }) => true,
            (Self::Remote { host_id: left, .. }, Self::Remote { host_id: right, .. }) => {
                left == right
            }
            (
                Self::Container {
                    host_id: left_host,
                    runtime: left_runtime,
                    container_id: left_id,
                    ..
                },
                Self::Container {
                    host_id: right_host,
                    runtime: right_runtime,
                    container_id: right_id,
                    ..
                },
            ) => left_host == right_host && left_runtime == right_runtime && left_id == right_id,
            _ => false,
        }
    }
}

/// Windows normalizes trailing dots and spaces and interprets device names and data streams, so these aliases must be rejected before join.
///
/// @author kongweiguang
fn windows_file_name_is_safe(name: &str) -> bool {
    if name.ends_with([' ', '.'])
        || name
            .chars()
            .any(|ch| matches!(ch, '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*'))
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
    ) && !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

/// Directory entry type preserves symbolic link identity; recursive deletion and transfer must not silently follow links.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileEntryKind {
    File,
    Directory,
    Symlink,
    Other,
}

/// A directory row is a read-only projection shareable by UI/MCP, not exposing the underlying SSH/SFTP metadata type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub endpoint: FileEndpoint,
    pub name: String,
    pub kind: FileEntryKind,
    pub size: Option<u64>,
    pub modified: Option<String>,
    pub permissions: Option<u32>,
    /// Hidden attribute reported by the source; domain objects do not participate in serde serialization, and protocol projections are maintained explicitly by each adapter.
    pub is_hidden: bool,
    /// Protocol raw text or a stable list row generated only from received attributes; unavailable values must be left empty explicitly.
    pub raw: Option<String>,
}

/// The file list carries the current canonical path, preventing the UI from writing an old directory's result into a new selection when a request completes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryListing {
    pub directory: FileEndpoint,
    pub entries: Vec<FileEntry>,
}

/// Identifies the version read at edit time using metadata and an optional content digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRevision {
    pub size: u64,
    pub modified: Option<String>,
    pub permissions: Option<u32>,
    pub content_digest: Option<String>,
}

/// Preview returns only bounded content; total_size and truncated keep the UI from mistaking a truncated result for a complete file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePreview {
    pub endpoint: FileEndpoint,
    pub bytes: Vec<u8>,
    pub total_size: Option<u64>,
    pub truncated: bool,
    pub binary: bool,
    pub revision: Option<FileRevision>,
}

/// The text editor read result preserves the original line ending and revision, enabling conflict checks and stable round-trip on save.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextDocument {
    pub endpoint: FileEndpoint,
    pub content: String,
    pub line_ending: LineEnding,
    pub revision: FileRevision,
    pub readonly: bool,
    pub truncated: bool,
}

/// Supports only line ending types the editor explicitly handles; mixed line endings stay unchanged before saving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineEnding {
    Lf,
    Crlf,
    Mixed,
}

/// The write policy separates concurrency checks, creation, and explicit user overwrite, avoiding bypassing conflict confirmation with a forged revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteTextStrategy {
    /// Performs an optimistic concurrency check against the revision from when the editor opened.
    CompareRevision(FileRevision),
    /// Creates only when the path does not exist; an existing path must stay unchanged.
    CreateNew,
    /// The user has explicitly confirmed overwriting the current content; does not claim to perform a revision CAS.
    ExplicitOverwrite,
}

/// The edit-write command carries an explicit policy; the adapter cannot guess on its own whether discarding concurrent modifications is allowed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteTextRequest {
    pub endpoint: FileEndpoint,
    pub content: String,
    pub strategy: WriteTextStrategy,
}

/// Returns the new revision after a successful save; the editor advances its baseline accordingly and keeps the dirty state closed-loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteTextResult {
    pub bytes_written: u64,
    pub revision: FileRevision,
}

/// The directory delete policy explicitly refuses to follow symbolic links, preventing recursive deletion from escaping the user-selected directory tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteTargetKind {
    File,
    Directory,
}

/// The file conflict policy expresses copy only and never deletes the source file due to an upload/download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictPolicy {
    Overwrite,
    Skip,
    Rename,
}

/// Upload, download, same-host copy, and cross-host copy share the same task contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferKind {
    File,
    Directory,
}

/// A queue request carries only host references and paths, accepting no password, private key body, or passphrase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferRequest {
    pub source: FileEndpoint,
    pub destination: FileEndpoint,
    pub kind: TransferKind,
    pub conflict_policy: ConflictPolicy,
    /// Overrides the global continuous no-progress threshold; retries reuse the value selected at enqueue time.
    pub idle_timeout_seconds: Option<u16>,
}

/// Task state is an explicit lifecycle; the UI can distinguish waiting, restoring, committing, cancelling, and final results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferStatus {
    Queued,
    Connecting,
    Transferring,
    WaitingForRecovery,
    Committing,
    Cancelling,
    Succeeded,
    /// An explicit Skip conflict policy forms an independent terminal state, counted as neither a successful transfer nor a failure.
    Skipped,
    /// Ends when a full directory traversal confirms the target needs no changes, not counted in any target commit receipt.
    Unchanged,
    Failed,
    Cancelled,
}

/// The backend run phase only participates in in-process transfer display, not entering persistence or external protocols.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferPhase {
    Preparing,
    Transferring,
    Verifying,
    Committing,
}

/// Failure categories let the UI and MCP decide the recovery action; raw network errors are written only to redacted logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferFailureKind {
    IdleTimeout,
    Connection,
    Permission,
    Conflict,
    InvalidSource,
    Unsupported,
    CommitUnknown,
    Internal,
}

/// A single transfer task aggregate maintains state transitions and trusted checkpoints, not using the queue DTO as a domain object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferTask {
    id: TransferId,
    request: TransferRequest,
    status: TransferStatus,
    bytes_transferred: u64,
    total_bytes: Option<u64>,
    retryable: bool,
    resumable: bool,
    /// Only a resume re-enqueue holds a trusted checkpoint; a first enqueue cannot obtain resume eligibility from zero progress.
    queued_from_checkpoint: bool,
    failure_kind: Option<TransferFailureKind>,
    safe_error: Option<String>,
    actual_destination: Option<FileEndpoint>,
    automatic_recovery_used: bool,
    retry_successor: Option<TransferId>,
    commit_protocol: TransferCommitProtocol,
}

/// The queue returns only this immutable view to UI/MCP, preventing callers from directly modifying the aggregate lifecycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferSummary {
    pub id: TransferId,
    pub request: TransferRequest,
    pub status: TransferStatus,
    /// Current run phase; terminal and waiting-for-resume states must be empty, and confirmed bytes are still represented by bytes_transferred.
    pub phase: Option<TransferPhase>,
    pub bytes_transferred: u64,
    pub total_bytes: Option<u64>,
    /// Throughput computed from the newly confirmed bytes this round and the sampling interval; the resume prefix is not counted.
    pub speed_bytes_per_second: u64,
    /// Unix epoch millisecond timestamp of the most recent confirmed-byte increase.
    pub last_progress_at: Option<u64>,
    /// The no-progress protection seconds fixed by the application queue when creating the task; empty when the bare domain aggregate has no run policy.
    pub effective_idle_timeout_seconds: Option<u64>,
    pub retryable: bool,
    pub resumable: bool,
    pub failure_kind: Option<TransferFailureKind>,
    pub safe_error: Option<String>,
    pub actual_destination: Option<FileEndpoint>,
    pub automatic_recovery_used: bool,
    pub retry_successor: Option<TransferId>,
    pub commit_summary: TransferCommitSummary,
    pub partial_commit: bool,
    /// The data result is finalized, but the queue still retains a resource-cleanup owner requiring explicit retry.
    pub cleanup_pending: bool,
}

/// Queue state errors let callers present illegal transitions and external operation failures separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferTransitionError {
    InvalidTransition,
    SameSourceAndDestination,
    ProgressRegressed,
    ProgressExceededTotal,
    RetryNotAllowed,
    RecoveryNotAllowed,
}

impl TransferTask {
    /// Rejects a copy where source and target are the same at enqueue, avoiding relying on the transfer backend to interpret overwriting itself.
    pub fn queued(
        id: TransferId,
        request: TransferRequest,
    ) -> Result<Self, TransferTransitionError> {
        if request.source.same_object(&request.destination) {
            return Err(TransferTransitionError::SameSourceAndDestination);
        }
        Ok(Self {
            id,
            request,
            status: TransferStatus::Queued,
            bytes_transferred: 0,
            total_bytes: None,
            retryable: false,
            resumable: false,
            queued_from_checkpoint: false,
            failure_kind: None,
            safe_error: None,
            actual_destination: None,
            automatic_recovery_used: false,
            retry_successor: None,
            commit_protocol: TransferCommitProtocol::default(),
        })
    }

    /// Connecting can only be entered from the queue or one safe resume wait; after connecting, the worker confirms the cancellation result.
    ///
    /// @author kongweiguang
    pub fn begin_connecting(&mut self) -> Result<(), TransferTransitionError> {
        match self.status {
            TransferStatus::Queued | TransferStatus::WaitingForRecovery => {
                self.status = TransferStatus::Connecting;
                self.queued_from_checkpoint = false;
                self.failure_kind = None;
                self.safe_error = None;
                Ok(())
            }
            _ => Err(TransferTransitionError::InvalidTransition),
        }
    }

    /// Reads the immutable identity in the queue worker without exposing aggregate field write entries.
    pub fn id(&self) -> &TransferId {
        &self.id
    }

    /// Reuses the validated request when executing a follow-up task, preventing the UI from forging retry parameters.
    pub fn request(&self) -> &TransferRequest {
        &self.request
    }

    /// Queue scheduling reads the state to decide whether it can start or release a concurrency slot.
    pub const fn status(&self) -> TransferStatus {
        self.status
    }

    /// Queries the confirmed byte count for progress projection and checkpoint diagnostics.
    pub const fn bytes_transferred(&self) -> u64 {
        self.bytes_transferred
    }

    /// Queries the file size upper bound; directory transfers allow an unknown total.
    pub const fn total_bytes(&self) -> Option<u64> {
        self.total_bytes
    }

    /// This decision is read only when the user triggers a retry; an unknown commit result is forbidden by domain rules.
    pub const fn retryable(&self) -> bool {
        self.retryable
    }

    /// The resume UI may only show a trusted server-side checkpoint, not guessing from the partial file length.
    pub const fn resumable(&self) -> bool {
        self.resumable
    }

    /// Reads the auto-resume flag to ensure the idle timeout reconnects at most once.
    pub const fn automatic_recovery_used(&self) -> bool {
        self.automatic_recovery_used
    }

    /// A follow-up task inherits a stable target; the rename policy does not pick another name on retry.
    pub fn actual_destination(&self) -> Option<&FileEndpoint> {
        self.actual_destination.as_ref()
    }

    /// Reads the retry subtask to provide an idempotent response to the same old task.
    pub fn retry_successor(&self) -> Option<&TransferId> {
        self.retry_successor.as_ref()
    }

    /// The queue checks the error recovery policy by target capability; the error text is always exposed through a read-only summary.
    pub fn failure_kind(&self) -> Option<TransferFailureKind> {
        self.failure_kind
    }

    /// Checkpoint resume can initialize a follow-up task from a confirmed offset; an unverified partial size must not call this method.
    pub fn restore_confirmed_progress(
        &mut self,
        bytes: u64,
        total: Option<u64>,
    ) -> Result<(), TransferTransitionError> {
        if self.status != TransferStatus::Queued || total.is_some_and(|limit| bytes > limit) {
            return Err(TransferTransitionError::InvalidTransition);
        }
        self.bytes_transferred = bytes;
        self.total_bytes = total;
        Ok(())
    }

    /// The original task can only re-enqueue from a trusted checkpoint; keeps the checkpoint identity from the queued phase to support cancelling again.
    ///
    /// @author kongweiguang
    pub fn resume_from_checkpoint(
        &mut self,
        bytes: u64,
        total: Option<u64>,
    ) -> Result<(), TransferTransitionError> {
        if !matches!(
            self.status,
            TransferStatus::Cancelled | TransferStatus::Failed
        ) || !self.resumable
            || self.retry_successor.is_some()
            || self.commit_protocol.item_in_progress()
            || self.commit_protocol.is_outcome_unknown()
            || self.commit_protocol.is_finalized()
            || !self.commit_protocol.summary().is_empty()
            || total.is_some_and(|limit| bytes > limit)
        {
            return Err(TransferTransitionError::RecoveryNotAllowed);
        }
        self.status = TransferStatus::Queued;
        self.bytes_transferred = bytes;
        self.total_bytes = total;
        self.retryable = false;
        self.resumable = false;
        self.queued_from_checkpoint = true;
        self.failure_kind = None;
        self.safe_error = None;
        self.automatic_recovery_used = false;
        self.commit_protocol = TransferCommitProtocol::default();
        Ok(())
    }

    /// The transfer phase resets the current speed statistics, but accumulated bytes must not roll back before the confirmed checkpoint.
    pub fn begin_transferring(
        &mut self,
        total_bytes: Option<u64>,
    ) -> Result<(), TransferTransitionError> {
        if self.status != TransferStatus::Connecting {
            return Err(TransferTransitionError::InvalidTransition);
        }
        self.status = TransferStatus::Transferring;
        self.total_bytes = total_bytes;
        Ok(())
    }

    /// Once the backend selects the actual target it is fixed; reconnect or manual retry cannot pick another rename name.
    pub fn select_actual_destination(
        &mut self,
        destination: FileEndpoint,
    ) -> Result<(), TransferTransitionError> {
        if !matches!(
            self.status,
            TransferStatus::Queued | TransferStatus::Connecting | TransferStatus::Transferring
        ) {
            return Err(TransferTransitionError::InvalidTransition);
        }
        if self
            .actual_destination
            .as_ref()
            .is_some_and(|existing| existing != &destination)
        {
            return Err(TransferTransitionError::InvalidTransition);
        }
        self.actual_destination = Some(destination);
        Ok(())
    }

    /// Accepts only monotonically increasing confirmed bytes; an unconfirmed buffer cannot become a checkpoint.
    pub fn record_progress(
        &mut self,
        bytes: u64,
        total: Option<u64>,
    ) -> Result<(), TransferTransitionError> {
        if self.status != TransferStatus::Transferring {
            return Err(TransferTransitionError::InvalidTransition);
        }
        if bytes < self.bytes_transferred {
            return Err(TransferTransitionError::ProgressRegressed);
        }
        let effective_total = total.or(self.total_bytes);
        if effective_total.is_some_and(|limit| bytes > limit) {
            return Err(TransferTransitionError::ProgressExceededTotal);
        }
        self.bytes_transferred = bytes;
        self.total_bytes = effective_total;
        Ok(())
    }

    /// Requests commit permission before each atomic target-item replacement; the same task state continues between items.
    pub fn begin_commit(
        &mut self,
        actual_destination: FileEndpoint,
    ) -> Result<(), TransferTransitionError> {
        match self.status {
            TransferStatus::Transferring => {
                self.commit_protocol
                    .begin_item()
                    .map_err(map_commit_protocol_error)?;
                self.status = TransferStatus::Committing;
                self.actual_destination = Some(actual_destination);
                Ok(())
            }
            TransferStatus::Committing
                if self.commit_protocol.between_items()
                    && self.actual_destination.as_ref() == Some(&actual_destination) =>
            {
                self.commit_protocol
                    .begin_item()
                    .map_err(map_commit_protocol_error)
            }
            _ => Err(TransferTransitionError::InvalidTransition),
        }
    }

    /// Accumulates target changes after the current item receives an explicit receipt, avoiding misreporting staging progress as committed.
    pub fn record_committed_entry(
        &mut self,
        committed_bytes: u64,
    ) -> Result<TransferCommitSummary, TransferTransitionError> {
        if self.status != TransferStatus::Committing {
            return Err(TransferTransitionError::InvalidTransition);
        }
        let summary = self
            .commit_protocol
            .record_confirmed_receipt(committed_bytes)
            .map_err(map_commit_protocol_error)?;
        if self.commit_protocol.cancellation_requested() {
            self.status = TransferStatus::Cancelling;
        }
        Ok(summary)
    }

    /// Releases the commit permission when a target item receives an explicit no-side-effect receipt, without increasing the committed item count or bytes.
    pub fn confirm_commit_item_unchanged(
        &mut self,
    ) -> Result<TransferCommitSummary, TransferTransitionError> {
        if self.status != TransferStatus::Committing {
            return Err(TransferTransitionError::InvalidTransition);
        }
        let summary = self
            .commit_protocol
            .confirm_item_unchanged()
            .map_err(map_commit_protocol_error)?;
        if self.commit_protocol.cancellation_requested() {
            self.status = TransferStatus::Cancelling;
        } else if summary.is_empty() {
            self.status = TransferStatus::Transferring;
        }
        Ok(summary)
    }

    /// After all target items receive receipts, enters the protected zone waiting only for the final result, starting no extra target commits.
    pub fn finish_commit(&mut self) -> Result<TransferCommitSummary, TransferTransitionError> {
        if !matches!(
            self.status,
            TransferStatus::Committing | TransferStatus::Cancelling
        ) {
            return Err(TransferTransitionError::InvalidTransition);
        }
        self.commit_protocol
            .finish_receipts()
            .map_err(map_commit_protocol_error)
    }

    /// Queries whether the current target item still has no receipt; the queue uses this to distinguish Unknown from a known partial result.
    pub const fn commit_item_in_progress(&self) -> bool {
        self.commit_protocol.item_in_progress()
    }

    /// Queries the cancellable window after a receipt for the previous target item.
    pub const fn commit_between_items(&self) -> bool {
        self.commit_protocol.between_items()
    }

    /// Queries whether the backend needs to stop subsequent target modifications after the current item receives a receipt.
    pub const fn commit_cancel_requested(&self) -> bool {
        self.commit_protocol.cancellation_requested()
    }

    /// Revokes a commit permission not yet delivered to the backend; called only when a reliable control channel proves the send failed.
    pub fn abort_unacknowledged_commit_item(&mut self) -> Result<(), TransferTransitionError> {
        let summary = self
            .commit_protocol
            .abort_unacknowledged_item()
            .map_err(map_commit_protocol_error)?;
        if self.commit_protocol.cancellation_requested() {
            self.status = TransferStatus::Cancelling;
        } else if summary.is_empty() {
            self.status = TransferStatus::Transferring;
        }
        Ok(())
    }

    /// Compatible with the old single-item domain entry and explicitly converges it into begin, receipt, and the final barrier.
    pub fn confirm_commit(
        &mut self,
        actual_destination: FileEndpoint,
    ) -> Result<(), TransferTransitionError> {
        self.begin_commit(actual_destination)?;
        self.record_committed_entry(0)?;
        self.finish_commit()?;
        Ok(())
    }

    /// Can only mark success after the explicit receipts of all target items cross the final barrier.
    pub fn complete(&mut self) -> Result<(), TransferTransitionError> {
        if !matches!(
            self.status,
            TransferStatus::Committing | TransferStatus::Cancelling
        ) || !self.commit_protocol.is_finalized()
        {
            return Err(TransferTransitionError::InvalidTransition);
        }
        self.status = TransferStatus::Succeeded;
        self.retryable = false;
        self.resumable = false;
        Ok(())
    }

    /// Ends after a full check confirms no target changes; rejects cancelling, already-receipted, or in-progress commits.
    pub fn finish_no_changes(&mut self) -> Result<TransferCommitSummary, TransferTransitionError> {
        if self.status != TransferStatus::Transferring
            || self.request.kind != TransferKind::Directory
            || !self.commit_protocol.summary().is_empty()
            || self.commit_protocol.cancellation_requested()
        {
            return Err(TransferTransitionError::InvalidTransition);
        }
        let summary = self
            .commit_protocol
            .finish_no_changes()
            .map_err(map_commit_protocol_error)?;
        self.status = TransferStatus::Unchanged;
        self.retryable = false;
        self.resumable = false;
        Ok(summary)
    }

    /// Ends the task only when the conflict policy skips the target before writing begins, preventing a partial copy from being disguised as a skip.
    pub fn skip(&mut self) -> Result<(), TransferTransitionError> {
        if self.status != TransferStatus::Transferring || self.bytes_transferred != 0 {
            return Err(TransferTransitionError::InvalidTransition);
        }
        self.status = TransferStatus::Skipped;
        self.retryable = false;
        self.resumable = false;
        Ok(())
    }

    /// Queued resume retains trusted-checkpoint eligibility; committing only registers cancellation intent, avoiding interrupting an atomic replacement.
    ///
    /// @author kongweiguang
    pub fn request_cancel(&mut self) -> bool {
        match self.status {
            TransferStatus::Queued => {
                self.status = TransferStatus::Cancelled;
                self.retryable = self.queued_from_checkpoint;
                self.resumable = self.queued_from_checkpoint;
                self.queued_from_checkpoint = false;
                true
            }
            TransferStatus::Connecting
            | TransferStatus::Transferring
            | TransferStatus::WaitingForRecovery => {
                self.status = TransferStatus::Cancelling;
                true
            }
            TransferStatus::Committing => {
                if !self.commit_protocol.item_in_progress() && !self.commit_protocol.between_items()
                {
                    return false;
                }
                self.commit_protocol.request_cancel();
                if self.commit_protocol.between_items() {
                    self.status = TransferStatus::Cancelling;
                }
                true
            }
            TransferStatus::Cancelling
            | TransferStatus::Succeeded
            | TransferStatus::Skipped
            | TransferStatus::Unchanged
            | TransferStatus::Failed
            | TransferStatus::Cancelled => false,
        }
    }

    /// The cancel terminal state can be confirmed only after the worker receives the cancel and releases this task's resources.
    pub fn confirm_cancelled(&mut self, resumable: bool) -> Result<(), TransferTransitionError> {
        if self.status != TransferStatus::Cancelling
            || self.commit_protocol.item_in_progress()
            || self.commit_protocol.is_outcome_unknown()
        {
            return Err(TransferTransitionError::InvalidTransition);
        }
        self.status = TransferStatus::Cancelled;
        self.retryable = self.commit_protocol.summary().is_empty();
        self.resumable = resumable && self.retryable;
        Ok(())
    }

    /// During cancellation, accepts only the checkpoint progress finally confirmed by the worker, avoiding treating an unfinished commit as recoverable data.
    ///
    /// @author kongweiguang
    pub fn record_cancellation_checkpoint_progress(
        &mut self,
        bytes: u64,
        total: Option<u64>,
    ) -> Result<(), TransferTransitionError> {
        if self.status != TransferStatus::Cancelling
            || self.commit_protocol.item_in_progress()
            || self.commit_protocol.is_outcome_unknown()
        {
            return Err(TransferTransitionError::InvalidTransition);
        }
        if bytes < self.bytes_transferred {
            return Err(TransferTransitionError::ProgressRegressed);
        }
        if self
            .total_bytes
            .zip(total)
            .is_some_and(|(existing, requested)| existing != requested)
        {
            return Err(TransferTransitionError::InvalidTransition);
        }
        let effective_total = total.or(self.total_bytes);
        if effective_total.is_some_and(|limit| bytes > limit) {
            return Err(TransferTransitionError::ProgressExceededTotal);
        }
        self.bytes_transferred = bytes;
        self.total_bytes = effective_total;
        Ok(())
    }

    /// Allows only one idle auto-resume with a trusted checkpoint, avoiding reconnect loops and endless occupation of connection slots.
    pub fn begin_automatic_recovery(
        &mut self,
        resumable: bool,
    ) -> Result<(), TransferTransitionError> {
        let has_resumed_bytes =
            self.status == TransferStatus::Connecting && self.bytes_transferred > 0;
        if (self.status != TransferStatus::Transferring && !has_resumed_bytes)
            || !resumable
            || self.automatic_recovery_used
        {
            return Err(TransferTransitionError::RecoveryNotAllowed);
        }
        self.status = TransferStatus::WaitingForRecovery;
        self.resumable = true;
        self.automatic_recovery_used = true;
        Ok(())
    }

    /// Auto-reconnect can only roll back to a checkpoint validated by the caller, keeping the new round's progress starting from the actual resume offset.
    ///
    /// @author kongweiguang
    pub fn begin_automatic_recovery_from_checkpoint(
        &mut self,
        bytes: u64,
        total: Option<u64>,
    ) -> Result<(), TransferTransitionError> {
        let effective_total = total.or(self.total_bytes);
        if bytes > self.bytes_transferred
            || effective_total.is_some_and(|limit| bytes > limit)
            || self
                .total_bytes
                .zip(total)
                .is_some_and(|(existing, requested)| existing != requested)
        {
            return Err(TransferTransitionError::RecoveryNotAllowed);
        }
        self.begin_automatic_recovery(true)?;
        self.bytes_transferred = bytes;
        self.total_bytes = effective_total;
        Ok(())
    }

    /// On failure, commitUnknown always forbids auto-retry; other failures are decided by the backend's trusted-checkpoint capability.
    pub fn fail(
        &mut self,
        kind: TransferFailureKind,
        safe_error: String,
        retryable: bool,
        resumable: bool,
    ) -> Result<(), TransferTransitionError> {
        if matches!(
            self.status,
            TransferStatus::Succeeded
                | TransferStatus::Skipped
                | TransferStatus::Unchanged
                | TransferStatus::Failed
                | TransferStatus::Cancelled
        ) {
            return Err(TransferTransitionError::InvalidTransition);
        }
        if kind == TransferFailureKind::CommitUnknown
            && self.commit_protocol.mark_outcome_unknown().is_err()
        {
            return Err(TransferTransitionError::InvalidTransition);
        }
        let no_committed_entries = self.commit_protocol.summary().is_empty();
        self.status = TransferStatus::Failed;
        self.failure_kind = Some(kind);
        self.safe_error = Some(safe_error);
        self.resumable =
            resumable && no_committed_entries && kind != TransferFailureKind::CommitUnknown;
        self.retryable =
            retryable && no_committed_entries && kind != TransferFailureKind::CommitUnknown;
        Ok(())
    }

    /// Saves the follow-up ID so a repeated retry request returns the same task, without duplicating the partial or committing concurrently.
    pub fn set_retry_successor(
        &mut self,
        successor: TransferId,
    ) -> Result<(), TransferTransitionError> {
        if let Some(existing) = &self.retry_successor {
            return if existing == &successor {
                Ok(())
            } else {
                Err(TransferTransitionError::RetryNotAllowed)
            };
        }
        if !self.retryable
            || !matches!(
                self.status,
                TransferStatus::Failed | TransferStatus::Cancelled
            )
        {
            return Err(TransferTransitionError::RetryNotAllowed);
        }
        self.retry_successor = Some(successor);
        Ok(())
    }

    /// Creates a read-only projection for consumers, keeping domain state transitions and display fields from a single source.
    ///
    /// @author kongweiguang
    pub fn summary(&self) -> TransferSummary {
        let commit_summary = self.commit_protocol.summary();
        let partial_commit = !commit_summary.is_empty()
            && !self.commit_protocol.is_finalized()
            && !matches!(
                self.status,
                TransferStatus::Succeeded | TransferStatus::Skipped | TransferStatus::Unchanged
            );
        TransferSummary {
            id: self.id.clone(),
            request: self.request.clone(),
            status: self.status,
            phase: None,
            bytes_transferred: self.bytes_transferred,
            total_bytes: self.total_bytes,
            speed_bytes_per_second: 0,
            last_progress_at: None,
            effective_idle_timeout_seconds: self.request.idle_timeout_seconds.map(u64::from),
            retryable: self.retryable,
            resumable: self.resumable,
            failure_kind: self.failure_kind,
            safe_error: self.safe_error.clone(),
            actual_destination: self.actual_destination.clone(),
            automatic_recovery_used: self.automatic_recovery_used,
            retry_successor: self.retry_successor.clone(),
            commit_summary,
            partial_commit,
            cleanup_pending: false,
        }
    }
}

/// Collapses internal commit-protocol state errors into domain transition errors, preventing callers from depending on protocol implementation details.
fn map_commit_protocol_error(_error: TransferCommitTransitionError) -> TransferTransitionError {
    TransferTransitionError::InvalidTransition
}

/// Bookmark scopes isolate local, SSH host, and container, preventing same-named paths on different remotes from being crossed.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum BookmarkTarget {
    Local,
    #[serde(rename = "ssh")]
    Remote {
        host_id: HostId,
    },
    #[serde(rename = "dockerContainer")]
    Container {
        /// None means the favorite scope of the local CLI, avoiding constructing a false persistent host identity.
        #[serde(skip_serializing_if = "Option::is_none")]
        host_id: Option<HostId>,
        runtime: ContainerRuntime,
        container_id: String,
    },
}

/// Path favorites are user data and are not removed with a directory refresh just because the path temporarily does not exist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileBookmark {
    pub created_at_unix_ms: i64,
    pub target: BookmarkTarget,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}
