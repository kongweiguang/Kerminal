//! Narrow ports for the Agent persistence workspace; the orchestration layer passes read revisions while adapters own recovery write transactions.
//!
//! @author kongweiguang

use std::fmt;

use async_trait::async_trait;
use kerminal_application::{AppError, AppResult};
use kerminal_domain::{
    agents::{AgentProviderSession, AgentSession},
    identity::{AgentSessionId, SessionId},
};
use tokio_util::sync::CancellationToken;

/// Fixed file set that Agent use cases may read or commit; arbitrary relative paths are never handed to the adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentWorkspaceDocumentKind {
    Session,
    Provider,
    AgentInstructions,
    ClaudeInstructions,
    CodexConfig,
    ClaudeMcpConfig,
    PiMcpConfig,
    McpEndpointContext,
    TargetBindingContext,
    TerminalSnapshotContext,
    WorkspaceSnapshotContext,
}

/// Readable states of the provider file; corrupt files and future schemas stay distinct states and must not be seeded with defaults as if missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentProviderSessionStatus {
    Available(AgentProviderSession),
    Missing,
    Malformed,
    UnsupportedSchemaVersion(u32),
    ProviderMismatch,
}

/// Provider contents, path, and original CAS revision all come from the same locked read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentProviderSessionSnapshot {
    pub status: AgentProviderSessionStatus,
    pub revision: AgentWorkspaceRevision,
    pub path: String,
}

/// On-disk version of the Agent document at read time; Missing is also an explicit CAS baseline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentWorkspaceRevision {
    Missing,
    Sha256(String),
}

/// Two-phase durable confirmation for pending resume; Unknown is a business projection and is never persisted as a misreadable success state.
///
/// @author kongweiguang
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentResumeCheckpointPhase {
    Prepared,
    Committed,
}

/// Records only the identity and revision needed for verification, never copying session/provider contents or launch data.
///
/// @author kongweiguang
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentResumeCheckpoint {
    pub attempt_id: uuid::Uuid,
    pub terminal_session_id: SessionId,
    pub base_session_revision: AgentWorkspaceRevision,
    pub base_provider_revision: AgentWorkspaceRevision,
    pub intended_session_revision: AgentWorkspaceRevision,
    pub intended_provider_revision: AgentWorkspaceRevision,
    pub phase: AgentResumeCheckpointPhase,
}

/// The checkpoint raw bytes' CAS revision and its typed projection must travel together.
///
/// @author kongweiguang
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentResumeCheckpointSnapshot {
    pub checkpoint: AgentResumeCheckpoint,
    pub revision: AgentWorkspaceRevision,
}

/// One-shot typed request for preparing a checkpoint; exposes no arbitrary file path or command fields.
///
/// @author kongweiguang
#[derive(Clone)]
pub struct PrepareAgentResumeCheckpointRequest {
    pub agent_session_id: AgentSessionId,
    pub attempt_id: uuid::Uuid,
    pub terminal_session_id: SessionId,
    pub base_session_revision: AgentWorkspaceRevision,
    pub base_provider_revision: AgentWorkspaceRevision,
    pub intended_session: AgentSession,
    pub intended_provider: AgentProviderSession,
}

/// Merges the original attempt's typed intent into the existing workspace journal without rebuilding launch data from disk.
///
/// @author kongweiguang
#[derive(Clone)]
pub struct CommitAgentResumeCheckpointRequest {
    pub agent_session_id: AgentSessionId,
    pub prepared: AgentResumeCheckpointSnapshot,
    pub intended_session: AgentSession,
    pub intended_provider: AgentProviderSession,
}

/// The Session aggregate and its original file revision must travel together, so commits never re-read and overwrite external edits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentWorkspaceSessionSnapshot {
    pub session: AgentSession,
    pub revision: AgentWorkspaceRevision,
}

/// Document contents and original byte revision come from the same locked read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentWorkspaceDocumentSnapshot {
    pub contents: Option<String>,
    pub revision: AgentWorkspaceRevision,
}

/// Document version returned after a successful commit, letting subsequent state writes in the same use case keep consuming CAS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentWorkspaceWriteReceipt {
    pub kind: AgentWorkspaceDocumentKind,
    pub revision: AgentWorkspaceRevision,
}

/// Distinguishes application text from legacy file contracts; Session owns its heap memory exclusively so text-managed documents do not carry aggregate size.
///
/// @author kongweiguang
#[derive(Clone, PartialEq, Eq)]
pub enum AgentWorkspaceDocumentContent {
    Text(String),
    Session(Box<AgentSession>),
    Provider(AgentProviderSession),
}

impl fmt::Debug for AgentWorkspaceDocumentContent {
    /// Shows only the content kind, never expanding Agent launch snapshots, provider resume commands, or user text.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self {
            Self::Text(_) => "Text",
            Self::Session(_) => "Session",
            Self::Provider(_) => "Provider",
        };
        formatter.write_str(kind)
    }
}

/// A managed document already generated by the application; content values are excluded from Debug so logs never leak sensitive values.
#[derive(Clone, PartialEq, Eq)]
pub struct AgentWorkspaceDocument {
    pub kind: AgentWorkspaceDocumentKind,
    pub content: AgentWorkspaceDocumentContent,
    pub expected_revision: AgentWorkspaceRevision,
}

