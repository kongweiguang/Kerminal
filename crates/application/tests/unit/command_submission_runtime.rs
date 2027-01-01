//! UI and MCP terminal submission tests call the real CommandsService use cases.
//!
//! @author kongweiguang

use super::*;
use crate::{
    AppError, AppResult, PublicErrorCode,
    commands::{
        CommandHistoryAvailability, CommandHistoryClearRequest, CommandHistoryDraft,
        CommandHistoryRepository, CommandSuggestionProvider, SnippetImportBatchRequest,
        SnippetImportBatchState, SnippetRepository, VersionedCommandDefinition, WorkflowRepository,
    },
    operations::{
        CurrentTerminalProxyRequest, FutureProxyPolicyStore, PortForwardRuntime,
        PortForwardRuntimeHandle, PortForwardService, TerminalProxyApplication,
        TerminalProxyApplyOutcome, TerminalProxyReconcileOutcome, TerminalProxyUnavailableReason,
    },
    sessions::{
        CreateSessionRequest, PlainTextSnapshot, PlainTextSnapshotRequest, RenderSnapshot,
        RenderSnapshotRequest, SessionChange, SessionChangeKind, SessionFilter,
        SessionRuntimeMetadata, SessionService, SessionSubscription, ShellCommandOutcome,
        ShellCommandRequest, TerminalCommandContext, TerminalSearchRequest, TerminalSearchResult,
        TerminalSelection, TerminalWriteReceipt, UiCommandLineRequest, UiSessionBinding,
        UiTerminalCommandSubmissionReceipt, UiTerminalCommandSubmissionRequest,
    },
};
use async_trait::async_trait;
use kerminal_domain::{
    commands::{
        CommandHistoryEntry, CommandHistoryListRequest, CommandSuggestionCandidate,
        CommandSuggestionRequest, CommandWorkflow, SnippetCatalogItem, SnippetCatalogListRequest,
        SnippetCatalogOrigin, SnippetDefinition, SuggestionProviderKind, WorkflowListRequest,
    },
    identity::{HostId, SessionId},
    operations::{
        ForwardEndpoint, ForwardKind, PortForwardConfig, ProxyProtocol, RemoteAccessScope,
    },
    preferences::ConfigRevision,
    sessions::{SessionInfo, SessionTarget, SshSessionTarget, TerminalSize},
};
use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio_util::sync::CancellationToken;

/// Observe with a stable in-memory repository whether the real CommandsService submitted the history draft.
#[derive(Default)]
struct CapturingHistoryRepository {
    drafts: Mutex<Vec<CommandHistoryDraft>>,
    append_error: Mutex<Option<AppError>>,
}

impl CapturingHistoryRepository {
    /// Return a copy of the history draft captured during the test, avoiding exposing internal locks.
    fn drafts(&self) -> Vec<CommandHistoryDraft> {
        self.drafts
            .lock()
            .expect("history test mutex should not be poisoned")
            .clone()
    }
}

#[async_trait]
impl CommandHistoryRepository for CapturingHistoryRepository {
    /// The test repository is always available, keeping SQLite startup state out of submission judgement.
    fn availability(&self) -> CommandHistoryAvailability {
        CommandHistoryAvailability::Available
    }

    /// These scenarios never query history; unexpected calls return an empty set.
    async fn list(
        &self,
        _request: CommandHistoryListRequest,
    ) -> AppResult<Vec<CommandHistoryEntry>> {
        Ok(Vec::new())
    }

    /// Injectable write errors stay empty in success scenarios; normally drafts are recorded to verify the use case reaches the single history write port.
    ///
    /// @author kongweiguang
    async fn append(&self, draft: CommandHistoryDraft) -> AppResult<CommandHistoryEntry> {
        if let Some(error) = self
            .append_error
            .lock()
            .expect("history test mutex should not be poisoned")
            .take()
        {
            return Err(error);
        }
        self.drafts
            .lock()
            .expect("history test mutex should not be poisoned")
            .push(draft.clone());
        Ok(CommandHistoryEntry {
            id: "history-test-entry".to_owned(),
            command: draft.command,
            source: draft.source,
            target: draft.target,
            session_id: draft.session_id,
            pane_id: draft.pane_id,
            tab_id: draft.tab_id,
            profile_id: draft.profile_id,
            remote_host_id: draft.remote_host_id,
            cwd: draft.cwd,
            shell: draft.shell,
            created_at: "2026-10-17T00:00:00Z".to_owned(),
        })
    }

    /// These scenarios never delete history; return a miss.
    async fn delete(&self, _entry_id: String) -> AppResult<bool> {
        Ok(false)
    }

    /// These scenarios never clean history; return zero deletions.
    async fn clear(&self, _request: CommandHistoryClearRequest) -> AppResult<u64> {
        Ok(0)
    }
}

/// Other command dependencies explicitly refuse non-participating calls, keeping the test scoped to submission and history boundaries.
struct UnusedSnippetRepository;

#[async_trait]
impl SnippetRepository for UnusedSnippetRepository {
    /// This test never reads the snippet catalog.
    async fn list(
        &self,
        _request: SnippetCatalogListRequest,
    ) -> AppResult<Vec<SnippetCatalogItem>> {
        unused_endpoint()
    }

    /// These scenarios never verify snippet catalog identity.
    async fn catalog_identity_exists(
        &self,
        _origin: SnippetCatalogOrigin,
        _snippet_id: String,
    ) -> AppResult<bool> {
        unused_endpoint()
    }

    /// These scenarios never commit snippet import batches.
    async fn commit_import_batch(
        &self,
        _request: SnippetImportBatchRequest,
    ) -> AppResult<SnippetImportBatchState> {
        unused_endpoint()
    }

    /// These scenarios never read snippet import receipts.
    async fn import_batch_status(&self, _batch_id: String) -> AppResult<SnippetImportBatchState> {
        unused_endpoint()
    }

    /// This test never reads user snippets.
    async fn get_user(&self, _snippet_id: String) -> AppResult<Option<SnippetDefinition>> {
        unused_endpoint()
    }

    /// This test never saves user snippets.
    async fn save_user(&self, _definition: SnippetDefinition) -> AppResult<SnippetDefinition> {
        unused_endpoint()
    }

    /// This test never deletes user snippets.
    async fn delete_user(&self, _snippet_id: String) -> AppResult<bool> {
        unused_endpoint()
    }

    /// This test never reads versioned user snippets.
    async fn get_user_versioned(
        &self,
        _snippet_id: String,
    ) -> AppResult<Option<VersionedCommandDefinition<SnippetDefinition>>> {
        unused_endpoint()
    }

    /// This test never saves versioned user snippets.
    async fn save_user_versioned(
        &self,
        _definition: SnippetDefinition,
        _expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedCommandDefinition<SnippetDefinition>> {
        unused_endpoint()
    }

    /// This test never deletes versioned user snippets.
    async fn delete_user_versioned(
        &self,
        _snippet_id: String,
        _expected_revision: ConfigRevision,
    ) -> AppResult<bool> {
        unused_endpoint()
    }
}

/// Workflow dependencies do not participate in the MCP terminal.write test; all unexpected calls fail closed.
struct UnusedWorkflowRepository;

#[async_trait]
impl WorkflowRepository for UnusedWorkflowRepository {
    /// This test never queries the workflow catalog.
    async fn list(&self, _request: WorkflowListRequest) -> AppResult<Vec<CommandWorkflow>> {
        unused_endpoint()
    }

    /// This test never reads workflows.
    async fn get(&self, _workflow_id: String) -> AppResult<Option<CommandWorkflow>> {
        unused_endpoint()
    }

    /// This test never saves workflows.
    async fn save(&self, _workflow: CommandWorkflow) -> AppResult<CommandWorkflow> {
        unused_endpoint()
    }

    /// This test never deletes workflows.
    async fn delete(&self, _workflow_id: String) -> AppResult<bool> {
        unused_endpoint()
    }

    /// This test never reads versioned workflows.
    async fn get_versioned(
        &self,
        _workflow_id: String,
    ) -> AppResult<Option<VersionedCommandDefinition<CommandWorkflow>>> {
        unused_endpoint()
    }

