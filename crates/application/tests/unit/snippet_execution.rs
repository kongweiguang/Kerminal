//! The independent use cases for regression include confirmation, directory versioning, terminal receipts, and security history, all of which are isolated from each other.
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    ffi::OsString,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use kerminal_domain::{
    commands::{
        CommandHistoryEntry, CommandHistoryListRequest, CommandHistorySource, CommandHistoryTarget,
        CommandWorkflow, SnippetApplicabilityReason, SnippetApplicabilityStatus,
        SnippetCatalogItem, SnippetCatalogListRequest, SnippetCatalogOrigin, SnippetDefaultAction,
        SnippetDefinition, SnippetPreference, SnippetPreferenceKey, SnippetRisk, SnippetScope,
        SnippetUsageClearResult, SnippetUsageReceipt, SnippetUsageRecordRequest, SnippetVariable,
        SnippetVariableKind, SnippetVariableRenderStrategy, SuggestionProviderKind,
        WorkflowListRequest,
    },
    connections::RemoteShellDialect,
    identity::{PaneId, SessionId, TabId},
    preferences::ConfigRevision,
    sessions::{
        LocalSessionTarget, SessionInfo, SessionLifecycle, SessionOwner, SessionTarget,
        TerminalSize,
    },
};
use tokio_util::sync::CancellationToken;

use crate::{
    AppError, AppResult, PublicErrorCode,
    commands::{
        CommandHistoryAvailability, CommandHistoryClearRequest, CommandHistoryDraft,
        CommandHistoryRepository, CommandSuggestionCandidate, CommandSuggestionProvider,
        CommandSuggestionRequest, CommandsService, SnippetExecutionService, SnippetFillPlan,
        SnippetImportBatchRequest, SnippetImportBatchState, SnippetPreferenceAvailability,
        SnippetPreferenceRepository, SnippetRenderResult, SnippetRepository, SnippetRunHistory,
        SnippetRunPreparation, SnippetRunResult, SnippetRunUsage, VersionedCommandDefinition,
        WorkflowRepository,
    },
    sessions::{
        CreateSessionRequest, PlainTextSnapshot, PlainTextSnapshotRequest, RenderSnapshot,
        RenderSnapshotRequest, ScrollRequest, SessionDeadline, SessionFilter,
        SessionRuntimeMetadata, SessionService, SessionSubscription, ShellCommandOutcome,
        ShellCommandRequest, TerminalCommandAvailability, TerminalCommandContext,
        TerminalCommandUnavailableReason, TerminalInputEvent, TerminalPalette,
        TerminalSearchRequest, TerminalSearchResult, TerminalSelection, UiCommandLineRequest,
        UiInputProjection, UiSessionBinding, UiTerminalInputRequest,
    },
};

const SNIPPET_ID: &str = "fixture-snippet";
const SESSION_TEXT: &str = "fixture-session";

#[derive(Clone, Copy)]
enum ExecutionMode {
    Finished,
    Failed,
    Rejected,
    Unknown,
    MismatchedFinished,
    MismatchedUnknown,
    WaitForCancellation,
    WaitForLateFinishedReceipt,
}

/// Control the paste confirmation message for fake entries, so that unknown branches can verify that the data cannot be replayed after being written.
#[derive(Clone, Copy)]
enum UiInputMode {
    Accepted,
    OutcomeUnknown,
}

struct MemorySessions {
    info: Mutex<SessionInfo>,
    context: Mutex<TerminalCommandContext>,
    mode: ExecutionMode,
    ui_input_mode: Mutex<UiInputMode>,
    calls: AtomicUsize,
    ui_input_calls: AtomicUsize,
    requests: Mutex<Vec<ShellCommandRequest>>,
    ui_input_requests: Mutex<Vec<UiTerminalInputRequest>>,
    command_started: tokio::sync::Notify,
    cancellation_observed: tokio::sync::Notify,
    release_cancelled_result: tokio::sync::Notify,
    cancelled_result_released: tokio::sync::Notify,
}

impl MemorySessions {
    /// Use a fixed UI owner, target, and shell tracker to define the test environment. Do not create any external processes.
    /// @author kongweiguang
    fn new(info: SessionInfo, context: TerminalCommandContext, mode: ExecutionMode) -> Self {
        Self {
            info: Mutex::new(info),
            context: Mutex::new(context),
            mode,
            ui_input_mode: Mutex::new(UiInputMode::Accepted),
            calls: AtomicUsize::new(0),
            ui_input_calls: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
            ui_input_requests: Mutex::new(Vec::new()),
            command_started: tokio::sync::Notify::new(),
            cancellation_observed: tokio::sync::Notify::new(),
            release_cancelled_result: tokio::sync::Notify::new(),
            cancelled_result_released: tokio::sync::Notify::new(),
        }
    }

    /// Update the trusted dialect while retaining the session generation and prompt status, to verify changes in applicability under the same binding.
    fn set_shell_dialect(&self, shell_dialect: RemoteShellDialect) {
        let mut context = self
            .context
            .lock()
            .expect("session fixture mutex should not be poisoned");
        context.shell_dialect = shell_dialect;
    }

    /// Return the command requests that specify the actual use cases to the terminal port. Security policies are only checked during testing processes.
    fn requests(&self) -> Vec<ShellCommandRequest> {
        self.requests
            .lock()
            .expect("session fixture mutex should not be poisoned")
            .clone()
    }

    /// Returns the number of calls to the terminal use case, where assertion failures and Unknown paths are not automatically replayed.
    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// Returns the original transaction received by the writer, which is used for testing purposes to verify the Paste type and version binding.
    /// @author kongweiguang
    fn ui_input_requests(&self) -> Vec<UiTerminalInputRequest> {
        self.ui_input_requests
            .lock()
            .expect("UI input request fixture mutex should not be poisoned")
            .clone()
    }

    /// Return the number of times the Paste Writer was called, ensuring that the stale and cancel branches are closed before the write boundary.
    /// @author kongweiguang
    fn ui_input_call_count(&self) -> usize {
        self.ui_input_calls.load(Ordering::SeqCst)
    }

    /// Set the reply message for the next owner constraint, simulating a situation where the submission has been completed, but the caller cannot confirm the actual outcome.
    /// @author kongweiguang
    fn set_ui_input_mode(&self, mode: UiInputMode) {
        *self
            .ui_input_mode
            .lock()
            .expect("UI input mode fixture mutex should not be poisoned") = mode;
    }

    /// Reconnect the fixed session target to ensure that the plan will not be reconnected or the target will not switch silently.
    /// @author kongweiguang
    fn set_target(&self, target: SessionTarget) {
        self.info
            .lock()
            .expect("session fixture mutex should not be poisoned")
            .target = target;
    }
}

#[async_trait]
impl SessionService for MemorySessions {
    /// The fragment test only binds to pre-configured sessions; no additional terminals are created.
    async fn create(&self, _request: CreateSessionRequest) -> AppResult<SessionInfo> {
        unsupported()
    }

    /// The fragment test does not create any terminals, nor does it invoke any actual transport factories.
    async fn create_cancellable(
        &self,
        _request: CreateSessionRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        unsupported()
    }

    /// Filter the returned fixed sessions based on requests, preventing tests from implicitly relying on the current tab. Variable snapshots are used for stale target use cases.
    /// @author kongweiguang
    async fn list(&self, filter: SessionFilter) -> AppResult<Vec<SessionInfo>> {
        let info = self
            .info
            .lock()
            .expect("session fixture mutex should not be poisoned");
        if filter
            .owner
            .as_ref()
            .is_some_and(|owner| owner != &info.owner)
            || filter
                .target
                .as_ref()
                .is_some_and(|target| target != &info.target)
        {
            return Ok(Vec::new());
        }
        Ok(vec![info.clone()])
    }

    /// In this scenario, neither the local PID nor the installation status of shell integration will be checked.
    async fn runtime_metadata(&self, _session_id: SessionId) -> AppResult<SessionRuntimeMetadata> {
        unsupported()
    }

    /// Return the fixed trusted tracker status, allowing the renderer to escape variables according to the actual Posix dialect.
    async fn terminal_command_context(
        &self,
        _session_id: SessionId,
    ) -> AppResult<TerminalCommandContext> {
        Ok(self
            .context
            .lock()
            .expect("session fixture mutex should not be poisoned")
            .clone())
    }