impl fmt::Debug for AgentWorkspaceDocument {
    /// Records only file category and content kind, never expanding session.toml or Agent configuration contents.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AgentWorkspaceDocument")
            .field("kind", &self.kind)
            .field("content", &self.content)
            .field("expected_revision", &"<opaque>")
            .finish()
    }
}

/// The actual file boundary of the Agent workspace; the orchestration layer owns call ordering and document policy while the adapter owns safe I/O.
#[async_trait]
pub trait AgentWorkspaceRepository: Send + Sync {
    /// Returns the current application configuration root as the workspace identity snapshot of a persisted AgentSession.
    fn workspace_root(&self) -> String;

    /// Creates a new session directory exclusive to this call; an existing directory must conflict rather than be reused.
    async fn create_session_root(
        &self,
        agent_session_id: AgentSessionId,
        cancellation: CancellationToken,
    ) -> AppResult<String>;

    /// Rolls back only workspaces successfully created by this call with exactly matching IDs; never cleans up historic directories.
    async fn rollback_created_session_root(
        &self,
        agent_session_id: AgentSessionId,
    ) -> AppResult<()>;

    /// Reads and validates the aggregate of one exact ID; future schemas or corrupt states must fail explicitly.
    async fn read_session(
        &self,
        agent_session_id: AgentSessionId,
        cancellation: CancellationToken,
    ) -> AppResult<AgentWorkspaceSessionSnapshot>;

    /// Enumerates and validates persisted sessions one by one; corrupt records must not be silently filtered into an empty list.
    async fn list_sessions(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<Vec<AgentWorkspaceSessionSnapshot>>;

    /// Reads one fixed managed document; returns None when missing so the application can generate it for the first time.
    async fn read_document(
        &self,
        agent_session_id: AgentSessionId,
        kind: AgentWorkspaceDocumentKind,
        cancellation: CancellationToken,
    ) -> AppResult<AgentWorkspaceDocumentSnapshot>;

    /// Reads provider.toml and validates ownership against session.toml; state classification never modifies the original files.
    async fn read_provider_session(
        &self,
        agent_session_id: AgentSessionId,
        cancellation: CancellationToken,
    ) -> AppResult<AgentProviderSessionSnapshot>;

    /// Updates provider.toml only when the read revision still matches and the current file validates.
    async fn write_provider_session(
        &self,
        agent_session_id: AgentSessionId,
        provider_session: AgentProviderSession,
        expected_revision: AgentWorkspaceRevision,
        cancellation: CancellationToken,
    ) -> AppResult<AgentWorkspaceWriteReceipt>;

    /// Batch-commits against the read-time CAS baseline; the adapter recovers via journal and does not promise instantaneous atomic visibility across files.
    async fn write_documents(
        &self,
        agent_session_id: AgentSessionId,
        documents: Vec<AgentWorkspaceDocument>,
        cancellation: CancellationToken,
    ) -> AppResult<Vec<AgentWorkspaceWriteReceipt>>;

    /// Verifies both base revisions and persists exact intended hashes before creating the PTY; must fail closed when unimplemented.
    ///
    /// @author kongweiguang
    async fn prepare_resume_checkpoint(
        &self,
        request: PrepareAgentResumeCheckpointRequest,
        cancellation: CancellationToken,
    ) -> AppResult<AgentResumeCheckpointSnapshot> {
        let _ = (request, cancellation);
        Err(AppError::unsupported(
            "Agent workspace repository does not support durable resume checkpoints",
        ))
    }

    /// Reuses the workspace journal with the original typed intent and checkpoint CAS to commit the Session, Provider, and Committed markers.
    ///
    /// @author kongweiguang
    async fn commit_resume_checkpoint(
        &self,
        request: CommitAgentResumeCheckpointRequest,
        cancellation: CancellationToken,
    ) -> AppResult<AgentResumeCheckpointSnapshot> {
        let _ = (request, cancellation);
        Err(AppError::unsupported(
            "Agent workspace repository does not support durable resume checkpoints",
        ))
    }

    /// Reads the durable checkpoint of an exact attempt; unsupported adapters must not misreport unknown as absent.
    ///
    /// @author kongweiguang
    async fn read_resume_checkpoint(
        &self,
        agent_session_id: AgentSessionId,
        cancellation: CancellationToken,
    ) -> AppResult<Option<AgentResumeCheckpointSnapshot>> {
        let _ = (agent_session_id, cancellation);
        Err(AppError::unsupported(
            "Agent workspace repository does not support durable resume checkpoints",
        ))
    }

    /// Clears the marker only for the caller-verified attempt and checkpoint revision; does not own terminal cleanup decisions.
    /// The adapter must additionally verify Session/Provider under lock: Prepared matches base, Committed matches intended; any third value must keep the record and report a conflict.
    ///
    /// @author kongweiguang
    async fn clear_resume_checkpoint(
        &self,
        agent_session_id: AgentSessionId,
        expected: AgentResumeCheckpointSnapshot,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        let _ = (agent_session_id, expected, cancellation);
        Err(AppError::unsupported(
            "Agent workspace repository does not support durable resume checkpoints",
        ))
    }
}