    /// This test never saves versioned workflows.
    async fn save_versioned(
        &self,
        _workflow: CommandWorkflow,
        _expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedCommandDefinition<CommandWorkflow>> {
        unused_endpoint()
    }

    /// This test never deletes versioned workflows.
    async fn delete_versioned(
        &self,
        _workflow_id: String,
        _expected_revision: ConfigRevision,
    ) -> AppResult<bool> {
        unused_endpoint()
    }
}

/// Suggestion sources do not participate in history submission; non-empty candidates must not change MCP write source or target either.
struct UnusedSuggestionProvider;

#[async_trait]
impl CommandSuggestionProvider for UnusedSuggestionProvider {
    /// No provider is declared, ensuring the test never triggers suggestion queries.
    fn supported_providers(&self) -> Vec<SuggestionProviderKind> {
        Vec::new()
    }

    /// This test never generates command suggestions.
    async fn suggest(
        &self,
        _request: CommandSuggestionRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<Vec<CommandSuggestionCandidate>> {
        Ok(Vec::new())
    }
}

/// The fake terminal records raw bytes and can advance the prompt or end the session before the full ACK returns.
struct ReceiptSessionService {
    session: AsyncMutex<SessionInfo>,
    command_context: AsyncMutex<TerminalCommandContext>,
    write_result: AsyncMutex<Option<AppResult<TerminalWriteReceipt>>>,
    after_write_session: AsyncMutex<Option<SessionInfo>>,
    after_write_context: AsyncMutex<Option<TerminalCommandContext>>,
    writes: Mutex<Vec<Vec<u8>>>,
    ui_command_submissions: Mutex<Vec<UiCommandLineRequest>>,
    ui_input_command_submissions: Mutex<Vec<UiTerminalCommandSubmissionRequest>>,
    ui_command_submission_error: Mutex<Option<AppError>>,
    ui_command_cancel_after_ack: Mutex<Option<CancellationToken>>,
    shell_results: AsyncMutex<VecDeque<TestShellCommandResult>>,
    shell_commands: Mutex<Vec<String>>,
    shell_bindings: Mutex<Vec<Option<UiSessionBinding>>>,
    changes: watch::Sender<SessionChange>,
    pause_after_next_shell: AtomicBool,
    pause_after_shell_count: AtomicUsize,
    list_calls: AtomicUsize,
    context_calls: AtomicUsize,
}

impl ReceiptSessionService {
    /// Pin pre-input state and writer receipts, letting tests simulate rapid state changes occurring before the ACK.
    ///
    /// @author kongweiguang
    fn new(
        session: SessionInfo,
        context: TerminalCommandContext,
        write_result: AppResult<TerminalWriteReceipt>,
        after_write_session: Option<SessionInfo>,
        after_write_context: Option<TerminalCommandContext>,
    ) -> Self {
        Self {
            session: AsyncMutex::new(session),
            command_context: AsyncMutex::new(context),
            write_result: AsyncMutex::new(Some(write_result)),
            after_write_session: AsyncMutex::new(after_write_session),
            after_write_context: AsyncMutex::new(after_write_context),
            writes: Mutex::new(Vec::new()),
            ui_command_submissions: Mutex::new(Vec::new()),
            ui_input_command_submissions: Mutex::new(Vec::new()),
            ui_command_submission_error: Mutex::new(None),
            ui_command_cancel_after_ack: Mutex::new(None),
            shell_results: AsyncMutex::new(VecDeque::new()),
            shell_commands: Mutex::new(Vec::new()),
            shell_bindings: Mutex::new(Vec::new()),
            changes: watch::channel(SessionChange {
                revision: 0,
                kind: SessionChangeKind::Output,
            })
            .0,
            pause_after_next_shell: AtomicBool::new(false),
            pause_after_shell_count: AtomicUsize::new(0),
            list_calls: AtomicUsize::new(0),
            context_calls: AtomicUsize::new(0),
        }
    }

    /// Queue definite real shell receipts for proxy-recovery use cases, so the fake never fakes success when the queue is exhausted.
    ///
    /// @author kongweiguang
    async fn queue_shell_results(&self, results: impl IntoIterator<Item = TestShellCommandResult>) {
        *self.shell_results.lock().await = results.into_iter().collect();
    }

    /// Use watch to simulate D and B arriving separately; the test depends on neither real terminals nor sleep polling.
    ///
    /// @author kongweiguang
    async fn set_prompt_ready(&self, ready: bool, advance_input: bool) {
        let mut context = self.command_context.lock().await;
        context.prompt_ready = ready;
        context.prompt_line_empty = ready;
        context.availability = if ready {
            crate::sessions::TerminalCommandAvailability::Available
        } else {
            crate::sessions::TerminalCommandAvailability::Unavailable(
                crate::sessions::TerminalCommandUnavailableReason::PromptNotReady,
            )
        };
        if advance_input {
            context.input_generation += 1;
        }
        drop(context);
        self.changes.send_modify(|change| change.revision += 1);
    }

    /// Only return copies of scripts the fake actually received, proving verification never replays apply or restore.
    ///
    /// @author kongweiguang
    fn shell_commands(&self) -> Vec<String> {
        self.shell_commands
            .lock()
            .expect("session test mutex should not be poisoned")
            .clone()
    }

    /// Return the binding carried by each managed command, proving post-stop recovery still points to the original owner and generation.
    ///
    /// @author kongweiguang
    fn shell_bindings(&self) -> Vec<Option<UiSessionBinding>> {
        self.shell_bindings
            .lock()
            .expect("session test mutex should not be poisoned")
            .clone()
    }

    /// Return copies of raw input the test received, verifying skipped history never alters sent bytes.
    fn writes(&self) -> Vec<Vec<u8>> {
        self.writes
            .lock()
            .expect("session test mutex should not be poisoned")
            .clone()
    }

    /// Return copies of single command-line requests, confirming the use case never splits body and Enter into two writes.
    ///
    /// @author kongweiguang
    fn ui_command_submissions(&self) -> Vec<UiCommandLineRequest> {
        self.ui_command_submissions
            .lock()
            .expect("session test mutex should not be poisoned")
            .clone()
    }

    /// Return one-shot UI input command attempts, distinguishing exact writer ACK, failure, and unknown outcomes without exposing internal locks.
    ///
    /// @author kongweiguang
    fn ui_input_command_submissions(&self) -> Vec<UiTerminalCommandSubmissionRequest> {
        self.ui_input_command_submissions
            .lock()
            .expect("session test mutex should not be poisoned")
            .clone()
    }

    /// Simulate the production gate exact-generation eligibility while still echoing plain input ACKs, verifying fail-closed history boundaries.
    ///
    /// @author kongweiguang
    async fn apply_ui_command_submission(
        &self,
        request: UiTerminalCommandSubmissionRequest,
    ) -> AppResult<UiTerminalCommandSubmissionReceipt> {
        let session = self.session.lock().await;
        let mut context = self.command_context.lock().await;
        if session.lifecycle != kerminal_domain::sessions::SessionLifecycle::Running
            || session.session_id != request.input.binding.session_id
            || session.owner != request.input.binding.owner
            || context.session_id != request.input.binding.session_id
            || context.owner != request.input.binding.owner
            || context.session_generation != request.input.binding.session_generation
        {
            return Err(AppError::conflict(
                "test UI command submission binding no longer owns the active generation",
            ));
        }
        let command_associated = request.input.expected_context == Some(context.version())
            && context.availability == crate::sessions::TerminalCommandAvailability::Available
            && request.input.projection == crate::sessions::UiInputProjection::Tracked
            && request.input.event == super::enter_event();
        self.ui_input_command_submissions
            .lock()
            .expect("session test mutex should not be poisoned")
            .push(request);
        if let Some(error) = self
            .ui_command_submission_error
            .lock()
            .expect("session test mutex should not be poisoned")
            .take()
        {
            return Err(error);
        }

        context.input_generation = context
            .input_generation
            .checked_add(1)
            .ok_or_else(|| AppError::outcome_unknown("test input generation overflow"))?;
        context.prompt_epoch = context.prompt_epoch.saturating_add(1);
        context.prompt_line_empty = true;
        if let Some(cancellation) = self
            .ui_command_cancel_after_ack
            .lock()
            .expect("session test mutex should not be poisoned")
            .take()
        {
            cancellation.cancel();
        }
        Ok(UiTerminalCommandSubmissionReceipt {
            context: context.clone(),
            command_associated,
        })
    }
}

/// Simulate the single real outcome of managed commands with exit codes or unknown receipts, never synthesizing success in verification flows.
#[derive(Clone, Copy)]
enum TestShellCommandResult {
    Finished(i32),
    Unknown(crate::sessions::ShellCommandUnknownReason),
}

/// The port-forwarding fake only keeps actual bindings and fault subscriptions; shutdown follows the production application-service resource reclamation path.
struct RecoveryPortForwardRuntime;

struct RecoveryPortForwardHandle {
    endpoint: ForwardEndpoint,
    failures: watch::Receiver<Option<PublicErrorCode>>,
    _failure_sender: watch::Sender<Option<PublicErrorCode>>,
}

#[async_trait]
impl PortForwardRuntime for RecoveryPortForwardRuntime {
    /// Reuse requested endpoints to build fake handles; the test only verifies owner start/stop without binding real sockets.
    async fn start(
        &self,
        _id: String,
        config: PortForwardConfig,
        _cancel: CancellationToken,
    ) -> AppResult<Arc<dyn PortForwardRuntimeHandle>> {
        let (failure_sender, failures) = watch::channel(None);
        Ok(Arc::new(RecoveryPortForwardHandle {
            endpoint: config.bind,
            failures,
            _failure_sender: failure_sender,
        }))
    }
}

#[async_trait]
impl PortForwardRuntimeHandle for RecoveryPortForwardHandle {
    /// Return the binding endpoints accepted by the fake adapter, keeping tests free of platform network resources.
    fn actual_bind(&self) -> ForwardEndpoint {
        self.endpoint.clone()
    }

