//! Recovery gate and writer non-replay orchestration tests for Agent text submission.
//!
//! @author kongweiguang

use super::*;
use async_trait::async_trait;
use kerminal_core::model::{
    agents::{
        AgentLauncherKey, AgentProvider, AgentProviderSession, AgentSession, AgentSessionScope,
        AgentSessionStatus, AgentTargetBinding, AgentTargetLiveStatus,
    },
    identity::{AgentSessionId, PaneId, SessionId, TabId},
    preferences::{
        ConfigDocument, ConfigDocumentPath, ConfigRevision, ConfigurationMode,
        ConfigurationRecoveryState,
    },
    sessions::{
        LocalSessionTarget, SessionExitStatus, SessionLifecycle, SessionOwner, SessionTarget,
        TerminalSize,
    },
};
use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsString,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio_util::sync::CancellationToken;
use toml_edit::DocumentMut;

use crate::{
    AgentSessionService,
    repository::{
        AgentProviderSessionSnapshot, AgentProviderSessionStatus, AgentResumeCheckpointPhase,
        AgentResumeCheckpointSnapshot, AgentWorkspaceDocument, AgentWorkspaceDocumentContent,
        AgentWorkspaceDocumentKind, AgentWorkspaceRepository, AgentWorkspaceRevision,
        AgentWorkspaceSessionSnapshot, AgentWorkspaceWriteReceipt,
    },
};
use kerminal_core::{
    AppError, AppResult, PreferencesService, PublicErrorCode,
    agents::{
        AgentHistoryMode, AgentHistoryRequest, AgentResumeRecoveryStatus,
        AgentTerminalSnapshotRequest, CreateAgentSessionFromHistoryRequest,
        RenameAgentSessionTitleRequest, SendAgentCommandRequest,
    },
    preferences::{
        ConfigurationGuideStatus, ConfigurationRepository, SettingsRepository, SettingsSnapshot,
        VersionedSettings,
    },
    sessions::{
        CommandBlockSnapshot, CreateSessionRequest, PlainTextSnapshot, PlainTextSnapshotRequest,
        RenderSnapshot, RenderSnapshotRequest, ScrollRequest, SessionDeadline, SessionFilter,
        SessionRuntimeMetadata, SessionService, SessionSubscription, ShellCommandOutcome,
        ShellCommandRequest, TerminalCommandContext, TerminalInputEvent, TerminalPalette,
        TerminalSearchRequest, TerminalSearchResult, TerminalSelection, TerminalWriteReceipt,
        UiCommandLineRequest,
    },
};

const TEST_SESSION_GENERATION: u64 = 42;
const TEST_AGENT_ENDPOINT: &str = "http://127.0.0.1:37657/mcp";

#[derive(Clone, Copy)]
enum CommitBehavior {
    Accept,
    AcceptThenReadCancelled,
    ConflictWithoutCommit,
    UnknownAfterSessionCommit,
}

#[derive(Clone, Copy)]
enum PrepareBehavior {
    Accept,
    AcceptThenCancelCaller,
    ErrorWithoutWrite,
    UnknownAfterWrite,
}

#[derive(Clone, Copy)]
enum ClearBehavior {
    Accept,
    AcceptWithUnknownReadback,
}

struct WorkspaceState {
    sessions: BTreeMap<String, AgentWorkspaceSessionSnapshot>,
    providers: BTreeMap<String, AgentProviderSessionSnapshot>,
    mcp_endpoint_documents: BTreeMap<String, crate::repository::AgentWorkspaceDocumentSnapshot>,
    context_documents: HashMap<
        (String, AgentWorkspaceDocumentKind),
        crate::repository::AgentWorkspaceDocumentSnapshot,
    >,
    first_session_binding_ids: BTreeMap<String, Option<String>>,
    resume_checkpoints: BTreeMap<String, AgentResumeCheckpointSnapshot>,
    next_prepare: PrepareBehavior,
    next_commit: CommitBehavior,
    next_clear: ClearBehavior,
    cancel_caller_after_prepare: Option<CancellationToken>,
    fail_next_checkpoint_read: bool,
    cancel_next_session_read: bool,
    fail_session_enumeration: bool,
    fail_session_read_ids: BTreeMap<String, usize>,
    endpoint_write_counts: BTreeMap<String, usize>,
}

/// Simulate reading one Agent workspace and one indeterminate commit with controlled in-memory snapshots.
struct MemoryAgentWorkspace {
    state: Mutex<WorkspaceState>,
}

impl MemoryAgentWorkspace {
    /// Pin the read baseline and next write result, recording the first Session/context to verify the ID is persisted before the CLI.
    ///
    /// @author kongweiguang
    fn new(
        session: AgentSession,
        provider: AgentProviderSession,
        next_commit: CommitBehavior,
    ) -> Self {
        let id = session.agent_session_id.as_str().to_owned();
        let mut sessions = BTreeMap::new();
        sessions.insert(
            id.clone(),
            AgentWorkspaceSessionSnapshot {
                session,
                revision: AgentWorkspaceRevision::Sha256("before-session".to_owned()),
            },
        );
        let mut providers = BTreeMap::new();
        providers.insert(
            id,
            AgentProviderSessionSnapshot {
                status: AgentProviderSessionStatus::Available(provider),
                revision: AgentWorkspaceRevision::Sha256("before-provider".to_owned()),
                path: "C:/fixture/agents/session/provider.toml".to_owned(),
            },
        );
        Self {
            state: Mutex::new(WorkspaceState {
                sessions,
                providers,
                mcp_endpoint_documents: BTreeMap::new(),
                context_documents: HashMap::new(),
                first_session_binding_ids: BTreeMap::new(),
                resume_checkpoints: BTreeMap::new(),
                next_prepare: PrepareBehavior::Accept,
                next_commit,
                next_clear: ClearBehavior::Accept,
                cancel_caller_after_prepare: None,
                fail_next_checkpoint_read: false,
                cancel_next_session_read: false,
                fail_session_enumeration: false,
                fail_session_read_ids: BTreeMap::new(),
                endpoint_write_counts: BTreeMap::new(),
            }),
        }
    }

    /// Seed legacy endpoint content only in the in-memory fake, keeping compatibility tests away from user configuration.
    ///
    /// @author kongweiguang
    fn seed_mcp_endpoint_context(&self, id: &AgentSessionId, contents: String) {
        self.state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned")
            .mcp_endpoint_documents
            .insert(
                id.as_str().to_owned(),
                crate::repository::AgentWorkspaceDocumentSnapshot {
                    contents: Some(contents),
                    revision: AgentWorkspaceRevision::Sha256("legacy-endpoint".to_owned()),
                },
            );
    }

    /// Seed ordinary managed text (such as Codex configuration) so recovery refresh can read the old address in isolated memory.
    ///
    /// @author kongweiguang
    fn seed_text_document(
        &self,
        id: &AgentSessionId,
        kind: AgentWorkspaceDocumentKind,
        contents: String,
    ) {
        self.state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned")
            .context_documents
            .insert(
                (id.as_str().to_owned(), kind),
                crate::repository::AgentWorkspaceDocumentSnapshot {
                    contents: Some(contents),
                    revision: AgentWorkspaceRevision::Sha256("seeded-text".to_owned()),
                },
            );
    }

    /// Read back managed text, verifying recovery refresh actually committed the new endpoint without touching Session/Provider.
    ///
    /// @author kongweiguang
    fn text_document(
        &self,
        id: &AgentSessionId,
        kind: AgentWorkspaceDocumentKind,
    ) -> Option<String> {
        self.state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned")
            .context_documents
            .get(&(id.as_str().to_owned(), kind))
            .and_then(|snapshot| snapshot.contents.clone())
    }

    /// Return the endpoint content the fake actually saved, verifying stop cleanup wrote the None terminal state.
    ///
    /// @author kongweiguang
    fn mcp_endpoint_context(&self, id: &AgentSessionId) -> Option<String> {
        self.state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned")
            .mcp_endpoint_documents
            .get(id.as_str())
            .and_then(|snapshot| snapshot.contents.clone())
    }

    /// Expose exact committed context bytes so legacy repair can be checked across all three files.
    ///
    /// @author kongweiguang
    fn context_document(
        &self,
        id: &AgentSessionId,
        kind: AgentWorkspaceDocumentKind,
    ) -> Option<String> {
        if kind == AgentWorkspaceDocumentKind::McpEndpointContext {
            return self.mcp_endpoint_context(id);
        }
        self.state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned")
            .context_documents
            .get(&(id.as_str().to_owned(), kind))
            .and_then(|snapshot| snapshot.contents.clone())
    }

    /// Capture the first session commit because a later post-launch refresh could otherwise hide a late ID repair.
    ///
    /// @author kongweiguang
    fn first_session_binding_id(&self, id: &AgentSessionId) -> Option<Option<String>> {
        self.state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned")
            .first_session_binding_ids
            .get(id.as_str())
            .cloned()
    }

    /// Read the session record actually written by the external test, confirming derived creation did not alter source identity.
    fn stored_session(&self, id: &AgentSessionId) -> AgentSession {
        self.state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned")
            .sessions
            .get(id.as_str())
            .expect("requested Agent fixture should exist")
            .session
            .clone()
    }

    /// Read the real provider document state, proving the derived new session has no legacy CLI session ID.
    fn stored_provider(&self, id: &AgentSessionId) -> AgentProviderSessionStatus {
        self.state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned")
            .providers
            .get(id.as_str())
            .expect("requested Agent provider fixture should exist")
            .status
            .clone()
    }

    /// Inject one checkpoint prepare result, covering both rejection and post-write unknown-receipt paths without a PTY.
    ///
    /// @author kongweiguang
    fn set_next_prepare(&self, behavior: PrepareBehavior) {
        self.state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned")
            .next_prepare = behavior;
    }

    /// Let prepare cancel the original caller after the durable write, stably covering the admission race between ACK and cancellation.
    ///
    /// @author kongweiguang
    fn cancel_caller_after_next_prepare(&self, cancellation: CancellationToken) {
        self.state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned")
            .cancel_caller_after_prepare = Some(cancellation);
    }

    /// Inject a one-shot readback failure after clear success, confirming the next explicit verification can safely close committed pending.
    ///
    /// @author kongweiguang
    fn set_next_clear_readback_unknown(&self) {
        self.state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned")
            .next_clear = ClearBehavior::AcceptWithUnknownReadback;
    }

    /// Return a copy of the current durable marker, verifying state was not cleared by restart or substitute owner.
    ///
    /// @author kongweiguang
    fn resume_checkpoint(&self, id: &AgentSessionId) -> Option<AgentResumeCheckpointSnapshot> {
        self.state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned")
            .resume_checkpoints
            .get(id.as_str())
            .cloned()
    }

    /// Add one extra history record to the isolated workspace for filter and derivative cases to reuse the real service.
    ///
    /// @author kongweiguang
    fn insert_history_session(&self, session: AgentSession, provider: AgentProviderSession) {
        let id = session.agent_session_id.as_str().to_owned();
        let mut state = self
            .state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned");
        state.sessions.insert(
            id.clone(),
            AgentWorkspaceSessionSnapshot {
                session,
                revision: AgentWorkspaceRevision::Sha256(format!("fixture-{id}")),
            },
        );
        state.providers.insert(
            id.clone(),
            AgentProviderSessionSnapshot {
                status: AgentProviderSessionStatus::Available(provider),
                revision: AgentWorkspaceRevision::Sha256(format!("provider-{id}")),
                path: format!("C:/fixture/.kerminal/agents/sessions/{id}/provider.toml"),
            },
        );
    }

    /// Inject a corrupted record into the full persistent-session enumeration, verifying endpoint sync no longer reads unrelated catalogs for this.
    ///
    /// @author kongweiguang
    fn fail_session_enumeration(&self) {
        self.state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned")
            .fail_session_enumeration = true;
    }

    /// Specify exact-ID read failures to simulate corruption of a live workspace still held by a terminal.
    ///
    /// @author kongweiguang
    fn fail_session_reads(&self, id: &AgentSessionId, times: usize) {
        self.state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned")
            .fail_session_read_ids
            .insert(id.as_str().to_owned(), times);
    }

    /// Return the endpoint context commit count, confirming a failing owner never affects other active sessions.
    ///
    /// @author kongweiguang
    fn endpoint_write_count(&self, id: &AgentSessionId) -> usize {
        let state = self
            .state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned");
        state
            .endpoint_write_counts
            .get(id.as_str())
            .copied()
            .unwrap_or_default()
    }

    /// Change session state and advance revision in the isolated repository, verifying non-Active sessions are rejected before the real snapshot write gate.
    /// Serve only the failure branches of this file; never simulate provider or recovery-material changes.
    ///
    /// @author kongweiguang
    fn set_session_status(&self, id: &AgentSessionId, status: AgentSessionStatus) {
        let mut state = self
            .state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned");
        let snapshot = state
            .sessions
            .get_mut(id.as_str())
            .expect("requested Agent fixture should exist");
        snapshot.session.status = status;
        snapshot.revision = AgentWorkspaceRevision::Sha256(format!("status-{status:?}"));
    }
}

#[async_trait]
impl AgentWorkspaceRepository for MemoryAgentWorkspace {
    /// Return the isolated test path, preventing the test from probing or creating the formal `.kerminal` directory.
    fn workspace_root(&self) -> String {
        "C:/fixture/.kerminal".to_owned()
    }