    /// The execution of the segment is carried out through the managed command port, without using raw byte writes.
    async fn write(&self, _session_id: SessionId, _bytes: Vec<u8>) -> AppResult<()> {
        unsupported()
    }

    /// Fragment tests do not involve the injection of any key presses or event triggers.
    async fn write_input(
        &self,
        _session_id: SessionId,
        _event: TerminalInputEvent,
    ) -> AppResult<()> {
        unsupported()
    }

    /// Simulate the admission process for the owner/context of a real-time UI writer. Only requests
    /// with context can be written to the Tracked projection. In the unknown mode, requests that
    /// have already reached the writer are retained, ensuring that the application layer does not
    /// implicitly replay these requests.
    /// @author kongweiguang
    async fn write_ui_input(
        &self,
        request: UiTerminalInputRequest,
    ) -> AppResult<TerminalCommandContext> {
        self.ui_input_calls.fetch_add(1, Ordering::SeqCst);
        let invalid_context_projection =
            request.expected_context.is_some() && request.projection != UiInputProjection::Tracked;
        self.ui_input_requests
            .lock()
            .expect("UI input request fixture mutex should not be poisoned")
            .push(request);
        if invalid_context_projection {
            return Err(AppError::conflict(
                "fixture context-bound UI input requires a tracked projection",
            ));
        }
        if matches!(
            *self
                .ui_input_mode
                .lock()
                .expect("UI input mode fixture mutex should not be poisoned"),
            UiInputMode::OutcomeUnknown
        ) {
            return Err(AppError::outcome_unknown(
                "fixture UI paste acknowledgement unknown",
            ));
        }
        Ok(self
            .context
            .lock()
            .expect("session fixture mutex should not be poisoned")
            .clone())
    }

    /// Fragmentation of executions is achieved through shell integration; it cannot be converted into individual line-by-line submissions via the command line.
    ///
    /// @author kongweiguang
    async fn submit_ui_command_line(
        &self,
        _request: UiCommandLineRequest,
    ) -> AppResult<TerminalCommandContext> {
        unsupported()
    }

    /// The execution of this fragment does not affect the target terminal grid.
    async fn resize(&self, _session_id: SessionId, _size: TerminalSize) -> AppResult<()> {
        unsupported()
    }

    /// This test does not generate a snapshot of the GPU's terminal rendering.
    async fn render_snapshot(
        &self,
        _session_id: SessionId,
        _request: RenderSnapshotRequest,
    ) -> AppResult<RenderSnapshot> {
        unsupported()
    }

    /// This test does not modify the terminal’s color configuration.
    async fn set_palette(
        &self,
        _session_id: SessionId,
        _palette: TerminalPalette,
    ) -> AppResult<()> {
        unsupported()
    }

    /// This test does not involve any changes to the terminal’s scrollback limit.
    async fn set_scrollback_limit(
        &self,
        _session_id: SessionId,
        _lines: usize,
    ) -> AppResult<usize> {
        unsupported()
    }

    /// The segment runs using port 133 of OSC, and the completion status is not inferred from screen snapshots.
    async fn plaintext_snapshot(
        &self,
        _session_id: SessionId,
        _request: PlainTextSnapshotRequest,
    ) -> AppResult<PlainTextSnapshot> {
        unsupported()
    }

    /// This use case does not change the scrolling position of the terminal.
    async fn scroll(&self, _session_id: SessionId, _request: ScrollRequest) -> AppResult<()> {
        unsupported()
    }

    /// This test does not involve any binding of scrolling behavior within the visible pane.
    async fn scroll_ui(
        &self,
        _binding: UiSessionBinding,
        _request: ScrollRequest,
    ) -> AppResult<()> {
        unsupported()
    }

    /// This test does not affect the selection of terminal text.
    async fn set_selection(
        &self,
        _session_id: SessionId,
        _selection: Option<TerminalSelection>,
    ) -> AppResult<()> {
        unsupported()
    }

    /// This test does not read the text in the terminal’s selection area.
    async fn selected_text(&self, _session_id: SessionId) -> AppResult<Option<String>> {
        unsupported()
    }

    /// This test does not include any processing of scrollback text.
    async fn search(
        &self,
        _session_id: SessionId,
        _request: TerminalSearchRequest,
    ) -> AppResult<TerminalSearchResult> {
        unsupported()
    }

    /// The fragment does not reconnect to the already fixed test session during execution.
    async fn reconnect_cancellable(
        &self,
        _session_id: SessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        unsupported()
    }

    /// This test does not terminate the session runtime.
    async fn close(&self, _session_id: SessionId) -> AppResult<()> {
        unsupported()
    }

    /// This test does not include the execution of any runtime cleanup tasks with a specified deadline.
    async fn close_until(
        &self,
        _session_id: SessionId,
        _deadline: SessionDeadline,
    ) -> AppResult<()> {
        unsupported()
    }

    /// This test does not disable the application-level terminal collection.
    async fn close_all(&self) -> AppResult<()> {
        unsupported()
    }

    /// This use case does not subscribe to any output; the execution result is returned by the explicit command `outcome`.
    async fn subscribe(&self, _session_id: SessionId) -> AppResult<SessionSubscription> {
        unsupported()
    }

    /// Record the single managed command and return to the controllable final state. Do not start
    /// shell child processes. Ensure that failure and admission rejection are not used
    /// interchangeably; after cancellation, it can return to the status of “Finished” to ensure
    /// that the cancellation request does not overwrite the actual receipt.
    /// @author kongweiguang
    async fn execute_shell_command(
        &self,
        request: ShellCommandRequest,
        cancellation: CancellationToken,
    ) -> AppResult<ShellCommandOutcome> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let request_id = request.command_id.clone();
        self.requests
            .lock()
            .expect("session fixture mutex should not be poisoned")
            .push(request);
        Ok(match self.mode {
            ExecutionMode::Finished => ShellCommandOutcome::Finished {
                command_id: request_id,
                exit_code: 0,
            },
            ExecutionMode::Failed => ShellCommandOutcome::Finished {
                command_id: request_id,
                exit_code: 17,
            },
            ExecutionMode::Rejected => {
                return Err(AppError::conflict(
                    "fixture rejected command before injection",
                ));
            }
            ExecutionMode::Unknown => ShellCommandOutcome::Unknown {
                command_id: request_id,
                reason: crate::sessions::ShellCommandUnknownReason::MissingCompletion,
            },
            ExecutionMode::MismatchedFinished => ShellCommandOutcome::Finished {
                command_id: "foreign-command-id".to_owned(),
                exit_code: 0,
            },
            ExecutionMode::MismatchedUnknown => ShellCommandOutcome::Unknown {
                command_id: "foreign-command-id".to_owned(),
                reason: crate::sessions::ShellCommandUnknownReason::MissingCompletion,
            },
            ExecutionMode::WaitForCancellation | ExecutionMode::WaitForLateFinishedReceipt => {
                self.command_started.notify_one();
                tokio::time::timeout(Duration::from_secs(2), cancellation.cancelled())
                    .await
                    .map_err(|_| {
                        AppError::infrastructure("workflow test did not cancel command")
                    })?;
                self.cancellation_observed.notify_one();
                tokio::time::timeout(
                    Duration::from_secs(2),
                    self.release_cancelled_result.notified(),
                )
                .await
                .map_err(|_| {
                    AppError::infrastructure("workflow test did not release command result")
                })?;
                self.cancelled_result_released.notify_one();
                match self.mode {
                    ExecutionMode::WaitForCancellation => ShellCommandOutcome::Unknown {
                        command_id: request_id,
                        reason: crate::sessions::ShellCommandUnknownReason::Cancelled,
                    },
                    ExecutionMode::WaitForLateFinishedReceipt => ShellCommandOutcome::Finished {
                        command_id: request_id,
                        exit_code: 0,
                    },
                    _ => unreachable!("only cancellation receipt modes share this branch"),
                }
            }
        })
    }
}

struct MemorySnippets {
    versioned: Mutex<VersionedCommandDefinition<SnippetDefinition>>,
    catalog_item: Mutex<Option<SnippetCatalogItem>>,
}