    /// Maintain a fault-free active state; the stop test still has the real service cancel this monitoring task.
    fn subscribe_failure(&self) -> watch::Receiver<Option<PublicErrorCode>> {
        self.failures.clone()
    }

    /// The fake handle holds no external resources and accepts production stop requests to cover owner cleanup and policy cancellation.
    async fn close_until(&self, _deadline: tokio::time::Instant) -> AppResult<()> {
        Ok(())
    }
}

#[async_trait]
impl SessionService for ReceiptSessionService {
    /// This test only binds existing sessions and never creates terminals.
    async fn create(&self, _request: CreateSessionRequest) -> AppResult<SessionInfo> {
        unused_endpoint()
    }

    /// This test only binds existing sessions and never creates terminals.
    async fn create_cancellable(
        &self,
        _request: CreateSessionRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        unused_endpoint()
    }

    /// The submission use case only needs target metadata read by explicit session ID.
    async fn list(&self, _filter: SessionFilter) -> AppResult<Vec<SessionInfo>> {
        self.list_calls.fetch_add(1, Ordering::SeqCst);
        Ok(vec![self.session.lock().await.clone()])
    }

    /// The test refuses MCP writes that rebuild eligibility via runtime metadata bypass.
    async fn runtime_metadata(&self, _session_id: SessionId) -> AppResult<SessionRuntimeMetadata> {
        unused_endpoint()
    }

    /// Count calls of this interface, confirming MCP history never depends on a fresh prompt snapshot after the writer ACK.
    async fn terminal_command_context(
        &self,
        _session_id: SessionId,
    ) -> AppResult<TerminalCommandContext> {
        self.context_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.command_context.lock().await.clone())
    }

    /// All test input is sent through the receipt-carrying writer path below.
    async fn write(&self, _session_id: SessionId, bytes: Vec<u8>) -> AppResult<()> {
        self.writes
            .lock()
            .expect("session test mutex should not be poisoned")
            .push(bytes);
        Ok(())
    }

    /// Keep raw bytes first, then return the ack; the post-state may become the next prompt or Exited before returning.
    async fn write_with_receipt(
        &self,
        session_id: SessionId,
        bytes: Vec<u8>,
    ) -> AppResult<TerminalWriteReceipt> {
        self.write(session_id, bytes).await?;
        if let Some(session) = self.after_write_session.lock().await.take() {
            *self.session.lock().await = session;
        }
        if let Some(context) = self.after_write_context.lock().await.take() {
            *self.command_context.lock().await = context;
        }
        self.write_result
            .lock()
            .await
            .take()
            .unwrap_or_else(|| Err(AppError::unsupported("test writer has no receipt")))
    }

    /// This test sends no key or paste events.
    async fn write_input(
        &self,
        _session_id: SessionId,
        _event: kerminal_terminal::input::TerminalInputEvent,
    ) -> AppResult<()> {
        unused_endpoint()
    }

    /// The fake re-verifies session, UI owner, and generation at the entry, verifying the application use case passes exact target identity.
    ///
    /// @author kongweiguang
    async fn submit_ui_command_line(
        &self,
        request: UiCommandLineRequest,
    ) -> AppResult<TerminalCommandContext> {
        let session = self.session.lock().await;
        let context = self.command_context.lock().await;
        if session.lifecycle != kerminal_domain::sessions::SessionLifecycle::Running
            || session.session_id != request.binding.session_id
            || session.owner != request.binding.owner
            || context.session_id != request.binding.session_id
            || context.owner != request.binding.owner
            || context.session_generation != request.binding.session_generation
        {
            return Err(AppError::conflict(
                "test UI command binding no longer owns the active generation",
            ));
        }
        self.ui_command_submissions
            .lock()
            .expect("session test mutex should not be poisoned")
            .push(request);
        Ok(context.clone())
    }

    /// Re-verify pinned binding/context at the same fake writer gate and capture the single atomic submission of body and Enter.
    ///
    /// @author kongweiguang
    async fn write_ui_command_submission(
        &self,
        request: UiTerminalCommandSubmissionRequest,
    ) -> AppResult<TerminalCommandContext> {
        self.apply_ui_command_submission(request)
            .await
            .map(|receipt| receipt.context)
    }

    /// Hand application only same-generation input eligibility verified by the test fake itself as trusted command-association receipts.
    ///
    /// @author kongweiguang
    async fn write_ui_command_submission_with_receipt(
        &self,
        request: UiTerminalCommandSubmissionRequest,
    ) -> AppResult<UiTerminalCommandSubmissionReceipt> {
        self.apply_ui_command_submission(request).await
    }

    /// This test never resizes the terminal grid.
    async fn resize(&self, _session_id: SessionId, _size: TerminalSize) -> AppResult<()> {
        unused_endpoint()
    }

    /// This test never generates GPU render snapshots.
    async fn render_snapshot(
        &self,
        _session_id: SessionId,
        _request: RenderSnapshotRequest,
    ) -> AppResult<RenderSnapshot> {
        unused_endpoint()
    }

    /// This test never changes the terminal palette.
    async fn set_palette(
        &self,
        _session_id: SessionId,
        _palette: kerminal_terminal::snapshot::TerminalPalette,
    ) -> AppResult<()> {
        unused_endpoint()
    }

    /// This test never changes scrollback limits.
    async fn set_scrollback_limit(
        &self,
        _session_id: SessionId,
        _lines: usize,
    ) -> AppResult<usize> {
        unused_endpoint()
    }

    /// This test never reads terminal text snapshots.
    async fn plaintext_snapshot(
        &self,
        _session_id: SessionId,
        _request: PlainTextSnapshotRequest,
    ) -> AppResult<PlainTextSnapshot> {
        unused_endpoint()
    }

    /// This test never scrolls the terminal viewport.
    async fn scroll(
        &self,
        _session_id: SessionId,
        _request: crate::sessions::ScrollRequest,
    ) -> AppResult<()> {
        unused_endpoint()
    }

    /// This fake only verifies command submission and maintains no session-bound render viewport.
    ///
    /// @author kongweiguang
    async fn scroll_ui(
        &self,
        _binding: crate::sessions::UiSessionBinding,
        _request: crate::sessions::ScrollRequest,
    ) -> AppResult<()> {
        unused_endpoint()
    }

    /// This test never changes terminal selection.
    async fn set_selection(
        &self,
        _session_id: SessionId,
        _selection: Option<TerminalSelection>,
    ) -> AppResult<()> {
        unused_endpoint()
    }

    /// This test never reads selection text.
    async fn selected_text(&self, _session_id: SessionId) -> AppResult<Option<String>> {
        unused_endpoint()
    }

    /// This test never searches scrollback.
    async fn search(
        &self,
        _session_id: SessionId,
        _request: TerminalSearchRequest,
    ) -> AppResult<TerminalSearchResult> {
        unused_endpoint()
    }

    /// This test never creates remote reconnects.
    async fn reconnect_cancellable(
        &self,
        _session_id: SessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        unused_endpoint()
    }

    /// This test never closes runtime sessions.
    async fn close(&self, _session_id: SessionId) -> AppResult<()> {
        unused_endpoint()
    }

    /// This test never waits for close deadlines.
    async fn close_until(
        &self,
        _session_id: SessionId,
        _deadline: tokio::time::Instant,
    ) -> AppResult<()> {
        unused_endpoint()
    }