    /// New history-derivation cases return an absolute fake path for the current platform, creating no actual directory and touching no user data.
    ///
    /// @author kongweiguang
    async fn create_session_root(
        &self,
        agent_session_id: AgentSessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<String> {
        Ok(std::env::temp_dir()
            .join("kerminal-agent-history-fixture")
            .join(agent_session_id.as_str())
            .to_string_lossy()
            .into_owned())
    }

    /// This test keeps all injected fixtures and performs no workspace rollback.
    async fn rollback_created_session_root(
        &self,
        agent_session_id: AgentSessionId,
    ) -> AppResult<()> {
        let key = agent_session_id.as_str().to_owned();
        let mut state = self
            .state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned");
        state.sessions.remove(&key);
        state.providers.remove(&key);
        Ok(())
    }

    /// Inject a bounded number of read failures by session identity, preventing failure samples from affecting cleanup assertions of other active sessions.
    /// Prioritize one-shot cancellation to simulate storage readback interruption after the commit ACK.
    ///
    /// @author kongweiguang
    async fn read_session(
        &self,
        agent_session_id: AgentSessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentWorkspaceSessionSnapshot> {
        let mut state = self
            .state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned");
        if std::mem::take(&mut state.cancel_next_session_read) {
            return Err(AppError::cancelled(
                "simulated post-commit readback cancellation",
            ));
        }
        let key = agent_session_id.as_str();
        if let Some(remaining) = state.fail_session_read_ids.get_mut(key)
            && *remaining > 0
        {
            *remaining -= 1;
            return Err(AppError::configuration_corrupt(
                "simulated live Agent workspace failure",
            ));
        }
        state
            .sessions
            .get(key)
            .cloned()
            .ok_or_else(|| AppError::not_found("Agent fixture session not found"))
    }

    /// Endpoint initialization only needs to enumerate the single fixed persistent session.
    async fn list_sessions(
        &self,
        _cancellation: CancellationToken,
    ) -> AppResult<Vec<AgentWorkspaceSessionSnapshot>> {
        let state = self
            .state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned");
        if state.fail_session_enumeration {
            return Err(AppError::configuration_corrupt(
                "simulated corrupt historical Agent session",
            ));
        }
        Ok(state.sessions.values().cloned().collect())
    }

    /// Return the context content saved by the same isolated repository, so tests do not assert only in-memory projection and miss actual serialization.
    ///
    /// @author kongweiguang
    async fn read_document(
        &self,
        agent_session_id: AgentSessionId,
        kind: AgentWorkspaceDocumentKind,
        _cancellation: CancellationToken,
    ) -> AppResult<crate::repository::AgentWorkspaceDocumentSnapshot> {
        if kind == AgentWorkspaceDocumentKind::McpEndpointContext {
            let state = self
                .state
                .lock()
                .expect("Agent workspace test mutex should not be poisoned");
            if let Some(snapshot) = state.mcp_endpoint_documents.get(agent_session_id.as_str()) {
                return Ok(snapshot.clone());
            }
        }
        if let Some(snapshot) = self
            .state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned")
            .context_documents
            .get(&(agent_session_id.as_str().to_owned(), kind))
            .cloned()
        {
            return Ok(snapshot);
        }
        Ok(crate::repository::AgentWorkspaceDocumentSnapshot {
            contents: None,
            revision: AgentWorkspaceRevision::Missing,
        })
    }

    /// Return the same provider read snapshot, ensuring recovery judgement compares paired session/provider state.
    async fn read_provider_session(
        &self,
        agent_session_id: AgentSessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentProviderSessionSnapshot> {
        let state = self
            .state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned");
        state
            .providers
            .get(agent_session_id.as_str())
            .cloned()
            .ok_or_else(|| AppError::not_found("Agent fixture provider not found"))
    }

    /// First persist recovery intent with session/provider dual-revision CAS; an unknown receipt keeps the marker and forbids CLI creation.
    ///
    /// @author kongweiguang
    async fn prepare_resume_checkpoint(
        &self,
        request: crate::repository::PrepareAgentResumeCheckpointRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<crate::repository::AgentResumeCheckpointSnapshot> {
        let mut state = self
            .state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned");
        let behavior = std::mem::replace(&mut state.next_prepare, PrepareBehavior::Accept);
        match behavior {
            PrepareBehavior::ErrorWithoutWrite => {
                return Err(AppError::conflict(
                    "simulated resume checkpoint prepare conflict",
                ));
            }
            PrepareBehavior::Accept
            | PrepareBehavior::AcceptThenCancelCaller
            | PrepareBehavior::UnknownAfterWrite => {}
        }
        let key = request.agent_session_id.as_str().to_owned();
        let session = state
            .sessions
            .get(&key)
            .ok_or_else(|| AppError::not_found("Agent fixture session not found"))?;
        let provider = state
            .providers
            .get(&key)
            .ok_or_else(|| AppError::not_found("Agent fixture provider not found"))?;
        if session.revision != request.base_session_revision
            || provider.revision != request.base_provider_revision
            || state.resume_checkpoints.contains_key(&key)
        {
            return Err(AppError::conflict(
                "simulated resume checkpoint base or marker conflict",
            ));
        }

        let attempt_id = request.attempt_id;
        let prepared = crate::repository::AgentResumeCheckpointSnapshot {
            checkpoint: crate::repository::AgentResumeCheckpoint {
                attempt_id,
                terminal_session_id: request.terminal_session_id,
                base_session_revision: request.base_session_revision,
                base_provider_revision: request.base_provider_revision,
                intended_session_revision: AgentWorkspaceRevision::Sha256(
                    "after-AgentWorkspaceDocumentKind::Session".to_owned(),
                ),
                intended_provider_revision: AgentWorkspaceRevision::Sha256(
                    "after-AgentWorkspaceDocumentKind::Provider".to_owned(),
                ),
                phase: crate::repository::AgentResumeCheckpointPhase::Prepared,
            },
            revision: AgentWorkspaceRevision::Sha256(format!("prepared-{attempt_id}")),
        };
        state.resume_checkpoints.insert(key, prepared.clone());
        if matches!(behavior, PrepareBehavior::AcceptThenCancelCaller) {
            state
                .cancel_caller_after_prepare
                .take()
                .expect("cancellation race test should configure its caller token")
                .cancel();
        }
        if matches!(behavior, PrepareBehavior::UnknownAfterWrite) {
            return Err(AppError::outcome_unknown(
                "simulated checkpoint prepare ACK loss",
            ));
        }
        Ok(prepared)
    }

    /// Commit only once the raw typed intent exactly matches the durable Prepared snapshot, keeping partial commits as Unknown.
    ///
    /// @author kongweiguang
    async fn commit_resume_checkpoint(
        &self,
        request: crate::repository::CommitAgentResumeCheckpointRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<crate::repository::AgentResumeCheckpointSnapshot> {
        let mut state = self
            .state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned");
        let key = request.agent_session_id.as_str().to_owned();
        if state.resume_checkpoints.get(&key) != Some(&request.prepared) {
            return Err(AppError::conflict(
                "simulated resume checkpoint attempt CAS conflict",
            ));
        }
        let session = state
            .sessions
            .get(&key)
            .ok_or_else(|| AppError::not_found("Agent fixture session not found"))?;
        let provider = state
            .providers
            .get(&key)
            .ok_or_else(|| AppError::not_found("Agent fixture provider not found"))?;
        if session.revision != request.prepared.checkpoint.base_session_revision
            || provider.revision != request.prepared.checkpoint.base_provider_revision
        {
            return Err(AppError::conflict(
                "simulated resume checkpoint base revision changed",
            ));
        }

        let behavior = std::mem::replace(&mut state.next_commit, CommitBehavior::Accept);
        if matches!(behavior, CommitBehavior::ConflictWithoutCommit) {
            return Err(AppError::conflict("simulated workspace CAS conflict"));
        }
        let intended_session_revision = request
            .prepared
            .checkpoint
            .intended_session_revision
            .clone();
        let intended_provider_revision = request
            .prepared
            .checkpoint
            .intended_provider_revision
            .clone();
        state
            .sessions
            .get_mut(&key)
            .expect("session was checked above")
            .session = request.intended_session.clone();
        state
            .sessions
            .get_mut(&key)
            .expect("session was checked above")
            .revision = intended_session_revision;

        if matches!(behavior, CommitBehavior::UnknownAfterSessionCommit) {
            return Err(AppError::outcome_unknown(
                "simulated partial resume workspace transaction",
            ));
        }

        let provider_snapshot = state
            .providers
            .get_mut(&key)
            .expect("provider was checked above");
        provider_snapshot.status = AgentProviderSessionStatus::Available(request.intended_provider);
        provider_snapshot.revision = intended_provider_revision;
        let mut committed = request.prepared;
        committed.checkpoint.phase = crate::repository::AgentResumeCheckpointPhase::Committed;
        committed.revision = AgentWorkspaceRevision::Sha256(format!(
            "committed-{}",
            committed.checkpoint.attempt_id
        ));
        state.resume_checkpoints.insert(key, committed.clone());
        if matches!(behavior, CommitBehavior::AcceptThenReadCancelled) {
            state.cancel_next_session_read = true;
        }
        Ok(committed)
    }

    /// Return the raw checkpoint CAS snapshot; the hard-restart case reuses the same repository to simulate disk persistence.
    ///
    /// @author kongweiguang
    async fn read_resume_checkpoint(
        &self,
        agent_session_id: AgentSessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<Option<crate::repository::AgentResumeCheckpointSnapshot>> {
        let mut state = self
            .state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned");
        if std::mem::take(&mut state.fail_next_checkpoint_read) {
            return Err(AppError::outcome_unknown(
                "simulated checkpoint readback interruption",
            ));
        }
        Ok(state
            .resume_checkpoints
            .get(agent_session_id.as_str())
            .cloned())
    }

    /// Align with the real repository: outside marker CAS, also perform in-lock cleanup CAS on the two document revisions by phase.
    ///
    /// @author kongweiguang
    async fn clear_resume_checkpoint(
        &self,
        agent_session_id: AgentSessionId,
        expected: crate::repository::AgentResumeCheckpointSnapshot,
        _cancellation: CancellationToken,
    ) -> AppResult<()> {
        let mut state = self
            .state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned");
        if state.resume_checkpoints.get(agent_session_id.as_str()) != Some(&expected) {
            return Err(AppError::conflict(
                "simulated resume checkpoint clear CAS conflict",
            ));
        }
        let session = state
            .sessions
            .get(agent_session_id.as_str())
            .ok_or_else(|| AppError::not_found("Agent fixture session not found"))?;
        let provider = state
            .providers
            .get(agent_session_id.as_str())
            .ok_or_else(|| AppError::not_found("Agent fixture provider not found"))?;
        let checkpoint = &expected.checkpoint;
        let (expected_session_revision, expected_provider_revision) = match checkpoint.phase {
            crate::repository::AgentResumeCheckpointPhase::Prepared => (
                &checkpoint.base_session_revision,
                &checkpoint.base_provider_revision,
            ),
            crate::repository::AgentResumeCheckpointPhase::Committed => (
                &checkpoint.intended_session_revision,
                &checkpoint.intended_provider_revision,
            ),
        };
        if &session.revision != expected_session_revision
            || &provider.revision != expected_provider_revision
        {
            return Err(AppError::conflict(
                "simulated resume checkpoint clear document revision CAS conflict",
            ));
        }
        state.resume_checkpoints.remove(agent_session_id.as_str());
        if matches!(state.next_clear, ClearBehavior::AcceptWithUnknownReadback) {
            state.next_clear = ClearBehavior::Accept;
            state.fail_next_checkpoint_read = true;
        }
        Ok(())
    }

    /// Standalone provider updates are outside this fixture; recovery only covers the session/provider journal batch write.
    ///
    /// @author kongweiguang
    async fn write_provider_session(
        &self,
        _agent_session_id: AgentSessionId,
        _provider_session: AgentProviderSession,
        _expected_revision: AgentWorkspaceRevision,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentWorkspaceWriteReceipt> {
        unused_port()
    }

    /// Inject one conflict, partial commit, or post-ACK readback cancellation, distinguishing uncommitted from past-commit-boundary outcomes.
    ///
    /// @author kongweiguang
    async fn write_documents(
        &self,
        agent_session_id: AgentSessionId,
        documents: Vec<AgentWorkspaceDocument>,
        _cancellation: CancellationToken,
    ) -> AppResult<Vec<AgentWorkspaceWriteReceipt>> {
        let mut state = self
            .state
            .lock()
            .expect("Agent workspace test mutex should not be poisoned");
        // Pre-recovery runtime document refresh is not a checkpoint transaction and should not consume the
        // CAS/ACK behavior reserved for commit preparation; only the whole batch write containing Session/Provider marks the commit boundary.
        let is_checkpoint_transaction = documents.iter().any(|document| {
            matches!(
                document.kind,
                AgentWorkspaceDocumentKind::Session | AgentWorkspaceDocumentKind::Provider
            )
        });
        let behavior = if is_checkpoint_transaction {
            std::mem::replace(&mut state.next_commit, CommitBehavior::Accept)
        } else {
            CommitBehavior::Accept
        };
        match behavior {
            CommitBehavior::ConflictWithoutCommit => {
                Err(AppError::conflict("simulated workspace CAS conflict"))
            }
            CommitBehavior::UnknownAfterSessionCommit => {
                apply_documents(&mut state, agent_session_id.as_str(), &documents, false);
                Err(AppError::outcome_unknown(
                    "simulated partial workspace transaction",
                ))
            }
            CommitBehavior::AcceptThenReadCancelled => {
                let receipts =
                    apply_documents(&mut state, agent_session_id.as_str(), &documents, true);
                state.cancel_next_session_read = true;
                Ok(receipts)
            }
            CommitBehavior::Accept => Ok(apply_documents(
                &mut state,
                agent_session_id.as_str(),
                &documents,
                true,
            )),
        }
    }
}

/// Advance isolated snapshots by document type and retain the first Session write plus managed context, verifying stable identity persistence order.
///
/// @author kongweiguang
fn apply_documents(
    state: &mut WorkspaceState,
    agent_session_id: &str,
    documents: &[AgentWorkspaceDocument],
    include_provider: bool,
) -> Vec<AgentWorkspaceWriteReceipt> {
    let mut receipts = Vec::with_capacity(documents.len());
    for document in documents {
        let revision = AgentWorkspaceRevision::Sha256(format!("after-{:?}", document.kind));
        match (&document.kind, &document.content) {
            (
                AgentWorkspaceDocumentKind::Session,
                AgentWorkspaceDocumentContent::Session(session),
            ) => {
                state
                    .first_session_binding_ids
                    .entry(agent_session_id.to_owned())
                    .or_insert_with(|| {
                        session
                            .target
                            .as_ref()
                            .and_then(|binding| binding.binding_id.clone())
                    });
                state
                    .sessions
                    .entry(agent_session_id.to_owned())
                    .and_modify(|snapshot| {
                        snapshot.session = session.as_ref().clone();
                        snapshot.revision = revision.clone();
                    })
                    .or_insert_with(|| AgentWorkspaceSessionSnapshot {
                        session: session.as_ref().clone(),
                        revision: revision.clone(),
                    });
            }
            (
                AgentWorkspaceDocumentKind::Provider,
                AgentWorkspaceDocumentContent::Provider(provider),
            ) if include_provider => {
                state
                    .providers
                    .entry(agent_session_id.to_owned())
                    .and_modify(|snapshot| {
                        snapshot.status = AgentProviderSessionStatus::Available(provider.clone());
                        snapshot.revision = revision.clone();
                    })
                    .or_insert_with(|| AgentProviderSessionSnapshot {
                        status: AgentProviderSessionStatus::Available(provider.clone()),
                        revision: revision.clone(),
                        path: format!(
                            "C:/fixture/.kerminal/agents/sessions/{agent_session_id}/provider.toml"
                        ),
                    });
            }
            (
                AgentWorkspaceDocumentKind::McpEndpointContext,
                AgentWorkspaceDocumentContent::Text(contents),
            ) if include_provider => {
                state.mcp_endpoint_documents.insert(
                    agent_session_id.to_owned(),
                    crate::repository::AgentWorkspaceDocumentSnapshot {
                        contents: Some(contents.clone()),
                        revision: revision.clone(),
                    },
                );
                *state
                    .endpoint_write_counts
                    .entry(agent_session_id.to_owned())
                    .or_default() += 1;
            }
            (kind, AgentWorkspaceDocumentContent::Text(contents)) if include_provider => {
                // All managed text (instructions, provider MCP configuration, target/snapshot context) goes through the same snapshot table,
                // so recovery regression can directly verify whether the provider-native configuration was updated.
                state.context_documents.insert(
                    (agent_session_id.to_owned(), *kind),
                    crate::repository::AgentWorkspaceDocumentSnapshot {
                        contents: Some(contents.clone()),
                        revision: revision.clone(),
                    },
                );
            }
            _ => {}
        }
        receipts.push(AgentWorkspaceWriteReceipt {
            kind: document.kind,
            revision,
        });
    }
    receipts
}

/// One corrupted record in the history catalog must never leave endpoint cleanup stuck in the sync phase forever.
/// The terminal list already provides the current owner; the service must bypass full enumeration and still really clear active sessions.
#[tokio::test]
async fn stop_sync_ignores_corrupt_historical_session_enumeration() {
    let agent_session_id = AgentSessionId::new();
    let workspace = Arc::new(MemoryAgentWorkspace::new(
        active_agent(agent_session_id.clone(), AgentSessionStatus::Active),
        codex_provider_session(),
        CommitBehavior::Accept,
    ));
    workspace.seed_mcp_endpoint_context(
        &agent_session_id,
        serde_json::json!({
            "schemaVersion": 1,
            "agentSessionId": agent_session_id.as_str(),
            "endpoint": null,
            "transport": "streamable-http",
            "toolsOnly": true,
            "generatedAt": "2026-10-19T00:00:00Z"
        })
        .to_string(),
    );
    workspace.fail_session_enumeration();
    let sessions = Arc::new(MemorySessions::new(
        vec![terminal_info(
            SessionId::new(),
            SessionOwner::Agent {
                agent_session_id: agent_session_id.clone(),
            },
            kerminal_core::model::sessions::SessionLifecycle::Running,
        )],
        TEST_SESSION_GENERATION,
        false,
    ));
    let service = agent_service(workspace.clone(), sessions);
    *service.endpoint.write().await = Some(TEST_AGENT_ENDPOINT.to_owned());

    service
        .configure_mcp_endpoint(None, CancellationToken::new())
        .await
        .expect("corrupt history must not block shutdown endpoint clearing");

    let saved = workspace
        .mcp_endpoint_context(&agent_session_id)
        .expect("live workspace must still be updated");
    let saved: serde_json::Value =
        serde_json::from_str(&saved).expect("committed context should be valid JSON");
    assert!(saved["endpoint"].is_null());
}

/// Read failures of a workspace genuinely held by a running terminal remain errors but must not affect other live owners.
#[tokio::test]
async fn stop_sync_reports_live_workspace_failure_without_blocking_other_owners() {
    let failed_id = AgentSessionId::new();
    let healthy_id = AgentSessionId::new();
    let workspace = Arc::new(MemoryAgentWorkspace::new(
        active_agent(failed_id.clone(), AgentSessionStatus::Active),
        codex_provider_session(),
        CommitBehavior::Accept,
    ));
    workspace.insert_history_session(
        active_agent(healthy_id.clone(), AgentSessionStatus::Active),
        codex_provider_session(),
    );
    workspace.seed_mcp_endpoint_context(
        &failed_id,
        serde_json::json!({
            "schemaVersion": 1,
            "agentSessionId": failed_id.as_str(),
            "endpoint": null,
            "transport": "streamable-http",
            "toolsOnly": true,
            "generatedAt": "2026-10-19T00:00:00Z"
        })
        .to_string(),
    );
    workspace.seed_mcp_endpoint_context(
        &healthy_id,
        serde_json::json!({
            "schemaVersion": 1,
            "agentSessionId": healthy_id.as_str(),
            "endpoint": null,
            "transport": "streamable-http",
            "toolsOnly": true,
            "generatedAt": "2026-10-19T00:00:00Z"
        })
        .to_string(),
    );
    workspace.fail_session_reads(&failed_id, 1);
    let sessions = Arc::new(MemorySessions::new(
        vec![
            terminal_info(
                SessionId::new(),
                SessionOwner::Agent {
                    agent_session_id: failed_id.clone(),
                },
                kerminal_core::model::sessions::SessionLifecycle::Running,
            ),
            terminal_info(
                SessionId::new(),
                SessionOwner::Agent {
                    agent_session_id: healthy_id.clone(),
                },
                kerminal_core::model::sessions::SessionLifecycle::Running,
            ),
        ],
        TEST_SESSION_GENERATION,
        false,
    ));
    let service = agent_service(workspace.clone(), sessions);
    *service.endpoint.write().await = Some(TEST_AGENT_ENDPOINT.to_owned());

    assert!(
        service
            .configure_mcp_endpoint(None, CancellationToken::new())
            .await
            .is_err(),
        "failure touching a genuinely live workspace must remain visible"
    );
    let healthy = workspace
        .mcp_endpoint_context(&healthy_id)
        .expect("unrelated live owner should still be updated");
    let healthy: serde_json::Value =
        serde_json::from_str(&healthy).expect("committed context should be valid JSON");
    assert!(healthy["endpoint"].is_null());
    assert_eq!(workspace.endpoint_write_count(&failed_id), 0);
}

/// Target-context refresh rebuilds compatible-read global addresses into scoped paths; after stop the listener
/// is no longer available, so readback of the managed file confirms the endpoint was cleared.
///
/// @author kongweiguang
#[tokio::test]
async fn current_endpoint_context_is_refreshed_to_scoped_path_and_stop_sync_clears_it() {
    let agent_session_id = AgentSessionId::new();
    let session = active_agent(agent_session_id.clone(), AgentSessionStatus::Active);
    let endpoint = "http://127.0.0.1:37657/mcp".to_owned();
    let workspace = Arc::new(MemoryAgentWorkspace::new(
        session,
        codex_provider_session(),
        CommitBehavior::Accept,
    ));
    let stored = serde_json::json!({
        "schemaVersion": 1,
        "agentSessionId": agent_session_id.as_str(),
        "endpoint": endpoint.clone(),
        "transport": "streamable-http",
        "toolsOnly": true,
        "generatedAt": "2026-10-19T00:00:00Z"
    });
    workspace.seed_mcp_endpoint_context(
        &agent_session_id,
        serde_json::to_string(&stored).expect("fixture context should serialize"),
    );
    let terminal_session_id = SessionId::new();
    let sessions = Arc::new(MemorySessions::new(
        vec![terminal_info(
            terminal_session_id,
            SessionOwner::Agent {
                agent_session_id: agent_session_id.clone(),
            },
            kerminal_core::model::sessions::SessionLifecycle::Running,
        )],
        TEST_SESSION_GENERATION,
        false,
    ));
    let service = agent_service(workspace.clone(), sessions);
    *service.endpoint.write().await = Some(endpoint.clone());

    let before = service
        .target_context(agent_session_id.clone(), 1024, CancellationToken::new())
        .await
        .expect("current endpoint should be queryable");
    let scoped_endpoint = format!("{endpoint}/agents/{}", agent_session_id.as_str());
    assert_eq!(
        before
            .record
            .mcp_endpoint
            .as_ref()
            .and_then(|context| context.endpoint.as_deref()),
        Some(scoped_endpoint.as_str())
    );

    service
        .configure_mcp_endpoint(None, CancellationToken::new())
        .await
        .expect("stop sync should clear a valid endpoint owned by this Agent");

    let saved = workspace
        .mcp_endpoint_context(&agent_session_id)
        .expect("stop sync should commit the endpoint context");
    let saved: serde_json::Value =
        serde_json::from_str(&saved).expect("committed context should be valid JSON");
    assert!(saved["endpoint"].is_null());
}

/// Before recovery, refresh runtime documents with old global addresses/old ports while leaving Session/Provider untouched,
/// keeping both the checkpoint CAS baseline and user configuration content valid.
///
/// @author kongweiguang
#[tokio::test]
async fn resume_refreshes_legacy_runtime_documents_before_cli_start() {
    let agent_session_id = AgentSessionId::new();
    let session = active_agent(agent_session_id.clone(), AgentSessionStatus::Stale);
    let workspace = Arc::new(MemoryAgentWorkspace::new(
        session,
        codex_provider_session(),
        CommitBehavior::Accept,
    ));
    let old_endpoint = "http://127.0.0.1:3000/mcp";
    let new_endpoint = "http://127.0.0.1:40137/mcp";
    workspace.seed_text_document(
        &agent_session_id,
        AgentWorkspaceDocumentKind::CodexConfig,
        format!("# user comment stays\n[mcp_servers.kerminal]\nurl = \"{old_endpoint}\"\n"),
    );
    let old_context = serde_json::json!({
        "schemaVersion": 1,
        "agentSessionId": agent_session_id.as_str(),
        "endpoint": old_endpoint,
        "transport": "streamable-http",
        "toolsOnly": true,
        "generatedAt": "2026-10-19T00:00:00Z"
    });
    workspace.seed_mcp_endpoint_context(
        &agent_session_id,
        serde_json::to_string(&old_context).expect("legacy endpoint context should serialize"),
    );
    let sessions = Arc::new(MemorySessions::new(
        Vec::new(),
        TEST_SESSION_GENERATION,
        false,
    ));
    let service = agent_service(workspace.clone(), sessions.clone());
    *service.endpoint.write().await = Some(new_endpoint.to_owned());

    let resumed = service
        .resume(agent_session_id.clone(), CancellationToken::new())
        .await
        .expect("resume should refresh runtime docs and start the fake CLI");
    assert_eq!(resumed.session.status, AgentSessionStatus::Active);
    assert_eq!(sessions.create_count(), 1);

    let expected = format!("{new_endpoint}/agents/{}", agent_session_id.as_str());
    let codex = workspace
        .text_document(&agent_session_id, AgentWorkspaceDocumentKind::CodexConfig)
        .expect("resume must rewrite provider MCP config");
    let codex = codex
        .parse::<DocumentMut>()
        .expect("refreshed Codex config remains valid TOML");
    assert_eq!(
        codex["mcp_servers"]["kerminal_session"]["url"].as_str(),
        Some(expected.as_str())
    );
    assert!(
        codex["mcp_servers"].get("kerminal").is_none(),
        "resume must remove legacy loopback HTTP kerminal entry to avoid global stdio merge conflict"
    );
    assert!(
        codex.to_string().contains("# user comment stays"),
        "runtime refresh must preserve user content"
    );
    assert!(
        !codex.to_string().contains(old_endpoint),
        "old global endpoint must not survive resume"
    );

    let context = workspace
        .mcp_endpoint_context(&agent_session_id)
        .expect("resume must rewrite endpoint context");
    let context: serde_json::Value =
        serde_json::from_str(&context).expect("refreshed endpoint context is valid JSON");
    assert_eq!(context["endpoint"].as_str(), Some(expected.as_str()));

    let instructions = workspace
        .text_document(
            &agent_session_id,
            AgentWorkspaceDocumentKind::AgentInstructions,
        )
        .expect("resume must rewrite managed instructions");
    assert!(instructions.contains(&expected));
}

/// Context must not be written back while the recovery outcome is undecided; the legacy identity header still provides migration diagnostics and preserves raw content.
///
/// @author kongweiguang
#[tokio::test]
async fn target_context_rejects_legacy_snake_case_context_headers_during_recovery() {
    let agent_session_id = AgentSessionId::new();
    let session = active_agent(agent_session_id.clone(), AgentSessionStatus::Stale);
    let workspace = Arc::new(MemoryAgentWorkspace::new(
        session,
        codex_provider_session(),
        CommitBehavior::Accept,
    ));
    let legacy = serde_json::json!({
        "schema_version": 1,
        "agent_session_id": agent_session_id.as_str(),
        "endpoint": null,
        "transport": "streamable-http",
        "toolsOnly": true,
        "generatedAt": "2026-10-19T00:00:00Z"
    });
    let legacy_contents =
        serde_json::to_string(&legacy).expect("synthetic legacy context should serialize");
    workspace.seed_mcp_endpoint_context(&agent_session_id, legacy_contents.clone());
    let sessions = Arc::new(MemorySessions::new(
        vec![terminal_info(
            SessionId::new(),
            SessionOwner::Agent {
                agent_session_id: agent_session_id.clone(),
            },
            kerminal_core::model::sessions::SessionLifecycle::Running,
        )],
        TEST_SESSION_GENERATION,
        false,
    ));
    let service = agent_service(workspace.clone(), sessions);

    let context = service
        .target_context(agent_session_id.clone(), 1024, CancellationToken::new())
        .await
        .expect("a malformed optional context is reported as a diagnostic");

    assert!(context.record.resume_recovery.is_some());
    assert!(context.record.mcp_endpoint.is_none());
    assert!(context.record.diagnostics.iter().any(|diagnostic| {
        diagnostic.code == "invalidMcpEndpoint"
            && diagnostic.message.contains("one-time data migration")
    }));
    assert_eq!(
        workspace.mcp_endpoint_context(&agent_session_id),
        Some(legacy_contents)
    );
}

/// Deleting a history record only performs a local state transition; it must succeed even when the MCP listener is not started and never rewrite context documents.
///
/// @author kongweiguang
#[tokio::test]
async fn archive_without_mcp_endpoint_keeps_history_and_workspace_context() {
    let agent_session_id = AgentSessionId::new();
    let session = active_agent(agent_session_id.clone(), AgentSessionStatus::Stale);
    let workspace = Arc::new(MemoryAgentWorkspace::new(
        session,
        codex_provider_session(),
        CommitBehavior::Accept,
    ));
    let endpoint_context = serde_json::json!({
        "schemaVersion": 1,
        "agentSessionId": agent_session_id.as_str(),
        "endpoint": TEST_AGENT_ENDPOINT,
        "transport": "streamable-http",
        "toolsOnly": true,
        "generatedAt": "2026-10-19T00:00:00Z"
    });
    let endpoint_context = serde_json::to_string(&endpoint_context)
        .expect("fixture endpoint context should serialize");
    workspace.seed_mcp_endpoint_context(&agent_session_id, endpoint_context.clone());
    let sessions = Arc::new(MemorySessions::new(
        Vec::new(),
        TEST_SESSION_GENERATION,
        false,
    ));
    let service = agent_service(workspace.clone(), sessions);
    assert!(
        service.endpoint().await.is_err(),
        "fixture must start without a published MCP endpoint"
    );

    let archived = service
        .archive(agent_session_id.clone(), CancellationToken::new())
        .await
        .expect("deleting a history record must not require the MCP listener");

    assert_eq!(archived.session.status, AgentSessionStatus::Archived);
    assert!(archived.terminal.is_none());
    assert_eq!(
        workspace.stored_session(&agent_session_id).status,
        AgentSessionStatus::Archived,
        "archive must persist the terminal-free state"
    );
    assert_eq!(
        workspace.mcp_endpoint_context(&agent_session_id),
        Some(endpoint_context),
        "archive must leave retained workspace context documents untouched"
    );
}

/// Legacy scoped endpoints still fail closed before migration; stopping sync must not bypass validation and overwrite the original document.
///
/// @author kongweiguang
#[tokio::test]
async fn stop_sync_preserves_an_unmigrated_scoped_endpoint_for_recovery() {
    let agent_session_id = AgentSessionId::new();
    let other_agent_session_id = AgentSessionId::new();
    let session = active_agent(agent_session_id.clone(), AgentSessionStatus::Active);
    let endpoint = format!("http://127.0.0.1:37657/mcp/agents/{other_agent_session_id}");
    let workspace = Arc::new(MemoryAgentWorkspace::new(
        session,
        codex_provider_session(),
        CommitBehavior::Accept,
    ));
    let stored = serde_json::json!({
        "schemaVersion": 1,
        "agentSessionId": agent_session_id.as_str(),
        "endpoint": endpoint.clone(),
        "transport": "streamable-http",
        "toolsOnly": true,
        "generatedAt": "2026-10-19T00:00:00Z"
    });
    workspace.seed_mcp_endpoint_context(
        &agent_session_id,
        serde_json::to_string(&stored).expect("fixture context should serialize"),
    );
    let sessions = Arc::new(MemorySessions::new(
        vec![terminal_info(
            SessionId::new(),
            SessionOwner::Agent {
                agent_session_id: agent_session_id.clone(),
            },
            kerminal_core::model::sessions::SessionLifecycle::Running,
        )],
        TEST_SESSION_GENERATION,
        false,
    ));
    let service = agent_service(workspace.clone(), sessions);

    assert!(
        service
            .configure_mcp_endpoint(None, CancellationToken::new())
            .await
            .is_err()
    );
    let saved = workspace
        .mcp_endpoint_context(&agent_session_id)
        .expect("invalid endpoint context must remain available for repair");
    let saved: serde_json::Value =
        serde_json::from_str(&saved).expect("retained context should remain valid JSON");
    assert_eq!(saved["endpoint"].as_str(), Some(endpoint.as_str()));
}

/// Config reads do not participate in path selection for builtin provider resume; the test fails closed on unexpected access.
struct UnusedConfigurationRepository;

#[async_trait]
impl SettingsRepository for UnusedConfigurationRepository {
    /// Recovery cases use provider.toml snapshots and never read the current selected launcher settings.
    async fn load_settings(&self) -> AppResult<VersionedSettings> {
        Ok(VersionedSettings {
            settings: SettingsSnapshot::default(),
            revision: None,
        })
    }

    /// This use case only reads configuration; no test fake may forge settings-save success.
    async fn save_settings(
        &self,
        _settings: SettingsSnapshot,
        _expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedSettings> {
        unused_port()
    }
}

#[async_trait]
impl ConfigurationRepository for UnusedConfigurationRepository {
    /// Only satisfies PreferencesService construction constraints; this recovery path never changes configuration state.
    fn recovery_state(&self) -> ConfigurationRecoveryState {
        ConfigurationRecoveryState {
            mode: ConfigurationMode::ReadWrite,
            issues: Vec::new(),
        }
    }

    /// This test never reads file-based settings.
    async fn read(&self, _path: ConfigDocumentPath) -> AppResult<Option<ConfigDocument>> {
        unused_port()
    }

    /// This test never writes formal configuration files.
    async fn write(
        &self,
        _path: ConfigDocumentPath,
        _source: String,
        _expected_revision: Option<ConfigRevision>,
    ) -> AppResult<ConfigRevision> {
        unused_port()
    }

    /// Keep the default guide state; the settings guide is not part of Agent recovery tests.
    fn configuration_guide_status(&self) -> ConfigurationGuideStatus {
        ConfigurationGuideStatus::Current
    }
}

struct MemorySessions {
    sessions: Mutex<Vec<kerminal_core::model::sessions::SessionInfo>>,
    snapshots: Mutex<HashMap<SessionId, String>>,
    create_count: AtomicUsize,
    created_session_ids: Mutex<Vec<SessionId>>,
    generation: u64,
    writes: AtomicUsize,
    written_text: Mutex<Vec<String>>,
    writer_unknown: bool,
}

impl MemorySessions {
    /// Pin the live owner and generation, recording commit counts to the single Agent writer.
    ///
    /// @author kongweiguang
    fn new(
        sessions: Vec<kerminal_core::model::sessions::SessionInfo>,
        generation: u64,
        writer_unknown: bool,
    ) -> Self {
        Self {
            sessions: Mutex::new(sessions),
            snapshots: Mutex::new(HashMap::new()),
            create_count: AtomicUsize::new(0),
            created_session_ids: Mutex::new(Vec::new()),
            generation,
            writes: AtomicUsize::new(0),
            written_text: Mutex::new(Vec::new()),
            writer_unknown,
        }
    }

    /// Return the single Agent writer call count, verifying the rejection path never reached the input boundary.
    fn write_count(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }

    /// Return the exact confirmation text received by the writer, locking that multiline content was not rewritten by the application layer.
    fn submitted_text(&self) -> Vec<String> {
        self.written_text
            .lock()
            .expect("Agent writer test mutex should not be poisoned")
            .clone()
    }

    /// Return the real PTY manager create call count, verifying no provider side effects before prepare.
    ///
    /// @author kongweiguang
    fn create_count(&self) -> usize {
        self.create_count.load(Ordering::SeqCst)
    }

    /// Return IDs accepted by the tested session adapter, locking checkpoint and PTY use the same pre-allocated identity.
    ///
    /// @author kongweiguang
    fn created_session_ids(&self) -> Vec<SessionId> {
        self.created_session_ids
            .lock()
            .expect("Agent session test mutex should not be poisoned")
            .clone()
    }

    /// Configure readable plain-text output for target-context cases; unconfigured sessions still use unused_port,
    /// ensuring legacy cases never misread the default empty snapshot because of the new fake capability.
    ///
    /// @author kongweiguang
    fn set_snapshot_text(&self, session_id: &SessionId, text: &str) {
        self.snapshots
            .lock()
            .expect("Agent snapshot test mutex should not be poisoned")
            .insert(session_id.clone(), text.to_owned());
    }

    /// Change the lifecycle of a registered terminal, covering real service branches where the Agent CLI is not Running or the explicit target has exited.
    ///
    /// @author kongweiguang
    fn set_lifecycle(&self, session_id: &SessionId, lifecycle: SessionLifecycle) {
        let mut sessions = self
            .sessions
            .lock()
            .expect("Agent session test mutex should not be poisoned");
        let session = sessions
            .iter_mut()
            .find(|session| &session.session_id == session_id)
            .expect("fixture terminal should exist");
        session.lifecycle = lifecycle;
    }

    /// Remove the terminal to simulate an explicit target no longer existing; the real service must return not_found, never falling back to preferred A.
    ///
    /// @author kongweiguang
    fn remove(&self, session_id: &SessionId) {
        self.sessions
            .lock()
            .expect("Agent session test mutex should not be poisoned")
            .retain(|session| &session.session_id != session_id);
    }
}

#[async_trait]
impl SessionService for MemorySessions {
    /// Existing session cases never create another transport through this fake port.
    async fn create(
        &self,
        _request: CreateSessionRequest,
    ) -> AppResult<kerminal_core::model::sessions::SessionInfo> {
        unused_port()
    }

    /// The real resume path creates the unique Agent owner here and returns bounded test terminal information.
    ///
    /// @author kongweiguang
    async fn create_cancellable(
        &self,
        request: CreateSessionRequest,
        cancellation: CancellationToken,
    ) -> AppResult<kerminal_core::model::sessions::SessionInfo> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("Agent resume fixture was cancelled"));
        }
        let session = kerminal_core::model::sessions::SessionInfo {
            session_id: SessionId::new(),
            target: request.target,
            owner: request.owner,
            size: request.size,
            lifecycle: kerminal_core::model::sessions::SessionLifecycle::Running,
            exit_status: None,
        };
        self.create_count.fetch_add(1, Ordering::SeqCst);
        self.created_session_ids
            .lock()
            .expect("Agent session test mutex should not be poisoned")
            .push(session.session_id.clone());
        self.sessions
            .lock()
            .expect("Agent session test mutex should not be poisoned")
            .push(session.clone());
        Ok(session)
    }

    /// Accept only the exact pre-allocated session ID, making the fake cover the marker-before-PTY ownership contract.
    ///
    /// @author kongweiguang
    async fn create_with_session_id(
        &self,
        request: CreateSessionRequest,
        session_id: SessionId,
        cancellation: CancellationToken,
    ) -> AppResult<kerminal_core::model::sessions::SessionInfo> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("Agent resume fixture was cancelled"));
        }
        let session = kerminal_core::model::sessions::SessionInfo {
            session_id: session_id.clone(),
            target: request.target,
            owner: request.owner,
            size: request.size,
            lifecycle: kerminal_core::model::sessions::SessionLifecycle::Running,
            exit_status: None,
        };
        self.create_count.fetch_add(1, Ordering::SeqCst);
        self.created_session_ids
            .lock()
            .expect("Agent session test mutex should not be poisoned")
            .push(session_id);
        self.sessions
            .lock()
            .expect("Agent session test mutex should not be poisoned")
            .push(session.clone());
        Ok(session)
    }

    /// Endpoint and Agent use cases only query the fixed live session list.
    async fn list(
        &self,
        filter: SessionFilter,
    ) -> AppResult<Vec<kerminal_core::model::sessions::SessionInfo>> {
        let sessions = self
            .sessions
            .lock()
            .expect("Agent session test mutex should not be poisoned")
            .clone();
        Ok(sessions
            .into_iter()
            .filter(|session| {
                filter
                    .owner
                    .as_ref()
                    .is_none_or(|owner| &session.owner == owner)
                    && filter
                        .target
                        .as_ref()
                        .is_none_or(|target| &session.target == target)
            })
            .collect())
    }

    /// This use case never reads process PID or shell integration metadata.
    async fn runtime_metadata(&self, _session_id: SessionId) -> AppResult<SessionRuntimeMetadata> {
        unused_port()
    }

    /// This test never writes to terminals via raw bytes.
    async fn write(&self, _session_id: SessionId, _bytes: Vec<u8>) -> AppResult<()> {
        unused_port()
    }

    /// A mismatched UI input channel cannot impersonate an Agent confirmation submission.
    async fn write_input(
        &self,
        _session_id: SessionId,
        _event: TerminalInputEvent,
    ) -> AppResult<()> {
        unused_port()
    }

    /// UI command-line submission must pass binding and generation admission; this fake does not model that production write boundary.
    ///
    /// @author kongweiguang
    async fn submit_ui_command_line(
        &self,
        _request: UiCommandLineRequest,
    ) -> AppResult<TerminalCommandContext> {
        Err(AppError::unsupported(
            "UI command-line submission is unavailable for this fake",
        ))
    }

    /// Application orchestration never changes terminal dimensions.
    async fn resize(&self, _session_id: SessionId, _size: TerminalSize) -> AppResult<()> {
        unused_port()
    }

    /// This test never constructs GPUI render snapshots.
    async fn render_snapshot(
        &self,
        _session_id: SessionId,
        _request: RenderSnapshotRequest,
    ) -> AppResult<RenderSnapshot> {
        unused_port()
    }

    /// This test never changes terminal colors.
    async fn set_palette(
        &self,
        _session_id: SessionId,
        _palette: TerminalPalette,
    ) -> AppResult<()> {
        unused_port()
    }

    /// This test never changes scrollback limits.
    async fn set_scrollback_limit(
        &self,
        _session_id: SessionId,
        _lines: usize,
    ) -> AppResult<usize> {
        unused_port()
    }

    /// Only explicitly configured terminals return plain text, allowing the real target_context to read A snapshot;
    /// unconfigured legacy cases keep using unused_port, avoiding silently changing existing failure semantics.
    ///
    /// @author kongweiguang
    async fn plaintext_snapshot(
        &self,
        session_id: SessionId,
        _request: PlainTextSnapshotRequest,
    ) -> AppResult<PlainTextSnapshot> {
        let text = self
            .snapshots
            .lock()
            .expect("Agent snapshot test mutex should not be poisoned")
            .get(&session_id)
            .cloned();
        let Some(text) = text else {
            return unused_port();
        };
        let line_count = text.lines().count();
        Ok(PlainTextSnapshot {
            session_id,
            text,
            first_line: 0,
            line_count,
            total_scrollback_lines: line_count,
            truncated: false,
        })
    }

    /// This test never scrolls the terminal viewport.
    async fn scroll(&self, _session_id: SessionId, _request: ScrollRequest) -> AppResult<()> {
        unused_port()
    }

    /// This fake maintains no visible terminal viewport, preventing the test from mistaking plain scrolling for bound scrolling.
    ///
    /// @author kongweiguang
    async fn scroll_ui(
        &self,
        _binding: kerminal_core::sessions::UiSessionBinding,
        _request: ScrollRequest,
    ) -> AppResult<()> {
        unused_port()
    }

    /// This test never changes text selection.
    async fn set_selection(
        &self,
        _session_id: SessionId,
        _selection: Option<TerminalSelection>,
    ) -> AppResult<()> {
        unused_port()
    }

    /// This test never extracts current selection text.
    async fn selected_text(&self, _session_id: SessionId) -> AppResult<Option<String>> {
        unused_port()
    }

    /// This test never searches scrollback.
    async fn search(
        &self,
        _session_id: SessionId,
        _request: TerminalSearchRequest,
    ) -> AppResult<TerminalSearchResult> {
        unused_port()
    }

    /// This use case never reconnects remote sessions.
    async fn reconnect_cancellable(
        &self,
        _session_id: SessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<kerminal_core::model::sessions::SessionInfo> {
        unused_port()
    }

    /// Agent session closing is outside the scope of lifecycle tests.
    async fn close(&self, _session_id: SessionId) -> AppResult<()> {
        unused_port()
    }

    /// This test never triggers terminal cleanup with a deadline.
    async fn close_until(
        &self,
        _session_id: SessionId,
        _deadline: SessionDeadline,
    ) -> AppResult<()> {
        unused_port()
    }

    /// This test never closes application-level terminal sets.
    async fn close_all(&self) -> AppResult<()> {
        unused_port()
    }

    /// This test never runs the session watch consumption loop.
    async fn subscribe(&self, _session_id: SessionId) -> AppResult<SessionSubscription> {
        unused_port()
    }

    /// This test never executes another class of managed shell command.
    async fn execute_shell_command(
        &self,
        _request: ShellCommandRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<ShellCommandOutcome> {
        unused_port()
    }

    /// Provide a real command-chunk query boundary with session generation for Agent use-case verification.
    async fn command_block_snapshot(
        &self,
        session_id: SessionId,
        _cancellation: &CancellationToken,
    ) -> AppResult<CommandBlockSnapshot> {
        Ok(CommandBlockSnapshot {
            session_id,
            session_generation: self.generation,
            revision: 1,
            blocks: Vec::new(),
        })
    }

    /// Count submissions only after application completes state verification; unknown ACK returns a typed error and is never replayed inside the service.
    async fn write_agent_submission(
        &self,
        request: kerminal_core::sessions::AgentTerminalSubmissionRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<TerminalWriteReceipt> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.written_text
            .lock()
            .expect("Agent writer test mutex should not be poisoned")
            .push(request.text.clone());
        if self.writer_unknown {
            return Err(AppError::outcome_unknown(
                "simulated terminal write ACK loss",
            ));
        }
        Ok(TerminalWriteReceipt {
            acknowledged_bytes: request.text.len(),
            admission: None,
        })
    }
}

/// Construct an isolated Agent with explicit global ownership in the current format, reading neither CLI nor user configuration on the machine.
///
/// @author kongweiguang
fn active_agent(agent_session_id: AgentSessionId, status: AgentSessionStatus) -> AgentSession {
    let session_root = format!("C:/fixture/agents/sessions/{}", agent_session_id);
    let launch = kerminal_core::model::agents::AgentSessionLaunch {
        command_label: "Codex".to_owned(),
        shell: "codex".to_owned(),
        args: Vec::new(),
        cwd: session_root.clone(),
    };
    AgentSession::restore(
        1,
        agent_session_id,
        AgentProvider::Codex,
        None,
        "test agent".to_owned(),
        "2026-10-17T00:00:00Z".to_owned(),
        "2026-10-17T00:00:00Z".to_owned(),
        status,
        "C:/fixture/.kerminal".to_owned(),
        session_root,
        launch,
        Some(AgentSessionScope::Global),
        None,
    )
    .expect("Agent fixture must satisfy the domain invariants")
}

/// Pin valid recovery metadata for builtin Codex, avoiding parsing current selected/custom configuration.
fn codex_provider_session() -> AgentProviderSession {
    AgentProviderSession {
        schema_version: 1,
        provider: AgentProvider::Codex,
        provider_session_id: None,
        resume_command: Some("codex resume --last".to_owned()),
        resume_supported: true,
        last_resume_at: None,
    }
}

/// Provide a provider file snapshot matching the original launch definition for Custom history.
///
/// @author kongweiguang
fn custom_provider_session() -> AgentProviderSession {
    AgentProviderSession {
        schema_version: 1,
        provider: AgentProvider::Custom,
        provider_session_id: Some("old-custom-session".to_owned()),
        resume_command: Some("custom-agent --continue old-custom-session".to_owned()),
        resume_supported: true,
        last_resume_at: Some("2026-10-16T00:00:00Z".to_owned()),
    }
}

/// Construct an independently derivable Custom history without touching real CLI or user installation paths.
///
/// @author kongweiguang
fn custom_history_agent(agent_session_id: AgentSessionId) -> AgentSession {
    let session_root = format!("C:/fixture/.kerminal/agents/sessions/{agent_session_id}");
    AgentSession::restore(
        1,
        agent_session_id.clone(),
        AgentProvider::Custom,
        Some(
            AgentLauncherKey::new(
                format!("custom:{}", agent_session_id.as_str()),
                AgentProvider::Custom,
            )
            .expect("canonical fixture ID produces a valid custom key"),
        ),
        "custom history".to_owned(),
        "2026-10-17T00:00:00Z".to_owned(),
        "2026-10-17T00:00:00Z".to_owned(),
        AgentSessionStatus::Archived,
        "C:/fixture/.kerminal".to_owned(),
        session_root.clone(),
        kerminal_core::model::agents::AgentSessionLaunch {
            command_label: "Custom CLI".to_owned(),
            shell: "C:/fixture/bin/custom-agent.cmd".to_owned(),
            args: vec!["--profile".to_owned(), "review".to_owned()],
            cwd: session_root,
        },
        Some(AgentSessionScope::Global),
        Some(AgentTargetBinding::unbound(2)),
    )
    .expect("custom history fixture must satisfy domain invariants")
}

/// Pin legacy scope and target identity after restore validation, preventing tests from bypassing domain invariants.
///
/// @author kongweiguang
fn agent_with_history_binding(
    agent_session_id: AgentSessionId,
    status: AgentSessionStatus,
    target: AgentTargetBinding,
) -> AgentSession {
    let base = active_agent(agent_session_id, status);
    AgentSession::restore(
        base.schema_version,
        base.agent_session_id,
        base.agent_id,
        base.launcher_key,
        base.title,
        base.created_at,
        base.updated_at,
        base.status,
        base.workspace_root,
        base.session_root,
        base.launch,
        Some(AgentSessionScope::Global),
        Some(target),
    )
    .expect("history binding fixture must satisfy domain invariants")
}

/// Construct a stale target usable for history filtering; it serves only as a stable identity and requires no active terminal.
///
/// @author kongweiguang
fn stale_target(reference: &str) -> AgentTargetBinding {
    let mut binding = AgentTargetBinding::unbound(3);
    binding.terminal_session_id = Some(SessionId::new());
    binding.target_ref = Some(reference.to_owned());
    binding.live_status = kerminal_core::model::agents::AgentTargetLiveStatus::Stale;
    binding
}

/// Create a service used only for recovery and send cases, keeping workspace/session ports in isolated memory.
fn agent_service(
    workspace: Arc<MemoryAgentWorkspace>,
    sessions: Arc<MemorySessions>,
) -> AgentSessionService {
    let preferences = Arc::new(PreferencesService::new(Arc::new(
        UnusedConfigurationRepository,
    )));
    AgentSessionService::new(sessions, workspace, preferences)
}

/// Build terminal records with explicit owner, lifecycle, and target, preventing tests from bypassing identity fields.
fn terminal_info(
    session_id: SessionId,
    owner: SessionOwner,
    lifecycle: kerminal_core::model::sessions::SessionLifecycle,
) -> kerminal_core::model::sessions::SessionInfo {
    kerminal_core::model::sessions::SessionInfo {
        session_id,
        target: SessionTarget::Local(LocalSessionTarget {
            program: OsString::from("codex"),
            args: Vec::new(),
            working_directory: Some(PathBuf::from("C:/fixture/agents/sessions")),
            environment: BTreeMap::new(),
        }),
        owner,
        size: TerminalSize::default(),
        lifecycle,
        exit_status: None::<SessionExitStatus>,
    }
}

/// Create an online Agent writer fixture with controllable generation and no pending recovery initially.
fn submission_fixture(
    status: AgentSessionStatus,
    owner_matches: bool,
    generation: u64,
    writer_unknown: bool,
) -> (
    AgentSessionService,
    Arc<MemorySessions>,
    AgentSessionId,
    SessionId,
) {
    let agent_session_id = AgentSessionId::new();
    let terminal_session_id = SessionId::new();
    let terminal_owner = SessionOwner::Agent {
        agent_session_id: if owner_matches {
            agent_session_id.clone()
        } else {
            AgentSessionId::new()
        },
    };
    let workspace = Arc::new(MemoryAgentWorkspace::new(
        active_agent(agent_session_id.clone(), status),
        codex_provider_session(),
        CommitBehavior::Accept,
    ));
    let sessions = Arc::new(MemorySessions::new(
        vec![terminal_info(
            terminal_session_id.clone(),
            terminal_owner,
            kerminal_core::model::sessions::SessionLifecycle::Running,
        )],
        generation,
        writer_unknown,
    ));
    (
        agent_service(workspace, sessions.clone()),
        sessions,
        agent_session_id,
        terminal_session_id,
    )
}

/// Generate directly submittable multiline text requests, pinning AgentId, TerminalId, and preview generation.
fn submission_request(
    agent_session_id: AgentSessionId,
    terminal_session_id: SessionId,
    generation: u64,
    text: &str,
) -> SendAgentCommandRequest {
    SendAgentCommandRequest {
        agent_session_id,
        terminal_session_id,
        expected_session_generation: generation,
        text: text.to_owned(),
    }
}

/// Mark application ports this test never calls, failing immediately if reached unexpectedly.
///
/// @author kongweiguang
fn unused_port<T>() -> AppResult<T> {
    Err(AppError::unsupported("unused Agent submission test port"))
}

/// After a CAS conflict, old session and new CLI coexist so submission must be blocked; only after full readback may the same owner submit once.
///
/// @author kongweiguang
#[tokio::test]
async fn pending_resume_blocks_then_readback_allows_one_exact_submission() {
    let agent_session_id = AgentSessionId::new();
    let workspace = Arc::new(MemoryAgentWorkspace::new(
        active_agent(agent_session_id.clone(), AgentSessionStatus::Active),
        codex_provider_session(),
        CommitBehavior::ConflictWithoutCommit,
    ));
    let sessions = Arc::new(MemorySessions::new(
        Vec::new(),
        TEST_SESSION_GENERATION,
        false,
    ));
    let service = agent_service(workspace.clone(), sessions.clone());
    *service.endpoint.write().await = Some(TEST_AGENT_ENDPOINT.to_owned());

    let resumed = service
        .resume(agent_session_id.clone(), CancellationToken::new())
        .await
        .expect("resume keeps the created CLI owner after a workspace CAS conflict");
    let terminal_session_id = resumed
        .terminal
        .expect("resumed CLI remains attached to the real owner")
        .session_id;
    assert_eq!(
        service
            .pending_resume(&agent_session_id)
            .await
            .expect("same resume attempt remains pending")
            .create_admission
            .state(),
        CreateAdmission::MayHaveStarted,
        "only an admitted create can reconcile a running owner"
    );
    assert_eq!(
        sessions.created_session_ids(),
        vec![terminal_session_id.clone()],
        "the PTY must use the ID reserved in the durable checkpoint"
    );
    assert_eq!(
        workspace
            .resume_checkpoint(&agent_session_id)
            .expect("pending marker remains durable")
            .checkpoint
            .terminal_session_id,
        terminal_session_id
    );
    assert_eq!(
        resumed
            .resume_recovery
            .as_ref()
            .map(|recovery| recovery.status),
        Some(AgentResumeRecoveryStatus::Pending)
    );

    let rename_error = service
        .rename_title(
            RenameAgentSessionTitleRequest {
                agent_session_id: agent_session_id.clone(),
                expected_title: resumed.session.title.clone(),
                title: "must wait for readback".to_owned(),
            },
            CancellationToken::new(),
        )
        .await
        .expect_err("pending recovery must freeze session metadata writes");
    assert_eq!(rename_error.public_code(), PublicErrorCode::Conflict);
    let binding_error = service
        .bind_preferred_target(
            agent_session_id.clone(),
            AgentTargetBinding::unbound(1),
            CancellationToken::new(),
        )
        .await
        .expect_err("pending recovery must freeze target rebinding");
    assert_eq!(binding_error.public_code(), PublicErrorCode::Conflict);

    let text = "show status\nready\tconfirmed";
    let pending = service
        .send_command_block_text(
            submission_request(
                agent_session_id.clone(),
                terminal_session_id.clone(),
                TEST_SESSION_GENERATION,
                text,
            ),
            CancellationToken::new(),
        )
        .await
        .expect_err("unconfirmed resume must block Agent input");
    assert_eq!(pending.public_code(), PublicErrorCode::OutcomeUnknown);
    assert_eq!(sessions.write_count(), 0);

    let reconciled = service
        .reconcile_resume(agent_session_id.clone(), CancellationToken::new())
        .await
        .expect("readback should retry only the original workspace transaction");
    assert!(reconciled.resume_recovery.is_none());
    assert_eq!(
        reconciled
            .terminal
            .as_ref()
            .expect("reconciliation must retain the exact owner")
            .session_id,
        terminal_session_id
    );
    assert_eq!(
        sessions
            .list(SessionFilter::default())
            .await
            .expect("live Agent sessions should remain readable")
            .len(),
        1,
        "reconciliation must not create another CLI terminal"
    );
    assert!(service.pending_resume(&agent_session_id).await.is_none());

    let receipt = service
        .send_command_block_text(
            submission_request(
                agent_session_id.clone(),
                terminal_session_id,
                TEST_SESSION_GENERATION,
                text,
            ),
            CancellationToken::new(),
        )
        .await
        .expect("only the confirmed original Agent owner may submit after reconciliation");
    assert_eq!(receipt.acknowledged_bytes, text.len());
    assert_eq!(sessions.write_count(), 1);
    assert_eq!(sessions.submitted_text(), vec![text.to_owned()]);
    assert!(service.pending_resume(&agent_session_id).await.is_none());
}

/// A readback cancellation after the disk write was ACKed must return an owner pending verification; never disguise a genuinely started session as cancel success.
///
/// @author kongweiguang
#[tokio::test]
async fn post_commit_readback_cancellation_retains_owner_until_explicit_reconciliation() {
    let id = AgentSessionId::new();
    let workspace = Arc::new(MemoryAgentWorkspace::new(
        active_agent(id.clone(), AgentSessionStatus::Stale),
        codex_provider_session(),
        CommitBehavior::AcceptThenReadCancelled,
    ));
    let sessions = Arc::new(MemorySessions::new(
        Vec::new(),
        TEST_SESSION_GENERATION,
        false,
    ));
    let service = agent_service(workspace.clone(), sessions.clone());
    *service.endpoint.write().await = Some(TEST_AGENT_ENDPOINT.to_owned());

    let resumed = service
        .resume(id.clone(), CancellationToken::new())
        .await
        .expect("an ACKed resume cannot become a cancellation-only result");
    let owner = resumed
        .terminal
        .expect("the ACKed CLI owner remains visible")
        .session_id;
    assert_eq!(
        resumed.resume_recovery.map(|recovery| recovery.status),
        Some(AgentResumeRecoveryStatus::Unknown)
    );
    assert_eq!(
        workspace.stored_session(&id).status,
        AgentSessionStatus::Active
    );

    let checked = service
        .reconcile_resume(id.clone(), CancellationToken::new())
        .await
        .expect("readback can confirm the already committed transaction");
    assert!(checked.resume_recovery.is_none());
    assert_eq!(
        checked.terminal.expect("same CLI remains owned").session_id,
        owner
    );
    assert!(service.pending_resume(&id).await.is_none());
    assert_eq!(
        sessions
            .list(SessionFilter::default())
            .await
            .expect("read live owners")
            .len(),
        1,
        "reconciliation must never create another CLI"
    );
}

/// When the original owner stopped and no Running owner proof exists, stay Unknown; no recovery entry may launch a second CLI.
///
/// @author kongweiguang
#[tokio::test]
async fn stopped_pending_owner_reconciles_without_starting_another_cli() {
    let id = AgentSessionId::new();
    let workspace = Arc::new(MemoryAgentWorkspace::new(
        active_agent(id.clone(), AgentSessionStatus::Active),
        codex_provider_session(),
        CommitBehavior::ConflictWithoutCommit,
    ));
    let sessions = Arc::new(MemorySessions::new(
        Vec::new(),
        TEST_SESSION_GENERATION,
        false,
    ));
    let service = agent_service(workspace.clone(), sessions.clone());
    *service.endpoint.write().await = Some(TEST_AGENT_ENDPOINT.to_owned());
    let pending = service
        .resume(id.clone(), CancellationToken::new())
        .await
        .expect("conflict retains original CLI owner");
    let owner = pending.terminal.expect("original owner").session_id;
    sessions.sessions.lock().expect("session registry")[0].lifecycle = SessionLifecycle::Exited;

    let checked = service
        .reconcile_resume(id.clone(), CancellationToken::new())
        .await
        .expect("stopped owner leaves the durable transaction unresolved");
    assert_eq!(
        checked
            .resume_recovery
            .as_ref()
            .map(|recovery| (recovery.status, recovery.terminal_session_id.clone())),
        Some((AgentResumeRecoveryStatus::Unknown, owner.clone()))
    );
    assert_eq!(checked.session.status, AgentSessionStatus::Active);
    assert_eq!(
        checked.terminal.expect("history owner remains").session_id,
        owner
    );
    assert_eq!(sessions.sessions.lock().expect("session registry").len(), 1);
    assert!(matches!(
        workspace.stored_provider(&id),
        AgentProviderSessionStatus::Available(provider) if provider.last_resume_at.is_none()
    ));
    assert!(workspace.resume_checkpoint(&id).is_some());

    let resumed = service
        .resume(id.clone(), CancellationToken::new())
        .await
        .expect("explicit resume also honors the unresolved checkpoint");
    assert_eq!(
        resumed
            .resume_recovery
            .as_ref()
            .map(|recovery| recovery.status),
        Some(AgentResumeRecoveryStatus::Unknown)
    );
    assert_eq!(
        resumed.terminal.expect("historical owner").session_id,
        owner
    );
    assert_eq!(sessions.create_count(), 1);
    assert!(workspace.resume_checkpoint(&id).is_some());
}

/// Never open a PTY when Prepare is rejected or ACK is unknown; an unknown marker must block subsequent normal resume.
///
/// @author kongweiguang
#[tokio::test]
async fn resume_prepare_failure_or_unknown_never_creates_a_terminal() {
    for behavior in [
        PrepareBehavior::ErrorWithoutWrite,
        PrepareBehavior::UnknownAfterWrite,
    ] {
        let id = AgentSessionId::new();
        let workspace = Arc::new(MemoryAgentWorkspace::new(
            active_agent(id.clone(), AgentSessionStatus::Active),
            codex_provider_session(),
            CommitBehavior::Accept,
        ));
        workspace.set_next_prepare(behavior);
        let sessions = Arc::new(MemorySessions::new(
            Vec::new(),
            TEST_SESSION_GENERATION,
            false,
        ));
        let service = agent_service(workspace.clone(), sessions.clone());
        *service.endpoint.write().await = Some(TEST_AGENT_ENDPOINT.to_owned());

        let error = service
            .resume(id.clone(), CancellationToken::new())
            .await
            .expect_err("prepare has to complete before any PTY provider open");
        assert_eq!(sessions.create_count(), 0);
        assert!(sessions.created_session_ids().is_empty());
        match behavior {
            PrepareBehavior::ErrorWithoutWrite => {
                assert_eq!(error.public_code(), PublicErrorCode::Conflict);
                assert!(workspace.resume_checkpoint(&id).is_none());
            }
            PrepareBehavior::UnknownAfterWrite => {
                assert_eq!(error.public_code(), PublicErrorCode::OutcomeUnknown);
                let marker = workspace
                    .resume_checkpoint(&id)
                    .expect("unknown prepare ACK keeps durable marker");
                assert_eq!(
                    marker.checkpoint.phase,
                    AgentResumeCheckpointPhase::Prepared
                );
                let blocked = service
                    .resume(id.clone(), CancellationToken::new())
                    .await
                    .expect("unknown marker projects as unresolved instead of reopening CLI");
                assert_eq!(
                    blocked
                        .resume_recovery
                        .as_ref()
                        .map(|recovery| recovery.status),
                    Some(AgentResumeRecoveryStatus::Unknown)
                );
                assert_eq!(sessions.create_count(), 0);
                assert_eq!(workspace.resume_checkpoint(&id), Some(marker));
            }
            PrepareBehavior::Accept | PrepareBehavior::AcceptThenCancelCaller => {
                unreachable!("test only injects non-accept behavior")
            }
        }
    }
}

/// Cancellation after prepare keeps NotAdmitted; explicit verification only cleans the original transaction, and later explicit user continuation launches the CLI.
///
/// @author kongweiguang
#[tokio::test]
async fn resume_cancellation_after_prepare_clears_before_explicit_retry() {
    let id = AgentSessionId::new();
    let workspace = Arc::new(MemoryAgentWorkspace::new(
        active_agent(id.clone(), AgentSessionStatus::Active),
        codex_provider_session(),
        CommitBehavior::Accept,
    ));
    workspace.set_next_prepare(PrepareBehavior::AcceptThenCancelCaller);
    let caller = CancellationToken::new();
    workspace.cancel_caller_after_next_prepare(caller.clone());
    let sessions = Arc::new(MemorySessions::new(
        Vec::new(),
        TEST_SESSION_GENERATION,
        false,
    ));
    let service = agent_service(workspace.clone(), sessions.clone());
    *service.endpoint.write().await = Some(TEST_AGENT_ENDPOINT.to_owned());

    let error = service
        .resume(id.clone(), caller)
        .await
        .expect_err("cancellation after prepare must not cross the PTY admission boundary");
    assert_eq!(error.public_code(), PublicErrorCode::Cancelled);
    assert_eq!(sessions.create_count(), 0);
    let marker = workspace
        .resume_checkpoint(&id)
        .expect("Prepared marker remains durable");
    assert_eq!(
        marker.checkpoint.phase,
        AgentResumeCheckpointPhase::Prepared
    );
    assert_eq!(
        service
            .pending_resume(&id)
            .await
            .expect("RAM attempt retained")
            .create_admission
            .state(),
        CreateAdmission::NotAdmitted
    );

    let historical_owner = SessionId::new();
    sessions
        .sessions
        .lock()
        .expect("session registry")
        .push(terminal_info(
            historical_owner.clone(),
            SessionOwner::Agent {
                agent_session_id: id.clone(),
            },
            SessionLifecycle::Exited,
        ));
    let checked = service
        .reconcile_resume(id.clone(), CancellationToken::new())
        .await
        .expect("reconcile confirms unchanged bases and absence without opening a CLI");
    assert!(checked.resume_recovery.is_none());
    assert!(workspace.resume_checkpoint(&id).is_none());
    assert!(service.pending_resume(&id).await.is_none());
    assert_eq!(sessions.create_count(), 0);

    sessions.sessions.lock().expect("session registry").clear();
    let resumed = service
        .resume(id.clone(), CancellationToken::new())
        .await
        .expect("a separate explicit resume may create after prestart cleanup");
    assert!(resumed.resume_recovery.is_none());
    assert_eq!(sessions.create_count(), 1);
    assert_eq!(sessions.created_session_ids().len(), 1);
    assert_ne!(sessions.created_session_ids()[0], historical_owner);
}
/// Any baseline change of Session or provider blocks cleanup of the NotAdmitted checkpoint.
///
/// @author kongweiguang
#[tokio::test]
async fn not_admitted_reconciliation_rejects_each_changed_base_revision() {
    for changed_session in [true, false] {
        let id = AgentSessionId::new();
        let workspace = Arc::new(MemoryAgentWorkspace::new(
            active_agent(id.clone(), AgentSessionStatus::Active),
            codex_provider_session(),
            CommitBehavior::Accept,
        ));
        workspace.set_next_prepare(PrepareBehavior::AcceptThenCancelCaller);
        let caller = CancellationToken::new();
        workspace.cancel_caller_after_next_prepare(caller.clone());
        let sessions = Arc::new(MemorySessions::new(
            Vec::new(),
            TEST_SESSION_GENERATION,
            false,
        ));
        let service = agent_service(workspace.clone(), sessions.clone());
        *service.endpoint.write().await = Some(TEST_AGENT_ENDPOINT.to_owned());
        assert_eq!(
            service
                .resume(id.clone(), caller)
                .await
                .unwrap_err()
                .public_code(),
            PublicErrorCode::Cancelled
        );
        let marker = workspace.resume_checkpoint(&id).expect("Prepared marker");
        {
            let mut state = workspace.state.lock().expect("workspace registry");
            if changed_session {
                state
                    .sessions
                    .get_mut(id.as_str())
                    .expect("session document")
                    .revision =
                    AgentWorkspaceRevision::Sha256("external-session-revision".to_owned());
            } else {
                state
                    .providers
                    .get_mut(id.as_str())
                    .expect("provider document")
                    .revision =
                    AgentWorkspaceRevision::Sha256("external-provider-revision".to_owned());
            }
        }
        let checked = service
            .reconcile_resume(id.clone(), CancellationToken::new())
            .await
            .expect("a third revision remains unknown");
        assert_eq!(
            checked.resume_recovery.map(|recovery| recovery.status),
            Some(AgentResumeRecoveryStatus::Unknown)
        );
        assert_eq!(workspace.resume_checkpoint(&id), Some(marker));
        assert!(service.pending_resume(&id).await.is_some());
        assert_eq!(sessions.create_count(), 0);
    }
}

/// A precisely reserved ID or another still-active Agent owner blocks NotAdmitted checkpoint cleanup.
///
/// @author kongweiguang
#[tokio::test]
async fn not_admitted_reconciliation_rejects_reserved_id_or_live_agent_owner() {
    for exact_reserved_id in [true, false] {
        let id = AgentSessionId::new();
        let workspace = Arc::new(MemoryAgentWorkspace::new(
            active_agent(id.clone(), AgentSessionStatus::Active),
            codex_provider_session(),
            CommitBehavior::Accept,
        ));
        workspace.set_next_prepare(PrepareBehavior::AcceptThenCancelCaller);
        let caller = CancellationToken::new();
        workspace.cancel_caller_after_next_prepare(caller.clone());
        let sessions = Arc::new(MemorySessions::new(
            Vec::new(),
            TEST_SESSION_GENERATION,
            false,
        ));
        let service = agent_service(workspace.clone(), sessions.clone());
        *service.endpoint.write().await = Some(TEST_AGENT_ENDPOINT.to_owned());
        assert_eq!(
            service
                .resume(id.clone(), caller)
                .await
                .unwrap_err()
                .public_code(),
            PublicErrorCode::Cancelled
        );
        let marker = workspace.resume_checkpoint(&id).expect("Prepared marker");
        sessions
            .sessions
            .lock()
            .expect("session registry")
            .push(terminal_info(
                if exact_reserved_id {
                    marker.checkpoint.terminal_session_id.clone()
                } else {
                    SessionId::new()
                },
                SessionOwner::Agent {
                    agent_session_id: id.clone(),
                },
                if exact_reserved_id {
                    SessionLifecycle::Exited
                } else {
                    SessionLifecycle::Running
                },
            ));
        let checked = service
            .reconcile_resume(id.clone(), CancellationToken::new())
            .await
            .expect("a present reserved ID or active owner is not proof of non-creation");
        assert_eq!(
            checked.resume_recovery.map(|recovery| recovery.status),
            Some(AgentResumeRecoveryStatus::Unknown)
        );
        assert_eq!(workspace.resume_checkpoint(&id), Some(marker));
        assert_eq!(sessions.create_count(), 0);
    }
}

/// A readback failure after Clear ACK first stays Unknown; later explicit verification safely converges using same-RAM NotAdmitted evidence.
///
/// @author kongweiguang
#[tokio::test]
async fn not_admitted_clear_readback_failure_reconciles_without_starting_cli() {
    let id = AgentSessionId::new();
    let workspace = Arc::new(MemoryAgentWorkspace::new(
        active_agent(id.clone(), AgentSessionStatus::Active),
        codex_provider_session(),
        CommitBehavior::Accept,
    ));
    workspace.set_next_clear_readback_unknown();
    workspace.set_next_prepare(PrepareBehavior::AcceptThenCancelCaller);
    let caller = CancellationToken::new();
    workspace.cancel_caller_after_next_prepare(caller.clone());
    let sessions = Arc::new(MemorySessions::new(
        Vec::new(),
        TEST_SESSION_GENERATION,
        false,
    ));
    let service = agent_service(workspace.clone(), sessions.clone());
    *service.endpoint.write().await = Some(TEST_AGENT_ENDPOINT.to_owned());
    assert_eq!(
        service
            .resume(id.clone(), caller)
            .await
            .unwrap_err()
            .public_code(),
        PublicErrorCode::Cancelled
    );

    let first = service
        .reconcile_resume(id.clone(), CancellationToken::new())
        .await
        .expect("clear ACK readback interruption remains unknown");
    assert_eq!(
        first.resume_recovery.map(|recovery| recovery.status),
        Some(AgentResumeRecoveryStatus::Unknown)
    );
    assert!(workspace.resume_checkpoint(&id).is_none());
    assert!(service.pending_resume(&id).await.is_some());

    let second = service
        .reconcile_resume(id.clone(), CancellationToken::new())
        .await
        .expect("same RAM NotAdmitted transaction can finish after absence is read back");
    assert!(second.resume_recovery.is_none());
    assert!(service.pending_resume(&id).await.is_none());
    assert!(workspace.resume_checkpoint(&id).is_none());
    assert_eq!(sessions.create_count(), 0);
}

/// A brief readback failure after Clear ACK only reports Unknown; the next explicit verification can safely finish using the original revision and owner.
///
/// @author kongweiguang
#[tokio::test]
async fn committed_resume_clear_readback_failure_recovers_without_opening_another_cli() {
    let id = AgentSessionId::new();
    let workspace = Arc::new(MemoryAgentWorkspace::new(
        active_agent(id.clone(), AgentSessionStatus::Stale),
        codex_provider_session(),
        CommitBehavior::Accept,
    ));
    workspace.set_next_clear_readback_unknown();
    let sessions = Arc::new(MemorySessions::new(
        Vec::new(),
        TEST_SESSION_GENERATION,
        false,
    ));
    let service = agent_service(workspace.clone(), sessions.clone());
    *service.endpoint.write().await = Some(TEST_AGENT_ENDPOINT.to_owned());

    let first = service
        .resume(id.clone(), CancellationToken::new())
        .await
        .expect("a completed CLI remains visible when marker readback is transiently unknown");
    let owner = first
        .terminal
        .expect("exact created owner remains attached")
        .session_id;
    assert_eq!(
        first.resume_recovery.map(|recovery| recovery.status),
        Some(AgentResumeRecoveryStatus::Unknown)
    );
    assert!(workspace.resume_checkpoint(&id).is_none());
    assert_eq!(sessions.create_count(), 1);
    assert_eq!(
        service
            .pending_resume(&id)
            .await
            .expect("committed RAM intent remains available for explicit readback")
            .checkpoint
            .checkpoint
            .phase,
        AgentResumeCheckpointPhase::Committed
    );

    let reconciled = service
        .reconcile_resume(id.clone(), CancellationToken::new())
        .await
        .expect("marker absence plus intended documents and exact owner can finish readback");
    assert!(reconciled.resume_recovery.is_none());
    assert_eq!(
        reconciled.terminal.expect("same exact owner").session_id,
        owner
    );
    assert!(service.pending_resume(&id).await.is_none());
    assert!(workspace.resume_checkpoint(&id).is_none());
    assert_eq!(sessions.create_count(), 1);
    assert_eq!(sessions.created_session_ids().len(), 1);
}

/// When the new process lacks the original RAM typed intent and the registry has no exact owner, keep the marker and refuse to start or replay.
///
/// @author kongweiguang
#[tokio::test]
async fn hard_restart_without_exact_owner_keeps_prepared_checkpoint_unknown() {
    let id = AgentSessionId::new();
    let workspace = Arc::new(MemoryAgentWorkspace::new(
        active_agent(id.clone(), AgentSessionStatus::Active),
        codex_provider_session(),
        CommitBehavior::ConflictWithoutCommit,
    ));
    let original_sessions = Arc::new(MemorySessions::new(
        Vec::new(),
        TEST_SESSION_GENERATION,
        false,
    ));
    let first_service = agent_service(workspace.clone(), original_sessions.clone());
    *first_service.endpoint.write().await = Some(TEST_AGENT_ENDPOINT.to_owned());
    let pending = first_service
        .resume(id.clone(), CancellationToken::new())
        .await
        .expect("failed commit leaves prepared intent and actual owner");
    let marker = workspace
        .resume_checkpoint(&id)
        .expect("prepared marker remains persisted");
    assert_eq!(original_sessions.create_count(), 1);
    assert_eq!(
        original_sessions.created_session_ids(),
        vec![marker.checkpoint.terminal_session_id.clone()]
    );
    assert_eq!(
        pending
            .resume_recovery
            .as_ref()
            .map(|recovery| recovery.status),
        Some(AgentResumeRecoveryStatus::Pending)
    );

    let restarted_sessions = Arc::new(MemorySessions::new(
        Vec::new(),
        TEST_SESSION_GENERATION,
        false,
    ));
    let restarted_service = agent_service(workspace.clone(), restarted_sessions.clone());
    *restarted_service.endpoint.write().await = Some(TEST_AGENT_ENDPOINT.to_owned());
    let resume = restarted_service
        .resume(id.clone(), CancellationToken::new())
        .await
        .expect("normal resume must consult durable state before opening another CLI");
    let reconcile = restarted_service
        .reconcile_resume(id.clone(), CancellationToken::new())
        .await
        .expect("hard-restart reconciliation without exact owner remains unknown");
    for view in [resume, reconcile] {
        assert_eq!(
            view.resume_recovery
                .as_ref()
                .map(|recovery| (recovery.status, recovery.terminal_session_id.clone())),
            Some((
                AgentResumeRecoveryStatus::Unknown,
                marker.checkpoint.terminal_session_id.clone()
            ))
        );
    }
    assert_eq!(restarted_sessions.create_count(), 0);
    assert!(restarted_sessions.created_session_ids().is_empty());
    assert_eq!(workspace.resume_checkpoint(&id), Some(marker));
}

/// When external modification produces a third baseline, stay Unknown with the original owner; never overwrite user new metadata via recovery retry.
///
/// @author kongweiguang
#[tokio::test]
async fn reconciliation_preserves_external_session_changes_and_original_owner() {
    let id = AgentSessionId::new();
    let workspace = Arc::new(MemoryAgentWorkspace::new(
        active_agent(id.clone(), AgentSessionStatus::Active),
        codex_provider_session(),
        CommitBehavior::ConflictWithoutCommit,
    ));
    let sessions = Arc::new(MemorySessions::new(
        Vec::new(),
        TEST_SESSION_GENERATION,
        false,
    ));
    let service = agent_service(workspace.clone(), sessions.clone());
    *service.endpoint.write().await = Some(TEST_AGENT_ENDPOINT.to_owned());
    let pending = service
        .resume(id.clone(), CancellationToken::new())
        .await
        .expect("pending original owner");
    let owner = pending.terminal.expect("original owner").session_id;
    {
        let mut state = workspace.state.lock().expect("workspace registry");
        let snapshot = state.sessions.get_mut(id.as_str()).expect("Agent record");
        snapshot.session.title = "external title must survive".to_owned();
        snapshot.revision = AgentWorkspaceRevision::Sha256("external-revision".to_owned());
    }

    let checked = service
        .reconcile_resume(id.clone(), CancellationToken::new())
        .await
        .expect("unrecognized baseline stays visible without being overwritten");
    assert_eq!(
        checked
            .resume_recovery
            .map(|recovery| (recovery.status, recovery.terminal_session_id)),
        Some((AgentResumeRecoveryStatus::Unknown, owner.clone()))
    );
    assert_eq!(checked.terminal.expect("same CLI").session_id, owner);
    assert_eq!(
        workspace.stored_session(&id).title,
        "external title must survive"
    );
    assert_eq!(sessions.sessions.lock().expect("session registry").len(), 1);
    assert!(service.pending_resume(&id).await.is_some());
    let rename = service
        .rename_title(
            RenameAgentSessionTitleRequest {
                agent_session_id: id.clone(),
                expected_title: "external title must survive".to_owned(),
                title: "cannot overwrite an unknown recovery".to_owned(),
            },
            CancellationToken::new(),
        )
        .await
        .expect_err("unknown recovery freezes title changes too");
    assert_eq!(rename.public_code(), PublicErrorCode::Conflict);
    let bind = service
        .bind_preferred_target(
            id.clone(),
            AgentTargetBinding::unbound(1),
            CancellationToken::new(),
        )
        .await
        .expect_err("unknown recovery freezes target changes too");
    assert_eq!(bind.public_code(), PublicErrorCode::Conflict);
    assert_eq!(
        workspace.stored_session(&id).title,
        "external title must survive"
    );
}

/// Starting and Closing still hold resources and must never be occluded by historical Exited entries to trigger a second CLI.
///
/// @author kongweiguang
#[tokio::test]
async fn resume_rejects_existing_starting_or_closing_owner() {
    for lifecycle in [SessionLifecycle::Starting, SessionLifecycle::Closing] {
        let id = AgentSessionId::new();
        let live_id = SessionId::new();
        let workspace = Arc::new(MemoryAgentWorkspace::new(
            active_agent(id.clone(), AgentSessionStatus::Stale),
            codex_provider_session(),
            CommitBehavior::Accept,
        ));
        let sessions = Arc::new(MemorySessions::new(
            vec![
                terminal_info(
                    SessionId::new(),
                    SessionOwner::Agent {
                        agent_session_id: id.clone(),
                    },
                    SessionLifecycle::Exited,
                ),
                terminal_info(
                    live_id.clone(),
                    SessionOwner::Agent {
                        agent_session_id: id.clone(),
                    },
                    lifecycle,
                ),
            ],
            TEST_SESSION_GENERATION,
            false,
        ));
        let service = agent_service(workspace, sessions.clone());
        *service.endpoint.write().await = Some(TEST_AGENT_ENDPOINT.to_owned());
        let error = service
            .resume(id.clone(), CancellationToken::new())
            .await
            .expect_err("pending lifecycle cannot be replaced by another CLI");
        assert_eq!(error.public_code(), PublicErrorCode::Conflict);
        let registry = sessions.sessions.lock().expect("session registry");
        assert_eq!(registry.len(), 2);
        assert_eq!(
            find_agent_terminal(&registry, &id)
                .expect("live owner")
                .session_id,
            live_id
        );
    }
}

/// When the original owner ended and another owner is alive, treat the new CLI as outside this transaction and never auto-launch a third.
///
/// @author kongweiguang
#[tokio::test]
async fn reconciliation_retains_original_identity_when_live_owner_was_replaced() {
    let id = AgentSessionId::new();
    let workspace = Arc::new(MemoryAgentWorkspace::new(
        active_agent(id.clone(), AgentSessionStatus::Active),
        codex_provider_session(),
        CommitBehavior::ConflictWithoutCommit,
    ));
    let sessions = Arc::new(MemorySessions::new(
        Vec::new(),
        TEST_SESSION_GENERATION,
        false,
    ));
    let service = agent_service(workspace.clone(), sessions.clone());
    *service.endpoint.write().await = Some(TEST_AGENT_ENDPOINT.to_owned());
    let pending = service
        .resume(id.clone(), CancellationToken::new())
        .await
        .expect("pending original CLI");
    let original = pending.terminal.expect("original owner").session_id;
    let replacement = SessionId::new();
    {
        let mut registry = sessions.sessions.lock().expect("session registry");
        registry[0].lifecycle = SessionLifecycle::Exited;
        registry.push(terminal_info(
            replacement.clone(),
            SessionOwner::Agent {
                agent_session_id: id.clone(),
            },
            SessionLifecycle::Running,
        ));
    }

    let checked = service
        .reconcile_resume(id.clone(), CancellationToken::new())
        .await
        .expect("replaced owner must stay an explicit unknown result");
    assert_eq!(
        checked
            .resume_recovery
            .map(|recovery| (recovery.status, recovery.terminal_session_id)),
        Some((AgentResumeRecoveryStatus::Unknown, original.clone()))
    );
    assert_eq!(
        checked.terminal.expect("actual current owner").session_id,
        replacement
    );
    assert_eq!(sessions.sessions.lock().expect("session registry").len(), 2);
    assert!(service.pending_resume(&id).await.is_some());
    assert_eq!(
        workspace
            .resume_checkpoint(&id)
            .expect("replaced owner cannot clear the durable attempt")
            .checkpoint
            .terminal_session_id,
        original
    );
}

/// Return Unknown when the session is partially persisted but the provider is unsynced; never treat a still-running CLI as confirmed.
#[tokio::test]
async fn unknown_partial_resume_blocks_submission_without_touching_writer() {
    let agent_session_id = AgentSessionId::new();
    let workspace = Arc::new(MemoryAgentWorkspace::new(
        active_agent(agent_session_id.clone(), AgentSessionStatus::Active),
        codex_provider_session(),
        CommitBehavior::UnknownAfterSessionCommit,
    ));
    let sessions = Arc::new(MemorySessions::new(
        Vec::new(),
        TEST_SESSION_GENERATION,
        false,
    ));
    let service = agent_service(workspace, sessions.clone());
    *service.endpoint.write().await = Some(TEST_AGENT_ENDPOINT.to_owned());

    let resumed = service
        .resume(agent_session_id.clone(), CancellationToken::new())
        .await
        .expect("resume preserves owner when only one document is confirmed");
    let terminal_session_id = resumed
        .terminal
        .expect("resume retains its actual terminal owner")
        .session_id;
    assert_eq!(
        resumed
            .resume_recovery
            .as_ref()
            .map(|recovery| recovery.status),
        Some(AgentResumeRecoveryStatus::Unknown)
    );

    let reconciled = service
        .reconcile_resume(agent_session_id.clone(), CancellationToken::new())
        .await
        .expect("reconciliation should retain a mixed session/provider result");
    assert_eq!(
        reconciled
            .resume_recovery
            .as_ref()
            .map(|recovery| recovery.status),
        Some(AgentResumeRecoveryStatus::Unknown)
    );
    assert_eq!(
        reconciled
            .terminal
            .as_ref()
            .expect("unknown result must retain its original terminal owner")
            .session_id,
        terminal_session_id
    );
    assert_eq!(
        sessions
            .list(SessionFilter::default())
            .await
            .expect("live Agent sessions should remain readable")
            .len(),
        1,
        "unknown reconciliation must not start another CLI"
    );

    let error = service
        .send_command_block_text(
            submission_request(
                agent_session_id,
                terminal_session_id,
                TEST_SESSION_GENERATION,
                "inspect\nresult",
            ),
            CancellationToken::new(),
        )
        .await
        .expect_err("mixed session/provider state must remain blocked");
    assert_eq!(error.public_code(), PublicErrorCode::OutcomeUnknown);
    assert_eq!(sessions.write_count(), 0);
}

/// Only Active, exact Agent owner, and current generation may reach the writer; all other states yield zero writes.
#[tokio::test]
async fn archived_stale_foreign_owner_and_stale_generation_never_reach_writer() {
    let (archived, archived_writer, archived_id, archived_terminal) = submission_fixture(
        AgentSessionStatus::Archived,
        true,
        TEST_SESSION_GENERATION,
        false,
    );
    let archived_error = archived
        .send_command_block_text(
            submission_request(
                archived_id,
                archived_terminal,
                TEST_SESSION_GENERATION,
                "visible text",
            ),
            CancellationToken::new(),
        )
        .await
        .expect_err("archived records are read-only");
    assert_eq!(archived_error.public_code(), PublicErrorCode::Conflict);
    assert_eq!(archived_writer.write_count(), 0);

    let (stale, stale_writer, stale_id, stale_terminal) = submission_fixture(
        AgentSessionStatus::Stale,
        true,
        TEST_SESSION_GENERATION,
        false,
    );
    let stale_error = stale
        .send_command_block_text(
            submission_request(
                stale_id,
                stale_terminal,
                TEST_SESSION_GENERATION,
                "visible text",
            ),
            CancellationToken::new(),
        )
        .await
        .expect_err("stale records cannot accept Agent text");
    assert_eq!(stale_error.public_code(), PublicErrorCode::Conflict);
    assert_eq!(stale_writer.write_count(), 0);

    let (foreign, foreign_writer, foreign_id, foreign_terminal) = submission_fixture(
        AgentSessionStatus::Active,
        false,
        TEST_SESSION_GENERATION,
        false,
    );
    // The fixture uses a distinct business ID; the foreign owner differs from the request ID and must be rejected before the writer.
    let foreign_error = foreign
        .send_command_block_text(
            submission_request(
                foreign_id,
                foreign_terminal,
                TEST_SESSION_GENERATION,
                "visible text",
            ),
            CancellationToken::new(),
        )
        .await
        .expect_err("a different Agent cannot use this runtime owner");
    assert_eq!(foreign_error.public_code(), PublicErrorCode::Conflict);
    assert_eq!(foreign_writer.write_count(), 0);

    let (generation, generation_writer, generation_id, generation_terminal) = submission_fixture(
        AgentSessionStatus::Active,
        true,
        TEST_SESSION_GENERATION + 1,
        false,
    );
    let generation_error = generation
        .send_command_block_text(
            submission_request(
                generation_id,
                generation_terminal,
                TEST_SESSION_GENERATION,
                "visible text",
            ),
            CancellationToken::new(),
        )
        .await
        .expect_err("stale preview generation must be refreshed before writing");
    assert_eq!(generation_error.public_code(), PublicErrorCode::Conflict);
    assert_eq!(generation_writer.write_count(), 0);
}

/// Writer ACK unknown is propagated to the caller and this case initiates only one submission; the service must never auto-replay.
#[tokio::test]
async fn unknown_writer_ack_is_returned_without_retry() {
    let (service, sessions, agent_session_id, terminal_session_id) = submission_fixture(
        AgentSessionStatus::Active,
        true,
        TEST_SESSION_GENERATION,
        true,
    );

    let error = service
        .send_command_block_text(
            submission_request(
                agent_session_id,
                terminal_session_id,
                TEST_SESSION_GENERATION,
                "confirmed text",
            ),
            CancellationToken::new(),
        )
        .await
        .expect_err("terminal ACK uncertainty must remain visible to the caller");
    assert_eq!(error.public_code(), PublicErrorCode::OutcomeUnknown);
    assert_eq!(sessions.write_count(), 1);
    assert_eq!(sessions.submitted_text(), vec!["confirmed text".to_owned()]);
}

/// The current view filters by session ownership rather than transient terminal identity; All and Archived stay isolated with accurate counts.
///
/// @author kongweiguang
#[tokio::test]
async fn history_modes_filter_by_scope_and_keep_archived_count() {
    let current_tab = TabId::new();
    let mut current_target = stale_target("local://terminal-a");
    current_target.tab_id = Some(current_tab.clone());
    let mut other_target = stale_target("local://terminal-b");
    other_target.tab_id = Some(current_tab.clone());
    let mut current = agent_with_history_binding(
        AgentSessionId::new(),
        AgentSessionStatus::Stale,
        current_target.clone(),
    );
    current.scope = Some(AgentSessionScope::Tab {
        tab_id: current_tab.clone(),
    });
    let mut other = agent_with_history_binding(
        AgentSessionId::new(),
        AgentSessionStatus::Stale,
        other_target,
    );
    other.scope = current.scope.clone();
    let foreign_tab = TabId::new();
    let mut foreign_target = stale_target("local://terminal-c");
    foreign_target.tab_id = Some(foreign_tab.clone());
    let mut foreign = agent_with_history_binding(
        AgentSessionId::new(),
        AgentSessionStatus::Stale,
        foreign_target,
    );
    foreign.scope = Some(AgentSessionScope::Tab {
        tab_id: foreign_tab.clone(),
    });
    let global = agent_with_history_binding(
        AgentSessionId::new(),
        AgentSessionStatus::Stale,
        AgentTargetBinding::unbound(0),
    );
    let archived = custom_history_agent(AgentSessionId::new());
    let current_id = current.agent_session_id.clone();
    let other_id = other.agent_session_id.clone();
    let foreign_id = foreign.agent_session_id.clone();
    let global_id = global.agent_session_id.clone();
    let archived_id = archived.agent_session_id.clone();
    let workspace = Arc::new(MemoryAgentWorkspace::new(
        current,
        codex_provider_session(),
        CommitBehavior::Accept,
    ));
    workspace.insert_history_session(other, codex_provider_session());
    workspace.insert_history_session(foreign, codex_provider_session());
    workspace.insert_history_session(global, codex_provider_session());
    workspace.insert_history_session(archived, custom_provider_session());
    let service = agent_service(
        workspace,
        Arc::new(MemorySessions::new(
            Vec::new(),
            TEST_SESSION_GENERATION,
            false,
        )),
    );

    let current_view = service
        .history(
            AgentHistoryRequest {
                scope: AgentSessionScope::Tab {
                    tab_id: current_tab.clone(),
                },
                target_candidate: Some(current_target),
                mode: AgentHistoryMode::CurrentTarget,
            },
            CancellationToken::new(),
        )
        .await
        .expect("current target history is a read-only projection");
    assert!(current_view.visible_session_ids.contains(&current_id));
    assert!(current_view.visible_session_ids.contains(&other_id));
    assert!(!current_view.visible_session_ids.contains(&foreign_id));
    assert!(!current_view.visible_session_ids.contains(&global_id));
    assert_eq!(current_view.visible_session_ids.len(), 2);
    assert_eq!(current_view.current_target_count, 2);
    assert_eq!(current_view.all_count, 4);
    assert_eq!(current_view.archived_count, 1);

    let no_candidate_view = service
        .history(
            AgentHistoryRequest {
                scope: AgentSessionScope::Tab {
                    tab_id: current_tab,
                },
                target_candidate: None,
                mode: AgentHistoryMode::CurrentTarget,
            },
            CancellationToken::new(),
        )
        .await
        .expect("losing a target candidate does not hide chats in the current scope");
    assert!(no_candidate_view.visible_session_ids.contains(&current_id));
    assert!(no_candidate_view.visible_session_ids.contains(&other_id));
    assert!(!no_candidate_view.visible_session_ids.contains(&foreign_id));
    assert!(!no_candidate_view.visible_session_ids.contains(&global_id));
    assert_eq!(no_candidate_view.visible_session_ids.len(), 2);
    assert_eq!(no_candidate_view.current_target_count, 2);
    assert_eq!(no_candidate_view.all_count, 4);
    assert_eq!(no_candidate_view.archived_count, 1);

    let foreign_view = service
        .history(
            AgentHistoryRequest {
                scope: AgentSessionScope::Tab {
                    tab_id: foreign_tab,
                },
                target_candidate: None,
                mode: AgentHistoryMode::CurrentTarget,
            },
            CancellationToken::new(),
        )
        .await
        .expect("another tab shows only its own chats");
    assert_eq!(foreign_view.visible_session_ids, vec![foreign_id.clone()]);
    assert_eq!(foreign_view.current_target_count, 1);

    let global_view = service
        .history(
            AgentHistoryRequest {
                scope: AgentSessionScope::Global,
                target_candidate: None,
                mode: AgentHistoryMode::CurrentTarget,
            },
            CancellationToken::new(),
        )
        .await
        .expect("the global scope retains its own unbound chat");
    assert_eq!(global_view.visible_session_ids, vec![global_id.clone()]);
    assert_eq!(global_view.current_target_count, 1);

    let all_view = service
        .history(
            AgentHistoryRequest {
                scope: AgentSessionScope::Global,
                target_candidate: None,
                mode: AgentHistoryMode::All,
            },
            CancellationToken::new(),
        )
        .await
        .expect("all mode includes non-archived sessions across target candidates");
    assert!(all_view.visible_session_ids.contains(&current_id));
    assert!(all_view.visible_session_ids.contains(&other_id));
    assert!(all_view.visible_session_ids.contains(&foreign_id));
    assert!(all_view.visible_session_ids.contains(&global_id));
    assert!(!all_view.visible_session_ids.contains(&archived_id));
    assert_eq!(all_view.visible_session_ids.len(), 4);

    let archived_view = service
        .history(
            AgentHistoryRequest {
                scope: AgentSessionScope::Global,
                target_candidate: None,
                mode: AgentHistoryMode::Archived,
            },
            CancellationToken::new(),
        )
        .await
        .expect("archive view includes retained archived records only");
    assert_eq!(archived_view.visible_session_ids, vec![archived_id]);
    assert_eq!(archived_view.archived_count, 1);
}

/// Title updates perform CAS against the old value; conflicts never overwrite the current record, and the same draft may retry after readback.
///
/// @author kongweiguang
#[tokio::test]
async fn title_rename_conflict_preserves_stored_value_and_can_retry() {
    let session = active_agent(AgentSessionId::new(), AgentSessionStatus::Stale);
    let id = session.agent_session_id.clone();
    let workspace = Arc::new(MemoryAgentWorkspace::new(
        session,
        codex_provider_session(),
        CommitBehavior::ConflictWithoutCommit,
    ));
    let service = agent_service(
        workspace.clone(),
        Arc::new(MemorySessions::new(
            Vec::new(),
            TEST_SESSION_GENERATION,
            false,
        )),
    );

    let failed = service
        .rename_title(
            RenameAgentSessionTitleRequest {
                agent_session_id: id.clone(),
                expected_title: "test agent".to_owned(),
                title: "  reviewed title  ".to_owned(),
            },
            CancellationToken::new(),
        )
        .await
        .expect_err("concurrent workspace edit must surface a CAS conflict");
    assert_eq!(failed.public_code(), PublicErrorCode::Conflict);
    assert_eq!(workspace.stored_session(&id).title, "test agent");

    let renamed = service
        .rename_title(
            RenameAgentSessionTitleRequest {
                agent_session_id: id.clone(),
                expected_title: "test agent".to_owned(),
                title: "  reviewed title  ".to_owned(),
            },
            CancellationToken::new(),
        )
        .await
        .expect("the same caller draft can retry against its still-current expected title");
    assert_eq!(renamed.session.title, "reviewed title");
    assert_eq!(workspace.stored_session(&id).title, "reviewed title");
}

/// Derive a new identity from Custom history, verifying the new target ID already exists at first workspace submission.
///
/// @author kongweiguang
#[tokio::test]
async fn create_from_history_keeps_custom_launch_but_allocates_fresh_session_state() {
    let source = custom_history_agent(AgentSessionId::new());
    let source_id = source.agent_session_id.clone();
    let source_root = source.session_root.clone();
    let source_launch = source.launch.clone();
    let workspace = Arc::new(MemoryAgentWorkspace::new(
        source,
        custom_provider_session(),
        CommitBehavior::Accept,
    ));
    let sessions = Arc::new(MemorySessions::new(
        Vec::new(),
        TEST_SESSION_GENERATION,
        false,
    ));
    let service = agent_service(workspace.clone(), sessions.clone());
    *service.endpoint.write().await = Some(TEST_AGENT_ENDPOINT.to_owned());
    let requested_target = stale_target("local://explicit-target-before-start");
    let requested_generation = 7;
    let mut requested_target = requested_target;
    requested_target.generation = requested_generation;

    let created = service
        .create_from_history(
            CreateAgentSessionFromHistoryRequest {
                source_agent_session_id: source_id.clone(),
                title: Some("new independent chat".to_owned()),
                scope: AgentSessionScope::Global,
                target: requested_target.clone(),
                initial_palette: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("Custom history launch settings can start an isolated new session");
    let new_id = created.session.agent_session_id.clone();
    let stored_source = workspace.stored_session(&source_id);
    let stored_new = workspace.stored_session(&new_id);
    let new_provider = workspace.stored_provider(&new_id);
    let new_terminal = created
        .terminal
        .expect("new Agent owns a fresh terminal session");

    assert_ne!(new_id, source_id);
    assert_eq!(stored_source.session_root, source_root);
    assert_eq!(stored_source.launch, source_launch);
    assert_ne!(stored_new.session_root, source_root);
    assert_eq!(stored_new.launch.command_label, source_launch.command_label);
    assert_eq!(stored_new.launch.shell, source_launch.shell);
    assert_eq!(stored_new.launch.args, source_launch.args);
    assert_eq!(stored_new.launch.cwd, stored_new.session_root);
    assert_eq!(stored_new.title, "new independent chat");
    let new_binding = stored_new
        .target
        .as_ref()
        .expect("explicit target remains attached to the new history-derived session");
    let binding_id = new_binding
        .binding_id
        .as_deref()
        .filter(|binding_id| !binding_id.trim().is_empty())
        .expect("application assigns the first stable binding identity");
    let mut expected_target = requested_target.clone();
    expected_target.binding_id = Some(binding_id.to_owned());
    assert_eq!(new_binding, &expected_target);
    assert_eq!(
        workspace.first_session_binding_id(&new_id),
        Some(Some(binding_id.to_owned())),
        "the initial persisted Session must already carry the ID before CLI creation"
    );
    let first_target_context = workspace
        .context_document(&new_id, AgentWorkspaceDocumentKind::TargetBindingContext)
        .expect("initial target context was persisted");
    let first_target_context: serde_json::Value =
        serde_json::from_str(&first_target_context).expect("target context is valid JSON");
    assert_eq!(
        first_target_context["binding"]["bindingId"], binding_id,
        "first target context must agree with the first Session write"
    );
    assert!(matches!(
        new_provider,
        AgentProviderSessionStatus::Available(AgentProviderSession {
            provider_session_id: None,
            resume_command: None,
            resume_supported: false,
            ..
        })
    ));
    assert_eq!(
        new_terminal.owner,
        SessionOwner::Agent {
            agent_session_id: new_id.clone()
        }
    );
    assert_eq!(
        sessions
            .list(SessionFilter::default())
            .await
            .expect("new terminal remains in the isolated registry")
            .len(),
        1
    );
}

/// Old ended histories gain one durable binding ID without selecting a replacement target or starting a CLI.
///
/// @author kongweiguang
#[tokio::test]
async fn target_context_repairs_legacy_binding_id_once_and_keeps_all_contexts_aligned() {
    let id = AgentSessionId::new();
    let mut target = stale_target("ssh://ended-host");
    target.pane_id = Some(PaneId::parse("pane-ended").expect("valid fixture pane ID"));
    target.tab_id = Some(TabId::parse("tab-ended").expect("valid fixture tab ID"));
    target.binding_id = None;
    let original_target = target.clone();
    let old_target_id = target
        .terminal_session_id
        .clone()
        .expect("legacy target retains its exact terminal identity");
    let session = agent_with_history_binding(id.clone(), AgentSessionStatus::Stale, target);
    let workspace = Arc::new(MemoryAgentWorkspace::new(
        session,
        codex_provider_session(),
        CommitBehavior::Accept,
    ));
    let sessions = Arc::new(MemorySessions::new(
        Vec::new(),
        TEST_SESSION_GENERATION,
        false,
    ));
    let service = agent_service(workspace.clone(), sessions.clone());
    *service.endpoint.write().await = Some(TEST_AGENT_ENDPOINT.to_owned());

    let first = service
        .target_context(id.clone(), 1024, CancellationToken::new())
        .await
        .expect("legacy context should be repaired using the session revision CAS");
    let first_binding_id = first
        .target
        .binding
        .binding_id
        .clone()
        .expect("resolved target projection has a stable ID");
    assert!(!first_binding_id.trim().is_empty());
    assert_eq!(
        first.target.status,
        kerminal_core::model::agents::AgentTargetLiveStatus::Stale
    );
    assert_eq!(
        first.target.binding.terminal_session_id.as_ref(),
        Some(&old_target_id),
        "a missing old terminal stays stale and is never rebound"
    );
    let mut expected_target = original_target;
    expected_target.binding_id = Some(first_binding_id.clone());
    assert_eq!(
        first.target.binding, expected_target,
        "repair may add only the binding ID, preserving the original target relation"
    );
    assert!(first.snapshot.is_none());
    assert_eq!(
        first
            .record
            .target_binding
            .as_ref()
            .map(|context| context.binding.binding_id.as_deref()),
        Some(Some(first_binding_id.as_str()))
    );

    let endpoint_context = workspace
        .context_document(&id, AgentWorkspaceDocumentKind::McpEndpointContext)
        .expect("endpoint context was persisted");
    let target_context = workspace
        .context_document(&id, AgentWorkspaceDocumentKind::TargetBindingContext)
        .expect("target context was persisted");
    let terminal_context = workspace
        .context_document(&id, AgentWorkspaceDocumentKind::TerminalSnapshotContext)
        .expect("terminal snapshot context was persisted");
    let endpoint_context: serde_json::Value =
        serde_json::from_str(&endpoint_context).expect("endpoint context is valid JSON");
    let target_context: serde_json::Value =
        serde_json::from_str(&target_context).expect("target context is valid JSON");
    let terminal_context: serde_json::Value =
        serde_json::from_str(&terminal_context).expect("terminal context is valid JSON");
    assert_eq!(endpoint_context["agentSessionId"], id.as_str());
    assert_eq!(target_context["agentSessionId"], id.as_str());
    assert_eq!(terminal_context["agentSessionId"], id.as_str());
    assert_eq!(target_context["binding"]["bindingId"], first_binding_id);
    assert_eq!(
        target_context["binding"]["targetTerminalSessionId"],
        old_target_id.as_str()
    );
    assert_eq!(
        terminal_context["targetTerminalSessionId"],
        old_target_id.as_str()
    );

    let second = service
        .target_context(id.clone(), 1024, CancellationToken::new())
        .await
        .expect("repeated context reads reuse the repaired binding");
    assert_eq!(
        second.target.binding.binding_id.as_deref(),
        Some(first_binding_id.as_str())
    );
    assert_eq!(
        workspace
            .stored_session(&id)
            .target
            .as_ref()
            .and_then(|binding| binding.binding_id.as_deref()),
        Some(first_binding_id.as_str())
    );
    assert_eq!(
        sessions.create_count(),
        0,
        "context reads never start a CLI"
    );
    assert!(sessions.created_session_ids().is_empty());
}

/// Same-generation replays preserve identity; older positive generations are rejected without changing the binding.
///
/// @author kongweiguang
#[tokio::test]
async fn target_binding_retry_keeps_identity_and_rejects_older_generation() {
    let id = AgentSessionId::new();
    let mut existing = stale_target("local://target-a");
    let current_generation = 9;
    existing.generation = current_generation;
    assert!(
        current_generation >= 2,
        "the older fixture generation must stay positive"
    );
    existing.binding_id = Some("binding-id-stable-9".to_owned());
    let workspace = Arc::new(MemoryAgentWorkspace::new(
        agent_with_history_binding(id.clone(), AgentSessionStatus::Stale, existing.clone()),
        codex_provider_session(),
        CommitBehavior::Accept,
    ));
    let sessions = Arc::new(MemorySessions::new(
        Vec::new(),
        TEST_SESSION_GENERATION,
        false,
    ));
    let service = agent_service(workspace.clone(), sessions);
    *service.endpoint.write().await = Some(TEST_AGENT_ENDPOINT.to_owned());

    let replay = service
        .bind_preferred_target(
            id.clone(),
            {
                let mut binding = existing.clone();
                binding.binding_id = None;
                binding
            },
            CancellationToken::new(),
        )
        .await
        .expect("same relation can be retried after an uncertain caller result");
    assert_eq!(
        replay
            .session
            .target
            .as_ref()
            .and_then(|binding| binding.binding_id.as_deref()),
        Some("binding-id-stable-9")
    );
    assert_eq!(
        workspace
            .stored_session(&id)
            .target
            .as_ref()
            .and_then(|binding| binding.binding_id.as_deref()),
        Some("binding-id-stable-9")
    );

    let expected_current = existing.clone();
    let mut stale_generation = existing;
    stale_generation.binding_id = None;
    stale_generation.generation = current_generation - 1;
    assert!(stale_generation.generation > 0);
    assert!(stale_generation.generation < current_generation);
    let error = service
        .bind_preferred_target(id.clone(), stale_generation, CancellationToken::new())
        .await
        .expect_err("a lower generation cannot overwrite the current relation");
    assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    assert_eq!(
        error.public_message(),
        "Agent target binding generation is stale"
    );
    let stored = workspace.stored_session(&id);
    assert_eq!(stored.target.as_ref(), Some(&expected_current));
    assert_eq!(
        stored.target.as_ref().map(|binding| binding.generation),
        Some(current_generation)
    );
    assert_eq!(
        stored
            .target
            .as_ref()
            .and_then(|binding| binding.binding_id.as_deref()),
        Some("binding-id-stable-9")
    );
}

/// A/B preferred-target fixture for the same Tab; keep only the identities the test needs so long tuples do not obscure assertion sources.
struct ContinuityTargets {
    service: AgentSessionService,
    workspace: Arc<MemoryAgentWorkspace>,
    sessions: Arc<MemorySessions>,
    agent_session_id: AgentSessionId,
    agent_terminal_session_id: SessionId,
    a_session_id: SessionId,
    b_session_id: SessionId,
    preferred: AgentTargetBinding,
}

const CONTINUITY_SNAPSHOT_LIMIT: usize = 4096;

/// Build the three-terminal scenario of the real AgentSessionService: Agent CLI, preferred A, and another pane B in the same Tab.
/// Both A and B must be Running UI terminals to enter production preferred-target resolution; snapshot text lives only in the in-memory fake.
///
/// @author kongweiguang
async fn continuity_targets() -> ContinuityTargets {
    let agent_session_id = AgentSessionId::new();
    let agent_terminal_session_id = SessionId::new();
    let a_session_id = SessionId::new();
    let b_session_id = SessionId::new();
    let tab_id = TabId::parse("tab-continuity").expect("valid fixture tab ID");
    let a_pane_id = PaneId::parse("pane-a").expect("valid fixture pane ID");
    let b_pane_id = PaneId::parse("pane-b").expect("valid fixture pane ID");
    let mut preferred = stale_target("local://target-a");
    preferred.binding_id = Some("binding-a".to_owned());
    preferred.generation = 3;
    preferred.pane_id = Some(a_pane_id.clone());
    preferred.tab_id = Some(tab_id.clone());
    preferred.terminal_session_id = Some(a_session_id.clone());
    preferred.live_status = AgentTargetLiveStatus::Ready;

    let workspace = Arc::new(MemoryAgentWorkspace::new(
        agent_with_history_binding(
            agent_session_id.clone(),
            AgentSessionStatus::Active,
            preferred.clone(),
        ),
        codex_provider_session(),
        CommitBehavior::Accept,
    ));
    let sessions = Arc::new(MemorySessions::new(
        vec![
            terminal_info(
                agent_terminal_session_id.clone(),
                SessionOwner::Agent {
                    agent_session_id: agent_session_id.clone(),
                },
                SessionLifecycle::Running,
            ),
            terminal_info(
                a_session_id.clone(),
                SessionOwner::Ui {
                    tab_id: tab_id.clone(),
                    pane_id: a_pane_id,
                },
                SessionLifecycle::Running,
            ),
            terminal_info(
                b_session_id.clone(),
                SessionOwner::Ui {
                    tab_id,
                    pane_id: b_pane_id,
                },
                SessionLifecycle::Running,
            ),
        ],
        TEST_SESSION_GENERATION,
        false,
    ));
    sessions.set_snapshot_text(&a_session_id, "preferred A output");
    sessions.set_snapshot_text(&b_session_id, "explicit B output");
    let service = agent_service(workspace.clone(), sessions.clone());
    *service.endpoint.write().await = Some(TEST_AGENT_ENDPOINT.to_owned());
    ContinuityTargets {
        service,
        workspace,
        sessions,
        agent_session_id,
        agent_terminal_session_id,
        a_session_id,
        b_session_id,
        preferred,
    }
}

/// Read the managed context document content generated by the real service, parse only without modifying; the in-memory workspace never writes to disk,
/// so this covers the document content actually generated by the service rather than an on-disk file.
///
/// @author kongweiguang
fn context_json(
    workspace: &MemoryAgentWorkspace,
    agent_session_id: &AgentSessionId,
    kind: AgentWorkspaceDocumentKind,
) -> serde_json::Value {
    let text = workspace
        .context_document(agent_session_id, kind)
        .unwrap_or_else(|| panic!("missing context document: {kind:?}"));
    serde_json::from_str(&text).expect("context document should be valid JSON")
}

/// Record explicit target output through the real application service; the test only replaces SessionService/workspace ports,
/// never bypassing Active, Agent CLI Running, target existence, or redaction/truncation gates.
///
/// @author kongweiguang
async fn record_terminal_output(
    service: &AgentSessionService,
    agent_session_id: &AgentSessionId,
    target_session_id: &SessionId,
    output: &str,
) -> AppResult<()> {
    service
        .record_terminal_snapshot(
            AgentTerminalSnapshotRequest {
                agent_session_id: agent_session_id.clone(),
                target_session_id: target_session_id.clone(),
                output: output.to_owned(),
                max_bytes: CONTINUITY_SNAPSHOT_LIMIT,
                truncated: false,
                redacted: false,
            },
            CancellationToken::new(),
        )
        .await
}

/// Explicitly recording B snapshot only allows writing B source metadata and output; preferred binding stays A, and re-reading
/// target_context must refresh according to A instead of turning B into the new binding.
///
/// @author kongweiguang
#[tokio::test]
async fn explicit_target_snapshot_keeps_preferred_a_and_target_context_refreshes_a() {
    let targets = continuity_targets().await;
    let first = targets
        .service
        .target_context(
            targets.agent_session_id.clone(),
            CONTINUITY_SNAPSHOT_LIMIT,
            CancellationToken::new(),
        )
        .await
        .expect("preferred A context should be readable");
    assert_eq!(
        first.target.resolved_session_id.as_ref(),
        Some(&targets.a_session_id)
    );
    assert_eq!(&first.target.binding, &targets.preferred);
    let first_snapshot = first
        .snapshot
        .as_ref()
        .expect("preferred A should expose a snapshot");
    assert_eq!(first_snapshot.session_id, targets.a_session_id);
    assert_eq!(first_snapshot.text, "preferred A output");
    assert_eq!(first.captured_bytes, "preferred A output".len());

    let b_output = "pane-b ready\nsecond line";
    record_terminal_output(
        &targets.service,
        &targets.agent_session_id,
        &targets.b_session_id,
        b_output,
    )
    .await
    .expect("explicit B snapshot should be accepted while Agent CLI remains running");

    assert_eq!(
        targets
            .workspace
            .stored_session(&targets.agent_session_id)
            .target
            .as_ref(),
        Some(&targets.preferred),
        "recording B must not change the preferred A binding"
    );
    let target_document = context_json(
        &targets.workspace,
        &targets.agent_session_id,
        AgentWorkspaceDocumentKind::TargetBindingContext,
    );
    assert_eq!(
        target_document["binding"]["bindingId"].as_str(),
        Some("binding-a")
    );
    assert_eq!(
        target_document["binding"]["targetTerminalSessionId"].as_str(),
        Some(targets.a_session_id.as_str())
    );
    let snapshot_document = context_json(
        &targets.workspace,
        &targets.agent_session_id,
        AgentWorkspaceDocumentKind::TerminalSnapshotContext,
    );
    assert_eq!(
        snapshot_document["targetTerminalSessionId"].as_str(),
        Some(targets.b_session_id.as_str())
    );
    assert_eq!(snapshot_document["output"].as_str(), Some(b_output));
    assert_eq!(
        snapshot_document["capturedBytes"].as_u64(),
        Some(b_output.len() as u64)
    );
    assert_eq!(
        snapshot_document["maxBytes"].as_u64(),
        Some(CONTINUITY_SNAPSHOT_LIMIT as u64)
    );
    assert_eq!(snapshot_document["truncated"].as_bool(), Some(false));
    assert_eq!(snapshot_document["redacted"].as_bool(), Some(false));

    let refreshed = targets
        .service
        .target_context(
            targets.agent_session_id.clone(),
            CONTINUITY_SNAPSHOT_LIMIT,
            CancellationToken::new(),
        )
        .await
        .expect("repeated context refresh should still resolve preferred A");
    assert_eq!(
        refreshed.target.resolved_session_id.as_ref(),
        Some(&targets.a_session_id)
    );
    assert_eq!(&refreshed.target.binding, &targets.preferred);
    let refreshed_snapshot = refreshed
        .snapshot
        .as_ref()
        .expect("refreshed A should expose its snapshot");
    assert_eq!(refreshed_snapshot.session_id, targets.a_session_id);
    assert_eq!(refreshed_snapshot.text, "preferred A output");
    assert_eq!(refreshed.captured_bytes, "preferred A output".len());
    let refreshed_document = context_json(
        &targets.workspace,
        &targets.agent_session_id,
        AgentWorkspaceDocumentKind::TerminalSnapshotContext,
    );
    // `target_context` uses None to mean "take the snapshot source by preferred binding rules", and the document layer falls back to
    // `session.target.terminal_session_id`, so the preferred A must be recorded exactly here, not B or null.
    assert_eq!(
        refreshed_document["targetTerminalSessionId"].as_str(),
        Some(targets.a_session_id.as_str()),
        "preferred target refresh must record the preferred A source, never the explicit B source"
    );
    assert_ne!(
        refreshed_document["targetTerminalSessionId"].as_str(),
        Some(targets.b_session_id.as_str()),
        "refreshing the preferred target must not retain the explicit B snapshot source"
    );
    assert_eq!(
        refreshed_document["output"].as_str(),
        Some("preferred A output")
    );
    let refreshed_target = context_json(
        &targets.workspace,
        &targets.agent_session_id,
        AgentWorkspaceDocumentKind::TargetBindingContext,
    );
    assert_eq!(
        refreshed_target["binding"]["bindingId"].as_str(),
        Some("binding-a")
    );
    assert_eq!(
        refreshed_target["binding"]["targetTerminalSessionId"].as_str(),
        Some(targets.a_session_id.as_str())
    );
    assert_eq!(
        targets
            .workspace
            .stored_session(&targets.agent_session_id)
            .target
            .as_ref(),
        Some(&targets.preferred)
    );
    assert_eq!(
        targets.sessions.create_count(),
        0,
        "context reads and snapshot writes must not start another CLI"
    );
}

/// When B has exited or no longer exists, the real service must return not_found for the explicit target; it must not fall back to preferred A,
/// nor overwrite the last successfully written B snapshot or change the A binding with a failing request.
///
/// @author kongweiguang
#[tokio::test]
async fn exited_or_missing_explicit_target_returns_not_found_without_overwriting_snapshot() {
    let targets = continuity_targets().await;
    record_terminal_output(
        &targets.service,
        &targets.agent_session_id,
        &targets.b_session_id,
        "first B snapshot",
    )
    .await
    .expect("initial explicit B snapshot should be recorded");
    let document_before = targets
        .workspace
        .context_document(
            &targets.agent_session_id,
            AgentWorkspaceDocumentKind::TerminalSnapshotContext,
        )
        .expect("initial B snapshot document should exist");

    targets
        .sessions
        .set_lifecycle(&targets.b_session_id, SessionLifecycle::Exited);
    let error = record_terminal_output(
        &targets.service,
        &targets.agent_session_id,
        &targets.b_session_id,
        "must not replace exited B",
    )
    .await
    .expect_err("exited explicit target must not be accepted");
    assert_eq!(error.public_code(), PublicErrorCode::NotFound);
    assert_eq!(error.public_message(), "Terminal snapshot target not found");
    assert_eq!(
        targets.workspace.context_document(
            &targets.agent_session_id,
            AgentWorkspaceDocumentKind::TerminalSnapshotContext
        ),
        Some(document_before.clone())
    );
    let unchanged = context_json(
        &targets.workspace,
        &targets.agent_session_id,
        AgentWorkspaceDocumentKind::TerminalSnapshotContext,
    );
    assert_eq!(
        unchanged["targetTerminalSessionId"].as_str(),
        Some(targets.b_session_id.as_str())
    );
    assert_eq!(unchanged["output"].as_str(), Some("first B snapshot"));

    targets.sessions.remove(&targets.b_session_id);
    let error = record_terminal_output(
        &targets.service,
        &targets.agent_session_id,
        &targets.b_session_id,
        "must not replace missing B",
    )
    .await
    .expect_err("missing explicit target must not be accepted");
    assert_eq!(error.public_code(), PublicErrorCode::NotFound);
    assert_eq!(error.public_message(), "Terminal snapshot target not found");
    assert_eq!(
        targets.workspace.context_document(
            &targets.agent_session_id,
            AgentWorkspaceDocumentKind::TerminalSnapshotContext
        ),
        Some(document_before)
    );
    assert_eq!(
        targets
            .workspace
            .stored_session(&targets.agent_session_id)
            .target
            .as_ref(),
        Some(&targets.preferred),
        "a failed explicit snapshot must not fall back to A or rebind"
    );
}

/// When the Agent CLI is not Running or the session is not Active, the real write gate must reject; failures must never touch
/// already successfully written snapshots nor change the preferred binding to the explicit request target.
///
/// @author kongweiguang
#[tokio::test]
async fn snapshot_write_rejects_nonrunning_cli_and_inactive_session() {
    let targets = continuity_targets().await;
    record_terminal_output(
        &targets.service,
        &targets.agent_session_id,
        &targets.b_session_id,
        "first B snapshot",
    )
    .await
    .expect("initial explicit B snapshot should be recorded");
    let document_before = targets
        .workspace
        .context_document(
            &targets.agent_session_id,
            AgentWorkspaceDocumentKind::TerminalSnapshotContext,
        )
        .expect("initial B snapshot document should exist");

    targets
        .sessions
        .set_lifecycle(&targets.agent_terminal_session_id, SessionLifecycle::Exited);
    let error = record_terminal_output(
        &targets.service,
        &targets.agent_session_id,
        &targets.b_session_id,
        "must not write when CLI exited",
    )
    .await
    .expect_err("non-running Agent CLI must reject the snapshot");
    assert_eq!(error.public_code(), PublicErrorCode::Conflict);
    assert_eq!(error.public_message(), "Agent CLI session is not running");
    assert_eq!(
        targets.workspace.context_document(
            &targets.agent_session_id,
            AgentWorkspaceDocumentKind::TerminalSnapshotContext
        ),
        Some(document_before.clone())
    );

    targets.sessions.set_lifecycle(
        &targets.agent_terminal_session_id,
        SessionLifecycle::Running,
    );
    targets
        .workspace
        .set_session_status(&targets.agent_session_id, AgentSessionStatus::Archived);
    targets.sessions.remove(&targets.agent_terminal_session_id);
    let error = record_terminal_output(
        &targets.service,
        &targets.agent_session_id,
        &targets.b_session_id,
        "must not write when session archived",
    )
    .await
    .expect_err("non-active Agent session must reject the snapshot");
    assert_eq!(error.public_code(), PublicErrorCode::Conflict);
    assert_eq!(error.public_message(), "Agent session is not active");
    assert_eq!(
        targets.workspace.context_document(
            &targets.agent_session_id,
            AgentWorkspaceDocumentKind::TerminalSnapshotContext
        ),
        Some(document_before)
    );
    assert_eq!(
        targets
            .workspace
            .stored_session(&targets.agent_session_id)
            .target
            .as_ref(),
        Some(&targets.preferred)
    );
    assert_eq!(targets.sessions.create_count(), 0);
}