impl MemorySnippets {
    /// Fixed precise user items and original byte revisions, allowing use cases to simulate external file editing.
    fn new(definition: SnippetDefinition) -> Self {
        Self {
            versioned: Mutex::new(VersionedCommandDefinition {
                definition,
                revision: Some(ConfigRevision::from_sha256("revision-1".to_owned())),
            }),
            catalog_item: Mutex::new(None),
        }
    }

    /// Replace the read-only metadata of the built-in directory. Verify that the relevant revisions are included in the running plan, without changing the actual content of the template.
    fn replace_catalog_item(&self, item: SnippetCatalogItem) {
        *self
            .catalog_item
            .lock()
            .expect("snippet fixture catalog mutex should not be poisoned") = Some(item);
    }

    /// Replace the file and revision between previewing and running, simulating the saving process in another editor.
    fn replace(&self, definition: SnippetDefinition, revision: &str) {
        *self
            .versioned
            .lock()
            .expect("snippet fixture mutex should not be poisoned") = VersionedCommandDefinition {
            definition,
            revision: Some(ConfigRevision::from_sha256(revision.to_owned())),
        };
    }
}

#[async_trait]
impl SnippetRepository for MemorySnippets {
    /// The list is only for directory testing purposes. This test utilizes precise versioning techniques to determine the appropriate reading port.
    async fn list(
        &self,
        _request: SnippetCatalogListRequest,
    ) -> AppResult<Vec<SnippetCatalogItem>> {
        Ok(self
            .catalog_item
            .lock()
            .expect("snippet fixture catalog mutex should not be poisoned")
            .clone()
            .into_iter()
            .collect())
    }

    /// Accurately retrieve the built-in items within the fixture; user-defined items are still accessed through versioned user-defined ports.
    async fn get_catalog_item(
        &self,
        origin: SnippetCatalogOrigin,
        snippet_id: String,
    ) -> AppResult<Option<SnippetCatalogItem>> {
        Ok(self
            .catalog_item
            .lock()
            .expect("snippet fixture catalog mutex should not be poisoned")
            .as_ref()
            .filter(|item| item.origin == origin && item.id == snippet_id)
            .cloned())
    }

    /// It has been confirmed that the usage record still corresponds to the currently defined user.
    async fn catalog_identity_exists(
        &self,
        origin: SnippetCatalogOrigin,
        snippet_id: String,
    ) -> AppResult<bool> {
        if origin == SnippetCatalogOrigin::Builtin {
            return Ok(self
                .catalog_item
                .lock()
                .expect("snippet fixture catalog mutex should not be poisoned")
                .as_ref()
                .is_some_and(|item| item.id == snippet_id));
        }
        let versioned = self
            .versioned
            .lock()
            .expect("snippet fixture mutex should not be poisoned");
        Ok(versioned.definition.id == snippet_id)
    }

    /// The batch import operation does not belong to this test. Any accidental calls will result in failure.
    async fn commit_import_batch(
        &self,
        _request: SnippetImportBatchRequest,
    ) -> AppResult<SnippetImportBatchState> {
        unsupported()
    }

    /// The batch status is not related to this test. Any unexpected calls will result in failure.
    async fn import_batch_status(&self, _batch_id: String) -> AppResult<SnippetImportBatchState> {
        unsupported()
    }

    /// Precisely read the user-defined values, without relying on a limited list of fallback options or guessing the source.
    async fn get_user(&self, snippet_id: String) -> AppResult<Option<SnippetDefinition>> {
        let versioned = self
            .versioned
            .lock()
            .expect("snippet fixture mutex should not be poisoned");
        Ok((versioned.definition.id == snippet_id).then(|| versioned.definition.clone()))
    }

    /// This use case does not save the editor's content.
    async fn save_user(&self, _definition: SnippetDefinition) -> AppResult<SnippetDefinition> {
        unsupported()
    }

    /// This use case does not delete directory items.
    async fn delete_user(&self, _snippet_id: String) -> AppResult<bool> {
        unsupported()
    }

    /// Returns the current content and its revisions, allowing for a complete comparison between the execution plan before and after.
    async fn get_user_versioned(
        &self,
        snippet_id: String,
    ) -> AppResult<Option<VersionedCommandDefinition<SnippetDefinition>>> {
        let versioned = self
            .versioned
            .lock()
            .expect("snippet fixture mutex should not be poisoned")
            .clone();
        Ok((versioned.definition.id == snippet_id).then_some(versioned))
    }

    /// Versioned editing is not part of this test.
    async fn save_user_versioned(
        &self,
        _definition: SnippetDefinition,
        _expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedCommandDefinition<SnippetDefinition>> {
        unsupported()
    }

    /// Version-based deletion is not part of this test.
    async fn delete_user_versioned(
        &self,
        _snippet_id: String,
        _expected_revision: ConfigRevision,
    ) -> AppResult<bool> {
        unsupported()
    }
}

struct MemoryHistory {
    drafts: Mutex<Vec<CommandHistoryDraft>>,
    fail_append: bool,
}

impl MemoryHistory {
    /// Independently observes the historical filtering results of CommandsService, without modifying any SQLite or user data.
    fn new(fail_append: bool) -> Self {
        Self {
            drafts: Mutex::new(Vec::new()),
            fail_append,
        }
    }

    /// The return adapter receives the secure draft, ensuring that any sensitive information has not been submitted.
    fn drafts(&self) -> Vec<CommandHistoryDraft> {
        self.drafts
            .lock()
            .expect("history fixture mutex should not be poisoned")
            .clone()
    }
}

#[async_trait]
impl CommandHistoryRepository for MemoryHistory {
    /// The isolated historical storage is still available. However, actual command execution continues to follow standard procedures and involves sensitive data filtering.
    fn availability(&self) -> CommandHistoryAvailability {
        CommandHistoryAvailability::Available
    }

    /// Querying history does not belong to the currently running use case.
    async fn list(
        &self,
        _request: CommandHistoryListRequest,
    ) -> AppResult<Vec<CommandHistoryEntry>> {
        Ok(Vec::new())
    }