    /// This test never closes application session sets.
    async fn close_all(&self) -> AppResult<()> {
        unused_endpoint()
    }

    /// Reuse the controllable watch, ensuring recovery from the current snapshot still works when the prompt arrives before subscription.
    async fn subscribe(&self, _session_id: SessionId) -> AppResult<SessionSubscription> {
        Ok(SessionSubscription::from_receiver(self.changes.subscribe()))
    }

    /// Drive managed shell calls with preset results, optionally separating D and B for specified probes.
    ///
    /// @author kongweiguang
    async fn execute_shell_command(
        &self,
        request: ShellCommandRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<ShellCommandOutcome> {
        let command_id = request.command_id;
        self.shell_bindings
            .lock()
            .expect("session test mutex should not be poisoned")
            .push(request.expected_ui_binding.clone());
        let command_count = {
            let mut commands = self
                .shell_commands
                .lock()
                .expect("session test mutex should not be poisoned");
            commands.push(request.command);
            commands.len()
        };
        if self.pause_after_next_shell.swap(false, Ordering::SeqCst)
            || self.pause_after_shell_count.load(Ordering::SeqCst) == command_count
        {
            self.set_prompt_ready(false, false).await;
        }
        match self.shell_results.lock().await.pop_front() {
            Some(TestShellCommandResult::Finished(exit_code)) => {
                Ok(ShellCommandOutcome::Finished {
                    command_id,
                    exit_code,
                })
            }
            Some(TestShellCommandResult::Unknown(reason)) => {
                Ok(ShellCommandOutcome::Unknown { command_id, reason })
            }
            None => Err(AppError::unsupported(
                "proxy recovery fake has no queued shell result",
            )),
        }
    }
}

/// Assemble the actual submission use case onto in-memory ports; uninvolved service dependencies use fail-closed test adapters.
fn commands_service(
    history: Arc<CapturingHistoryRepository>,
    sessions: Arc<ReceiptSessionService>,
) -> CommandsService {
    CommandsService::new(
        history,
        Arc::new(UnusedSnippetRepository),
        Arc::new(UnusedWorkflowRepository),
        Arc::new(UnusedSuggestionProvider),
        sessions,
    )
}

/// Assemble the unique UI SSH binding, real application services, and isolated forwarding adapter for proxy-recovery scenarios.
///
/// @author kongweiguang
struct ProxyRecoveryFixture {
    proxy: TerminalProxyApplication,
    port_forwards: PortForwardService,
    sessions: Arc<ReceiptSessionService>,
    binding: UiSessionBinding,
    forward_id: String,
}

/// Create remote-dynamic forwarding without network side effects; the test only verifies production application-layer owner lifecycle.
///
/// @author kongweiguang
async fn proxy_recovery_fixture() -> ProxyRecoveryFixture {
    let session_id = super::session_id();
    let owner = super::ui_owner();
    let host_id = HostId::parse("host-proxy-recovery").expect("fixture host id is valid");
    let version = super::TerminalCommandContextVersion {
        session_generation: 7,
        prompt_epoch: 11,
        input_generation: 19,
    };
    let context = super::context(
        session_id.clone(),
        owner.clone(),
        version,
        crate::sessions::TerminalCommandAvailability::Available,
        true,
    );
    let mut session = super::session(session_id.clone(), owner.clone());
    session.target = SessionTarget::Ssh(SshSessionTarget {
        host_id: host_id.clone(),
        working_directory: None,
        command: None,
    });
    let sessions = Arc::new(ReceiptSessionService::new(
        session,
        context,
        Err(AppError::unsupported("proxy test does not write raw input")),
        None,
        None,
    ));
    let history = Arc::new(CapturingHistoryRepository::default());
    let commands = commands_service(history, sessions.clone());
    let policy = FutureProxyPolicyStore::new();
    let port_forwards = PortForwardService::new(Arc::new(RecoveryPortForwardRuntime))
        .with_future_proxy_policy_store(policy.clone());
    let started = port_forwards
        .start(
            PortForwardConfig {
                host_id,
                name: "isolated recovery fixture".to_owned(),
                kind: ForwardKind::RemoteDynamic,
                bind: ForwardEndpoint::new("127.0.0.1", 1080)
                    .expect("fixture bind endpoint is valid"),
                destination: None,
                proxy_protocol: Some(ProxyProtocol::Socks5),
                remote_access_scope: Some(RemoteAccessScope::Loopback),
                proxy_apply_scope: Default::default(),
            },
            CancellationToken::new(),
        )
        .await
        .expect("isolated fake forward starts");
    let forward_id = started.forward.id;
    let proxy = TerminalProxyApplication::new(
        Arc::new(commands),
        sessions.clone(),
        port_forwards.clone(),
        policy,
    );
    ProxyRecoveryFixture {
        proxy,
        port_forwards,
        sessions,
        binding: UiSessionBinding {
            session_id,
            owner,
            session_generation: version.session_generation,
        },
        forward_id,
    }
}

/// First obtain the real Applied receipt, then clean the forwarding through production stop, covering recovery boundaries after tunnel stop.
///
/// @author kongweiguang
async fn stop_after_confirmed_proxy_apply(fixture: &ProxyRecoveryFixture) {
    fixture
        .sessions
        .queue_shell_results([TestShellCommandResult::Finished(0)])
        .await;
    let applied = fixture
        .proxy
        .apply_current(
            CurrentTerminalProxyRequest {
                forward_id: fixture.forward_id.clone(),
                binding: fixture.binding.clone(),
            },
            CancellationToken::new(),
        )
        .await
        .expect("fake shell returns a known apply result");
    assert_eq!(applied.outcome, TerminalProxyApplyOutcome::Applied);

    fixture
        .port_forwards
        .stop(&fixture.forward_id)
        .await
        .expect("production service stops the fake forward");
    assert!(
        fixture
            .port_forwards
            .get(&fixture.forward_id)
            .await
            .is_none()
    );
}

/// After stopping the original forward, verification and recovery of the same UI session generation still work without depending on the active forward list.
///
/// @author kongweiguang
#[tokio::test]
async fn stopped_forward_keeps_same_binding_recovery_available() {
    let fixture = proxy_recovery_fixture().await;
    stop_after_confirmed_proxy_apply(&fixture).await;

    fixture
        .sessions
        .queue_shell_results([
            TestShellCommandResult::Finished(1),
            TestShellCommandResult::Finished(1),
            TestShellCommandResult::Finished(0),
            TestShellCommandResult::Finished(0),
            TestShellCommandResult::Finished(0),
            TestShellCommandResult::Finished(0),
        ])
        .await;
    let reconciled = fixture
        .proxy
        .reconcile_unique_current_application(fixture.binding.clone(), CancellationToken::new())
        .await
        .expect("unique tracked application can be reconciled after stop")
        .expect("original transaction remains tracked");
    assert_eq!(reconciled.forward_id, fixture.forward_id);
    assert!(matches!(
        reconciled.outcome,
        TerminalProxyReconcileOutcome::Applied | TerminalProxyReconcileOutcome::AppliedWithChanges
    ));

    fixture
        .sessions
        .queue_shell_results([
            TestShellCommandResult::Finished(0),
            TestShellCommandResult::Finished(0),
            TestShellCommandResult::Finished(0),
        ])
        .await;
    let restored = fixture
        .proxy
        .restore_current(
            CurrentTerminalProxyRequest {
                forward_id: fixture.forward_id.clone(),
                binding: fixture.binding.clone(),
            },
            CancellationToken::new(),
        )
        .await
        .expect("restore remains callable after the original forward stopped");
    assert_eq!(restored.outcome, TerminalProxyApplyOutcome::Restored);
    assert!(
        fixture
            .sessions
            .shell_bindings()
            .iter()
            .all(|binding| binding.as_ref() == Some(&fixture.binding))
    );
}

/// Proxy readback waits for B after D, and after each probe finishes waits again for the next prompt of the same session.
///
/// @author kongweiguang
#[tokio::test]
async fn proxy_recovery_waits_for_each_prompt_after_command_completion() {
    let fixture = proxy_recovery_fixture().await;
    stop_after_confirmed_proxy_apply(&fixture).await;
    fixture.sessions.set_prompt_ready(false, false).await;
    fixture
        .sessions
        .queue_shell_results([
            TestShellCommandResult::Finished(1),
            TestShellCommandResult::Finished(1),
            TestShellCommandResult::Finished(0),
            TestShellCommandResult::Finished(0),
            TestShellCommandResult::Finished(0),
            TestShellCommandResult::Finished(0),
        ])
        .await;
    fixture
        .sessions
        .pause_after_next_shell
        .store(true, Ordering::SeqCst);

    let operation = fixture
        .proxy
        .reconcile_unique_current_application(fixture.binding.clone(), CancellationToken::new());
    tokio::pin!(operation);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(30), &mut operation)
            .await
            .is_err()
    );
    assert_eq!(fixture.sessions.shell_commands().len(), 1);