    /// Captures the complete security record of requests, or simulates storage failures without affecting the facts of already executed commands.
    async fn append(&self, draft: CommandHistoryDraft) -> AppResult<CommandHistoryEntry> {
        if self.fail_append {
            return Err(AppError::infrastructure("history fixture unavailable"));
        }
        let mut drafts = self
            .drafts
            .lock()
            .expect("history fixture mutex should not be poisoned");
        drafts.push(draft.clone());
        Ok(CommandHistoryEntry {
            id: format!("history-{}", drafts.len()),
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

    /// Historical deletions are not part of the currently executed use cases.
    async fn delete(&self, _entry_id: String) -> AppResult<bool> {
        Ok(false)
    }

    /// Historical cleanup does not belong to the current execution use case.
    async fn clear(&self, _request: CommandHistoryClearRequest) -> AppResult<u64> {
        Ok(0)
    }
}

struct MemorySnippetPreferences {
    receipts: Mutex<Vec<SnippetUsageRecordRequest>>,
    fail_record: bool,
}

impl MemorySnippetPreferences {
    /// The recording of execution metrics is independent of the command history. It’s possible for both the command and its execution to succeed or fail independently.
    fn new(fail_record: bool) -> Self {
        Self {
            receipts: Mutex::new(Vec::new()),
            fail_record,
        }
    }

    /// The return segment uses the stable receipt requests received from the warehouse.
    fn receipts(&self) -> Vec<SnippetUsageRecordRequest> {
        self.receipts
            .lock()
            .expect("usage fixture mutex should not be poisoned")
            .clone()
    }
}

#[async_trait]
impl SnippetPreferenceRepository for MemorySnippetPreferences {
    /// The preference storage during testing remains available, and the writing results are still determined by the requests from real use cases.
    fn availability(&self) -> SnippetPreferenceAvailability {
        SnippetPreferenceAvailability::Available
    }

    /// The directory preference for batch reading does not apply to the currently executed use cases.
    async fn list(&self, _keys: Vec<SnippetPreferenceKey>) -> AppResult<Vec<SnippetPreference>> {
        Ok(Vec::new())
    }

    /// The change in favorites does not belong to the currently executed use case.
    async fn set_favorite(
        &self,
        _key: SnippetPreferenceKey,
        _favorite: bool,
    ) -> AppResult<SnippetPreference> {
        unsupported()
    }

    /// Record stable usage patterns of the receipt system, or simulate failures in the preference library while not reversing the results of shell commands.
    async fn record_usage(
        &self,
        request: SnippetUsageRecordRequest,
    ) -> AppResult<SnippetUsageReceipt> {
        if self.fail_record {
            return Err(AppError::infrastructure("usage fixture unavailable"));
        }
        self.receipts
            .lock()
            .expect("usage fixture mutex should not be poisoned")
            .push(request.clone());
        Ok(SnippetUsageReceipt {
            receipt_id: request.receipt_id,
            key: request.key,
            action: request.action,
            occurred_at_unix_ms: 1,
        })
    }

    /// Cleaning up usage history is not part of the current use case.
    async fn clear_usage(&self) -> AppResult<SnippetUsageClearResult> {
        Ok(SnippetUsageClearResult::default())
    }
}

struct UnusedWorkflows;

#[async_trait]
impl WorkflowRepository for UnusedWorkflows {
    /// The workflow is not listed in the current test.
    async fn list(&self, _request: WorkflowListRequest) -> AppResult<Vec<CommandWorkflow>> {
        unsupported()
    }

    /// The current test does not read any workflows.
    async fn get(&self, _workflow_id: String) -> AppResult<Option<CommandWorkflow>> {
        unsupported()
    }

    /// The current test does not save the workflow.
    async fn save(&self, _workflow: CommandWorkflow) -> AppResult<CommandWorkflow> {
        unsupported()
    }

    /// The workflow will not be deleted during this test.
    async fn delete(&self, _workflow_id: String) -> AppResult<bool> {
        unsupported()
    }

    /// The current test does not include any queries related to versioned workflows.
    async fn get_versioned(
        &self,
        _workflow_id: String,
    ) -> AppResult<Option<VersionedCommandDefinition<CommandWorkflow>>> {
        unsupported()
    }

    /// The current test does not save any versioned workflows.
    async fn save_versioned(
        &self,
        _workflow: CommandWorkflow,
        _expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedCommandDefinition<CommandWorkflow>> {
        unsupported()
    }

    /// The current test does not delete versioned workflows.
    async fn delete_versioned(
        &self,
        _workflow_id: String,
        _expected_revision: ConfigRevision,
    ) -> AppResult<bool> {
        unsupported()
    }
}

struct NoSuggestions;

#[async_trait]
impl CommandSuggestionProvider for NoSuggestions {
    /// This fake service does not indicate any source of recommendations.
    fn supported_providers(&self) -> Vec<SuggestionProviderKind> {
        Vec::new()
    }

    /// Currently, no commands are generated during the testing process.
    async fn suggest(
        &self,
        _request: CommandSuggestionRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<Vec<CommandSuggestionCandidate>> {
        Ok(Vec::new())
    }
}

struct World {
    service: SnippetExecutionService,
    commands: Arc<CommandsService>,
    snippets: Arc<MemorySnippets>,
    sessions: Arc<MemorySessions>,
    history: Arc<MemoryHistory>,
    preferences: Arc<MemorySnippetPreferences>,
    key: SnippetPreferenceKey,
    binding: UiSessionBinding,
}

/// The Commands and SessionService are completely isolated from each other. All calls are processed via a fake port in memory.
fn world(
    definition: SnippetDefinition,
    mode: ExecutionMode,
    fail_history: bool,
    fail_usage: bool,
) -> World {
    world_with_origin(
        definition,
        mode,
        fail_history,
        fail_usage,
        SnippetCatalogOrigin::User,
        None,
    )
}

/// Assembles fragments from the specified source; includes built-in applicability statements, and maintains a different reading path compared to user-defined definitions.
fn world_with_origin(
    definition: SnippetDefinition,
    mode: ExecutionMode,
    fail_history: bool,
    fail_usage: bool,
    origin: SnippetCatalogOrigin,
    catalog_item: Option<SnippetCatalogItem>,
) -> World {
    let session_id = SessionId::parse(SESSION_TEXT).expect("fixture session ID should be valid");
    let owner = SessionOwner::Ui {
        tab_id: TabId::parse("fixture-tab").expect("fixture tab ID should be valid"),
        pane_id: PaneId::parse("fixture-pane").expect("fixture pane ID should be valid"),
    };
    let target = SessionTarget::Local(LocalSessionTarget {
        program: OsString::from("bash"),
        args: Vec::new(),
        working_directory: Some(PathBuf::from("C:/fixture/workspace")),
        environment: BTreeMap::new(),
    });
    let info = SessionInfo {
        session_id: session_id.clone(),
        target,
        owner: owner.clone(),
        size: TerminalSize::default(),
        lifecycle: SessionLifecycle::Running,
        exit_status: None,
    };
    let context = TerminalCommandContext {
        session_id: session_id.clone(),
        owner: owner.clone(),
        session_generation: 7,
        prompt_epoch: 3,
        input_generation: 0,
        shell_dialect: RemoteShellDialect::Posix,
        prompt_ready: true,
        prompt_line_empty: true,
        alternate_screen: false,
        screen_epoch: 0,
        availability: TerminalCommandAvailability::Available,
    };
    let sessions = Arc::new(MemorySessions::new(info, context, mode));
    let snippets = Arc::new(MemorySnippets::new(definition));
    if let Some(catalog_item) = catalog_item {
        snippets.replace_catalog_item(catalog_item);
    }
    let history = Arc::new(MemoryHistory::new(fail_history));
    let preferences = Arc::new(MemorySnippetPreferences::new(fail_usage));
    let commands = Arc::new(
        CommandsService::new(
            history.clone(),
            snippets.clone(),
            Arc::new(UnusedWorkflows),
            Arc::new(NoSuggestions),
            sessions.clone(),
        )
        .with_snippet_preference_repository(preferences.clone()),
    );
    World {
        service: SnippetExecutionService::new(commands.clone(), sessions.clone()),
        commands,
        snippets,
        sessions,
        history,
        preferences,
        key: SnippetPreferenceKey {
            origin,
            snippet_id: SNIPPET_ID.to_owned(),
        },
        binding: UiSessionBinding {
            session_id,
            owner,
            session_generation: 7,
        },
    }
}

/// Construct a built-in directory projection, allowing applicability testing to proceed with real execution snapshots and prepare/commit use cases.
fn builtin_world(
    definition: SnippetDefinition,
    mode: ExecutionMode,
    platforms: &[&str],
    shells: &[&str],
) -> World {
    let item = catalog_item_for_definition(
        &definition,
        SnippetCatalogOrigin::Builtin,
        platforms,
        shells,
    );
    world_with_origin(
        definition,
        mode,
        false,
        false,
        SnippetCatalogOrigin::Builtin,
        Some(item),
    )
}

/// Only the directory fields necessary for execution and applicability are filled in; all other fields are left empty, indicating that they do not contain any metadata.
fn catalog_item_for_definition(
    definition: &SnippetDefinition,
    origin: SnippetCatalogOrigin,
    platforms: &[&str],
    shells: &[&str],
) -> SnippetCatalogItem {
    SnippetCatalogItem {
        id: definition.id.clone(),
        origin,
        title: definition.title.clone(),
        description: definition.description.clone().unwrap_or_default(),
        template: definition.command.clone(),
        category: definition.category.clone().unwrap_or_default(),
        pack: "fixture".to_owned(),
        tags: definition.tags.clone(),
        scope: definition.scope,
        platforms: platforms.iter().map(|value| (*value).to_owned()).collect(),
        shells: shells.iter().map(|value| (*value).to_owned()).collect(),
        capabilities: Vec::new(),
        risk: definition.risk,
        sensitive: false,
        duration: String::new(),
        default_action: definition.default_action,
        variables: definition.variables.clone(),
        context_bindings: definition.context_bindings.clone(),
        derived_from: definition.derived_from.clone(),
        catalog_version: Some("fixture-catalog-v1".to_owned()),
        command_spec: None,
        owner: None,
        tested_version: None,
        source_name: None,
        source_url: None,
        deprecated: false,
        favorite: false,
        use_count: 0,
        last_used_at_unix_ms: None,
        sort_order: definition.sort_order,
        updated_at: String::new(),
    }
}

/// To test the default read-only definition; risks and sensitive variables can be covered by individual use cases.
fn definition(command: &str, risk: SnippetRisk) -> SnippetDefinition {
    SnippetDefinition {
        id: SNIPPET_ID.to_owned(),
        title: "fixture snippet".to_owned(),
        command: command.to_owned(),
        description: None,
        tags: Vec::new(),
        sort_order: 0,
        scope: SnippetScope::Any,
        category: None,
        risk,
        default_action: SnippetDefaultAction::Run,
        variables: Vec::new(),
        context_bindings: Vec::new(),
        derived_from: None,
    }
}

/// Begin the preparation process for actual applications, and use proper session binding mechanisms. Do not access the global state of the current UI tab.
async fn prepare(
    world: &World,
    record_history: bool,
    variables: BTreeMap<String, String>,
) -> crate::commands::SnippetRunPlan {
    world
        .service
        .prepare_run(SnippetRunPreparation {
            key: world.key.clone(),
            binding: world.binding.clone(),
            variables,
            record_history,
        })
        .await
        .expect("fixture definition and binding should produce a plan")
}

/// Only the plans that require specific markings need to generate their exclusive tokens. This ensures that no real approval processes are missed during testing.
fn confirmation(
    plan: &crate::commands::SnippetRunPlan,
) -> Option<crate::commands::SnippetRunConfirmation> {
    plan.confirmation()
        .requires_confirmation
        .then(|| plan.confirm())
}

/// It is recommended to prepare the Fill according to the current precise definition of the fixture and its revisions, to avoid using cases that leave the execution target to global state inference.
/// @author kongweiguang
async fn prepare_fill(
    world: &World,
    expected_definition: SnippetDefinition,
    expected_revision: Option<ConfigRevision>,
) -> SnippetFillPlan {
    world
        .service
        .prepare_fill(
            SnippetRunPreparation {
                key: world.key.clone(),
                binding: world.binding.clone(),
                variables: BTreeMap::new(),
                record_history: true,
            },
            expected_definition,
            expected_revision,
        )
        .await
        .expect("fixture definition and binding should produce a fill plan")
}

/// Fill must send a Paste request along with the original binding/context information. It neither submits any commands nor affects the execution records.
/// @author kongweiguang
#[tokio::test]
async fn fill_writes_exact_ui_paste_without_enter_history_or_usage() {
    let definition = definition("echo ready", SnippetRisk::Inspect);
    let world = world(definition.clone(), ExecutionMode::Finished, false, false);
    let prepared_context = world
        .sessions
        .context
        .lock()
        .expect("session fixture mutex should not be poisoned")
        .version();
    let plan = prepare_fill(
        &world,
        definition,
        Some(ConfigRevision::from_sha256("revision-1".to_owned())),
    )
    .await;

    world
        .service
        .fill(plan, CancellationToken::new())
        .await
        .expect("current single-line plan should populate the visible terminal draft");

    let requests = world.sessions.ui_input_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(world.sessions.ui_input_call_count(), 1);
    assert_eq!(world.sessions.call_count(), 0);
    assert_eq!(requests[0].binding, world.binding);
    assert_eq!(requests[0].expected_context, Some(prepared_context));
    assert_eq!(requests[0].projection, UiInputProjection::Tracked);
    assert_eq!(
        requests[0].event,
        TerminalInputEvent::Paste("echo ready".to_owned())
    );
    assert!(world.history.drafts().is_empty());
    assert!(world.preferences.receipts().is_empty());
}

/// When filled into a terminal without any shell integration, it still only sends the “Paste” result. Blank spaces at the beginning and end of the text are removed; tabs within lines are retained.
/// @author kongweiguang
#[tokio::test]
async fn direct_fill_supports_unobserved_shell_without_enter_or_history() {
    let world = world(
        definition("echo ready", SnippetRisk::Inspect),
        ExecutionMode::Finished,
        false,
        false,
    );
    {
        let mut context = world.sessions.context.lock().unwrap();
        context.shell_dialect = RemoteShellDialect::Unknown;
        context.availability = TerminalCommandAvailability::Unavailable(
            TerminalCommandUnavailableReason::ShellIntegrationNotObserved,
        );
    }
    world
        .service
        .fill_direct(
            SnippetRenderResult {
                command: " \n\tping\t-c 4 127.0.0.1\r\n ".to_owned(),
                sensitive: false,
            },
            world.binding.clone(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let requests = world.sessions.ui_input_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].binding, world.binding);
    assert_eq!(requests[0].expected_context, None);
    assert_eq!(
        requests[0].event,
        TerminalInputEvent::Paste("ping\t-c 4 127.0.0.1".to_owned())
    );
    assert_eq!(world.sessions.call_count(), 0);
    assert!(world.history.drafts().is_empty());
    assert!(world.preferences.receipts().is_empty());
}

/// Invalid single lines, cancellations, and changes in the owner all close before the writer. The target boundary cannot be relaxed due to the normal filling of non-detection prompts.
/// @author kongweiguang
#[tokio::test]
async fn direct_fill_rejects_invalid_cancelled_and_stale_targets_before_write() {
    let world = world(
        definition("echo ready", SnippetRisk::Inspect),
        ExecutionMode::Finished,
        false,
        false,
    );
    for command in ["", "echo first\necho second", "echo first\recho second"] {
        assert!(
            world
                .service
                .fill_direct(
                    SnippetRenderResult {
                        command: command.to_owned(),
                        sensitive: false
                    },
                    world.binding.clone(),
                    CancellationToken::new()
                )
                .await
                .is_err()
        );
    }
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    assert!(
        world
            .service
            .fill_direct(
                SnippetRenderResult {
                    command: "echo ready".to_owned(),
                    sensitive: false
                },
                world.binding.clone(),
                cancellation
            )
            .await
            .is_err()
    );
    let mut stale = world.binding.clone();
    stale.owner = SessionOwner::Ui {
        tab_id: TabId::parse("other-tab").unwrap(),
        pane_id: PaneId::parse("other-pane").unwrap(),
    };
    assert!(
        world
            .service
            .fill_direct(
                SnippetRenderResult {
                    command: "echo ready".to_owned(),
                    sensitive: false
                },
                stale,
                CancellationToken::new()
            )
            .await
            .is_err()
    );
    assert_eq!(world.sessions.ui_input_call_count(), 0);
}

/// When the writer receives an unknown receipt, it only reports the original result. It cannot automatically replay the Paste operation due to a lack of Shell integration.
/// @author kongweiguang
#[tokio::test]
async fn direct_fill_unknown_receipt_is_not_replayed() {
    let world = world(
        definition("echo ready", SnippetRisk::Inspect),
        ExecutionMode::Finished,
        false,
        false,
    );
    world
        .sessions
        .set_ui_input_mode(UiInputMode::OutcomeUnknown);
    let result = world
        .service
        .fill_direct(
            SnippetRenderResult {
                command: "echo ready".to_owned(),
                sensitive: false,
            },
            world.binding.clone(),
            CancellationToken::new(),
        )
        .await;
    assert_eq!(
        result.unwrap_err().public_code(),
        PublicErrorCode::OutcomeUnknown
    );
    assert_eq!(world.sessions.ui_input_call_count(), 1);
}

/// The Fill function only accepts secure single-line inputs. Any need to handle multi-line input or other special characters requires the user to go through the Run process before any writer calls can be made.
/// @author kongweiguang
#[tokio::test]
async fn fill_rejects_multiline_and_control_character_templates() {
    for command in ["echo first\necho second", "echo \u{1b}danger"] {
        let definition = definition(command, SnippetRisk::Inspect);
        let world = world(definition.clone(), ExecutionMode::Finished, false, false);
        let error = world
            .service
            .prepare_fill(
                SnippetRunPreparation {
                    key: world.key.clone(),
                    binding: world.binding.clone(),
                    variables: BTreeMap::new(),
                    record_history: true,
                },
                definition,
                Some(ConfigRevision::from_sha256("revision-1".to_owned())),
            )
            .await
            .expect_err("non-single-line content must use the explicit Run flow");

        assert_eq!(error.public_code(), PublicErrorCode::Invalid);
        assert!(error.public_message().contains("运行预览"));
        assert_eq!(world.sessions.ui_input_call_count(), 0);
    }
}

/// When the definition of "Prepare" or the revision does not match the displayed snapshot, it is necessary to require a re-selection. No usable Fill plan should be generated first.
/// @author kongweiguang
#[tokio::test]
async fn fill_rejects_stale_expected_definition_and_revision() {
    let definition = definition("echo current", SnippetRisk::Inspect);
    let world = world(definition.clone(), ExecutionMode::Finished, false, false);
    let mut stale_definition = definition.clone();
    stale_definition.command = "echo stale".to_owned();

    let definition_error = world
        .service
        .prepare_fill(
            SnippetRunPreparation {
                key: world.key.clone(),
                binding: world.binding.clone(),
                variables: BTreeMap::new(),
                record_history: true,
            },
            stale_definition,
            Some(ConfigRevision::from_sha256("revision-1".to_owned())),
        )
        .await
        .expect_err("the selected definition must match the loaded catalog snapshot");
    assert_eq!(definition_error.public_code(), PublicErrorCode::Conflict);

    let revision_error = world
        .service
        .prepare_fill(
            SnippetRunPreparation {
                key: world.key.clone(),
                binding: world.binding.clone(),
                variables: BTreeMap::new(),
                record_history: true,
            },
            definition,
            Some(ConfigRevision::from_sha256("revision-2".to_owned())),
        )
        .await
        .expect_err("the selected revision must match the loaded catalog snapshot");
    assert_eq!(revision_error.public_code(), PublicErrorCode::Conflict);
    assert_eq!(world.sessions.ui_input_call_count(), 0);
}

/// After waiting for the necessary time, Fill rechecks the directory content and revisions. The old plan cannot be applied to the replaced sections.
/// @author kongweiguang
#[tokio::test]
async fn fill_rejects_catalog_change_after_preparation() {
    let current_definition = definition("echo before", SnippetRisk::Inspect);
    let world = world(
        current_definition.clone(),
        ExecutionMode::Finished,
        false,
        false,
    );
    let plan = prepare_fill(
        &world,
        current_definition,
        Some(ConfigRevision::from_sha256("revision-1".to_owned())),
    )
    .await;
    world
        .snippets
        .replace(definition("echo after", SnippetRisk::Inspect), "revision-2");

    let error = world
        .service
        .fill(plan, CancellationToken::new())
        .await
        .expect_err("catalog mutation must invalidate the fill plan");

    assert_eq!(error.public_code(), PublicErrorCode::Conflict);
    assert_eq!(world.sessions.ui_input_call_count(), 0);
}

/// Any changes to the target, session generation method, or prompt/input format will render the initial input preparation ineffective.
/// @author kongweiguang
#[tokio::test]
async fn fill_rejects_target_generation_and_context_changes() {
    let base = definition("echo stable", SnippetRisk::Inspect);

    let target_world = world(base.clone(), ExecutionMode::Finished, false, false);
    let plan = prepare_fill(
        &target_world,
        base.clone(),
        Some(ConfigRevision::from_sha256("revision-1".to_owned())),
    )
    .await;
    target_world
        .sessions
        .set_target(SessionTarget::Local(LocalSessionTarget {
            program: OsString::from("pwsh"),
            args: Vec::new(),
            working_directory: Some(PathBuf::from("C:/fixture/other")),
            environment: BTreeMap::new(),
        }));
    let error = target_world
        .service
        .fill(plan, CancellationToken::new())
        .await
        .expect_err("the fill must remain bound to the prepared session target");
    assert_eq!(error.public_code(), PublicErrorCode::Conflict);
    assert_eq!(target_world.sessions.ui_input_call_count(), 0);

    let generation_world = world(base.clone(), ExecutionMode::Finished, false, false);
    let plan = prepare_fill(
        &generation_world,
        base.clone(),
        Some(ConfigRevision::from_sha256("revision-1".to_owned())),
    )
    .await;
    generation_world
        .sessions
        .context
        .lock()
        .expect("session fixture mutex should not be poisoned")
        .session_generation = 8;
    let error = generation_world
        .service
        .fill(plan, CancellationToken::new())
        .await
        .expect_err("a reconnect must not inherit a previous fill plan");
    assert_eq!(error.public_code(), PublicErrorCode::Conflict);
    assert_eq!(generation_world.sessions.ui_input_call_count(), 0);

    let context_world = world(base.clone(), ExecutionMode::Finished, false, false);
    let plan = prepare_fill(
        &context_world,
        base,
        Some(ConfigRevision::from_sha256("revision-1".to_owned())),
    )
    .await;
    context_world
        .sessions
        .context
        .lock()
        .expect("session fixture mutex should not be poisoned")
        .prompt_epoch += 1;
    let error = context_world
        .service
        .fill(plan, CancellationToken::new())
        .await
        .expect_err("input context changes must invalidate the prepared paste");
    assert_eq!(error.public_code(), PublicErrorCode::Conflict);
    assert_eq!(context_world.sessions.ui_input_call_count(), 0);
}

/// Stop immediately when the cancel is detected before any writer calls it, to avoid double-pasting when the cancel is triggered again by the user.
/// @author kongweiguang
#[tokio::test]
async fn fill_cancelled_before_write_does_not_touch_terminal() {
    let definition = definition("echo cancelled", SnippetRisk::Inspect);
    let world = world(definition.clone(), ExecutionMode::Finished, false, false);
    let plan = prepare_fill(
        &world,
        definition,
        Some(ConfigRevision::from_sha256("revision-1".to_owned())),
    )
    .await;
    let cancellation = CancellationToken::new();
    cancellation.cancel();

    let error = world
        .service
        .fill(plan, cancellation)
        .await
        .expect_err("pre-cancelled fill must not write into the terminal");

    assert_eq!(error.public_code(), PublicErrorCode::Cancelled);
    assert_eq!(world.sessions.ui_input_call_count(), 0);
    assert!(world.sessions.ui_input_requests().is_empty());
}

/// `OutcomeUnknown` means paste delivery to the shell cannot be confirmed; keep it to one request without auto-replaying or recording execution.
/// @author kongweiguang
#[tokio::test]
async fn fill_unknown_writer_result_is_not_replayed_or_recorded() {
    let definition = definition("echo uncertain paste", SnippetRisk::Inspect);
    let world = world(definition.clone(), ExecutionMode::Finished, false, false);
    let plan = prepare_fill(
        &world,
        definition,
        Some(ConfigRevision::from_sha256("revision-1".to_owned())),
    )
    .await;
    world
        .sessions
        .set_ui_input_mode(UiInputMode::OutcomeUnknown);

    let error = world
        .service
        .fill(plan, CancellationToken::new())
        .await
        .expect_err("unknown writer result must be surfaced without replay");

    assert_eq!(error.public_code(), PublicErrorCode::OutcomeUnknown);
    assert_eq!(world.sessions.ui_input_call_count(), 1);
    assert_eq!(world.sessions.ui_input_requests().len(), 1);
    assert!(world.history.drafts().is_empty());
    assert!(world.preferences.receipts().is_empty());
}

/// Detailed evaluations retain the original statements; when there are no precise targets or Bash/Zsh names, “Unknown” is returned.
#[tokio::test]
async fn applicability_projection_preserves_constraints_and_unknown_reasons() {
    let world = builtin_world(
        definition("pwd", SnippetRisk::Inspect),
        ExecutionMode::Finished,
        &["linux"],
        &["bash", "zsh"],
    );
    let projection = world
        .commands
        .snippet_applicability(world.key.clone(), Some(world.binding.clone()))
        .await
        .expect("valid query should return applicability")
        .expect("fixture builtin should exist");
    assert_eq!(projection.platforms, vec!["linux".to_owned()]);
    assert_eq!(projection.shells, vec!["bash".to_owned(), "zsh".to_owned()]);
    assert_eq!(
        projection.assessment.status,
        SnippetApplicabilityStatus::Unknown
    );
    assert_eq!(
        projection.assessment.reason,
        Some(SnippetApplicabilityReason::ExactShellNotReported)
    );

    let no_target = world
        .commands
        .snippet_applicability(world.key.clone(), None)
        .await
        .expect("missing target is an assessment, not a query failure")
        .expect("fixture builtin should exist");
    assert_eq!(
        no_target.assessment.status,
        SnippetApplicabilityStatus::Unknown
    );
    assert_eq!(
        no_target.assessment.reason,
        Some(SnippetApplicabilityReason::TargetNotAvailable)
    );
}

/// Even if a backup is created from a built-in segment, it does not automatically gain access to the read-only directories.
#[tokio::test]
async fn user_snippet_applicability_does_not_inherit_builtin_declarations() {
    let mut definition = definition("pwd", SnippetRisk::Inspect);
    definition.derived_from = Some("snippet.builtin.current-directory".to_owned());
    let world = world(definition, ExecutionMode::Finished, false, false);
    let projection = world
        .commands
        .snippet_applicability(world.key.clone(), Some(world.binding.clone()))
        .await
        .expect("valid query should return applicability")
        .expect("fixture user item should exist");

    assert!(projection.platforms.is_empty());
    assert!(projection.shells.is_empty());
    assert_eq!(
        projection.assessment.status,
        SnippetApplicabilityStatus::Unrestricted
    );
    assert_eq!(projection.assessment.reason, None);
}

/// Even if the live dialect matches the declared specifications, remote platforms that are not reported as compatible cannot be marked as compatible in the UI.
#[tokio::test]
async fn applicability_projection_keeps_platform_unreported() {
    let world = builtin_world(
        definition("Get-Location", SnippetRisk::Inspect),
        ExecutionMode::Finished,
        &["windows"],
        &["power_shell"],
    );
    world
        .sessions
        .set_shell_dialect(RemoteShellDialect::PowerShell);

    let projection = world
        .commands
        .snippet_applicability(world.key.clone(), Some(world.binding.clone()))
        .await
        .expect("valid query should return applicability")
        .expect("fixture builtin should exist");

    assert_eq!(
        projection.assessment.status,
        SnippetApplicabilityStatus::Unknown
    );
    assert_eq!(
        projection.assessment.reason,
        Some(SnippetApplicabilityReason::PlatformNotReported)
    );
}

/// Only credible dialects can prove that there is a conflict within the Shell family. In such cases, prepare will be rejected, and the terminal writer will not receive any commands at all.
#[tokio::test]
async fn builtin_shell_family_mismatch_is_rejected_before_execution() {
    let world = builtin_world(
        definition("Get-Location", SnippetRisk::Inspect),
        ExecutionMode::Finished,
        &[],
        &["powershell"],
    );

    let error = world
        .service
        .prepare_run(SnippetRunPreparation {
            key: world.key.clone(),
            binding: world.binding.clone(),
            variables: BTreeMap::new(),
            record_history: false,
        })
        .await
        .expect_err("POSIX and PowerShell are provably incompatible shell families");

    assert_eq!(error.public_code(), PublicErrorCode::CapabilityNotSupported);
    assert_eq!(world.sessions.call_count(), 0);
}

/// Projection failures cannot be falsely attributed to changes in session generations, nor can they trigger terminal writes during the preparation phase.
///
/// @author kongweiguang
#[tokio::test]
async fn invalidated_prompt_projection_reports_safe_recovery_without_running() {
    let world = world(
        definition("pwd && ls -la", SnippetRisk::Inspect),
        ExecutionMode::Finished,
        false,
        false,
    );
    world
        .sessions
        .context
        .lock()
        .expect("session fixture mutex should not be poisoned")
        .availability = TerminalCommandAvailability::Unavailable(
        TerminalCommandUnavailableReason::UiInputProjectionInvalidated,
    );

    let error = world
        .service
        .prepare_run(SnippetRunPreparation {
            key: world.key.clone(),
            binding: world.binding.clone(),
            variables: BTreeMap::new(),
            record_history: false,
        })
        .await
        .expect_err("an untrusted terminal input projection must stop run preparation");

    assert_eq!(error.public_code(), PublicErrorCode::Conflict);
    assert_eq!(
        error.public_message(),
        "终端输入状态暂不可核对，请回到新的命令提示符后重试"
    );
    assert_eq!(world.sessions.call_count(), 0);
    assert_eq!(world.sessions.ui_input_call_count(), 0);
}

/// The POSIX dialect cannot distinguish between Bash and Zsh. Therefore, the “Unknown” category still follows the same explicit preview and execution processes.
#[tokio::test]
async fn ambiguous_posix_builtin_remains_explicitly_runnable() {
    let world = builtin_world(
        definition("pwd", SnippetRisk::Inspect),
        ExecutionMode::Finished,
        &[],
        &["bash", "zsh"],
    );
    let plan = prepare(&world, false, BTreeMap::new()).await;
    let result = world
        .service
        .run(plan, None, CancellationToken::new())
        .await
        .expect("an unproved exact shell is not treated as a definite mismatch");

    assert!(matches!(
        result,
        SnippetRunResult::Finished { exit_code: 0, .. }
    ));
    assert_eq!(world.sessions.call_count(), 1);
}

/// Changes to the directory declaration will cause conflicts with existing plans, even if the content of the template and the directory version string remain unchanged.
#[tokio::test]
async fn changed_builtin_applicability_declarations_invalidate_prepared_plan() {
    let world = builtin_world(
        definition("pwd", SnippetRisk::Inspect),
        ExecutionMode::Finished,
        &[],
        &["bash", "zsh"],
    );
    let plan = prepare(&world, false, BTreeMap::new()).await;
    let changed = catalog_item_for_definition(
        &definition("pwd", SnippetRisk::Inspect),
        SnippetCatalogOrigin::Builtin,
        &[],
        &["fish"],
    );
    world.snippets.replace_catalog_item(changed);

    let error = world
        .service
        .run(plan, None, CancellationToken::new())
        .await
        .expect_err("declaration changes must invalidate the frozen catalog snapshot");

    assert_eq!(error.public_code(), PublicErrorCode::Conflict);
    assert_eq!(world.sessions.call_count(), 0);
}

/// After the directory changes, the old plans will conflict with the current state. Therefore, it’s not possible to use the old commands or replace the current content automatically.
#[tokio::test]
async fn changed_definition_after_preview_is_rejected_before_execution() {
    let world = world(
        definition("echo before", SnippetRisk::Inspect),
        ExecutionMode::Finished,
        false,
        false,
    );
    let plan = prepare(&world, true, BTreeMap::new()).await;
    world
        .snippets
        .replace(definition("echo after", SnippetRisk::Inspect), "revision-2");

    let error = world
        .service
        .run(plan, None, CancellationToken::new())
        .await
        .expect_err("a plan must not run after the source file changes");

    assert_eq!(error.public_code(), crate::PublicErrorCode::Conflict);
    assert_eq!(world.sessions.call_count(), 0);
    assert!(world.history.drafts().is_empty());
    assert!(world.preferences.receipts().is_empty());
}

/// The “Finished” command generates reports for usage and security history. The confirmation page
/// also displays the session owner who was locked during the processing phase. Arc only changes the
/// way results are stored, but does not alter the persistence semantics of the data.
/// @author kongweiguang
#[tokio::test]
async fn finished_run_records_snippet_usage_and_command_history() {
    let world = world(
        definition("echo ready", SnippetRisk::Inspect),
        ExecutionMode::Finished,
        false,
        false,
    );
    let plan = prepare(&world, true, BTreeMap::new()).await;
    assert_eq!(plan.confirmation().session_id.as_str(), SESSION_TEXT);
    assert_eq!(plan.confirmation().owner, world.binding.owner);
    assert_eq!(plan.confirmation().command_preview, "echo ready");

    let result = world
        .service
        .run(plan, None, CancellationToken::new())
        .await
        .expect("matching Finished outcome should remain successful");

    let SnippetRunResult::Finished {
        command_id,
        exit_code,
        usage,
        history,
    } = result
    else {
        panic!("test terminal should return Finished")
    };
    assert_eq!(exit_code, 0);
    assert!(!command_id.is_empty());
    assert!(matches!(usage, SnippetRunUsage::Recorded(_)));
    assert!(matches!(
        history,
        SnippetRunHistory::Evaluated(result) if result.recorded
    ));
    assert_eq!(world.sessions.call_count(), 1);
    assert_eq!(world.preferences.receipts().len(), 1);
    let drafts = world.history.drafts();
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].source, CommandHistorySource::Snippet);
    assert_eq!(drafts[0].target, CommandHistoryTarget::Local);
    assert_eq!(
        drafts[0].session_id.as_ref(),
        Some(&world.binding.session_id)
    );
    assert_eq!(
        drafts[0].pane_id.as_ref(),
        Some(match &world.binding.owner {
            SessionOwner::Ui { pane_id, .. } => pane_id,
            _ => unreachable!(),
        })
    );
    assert_eq!(
        world.sessions.requests()[0].expected_ui_binding.as_ref(),
        Some(&world.binding)
    );
}

/// The sensitive values are only used in the execution plan and terminal requests. Preview, debugging, and historical data storage do not receive any expanded values.
#[tokio::test]
async fn sensitive_run_requires_confirmation_and_never_persists_expanded_command() {
    let mut definition = definition("echo {{secret}}", SnippetRisk::Inspect);
    definition.variables.push(SnippetVariable {
        name: "secret".to_owned(),
        label: "secret".to_owned(),
        description: String::new(),
        kind: SnippetVariableKind::Secret,
        required: true,
        default_value: None,
        suggestions: Vec::new(),
        validation: None,
        render_strategy: SnippetVariableRenderStrategy::ShellArg,
        sensitive: true,
    });
    let world = world(definition, ExecutionMode::Finished, false, false);
    let secret = "never-store-this-value";
    let plan = prepare(
        &world,
        true,
        BTreeMap::from([("secret".to_owned(), secret.to_owned())]),
    )
    .await;
    assert!(plan.confirmation().requires_confirmation);
    assert_eq!(plan.confirmation().command_preview, "echo {{secret}}");
    assert!(!format!("{plan:?}").contains(secret));
    assert!(!format!("{:?}", plan.confirmation()).contains(secret));
    let confirmation = confirmation(&plan);

    let result = world
        .service
        .run(plan, confirmation, CancellationToken::new())
        .await
        .expect("explicitly confirmed sensitive command should execute");

    assert!(matches!(
        result,
        SnippetRunResult::Finished {
            history: SnippetRunHistory::SkippedSensitive,
            ..
        }
    ));
    assert!(world.history.drafts().is_empty());
    assert!(world.sessions.requests()[0].command.contains(secret));
    assert_eq!(world.preferences.receipts().len(), 1);
}

/// For any changes, it is necessary to use the confirmation token of the same plan. If confirmation is not provided, neither terminal calls nor statistics will be recorded.
#[tokio::test]
async fn change_risk_requires_plan_bound_confirmation() {
    let world = world(
        definition("touch fixture", SnippetRisk::Change),
        ExecutionMode::Finished,
        false,
        false,
    );
    let plan = prepare(&world, true, BTreeMap::new()).await;
    assert!(plan.confirmation().requires_confirmation);

    let error = world
        .service
        .run(plan, None, CancellationToken::new())
        .await
        .expect_err("change risk is never submitted without confirmation");

    assert_eq!(error.public_code(), crate::PublicErrorCode::Conflict);
    assert_eq!(world.sessions.call_count(), 0);
    assert!(world.preferences.receipts().is_empty());
}

/// For terminals with the "Unknown" status, the original request identity remains preserved. No success records or statistics are generated, and commands will never be replayed automatically.
#[tokio::test]
async fn unknown_result_is_not_recorded_or_retried() {
    let world = world(
        definition("echo uncertain", SnippetRisk::Inspect),
        ExecutionMode::Unknown,
        false,
        false,
    );
    let plan = prepare(&world, true, BTreeMap::new()).await;

    let result = world
        .service
        .run(plan, None, CancellationToken::new())
        .await
        .expect("a typed unknown outcome must be surfaced without retry");

    assert!(matches!(result, SnippetRunResult::Unknown { .. }));
    assert_eq!(world.sessions.call_count(), 1);
    assert!(world.history.drafts().is_empty());
    assert!(world.preferences.receipts().is_empty());
}

/// When the terminal receipt string contains incorrect request IDs, it is set to `outcome_unknown`. It is also prohibited to record any other commands under this segment.
#[tokio::test]
async fn mismatched_terminal_receipt_is_unknown_and_never_attributed() {
    let world = world(
        definition("echo mismatch", SnippetRisk::Inspect),
        ExecutionMode::MismatchedFinished,
        false,
        false,
    );
    let plan = prepare(&world, true, BTreeMap::new()).await;

    let error = world
        .service
        .run(plan, None, CancellationToken::new())
        .await
        .expect_err("a foreign completion receipt cannot confirm this request");

    assert_eq!(error.public_code(), crate::PublicErrorCode::OutcomeUnknown);
    assert_eq!(world.sessions.call_count(), 1);
    assert!(world.history.drafts().is_empty());
    assert!(world.preferences.receipts().is_empty());
}

/// The unknown response messages must also match the current command ID. This ensures that uncertain results from external commands are not attributed to any specific segment, and no additional retries are performed.
///
/// @author kongweiguang
#[tokio::test]
async fn mismatched_unknown_terminal_receipt_is_not_retried_or_attributed() {
    let world = world(
        definition("echo mismatched unknown", SnippetRisk::Inspect),
        ExecutionMode::MismatchedUnknown,
        false,
        false,
    );
    let plan = prepare(&world, true, BTreeMap::new()).await;

    let error = world
        .service
        .run(plan, None, CancellationToken::new())
        .await
        .expect_err("a foreign unknown receipt cannot identify this snippet request");

    assert_eq!(error.public_code(), crate::PublicErrorCode::OutcomeUnknown);
    assert_eq!(world.sessions.call_count(), 1);
    assert!(world.history.drafts().is_empty());
    assert!(world.preferences.receipts().is_empty());
}

/// Failed commands are returned separately. It’s not possible to report failed execution of already completed shell commands.
#[tokio::test]
async fn usage_storage_failure_does_not_reverse_finished_execution() {
    let world = world(
        definition("echo usage", SnippetRisk::Inspect),
        ExecutionMode::Finished,
        false,
        true,
    );
    let plan = prepare(&world, false, BTreeMap::new()).await;

    let result = world
        .service
        .run(plan, None, CancellationToken::new())
        .await
        .expect("storage failure is a separate result from shell execution");

    assert!(matches!(
        result,
        SnippetRunResult::Finished {
            usage: SnippetRunUsage::NotRecorded {
                error_code: crate::PublicErrorCode::Infrastructure
            },
            history: SnippetRunHistory::NotRequested,
            ..
        }
    ));
    assert_eq!(world.sessions.call_count(), 1);
    assert!(world.history.drafts().is_empty());
}

/// Historical storage failures only affect the historical records. The `usage` and `Finished` states are still retained as usual.
#[tokio::test]
async fn history_storage_failure_is_reported_separately() {
    let world = world(
        definition("echo history", SnippetRisk::Inspect),
        ExecutionMode::Finished,
        true,
        false,
    );
    let plan = prepare(&world, true, BTreeMap::new()).await;

    let result = world
        .service
        .run(plan, None, CancellationToken::new())
        .await
        .expect("history adapter failure must not reverse a finished command");

    assert!(matches!(
        result,
        SnippetRunResult::Finished {
            usage: SnippetRunUsage::Recorded(_),
            history: SnippetRunHistory::Failed {
                error_code: crate::PublicErrorCode::Infrastructure
            },
            ..
        }
    ));
    assert_eq!(world.sessions.call_count(), 1);
    assert_eq!(world.preferences.receipts().len(), 1);
}

/// Use stable, non-existent errors to fail the testing of unoverridden test ports. Avoid creating false indications of successful application operations.
fn unsupported<T>() -> AppResult<T> {
    Err(AppError::unsupported(
        "unused snippet execution fixture port",
    ))
}

#[path = "workflow_execution.rs"]
mod workflow_service_tests;