    fixture.sessions.set_prompt_ready(true, false).await;
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(30), &mut operation)
            .await
            .is_err()
    );
    assert_eq!(fixture.sessions.shell_commands().len(), 2);
    fixture.sessions.set_prompt_ready(true, false).await;

    let result = operation
        .await
        .expect("reconciliation completes")
        .expect("the original transaction remains tracked");
    assert_eq!(result.outcome, TerminalProxyReconcileOutcome::Applied);
    assert_eq!(fixture.sessions.shell_commands().len(), 7);
}

/// After the final probe completes, still wait for B so callers never receive Applied before the terminal returns to an operable state.
///
/// @author kongweiguang
#[tokio::test]
async fn proxy_recovery_waits_for_prompt_after_final_probe() {
    let fixture = proxy_recovery_fixture().await;
    stop_after_confirmed_proxy_apply(&fixture).await;
    fixture
        .sessions
        .queue_shell_results([
            TestShellCommandResult::Finished(1),
            TestShellCommandResult::Finished(1),
            TestShellCommandResult::Finished(0),
            TestShellCommandResult::Finished(0),
            TestShellCommandResult::Finished(0),
            TestShellCommandResult::Finished(0),
        ])
        .await;
    fixture
        .sessions
        .pause_after_shell_count
        .store(7, Ordering::SeqCst);

    let operation = fixture
        .proxy
        .reconcile_unique_current_application(fixture.binding.clone(), CancellationToken::new());
    tokio::pin!(operation);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(30), &mut operation)
            .await
            .is_err(),
        "the final D cannot be returned as ready before its following B"
    );
    assert_eq!(fixture.sessions.shell_commands().len(), 7);
    fixture.sessions.set_prompt_ready(true, false).await;
    let result = operation
        .await
        .expect("reconciliation completes after B")
        .expect("the original transaction remains tracked");
    assert_eq!(result.outcome, TerminalProxyReconcileOutcome::Applied);
    assert!(fixture.sessions.command_context.lock().await.prompt_ready);
}

/// Once new input appears while waiting after the active probe finishes, the whole readback chain stops immediately without sending backups probes to the new prompt.
///
/// @author kongweiguang
#[tokio::test]
async fn proxy_recovery_stops_after_input_changes_during_active_probe() {
    let fixture = proxy_recovery_fixture().await;
    stop_after_confirmed_proxy_apply(&fixture).await;
    fixture
        .sessions
        .queue_shell_results([
            TestShellCommandResult::Finished(1),
            TestShellCommandResult::Finished(1),
            TestShellCommandResult::Finished(0),
            TestShellCommandResult::Finished(0),
        ])
        .await;
    fixture
        .sessions
        .pause_after_shell_count
        .store(4, Ordering::SeqCst);
    let operation = fixture
        .proxy
        .reconcile_unique_current_application(fixture.binding.clone(), CancellationToken::new());
    tokio::pin!(operation);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(30), &mut operation)
            .await
            .is_err()
    );
    assert_eq!(fixture.sessions.shell_commands().len(), 4);
    fixture.sessions.set_prompt_ready(true, true).await;
    let result = operation
        .await
        .expect("the changed input returns a typed result")
        .expect("the original transaction remains tracked");
    assert_eq!(
        result.outcome,
        TerminalProxyReconcileOutcome::NotAvailable {
            reason: TerminalProxyUnavailableReason::PromptNotReady,
        }
    );
    assert_eq!(fixture.sessions.shell_commands().len(), 4);
}

/// When the active probe receipt is unknown, keep the original transaction; never send subsequent read-only commands to a possibly changed shell.
///
/// @author kongweiguang
#[tokio::test]
async fn proxy_recovery_stops_after_unknown_active_probe() {
    let fixture = proxy_recovery_fixture().await;
    stop_after_confirmed_proxy_apply(&fixture).await;
    fixture
        .sessions
        .queue_shell_results([
            TestShellCommandResult::Finished(1),
            TestShellCommandResult::Finished(1),
            TestShellCommandResult::Unknown(
                crate::sessions::ShellCommandUnknownReason::MissingCompletion,
            ),
            TestShellCommandResult::Finished(0),
        ])
        .await;
    let result = fixture
        .proxy
        .reconcile_unique_current_application(fixture.binding.clone(), CancellationToken::new())
        .await
        .expect("unknown active probe returns a typed result")
        .expect("the original transaction remains tracked");
    assert_eq!(
        result.outcome,
        TerminalProxyReconcileOutcome::Unknown {
            reason: crate::sessions::ShellCommandUnknownReason::MissingCompletion,
        }
    );
    assert_eq!(fixture.sessions.shell_commands().len(), 4);
}

/// After the user types while waiting for the next prompt, the stale readback must never inject probes into the changed terminal.
///
/// @author kongweiguang
#[tokio::test]
async fn proxy_recovery_does_not_probe_after_input_changes_while_waiting() {
    let fixture = proxy_recovery_fixture().await;
    stop_after_confirmed_proxy_apply(&fixture).await;
    fixture.sessions.set_prompt_ready(false, false).await;
    let operation = fixture
        .proxy
        .reconcile_unique_current_application(fixture.binding.clone(), CancellationToken::new());
    tokio::pin!(operation);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(30), &mut operation)
            .await
            .is_err()
    );
    fixture.sessions.set_prompt_ready(true, true).await;
    let result = operation
        .await
        .expect("the changed input returns a typed result")
        .expect("the original transaction remains tracked");
    assert_eq!(
        result.outcome,
        TerminalProxyReconcileOutcome::NotAvailable {
            reason: TerminalProxyUnavailableReason::PromptNotReady,
        }
    );
    assert_eq!(fixture.sessions.shell_commands().len(), 1);
}

/// Cancellation while waiting for the prompt never submits probes; unknown transactions remain for later verification.
///
/// @author kongweiguang
#[tokio::test]
async fn proxy_recovery_can_cancel_while_waiting_for_prompt() {
    let fixture = proxy_recovery_fixture().await;
    stop_after_confirmed_proxy_apply(&fixture).await;
    fixture.sessions.set_prompt_ready(false, false).await;
    let cancellation = CancellationToken::new();
    let operation = fixture
        .proxy
        .reconcile_unique_current_application(fixture.binding.clone(), cancellation.clone());
    tokio::pin!(operation);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(30), &mut operation)
            .await
            .is_err()
    );
    cancellation.cancel();
    let result = operation
        .await
        .expect("cancellation returns a typed result")
        .expect("the original transaction remains tracked");
    assert_eq!(
        result.outcome,
        TerminalProxyReconcileOutcome::Unknown {
            reason: crate::sessions::ShellCommandUnknownReason::Cancelled,
        }
    );
    assert_eq!(fixture.sessions.shell_commands().len(), 1);
}

/// Wrong generation neither discovers nor mutates the prior generation's recovery record.
///
/// @author kongweiguang
#[tokio::test]
async fn proxy_recovery_refuses_a_different_session_generation_without_shell_write() {
    let fixture = proxy_recovery_fixture().await;
    stop_after_confirmed_proxy_apply(&fixture).await;
    let mut wrong_binding = fixture.binding.clone();
    wrong_binding.session_generation += 1;

    assert!(
        fixture
            .proxy
            .reconcile_unique_current_application(wrong_binding.clone(), CancellationToken::new())
            .await
            .expect("wrong generation has no unique transaction")
            .is_none()
    );
    let result = fixture
        .proxy
        .restore_current(
            CurrentTerminalProxyRequest {
                forward_id: fixture.forward_id.clone(),
                binding: wrong_binding,
            },
            CancellationToken::new(),
        )
        .await
        .expect("stale binding is returned as a safe not-applied result");
    assert!(matches!(
        result.outcome,
        TerminalProxyApplyOutcome::NotApplied {
            reason: TerminalProxyUnavailableReason::SessionBindingMismatch
        }
    ));
    assert_eq!(fixture.sessions.shell_commands().len(), 1);
}

/// Unknown receipts run the original transaction probe only once; apply or restore shell scripts must never be auto-replayed.
///
/// @author kongweiguang
#[tokio::test]
async fn unknown_proxy_recovery_probes_original_transaction_without_replay() {
    let fixture = proxy_recovery_fixture().await;
    stop_after_confirmed_proxy_apply(&fixture).await;
    fixture
        .sessions
        .queue_shell_results([TestShellCommandResult::Unknown(
            crate::sessions::ShellCommandUnknownReason::MissingCompletion,
        )])
        .await;

    let result = fixture
        .proxy
        .reconcile_unique_current_application(fixture.binding.clone(), CancellationToken::new())
        .await
        .expect("unknown probe remains a typed result")
        .expect("original record remains uniquely tracked");

    assert_eq!(result.forward_id, fixture.forward_id);
    assert!(matches!(
        result.outcome,
        TerminalProxyReconcileOutcome::Unknown { .. }
    ));
    let commands = fixture.sessions.shell_commands();
    assert_eq!(commands.len(), 2, "one apply plus one read-only probe");
    assert!(
        fixture
            .sessions
            .shell_bindings()
            .iter()
            .all(|binding| binding.as_ref() == Some(&fixture.binding))
    );
}

/// Generate clear errors for absent paths, preventing test stubs from silently forging business success.
fn unused_endpoint<T>() -> AppResult<T> {
    Err(AppError::unsupported(
        "unused command submission test endpoint",
    ))
}

/// Build bindings consistent with the cached context plus explicit Enter events for the UI history regression test.
///
/// @author kongweiguang
fn ui_input(
    session_id: SessionId,
    owner: kerminal_domain::sessions::SessionOwner,
    version: super::TerminalCommandContextVersion,
) -> UiTerminalInputRequest {
    UiTerminalInputRequest {
        binding: UiSessionBinding {
            session_id,
            owner,
            session_generation: version.session_generation,
        },
        expected_context: Some(version),
        projection: crate::sessions::UiInputProjection::Tracked,
        event: super::enter_event(),
    }
}

/// Only complete writer ACKs of the same UI binding/context are written into User history.
///
/// @author kongweiguang
#[tokio::test]
async fn ui_typed_submission_history_requires_proven_writer_ack() {
    let session_id = super::session_id();
    let owner = super::ui_owner();
    let session = super::session(session_id.clone(), owner.clone());
    let expected = super::TerminalCommandContextVersion {
        session_generation: 7,
        prompt_epoch: 11,
        input_generation: 20,
    };
    let before = super::context(
        session_id.clone(),
        owner.clone(),
        expected,
        crate::sessions::TerminalCommandAvailability::Available,
        false,
    );
    let history = Arc::new(CapturingHistoryRepository::default());
    let sessions = Arc::new(ReceiptSessionService::new(
        session,
        before.clone(),
        Err(AppError::unsupported(
            "UI writer uses its structured request",
        )),
        None,
        None,
    ));
    let commands = commands_service(history.clone(), sessions.clone());

    let result = commands
        .submit_ui_terminal_command(
            ui_input(session_id.clone(), owner.clone(), expected),
            "dir".to_owned(),
            before,
            true,
            CancellationToken::new(),
        )
        .await
        .expect("structured UI writer should acknowledge the command");

    assert_eq!(
        result.context.input_generation,
        expected.input_generation + 1
    );
    assert!(
        result
            .history
            .history_record
            .is_some_and(|record| record.recorded)
    );
    assert_eq!(result.history.history_error_code, None);
    let drafts = history.drafts();
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].command, "dir");
    assert_eq!(
        drafts[0].source,
        kerminal_domain::commands::CommandHistorySource::User
    );
    assert_eq!(
        drafts[0].target,
        kerminal_domain::commands::CommandHistoryTarget::Local
    );
    assert_eq!(drafts[0].session_id.as_ref(), Some(&session_id));
    let expected_pane = match &owner {
        kerminal_domain::sessions::SessionOwner::Ui { pane_id, .. } => pane_id.clone(),
        _ => unreachable!("fixture owner is a UI pane"),
    };
    assert_eq!(drafts[0].pane_id.as_ref(), Some(&expected_pane));
    let submissions = sessions.ui_input_command_submissions();
    assert_eq!(submissions.len(), 1);
    assert_eq!(submissions[0].command, "dir");
    assert_eq!(submissions[0].input.event, super::enter_event());
    assert_eq!(submissions[0].input.expected_context, Some(expected));
}

/// Commands can still be sent when shell integration is unavailable, but the body lacks sufficient evidence for history.
///
/// @author kongweiguang
#[tokio::test]
async fn ui_typed_submission_history_skips_untrusted_shell_context() {
    let session_id = super::session_id();
    let owner = super::ui_owner();
    let expected = super::TerminalCommandContextVersion {
        session_generation: 7,
        prompt_epoch: 11,
        input_generation: 20,
    };
    let before = super::context(
        session_id.clone(),
        owner.clone(),
        expected,
        crate::sessions::TerminalCommandAvailability::Unavailable(
            crate::sessions::TerminalCommandUnavailableReason::ShellIntegrationDisabled,
        ),
        false,
    );
    let history = Arc::new(CapturingHistoryRepository::default());
    let sessions = Arc::new(ReceiptSessionService::new(
        super::session(session_id.clone(), owner.clone()),
        before.clone(),
        Err(AppError::unsupported(
            "UI writer uses its structured request",
        )),
        None,
        None,
    ));
    let commands = commands_service(history.clone(), sessions.clone());

    let result = commands
        .submit_ui_terminal_command(
            ui_input(session_id, owner, expected),
            "dir".to_owned(),
            before,
            true,
            CancellationToken::new(),
        )
        .await
        .expect("shell-integration state must not block ordinary UI input");

    assert_eq!(result.history.history_record, None);
    assert_eq!(result.history.history_error_code, None);
    assert!(history.drafts().is_empty());
    assert_eq!(sessions.ui_input_command_submissions().len(), 1);
}

/// When the prompt epoch changes during queueing but the input generation does not, the writer may send input yet cannot prove old-body association.
///
/// @author kongweiguang
#[tokio::test]
async fn ui_typed_submission_history_skips_stale_prompt_projection() {
    let session_id = super::session_id();
    let owner = super::ui_owner();
    let expected = super::TerminalCommandContextVersion {
        session_generation: 7,
        prompt_epoch: 11,
        input_generation: 20,
    };
    let before = super::context(
        session_id.clone(),
        owner.clone(),
        expected,
        crate::sessions::TerminalCommandAvailability::Available,
        false,
    );
    let history = Arc::new(CapturingHistoryRepository::default());
    let sessions = Arc::new(ReceiptSessionService::new(
        super::session(session_id.clone(), owner.clone()),
        before.clone(),
        Err(AppError::unsupported(
            "UI writer uses its structured request",
        )),
        None,
        None,
    ));
    let mut actual_context = before.clone();
    actual_context.prompt_epoch += 1;
    *sessions.command_context.lock().await = actual_context;
    let commands = commands_service(history.clone(), sessions.clone());

    let result = commands
        .submit_ui_terminal_command(
            ui_input(session_id, owner, expected),
            "dir".to_owned(),
            before,
            true,
            CancellationToken::new(),
        )
        .await
        .expect("stale projection does not reject ordinary terminal input");

    assert_eq!(
        result.context.input_generation,
        expected.input_generation + 1
    );
    assert!(result.context.prompt_epoch > expected.prompt_epoch);
    assert_eq!(result.history.history_record, None);
    assert_eq!(result.history.history_error_code, None);
    assert!(history.drafts().is_empty());
    assert_eq!(sessions.ui_input_command_submissions().len(), 1);
}

/// A disabled history policy only skips auxiliary recording, never altering the single structured terminal submission.
///
/// @author kongweiguang
#[tokio::test]
async fn ui_typed_submission_history_respects_record_opt_out() {
    let session_id = super::session_id();
    let owner = super::ui_owner();
    let expected = super::TerminalCommandContextVersion {
        session_generation: 7,
        prompt_epoch: 11,
        input_generation: 20,
    };
    let before = super::context(
        session_id.clone(),
        owner.clone(),
        expected,
        crate::sessions::TerminalCommandAvailability::Available,
        false,
    );
    let history = Arc::new(CapturingHistoryRepository::default());
    let sessions = Arc::new(ReceiptSessionService::new(
        super::session(session_id.clone(), owner.clone()),
        before.clone(),
        Err(AppError::unsupported(
            "UI writer uses its structured request",
        )),
        None,
        None,
    ));
    let commands = commands_service(history.clone(), sessions.clone());

    let result = commands
        .submit_ui_terminal_command(
            ui_input(session_id, owner, expected),
            "dir".to_owned(),
            before,
            false,
            CancellationToken::new(),
        )
        .await
        .expect("record opt-out must not block terminal submission");

    assert_eq!(result.history.history_record, None);
    assert_eq!(result.history.history_error_code, None);
    assert!(history.drafts().is_empty());
    assert_eq!(sessions.ui_input_command_submissions().len(), 1);
}

/// History repository failure only enters its own receipt and never rewrites an already successful terminal writer ACK.
///
/// @author kongweiguang
#[tokio::test]
async fn ui_typed_submission_history_failure_is_separate_from_writer_success() {
    let session_id = super::session_id();
    let owner = super::ui_owner();
    let expected = super::TerminalCommandContextVersion {
        session_generation: 7,
        prompt_epoch: 11,
        input_generation: 20,
    };
    let before = super::context(
        session_id.clone(),
        owner.clone(),
        expected,
        crate::sessions::TerminalCommandAvailability::Available,
        false,
    );
    let history = Arc::new(CapturingHistoryRepository::default());
    *history
        .append_error
        .lock()
        .expect("history test mutex should not be poisoned") =
        Some(AppError::infrastructure("test history storage failure"));
    let sessions = Arc::new(ReceiptSessionService::new(
        super::session(session_id.clone(), owner.clone()),
        before.clone(),
        Err(AppError::unsupported(
            "UI writer uses its structured request",
        )),
        None,
        None,
    ));
    let commands = commands_service(history.clone(), sessions.clone());

    let result = commands
        .submit_ui_terminal_command(
            ui_input(session_id, owner, expected),
            "dir".to_owned(),
            before,
            true,
            CancellationToken::new(),
        )
        .await
        .expect("history failure must not turn a successful writer ACK into a send failure");

    assert_eq!(
        result.context.input_generation,
        expected.input_generation + 1
    );
    assert_eq!(result.history.history_record, None);
    assert_eq!(
        result.history.history_error_code,
        Some(crate::PublicErrorCode::Infrastructure)
    );
    assert!(history.drafts().is_empty());
    assert_eq!(sessions.ui_input_command_submissions().len(), 1);
}

/// When the writer returns unknown outcome, no history is appended and application neither retries nor replays.
///
/// @author kongweiguang
#[tokio::test]
async fn ui_typed_submission_history_skips_unknown_writer_outcome() {
    let session_id = super::session_id();
    let owner = super::ui_owner();
    let expected = super::TerminalCommandContextVersion {
        session_generation: 7,
        prompt_epoch: 11,
        input_generation: 20,
    };
    let before = super::context(
        session_id.clone(),
        owner.clone(),
        expected,
        crate::sessions::TerminalCommandAvailability::Available,
        false,
    );
    let history = Arc::new(CapturingHistoryRepository::default());
    let sessions = Arc::new(ReceiptSessionService::new(
        super::session(session_id.clone(), owner.clone()),
        before.clone(),
        Err(AppError::unsupported(
            "UI writer uses its structured request",
        )),
        None,
        None,
    ));
    *sessions
        .ui_command_submission_error
        .lock()
        .expect("session test mutex should not be poisoned") =
        Some(AppError::outcome_unknown("test writer result is unknown"));
    let commands = commands_service(history.clone(), sessions.clone());

    let error = commands
        .submit_ui_terminal_command(
            ui_input(session_id, owner, expected),
            "dir".to_owned(),
            before,
            true,
            CancellationToken::new(),
        )
        .await
        .expect_err("unknown writer ACK must remain an error");

    assert_eq!(error.public_code(), crate::PublicErrorCode::OutcomeUnknown);
    assert!(history.drafts().is_empty());
    assert_eq!(sessions.ui_input_command_submissions().len(), 1);
}

/// When the writer already ACKed but the call is cancelled, keep the single-send result without touching the history repository or replaying input.
///
/// @author kongweiguang
#[tokio::test]
async fn ui_typed_submission_history_skips_when_cancelled_after_writer_ack() {
    let session_id = super::session_id();
    let owner = super::ui_owner();
    let expected = super::TerminalCommandContextVersion {
        session_generation: 7,
        prompt_epoch: 11,
        input_generation: 20,
    };
    let before = super::context(
        session_id.clone(),
        owner.clone(),
        expected,
        crate::sessions::TerminalCommandAvailability::Available,
        false,
    );
    let history = Arc::new(CapturingHistoryRepository::default());
    let sessions = Arc::new(ReceiptSessionService::new(
        super::session(session_id.clone(), owner.clone()),
        before.clone(),
        Err(AppError::unsupported(
            "UI writer uses its structured request",
        )),
        None,
        None,
    ));
    let cancellation = CancellationToken::new();
    *sessions
        .ui_command_cancel_after_ack
        .lock()
        .expect("session test mutex should not be poisoned") = Some(cancellation.clone());
    let commands = commands_service(history.clone(), sessions.clone());

    let result = commands
        .submit_ui_terminal_command(
            ui_input(session_id, owner, expected),
            "dir".to_owned(),
            before,
            true,
            cancellation,
        )
        .await
        .expect("a completed writer ACK remains successful if cancellation races afterward");

    assert_eq!(
        result.context.input_generation,
        expected.input_generation + 1
    );
    assert_eq!(result.history.history_record, None);
    assert_eq!(result.history.history_error_code, None);
    assert!(history.drafts().is_empty());
    assert_eq!(sessions.ui_input_command_submissions().len(), 1);
}

/// Safe-body filtering continues through the existing record_history, never sending credential-styled commands into the repository.
///
/// @author kongweiguang
#[tokio::test]
async fn ui_typed_submission_history_keeps_sensitive_filter() {
    let session_id = super::session_id();
    let owner = super::ui_owner();
    let expected = super::TerminalCommandContextVersion {
        session_generation: 7,
        prompt_epoch: 11,
        input_generation: 20,
    };
    let before = super::context(
        session_id.clone(),
        owner.clone(),
        expected,
        crate::sessions::TerminalCommandAvailability::Available,
        false,
    );
    let history = Arc::new(CapturingHistoryRepository::default());
    let sessions = Arc::new(ReceiptSessionService::new(
        super::session(session_id.clone(), owner.clone()),
        before.clone(),
        Err(AppError::unsupported(
            "UI writer uses its structured request",
        )),
        None,
        None,
    ));
    let commands = commands_service(history.clone(), sessions.clone());

    let result = commands
        .submit_ui_terminal_command(
            ui_input(session_id, owner, expected),
            "curl -H 'Authorization: Bearer fixture-token'".to_owned(),
            before,
            true,
            CancellationToken::new(),
        )
        .await
        .expect("history filtering must not block an acknowledged command");

    assert_eq!(result.history.history_error_code, None);
    assert!(
        result
            .history
            .history_record
            .is_some_and(|record| !record.recorded)
    );
    assert!(history.drafts().is_empty());
    assert_eq!(sessions.ui_input_command_submissions().len(), 1);
}

/// Fast commands that already switched to a new prompt and exited before the writer ACK still use the input-time receipt and target for history.
#[tokio::test]
async fn mcp_write_records_original_admission_after_fast_prompt_and_exit() {
    let session_id = super::session_id();
    let owner = kerminal_domain::sessions::SessionOwner::Mcp;
    let before = super::session(session_id.clone(), owner.clone());
    let mut after = before.clone();
    after.lifecycle = kerminal_domain::sessions::SessionLifecycle::Exited;

    let before_context = super::context(
        session_id.clone(),
        owner.clone(),
        super::TerminalCommandContextVersion {
            session_generation: 7,
            prompt_epoch: 11,
            input_generation: 20,
        },
        crate::sessions::TerminalCommandAvailability::Unavailable(
            crate::sessions::TerminalCommandUnavailableReason::NonUiOwner,
        ),
        true,
    );
    let mut next_prompt = before_context.clone();
    next_prompt.prompt_epoch += 1;
    next_prompt.input_generation += 1;
    let mut admission = super::admission(session_id.clone(), owner);
    admission.session_generation = 7;
    admission.prompt_epoch = 11;
    admission.input_generation_before = 20;
    admission.accepted_input_generation = 21;
    let payload = "pwd\r";
    let session_service = Arc::new(ReceiptSessionService::new(
        before,
        before_context,
        Ok(TerminalWriteReceipt {
            acknowledged_bytes: payload.len(),
            admission: Some(admission),
        }),
        Some(after),
        Some(next_prompt),
    ));
    let history = Arc::new(CapturingHistoryRepository::default());
    let commands = commands_service(history.clone(), session_service.clone());

    let result = super::write_mcp_terminal_input(&commands, session_id.clone(), payload.to_owned())
        .await
        .expect("complete writer ACK should keep the input successful");

    assert!(result.history_record.is_some_and(|record| record.recorded));
    assert_eq!(history.drafts().len(), 1);
    assert_eq!(
        history.drafts()[0].source,
        kerminal_domain::commands::CommandHistorySource::Tool
    );
    assert_eq!(history.drafts()[0].session_id.as_ref(), Some(&session_id));
    assert_eq!(session_service.list_calls.load(Ordering::SeqCst), 1);
    assert_eq!(session_service.context_calls.load(Ordering::SeqCst), 0);
    assert_eq!(session_service.writes(), vec![payload.as_bytes().to_vec()]);
}

/// The default adapter still sends original text without trusted admission, but cannot generate Tool history.
#[tokio::test]
async fn mcp_write_preserves_bytes_without_admission_and_skips_history() {
    let session_id = super::session_id();
    let owner = kerminal_domain::sessions::SessionOwner::Mcp;
    let before = super::session(session_id.clone(), owner.clone());
    let context = super::context(
        session_id.clone(),
        owner,
        super::TerminalCommandContextVersion {
            session_generation: 7,
            prompt_epoch: 11,
            input_generation: 20,
        },
        crate::sessions::TerminalCommandAvailability::Unavailable(
            crate::sessions::TerminalCommandUnavailableReason::NonUiOwner,
        ),
        true,
    );
    let payload = "echo raw\r";
    let session_service = Arc::new(ReceiptSessionService::new(
        before,
        context,
        Ok(TerminalWriteReceipt {
            acknowledged_bytes: payload.len(),
            admission: None,
        }),
        None,
        None,
    ));
    let history = Arc::new(CapturingHistoryRepository::default());
    let commands = commands_service(history.clone(), session_service.clone());

    let result = super::write_mcp_terminal_input(&commands, session_id, payload.to_owned())
        .await
        .expect("missing admission must not reject valid raw terminal bytes");

    assert!(result.history_record.is_none());
    assert!(history.drafts().is_empty());
    assert_eq!(session_service.writes(), vec![payload.as_bytes().to_vec()]);
}

/// On partial writes or unknown flush results, keep the writer OutcomeUnknown and never append history.
#[tokio::test]
async fn mcp_write_does_not_record_an_unknown_writer_outcome() {
    let session_id = super::session_id();
    let owner = kerminal_domain::sessions::SessionOwner::Mcp;
    let before = super::session(session_id.clone(), owner.clone());
    let context = super::context(
        session_id.clone(),
        owner,
        super::TerminalCommandContextVersion {
            session_generation: 7,
            prompt_epoch: 11,
            input_generation: 20,
        },
        super::TerminalCommandAvailability::Available,
        true,
    );
    let payload = "pwd\r";
    let session_service = Arc::new(ReceiptSessionService::new(
        before,
        context,
        Err(AppError::outcome_unknown(
            "test writer flush outcome is unknown",
        )),
        None,
        None,
    ));
    let history = Arc::new(CapturingHistoryRepository::default());
    let commands = commands_service(history.clone(), session_service.clone());

    let result = super::write_mcp_terminal_input(&commands, session_id, payload.to_owned()).await;

    assert_eq!(
        result
            .expect_err("unknown writer outcome must remain an error")
            .public_code(),
        super::PublicErrorCode::OutcomeUnknown
    );
    assert!(history.drafts().is_empty());
    assert_eq!(session_service.writes(), vec![payload.as_bytes().to_vec()]);
}

/// When session and admission owners mismatch, keep the completed original-text write but skip the misattributed history.
#[tokio::test]
async fn mcp_write_rejects_metadata_with_a_different_admission_owner() {
    let session_id = super::session_id();
    let owner = kerminal_domain::sessions::SessionOwner::Mcp;
    let before = super::session(session_id.clone(), owner.clone());
    let context = super::context(
        session_id.clone(),
        owner,
        super::TerminalCommandContextVersion {
            session_generation: 7,
            prompt_epoch: 11,
            input_generation: 20,
        },
        super::TerminalCommandAvailability::Available,
        true,
    );
    let payload = "pwd\r";
    let admission = super::admission(session_id.clone(), super::ui_owner());
    let session_service = Arc::new(ReceiptSessionService::new(
        before,
        context,
        Ok(TerminalWriteReceipt {
            acknowledged_bytes: payload.len(),
            admission: Some(admission),
        }),
        None,
        None,
    ));
    let history = Arc::new(CapturingHistoryRepository::default());
    let commands = commands_service(history.clone(), session_service.clone());

    let result = super::write_mcp_terminal_input(&commands, session_id, payload.to_owned())
        .await
        .expect("metadata mismatch must not rewrite or fail the acknowledged bytes");

    assert!(result.history_record.is_none());
    assert!(history.drafts().is_empty());
    assert_eq!(session_service.writes(), vec![payload.as_bytes().to_vec()]);
}

/// Plain commands need no prompt-state inference, but must hand body and Enter to one writer request of the bound generation.
///
/// @author kongweiguang
#[tokio::test]
async fn ui_command_submission_uses_one_generation_bound_writer_request() {
    let session_id = super::session_id();
    let owner = super::ui_owner();
    let session = super::session(session_id.clone(), owner.clone());
    let context = super::context(
        session_id.clone(),
        owner.clone(),
        super::TerminalCommandContextVersion {
            session_generation: 7,
            prompt_epoch: 11,
            input_generation: 20,
        },
        crate::sessions::TerminalCommandAvailability::Unavailable(
            crate::sessions::TerminalCommandUnavailableReason::PromptNotReady,
        ),
        false,
    );
    let binding = UiSessionBinding {
        session_id: session_id.clone(),
        owner,
        session_generation: 7,
    };
    let command = "echo ready".to_owned();
    let session_service = Arc::new(ReceiptSessionService::new(
        session,
        context.clone(),
        Err(AppError::unsupported("raw writer is not used")),
        None,
        None,
    ));
    let history = Arc::new(CapturingHistoryRepository::default());
    let commands = commands_service(history.clone(), session_service.clone());

    let receipt = commands
        .send_ui_command(
            binding.clone(),
            command.clone(),
            true,
            CancellationToken::new(),
        )
        .await
        .expect("the bound UI writer should accept one complete command line");

    assert!(receipt.sent);
    assert!(!receipt.completion_tracked);
    assert_eq!(
        session_service.ui_command_submissions(),
        vec![UiCommandLineRequest {
            binding,
            command: command.clone()
        }]
    );
    assert_eq!(history.drafts().len(), 1);
    assert_eq!(history.drafts()[0].command, command);
    assert_eq!(
        history.drafts()[0].source,
        kerminal_domain::commands::CommandHistorySource::User
    );
}

/// Once generation change is rejected by the atomic writer gate, record no history and never fall back to unbound raw writes.
///
/// @author kongweiguang
#[tokio::test]
async fn ui_command_submission_rejects_a_stale_generation_without_history() {
    let session_id = super::session_id();
    let owner = super::ui_owner();
    let session = super::session(session_id.clone(), owner.clone());
    let context = super::context(
        session_id.clone(),
        owner.clone(),
        super::TerminalCommandContextVersion {
            session_generation: 7,
            prompt_epoch: 11,
            input_generation: 20,
        },
        crate::sessions::TerminalCommandAvailability::Unavailable(
            crate::sessions::TerminalCommandUnavailableReason::PromptNotReady,
        ),
        false,
    );
    let binding = UiSessionBinding {
        session_id,
        owner,
        session_generation: 8,
    };
    let session_service = Arc::new(ReceiptSessionService::new(
        session,
        context,
        Err(AppError::unsupported("raw writer is not used")),
        None,
        None,
    ));
    let history = Arc::new(CapturingHistoryRepository::default());
    let commands = commands_service(history.clone(), session_service.clone());

    let error = commands
        .send_ui_command(
            binding,
            "echo stale".to_owned(),
            true,
            CancellationToken::new(),
        )
        .await
        .expect_err("stale visible-pane generation must be rejected");

    assert_eq!(error.public_code(), crate::PublicErrorCode::Conflict);
    assert!(session_service.ui_command_submissions().is_empty());
    assert!(history.drafts().is_empty());
}
