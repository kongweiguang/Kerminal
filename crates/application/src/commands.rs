//! Command history, segments, workflows, suggestions, and terminal broadcasts use cases.
//!
//! User directories, SQLite, and terminal sessions are all accessed via port injections. This module does not directly interact with file paths or underlying infrastructure mechanisms.
//!
//! @author kongweiguang

use std::{
    sync::{Arc, RwLock},
    time::SystemTime,
};

use async_trait::async_trait;
use kerminal_domain::{
    commands::{
        BroadcastAnalysis, BroadcastTarget, CommandHistoryEntry, CommandHistoryListRequest,
        CommandHistoryRecordRequest, CommandHistoryRecordResult, CommandHistorySource,
        CommandHistoryTarget, CommandSuggestionCandidate, CommandSuggestionFeedbackRequest,
        CommandSuggestionRequest, CommandSuggestionResult, CommandWorkflow,
        NormalizedCommandHistory, SnippetCatalogItem, SnippetCatalogListRequest,
        SnippetCatalogOrigin, SnippetDefinition, SuggestionProviderKind, SuggestionSourceState,
        SuggestionSourceStatus, WorkflowListRequest, WorkflowStepInput, WorkflowUpdateRequest,
        validate_history_context, validate_workflow,
    },
    identity::{HostId, PaneId, SessionId},
    preferences::ConfigRevision,
    sessions::{SessionInfo, SessionLifecycle, SessionOwner, SessionTarget},
};

use crate::{
    AppError, AppResult, PublicErrorCode,
    configuration_changes::{ConfigurationChangeService, ConfigurationChangeSubscription},
    preferences::{
        PreferencesService, TerminalCommandSuggestionRemoteRefresh,
        TerminalInlineSuggestionSettings,
    },
    sessions::{SessionFilter, SessionService, UiSessionBinding, UiSnippetCommandLineRequest},
};
use tokio_util::sync::CancellationToken;

mod coordinator;
mod execution;
mod snippet_catalog;
mod snippet_execution;
mod snippet_preferences;
mod snippet_transfer;
mod snippet_transfer_file;
mod snippets;
mod submission;
mod suggestions;
mod terminal_suggestions;
mod versioned;
mod workflow_execution;

/// The upper limit of unified entries for a single exchange of user segments, shared by application use cases and infrastructure journals.
pub const MAX_SNIPPET_TRANSFER_ITEMS: usize = 1_000;
/// A unified UTF-8 JSON format is used for both importing and exporting user segments, thereby preventing unlimited memory and disk usage due to single batch operations.
pub const MAX_SNIPPET_TRANSFER_BYTES: usize = 32 * 1024 * 1024;

pub use execution::CommandExecutionReceipt;
pub use kerminal_domain::commands::{
    SnippetApplicabilityAssessment, SnippetApplicabilityReason, SnippetApplicabilityStatus,
};
pub use snippet_catalog::{
    SnippetApplicabilityProjection, SnippetCatalogCursor, SnippetCatalogPage,
    SnippetCatalogPageOutcome, SnippetCatalogPageRequest, SnippetCatalogRevision,
    SnippetCatalogSection, SnippetExecutionCatalogSnapshot,
};
pub use snippet_execution::{
    SnippetExecutionService, SnippetFillPlan, SnippetRunConfirmation, SnippetRunConfirmationInfo,
    SnippetRunHistory, SnippetRunPlan, SnippetRunPreparation, SnippetRunResult,
    SnippetRunTargetSummary, SnippetRunUsage,
};
pub use snippet_preferences::{
    SnippetPreferenceAvailability, SnippetPreferenceRepository, SnippetPreferenceUnavailableReason,
};
pub use snippet_transfer::{
    SnippetImportBatchRequest, SnippetImportBatchState, SnippetImportCandidate, SnippetImportIssue,
    SnippetImportPreview, SnippetImportReceipt, export_user_snippets_json,
};
pub use snippet_transfer_file::{
    SnippetTransferFileConfirmation, SnippetTransferFilePort, SnippetTransferFileService,
    SnippetTransferFileWriteReceipt,
};
pub use snippets::{
    SnippetRenderDialect, SnippetRenderResult, direct_snippet_catalog_command,
    direct_snippet_command, render_snippet_definition,
};
pub use submission::{
    TerminalInputSubmissionReceipt, UiTerminalInputSubmissionResult, UiTerminalSubmissionRequest,
};
pub use suggestions::CompositeCommandSuggestionProvider;
pub use suggestions::HistoryCommandSuggestionProvider;
pub use terminal_suggestions::{
    TerminalSuggestionBatch, TerminalSuggestionProgress, TerminalSuggestionProgressPublisher,
    TerminalSuggestionProgressSubscription, TerminalSuggestionQuery,
};
pub use versioned::VersionedCommandDefinition;
pub use workflow_execution::{
    WorkflowExecution, WorkflowExecutionControl, WorkflowExecutionRequest, WorkflowProgressEvent,
    WorkflowProgressPublisher, WorkflowProgressSubscription, WorkflowRunProgress,
    WorkflowStepExecution, WorkflowStepProgress,
};

/// The combined cleanup results of command suggestions, feedback, and audits should be based on the actual number of records deleted by the database, which will then be used in the diagnostic interface for reporting purposes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CommandSuggestionRetentionResult {
    pub feedback_deleted: u64,
    pub audit_deleted: u64,
}

/// Sensitive input data is skipped at the application boundary. The UI is not allowed to handle any masking operations directly through SQLite.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommandSuggestionFeedbackOutcome {
    Recorded,
    SkippedSensitive,
}

/// Historical input data does not contain the IDs/timestamps assigned by the database, to prevent use cases from falsifying the storage of identities and sequences.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandHistoryDraft {
    pub command: String,
    pub source: CommandHistorySource,
    pub target: CommandHistoryTarget,
    pub session_id: Option<SessionId>,
    pub pane_id: Option<PaneId>,
    pub tab_id: Option<kerminal_domain::identity::TabId>,
    pub profile_id: Option<String>,
    pub remote_host_id: Option<HostId>,
    pub cwd: Option<String>,
    pub shell: Option<String>,
}

/// Cleaning up history can be done by specifying the session, split pane, or host as the filter range; an empty filter indicates that the user explicitly requested to clear all history.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CommandHistoryClearRequest {
    pub target: Option<CommandHistoryTarget>,
    pub session_id: Option<SessionId>,
    pub pane_id: Option<PaneId>,
    pub remote_host_id: Option<HostId>,
}

/// The status of historical storage should be clearly displayed in both the UI and the MCP. If it is not available, it cannot be represented as “empty history”.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommandHistoryAvailability {
    Available,
    Unavailable {
        reason: CommandHistoryUnavailableReason,
    },
}

/// The failure to start the storage process only reveals information related to the stability category, without providing any details about the local path, SQL statements, or other sensitive information.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommandHistoryUnavailableReason {
    UnsupportedSchemaVersion(u32),
    CorruptDatabase,
    StorageUnavailable,
    BackupFailed,
    StorageLockUnavailable,
}

/// It represents a historical implementation of the SQLite adapter. Callers do not need to rely on table names or SQL versions.
#[async_trait]
pub trait CommandHistoryRepository: Send + Sync + 'static {
    /// Returns to the stable state at the time of storage initialization. The caller can then distinguish between empty results and unavailable historical data.
    fn availability(&self) -> CommandHistoryAvailability;

    /// Queries are performed based on the filtered conditions that have been defined. The results are displayed in reverse chronological order and are limited by the specified limit.
    async fn list(&self, request: CommandHistoryListRequest)
    -> AppResult<Vec<CommandHistoryEntry>>;

    /// It is recommended to filter results using precise prefixes before truncating them. Storage systems that do not support this functionality will be explicitly marked as “downgraded”, and cannot be disguised as complete results.
    async fn list_prefix(
        &self,
        _request: CommandHistoryListRequest,
        _prefix: String,
    ) -> AppResult<Vec<CommandHistoryEntry>> {
        Err(AppError::unsupported("命令历史前缀查询不可用"))
    }

    /// It involves persistent security measures, with stable IDs and creation timestamps assigned by the storage layer.
    async fn append(&self, draft: CommandHistoryDraft) -> AppResult<CommandHistoryEntry>;

    /// Delete a single record; return false if it does not exist. Repeated deletions will be handled as idempotent operations.
    async fn delete(&self, entry_id: String) -> AppResult<bool>;

    /// Clean up the records within the specified range, and return the actual number of records that were deleted.
    async fn clear(&self, request: CommandHistoryClearRequest) -> AppResult<u64>;
}

/// It serves as a unified access point for user-defined segment files and the built-in read-only catalogs.
#[async_trait]
pub trait SnippetRepository: Send + Sync + 'static {
    /// Both built-in segments and user-defined segments are projected together. `limit: None` reads the entire directory, and explicit limits are applied to control the number of results returned.
    async fn list(&self, request: SnippetCatalogListRequest) -> AppResult<Vec<SnippetCatalogItem>>;

    /// Precisely retrieve individual directory items based on their source and stable IDs. By default, the full enumeration is only available for lightweight fake implementations. File adapters, however, allow direct retrieval of these items.
    async fn get_catalog_item(
        &self,
        origin: SnippetCatalogOrigin,
        snippet_id: String,
    ) -> AppResult<Option<SnippetCatalogItem>> {
        self.list(SnippetCatalogListRequest {
            origin: Some(origin),
            limit: None,
            ..SnippetCatalogListRequest::default()
        })
        .await
        .map(|items| items.into_iter().find(|item| item.id == snippet_id))
    }

    /// Verifies identity based on the actual source of the directory structure. This prevents SQLite from saving any orphaned or forged snippet keys in the collection tables.
    async fn catalog_identity_exists(
        &self,
        origin: kerminal_domain::commands::SnippetCatalogOrigin,
        snippet_id: String,
    ) -> AppResult<bool>;

    /// Atomicly import entire batches of new user files into the dedicated journal, within the same storage lock. These files are arranged in a specific order based on their requests, and then appended to the end of the directory.
    async fn commit_import_batch(
        &self,
        request: SnippetImportBatchRequest,
    ) -> AppResult<SnippetImportBatchState>;

    /// Read the proven status of the imported batch. For unknown results, only queries are performed; no automatic replay of the written data is carried out by the caller.
    async fn import_batch_status(&self, batch_id: String) -> AppResult<SnippetImportBatchState>;

    /// Only editable user-defined items are read. Built-in items will not be converted into writable copies.
    async fn get_user(&self, snippet_id: String) -> AppResult<Option<SnippetDefinition>>;

    /// Atomic saves allow for the preservation of user-defined definitions that have been verified in the field.
    async fn save_user(&self, definition: SnippetDefinition) -> AppResult<SnippetDefinition>;

    /// Deleting the user segment; both built-in entries and entries with unknown IDs will return false.
    async fn delete_user(&self, snippet_id: String) -> AppResult<bool>;

    /// Reading segments with original byte revisions is possible. However, warehouses that lack CAS capabilities should not be misrepresented as secure updates.
    async fn get_user_versioned(
        &self,
        snippet_id: String,
    ) -> AppResult<Option<VersionedCommandDefinition<SnippetDefinition>>>;

    /// Create or replace files based on the revision at the time of reading, to prevent overwriting changes made by editors other than the file system watcher.
    async fn save_user_versioned(
        &self,
        definition: SnippetDefinition,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedCommandDefinition<SnippetDefinition>>;

    /// Only with versioned UI can user drafts be deleted. When there are discrepancies between the CAS and other versions, the external editing results will be retained.
    async fn delete_user_versioned(
        &self,
        snippet_id: String,
        expected_revision: ConfigRevision,
    ) -> AppResult<bool>;
}

/// The workflow configuration file is stored in a repository. The persistence mechanism ensures that atomic replacements can be performed, and damaged files can be restored to their original state.
#[async_trait]
pub trait WorkflowRepository: Send + Sync + 'static {
    /// Search for workflow definitions based on keywords, scope, and tags, and sort the results properly.
    async fn list(&self, request: WorkflowListRequest) -> AppResult<Vec<CommandWorkflow>>;

    /// Read the currently defined stable workflow ID.
    async fn get(&self, workflow_id: String) -> AppResult<Option<CommandWorkflow>>;

    /// The addition or update of atoms involves a workflow that undergoes domain validation.
    async fn save(&self, workflow: CommandWorkflow) -> AppResult<CommandWorkflow>;

    /// The workflow definition is being deleted. The running instances are managed independently at the application level.
    async fn delete(&self, workflow_id: String) -> AppResult<bool>;

    /// Read workflows with original byte revisions, to avoid using non-atomic reads in CAS operations.
    async fn get_versioned(
        &self,
        workflow_id: String,
    ) -> AppResult<Option<VersionedCommandDefinition<CommandWorkflow>>>;

    /// Create or replace the workflow definition based on the revision that was previously read.
    async fn save_versioned(
        &self,
        workflow: CommandWorkflow,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedCommandDefinition<CommandWorkflow>>;

    /// When deleting, it is necessary to specify the version number for accuracy. This prevents outdated deletions from removing definitions that have just been edited by others.
    async fn delete_versioned(
        &self,
        workflow_id: String,
        expected_revision: ConfigRevision,
    ) -> AppResult<bool>;
}

/// It is suggested that the SQLite port uses the same transaction boundaries as command.sqlite, thereby avoiding the need to save any secrets related to expanded fragments.
#[async_trait]
pub trait CommandSuggestionFeedbackRepository: Send + Sync + 'static {
    /// The atomic storage mechanism ensures secure feedback during storage; the SQLite adapter handles validation of lengths and sensitive text.
    async fn record_feedback(&self, request: CommandSuggestionFeedbackRequest) -> AppResult<()>;

    /// Return the net feedback scores (`accepted = +1`, `dismissed = -1`) for each candidate text
    /// (`replacement_text`) under the specified target context, so that the recommendation
    /// aggregator can adjust the sorting based on these scores.
    ///
    /// By default, an empty mapping is returned, thereby avoiding the need for lightweight tests to implement query logic manually.
    ///
    /// @author kongweiguang
    async fn candidate_scores(
        &self,
        _target: CommandHistoryTarget,
        _remote_host_id: Option<HostId>,
    ) -> AppResult<std::collections::HashMap<String, i64>> {
        Ok(std::collections::HashMap::new())
    }

    /// Clean up the feedback and audit data according to the number of days specified in the current configuration. The calculation of time periods and handling of transactions is performed by the storage adapter.
    async fn prune_expired(
        &self,
        feedback_retention_days: u32,
        audit_retention_days: u32,
    ) -> AppResult<CommandSuggestionRetentionResult>;
}

/// Shell recommends that the generator be implemented using terminal snapshots, historical data, or platform context. The application layer should not make assumptions about the currently active tab.
#[async_trait]
pub trait CommandSuggestionProvider: Send + Sync + 'static {
    /// Indicate the limit of this provider, so that the application combiner only calls the selected sources.
    fn supported_providers(&self) -> Vec<SuggestionProviderKind>;

    /// The source can exclude adapters that are not applicable to the target, thereby avoiding false positives for remote queries that were not actually executed.
    fn supports_provider_target(
        &self,
        _provider: SuggestionProviderKind,
        _target: CommandHistoryTarget,
    ) -> bool {
        true
    }

    /// Based on the clear session and input prefixes, candidates are generated; tokens allow remote probes to end internal I/O when canceling.
    async fn suggest(
        &self,
        request: CommandSuggestionRequest,
        cancellation: CancellationToken,
    ) -> AppResult<Vec<CommandSuggestionCandidate>>;

    /// The optional progress interface retains the old batch-based implementation used by the previous provider. The aggregator can be configured to return data incrementally based on the source of the data.
    async fn suggest_with_progress(
        &self,
        request: CommandSuggestionRequest,
        cancellation: CancellationToken,
        updates: Option<tokio::sync::mpsc::Sender<CommandSuggestionResult>>,
    ) -> AppResult<CommandSuggestionResult> {
        let sources = self
            .supported_providers()
            .into_iter()
            .filter(|provider| {
                request
                    .providers
                    .as_ref()
                    .is_none_or(|selected| selected.contains(provider))
                    && self.supports_provider_target(*provider, request.target)
            })
            .map(|provider| SuggestionSourceStatus {
                provider,
                state: SuggestionSourceState::Ready,
            })
            .collect();
        let result = CommandSuggestionResult {
            candidates: self.suggest(request, cancellation).await?,
            sources,
        };
        if let Some(updates) = updates {
            let _ = updates.try_send(result.clone());
        }
        Ok(result)
    }
}

/// The broadcast binding explicitly specifies the pane/session to be used. Switching to the Tab key will not redirect any commands to another terminal.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BroadcastSessionBinding {
    pub pane_id: PaneId,
    pub session_id: SessionId,
    pub target: CommandHistoryTarget,
}

/// Each broadcast target reports its own completion status. Partial failures will not be disguised as complete successes, nor will messages that have already been delivered be resent.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BroadcastDeliveryResult {
    pub pane_id: PaneId,
    pub session_id: SessionId,
    pub attempted: bool,
    pub sent: bool,
    pub cancelled: bool,
    pub error_code: Option<PublicErrorCode>,
    pub history_recorded: Option<bool>,
    pub history_skip_reason: Option<String>,
    pub history_error_code: Option<PublicErrorCode>,
}

/// The broadcast response includes information on potential risks and results for each target. The UI allows for a clear visualization of the delivery status of certain items.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BroadcastExecutionResult {
    pub analysis: BroadcastAnalysis,
    pub deliveries: Vec<BroadcastDeliveryResult>,
}

/// This loop processes both regular broadcasts and segment transmissions for each target. Segments are generated using a complete UI-binding mechanism.
enum BroadcastBindings {
    Stable(Vec<BroadcastSessionBinding>),
    Ui(Vec<UiSessionBinding>),
}

/// Ensure that the source, sensitivity, and target specifications of broadcast entries are transmitted in groups, to avoid conflicts between the parameters used and existing policies.
#[derive(Clone, Copy)]
struct BroadcastMode {
    history_source: CommandHistorySource,
    sensitive: bool,
}

/// The stable recipient is determined before writing data. The path to the fragment, which includes UI binding capabilities, is managed by the session writer’s atomic counters, along with its owner and generation information.
struct ResolvedBroadcastTarget {
    pane_id: PaneId,
    session_id: SessionId,
    ui_binding: Option<UiSessionBinding>,
}

/// Deliver immutable snapshots required for target-specific deliveries; the shared cycle processes cancellations, writes to the receipt, and historical policies uniformly.
struct BroadcastDeliveryPlan<'a> {
    analysis: BroadcastAnalysis,
    targets: Vec<ResolvedBroadcastTarget>,
    sessions: &'a [SessionInfo],
    cancellations: &'a [CancellationToken],
    mode: BroadcastMode,
}

/// The command use case aggregates stable repository ports and unique SessionService.
#[derive(Clone)]
pub struct CommandsService {
    history: Arc<dyn CommandHistoryRepository>,
    snippets: Arc<dyn SnippetRepository>,
    workflows: Arc<dyn WorkflowRepository>,
    suggestions: Arc<dyn CommandSuggestionProvider>,
    sessions: Arc<dyn SessionService>,
    preferences: Option<PreferencesService>,
    suggestion_feedback: Option<Arc<dyn CommandSuggestionFeedbackRepository>>,
    snippet_preferences: Option<Arc<dyn SnippetPreferenceRepository>>,
    configuration_changes: Option<ConfigurationChangeService>,
    suggestion_settings_preview: SuggestionSettingsPreview,
    command_coordinator: coordinator::SessionCommandCoordinator,
}

/// When the Root sets up a preview update, it writes the shared snapshot. The terminal only briefly holds the lock and copies the set values.
#[derive(Clone, Default)]
struct SuggestionSettingsPreview {
    settings: Arc<RwLock<Option<TerminalInlineSuggestionSettings>>>,
}

impl SuggestionSettingsPreview {
    /// Use the latest preview to overwrite the previous snapshot, preventing accumulation of unconsumed configuration events due to rapid continuous editing.
    fn update(&self, settings: &TerminalInlineSuggestionSettings) {
        *self
            .settings
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(settings.clone());
    }

    /// Release the lock immediately after copying the current snapshot. It is prohibited to hold the lock during queries across asynchronous providers.
    fn current(&self) -> Option<TerminalInlineSuggestionSettings> {
        self.settings
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

/// Determine whether the source of the explicitly selected request includes remote capabilities. By default, the list is sorted based on the capabilities actually registered by the provider.
fn request_has_remote_provider(
    request: &CommandSuggestionRequest,
    supported: &[SuggestionProviderKind],
) -> bool {
    request.target == CommandHistoryTarget::Ssh
        && request
            .providers
            .as_deref()
            .unwrap_or(supported)
            .iter()
            .copied()
            .any(is_remote_suggestion_provider)
}

/// Only three types of sources that require SSH/SFTP access are included in the remote configuration gate. Local history, fragments, and specifications are still up to the requester to decide.
fn is_remote_suggestion_provider(provider: SuggestionProviderKind) -> bool {
    matches!(
        provider,
        SuggestionProviderKind::RemotePath
            | SuggestionProviderKind::RemoteCommand
            | SuggestionProviderKind::Git
    )
}

/// The request retains the selected local source, and applies persistent settings and configuration restoration to the remote source, thereby closing the hard gate again.
fn restrict_remote_providers_to_persisted_settings(
    request: &mut CommandSuggestionRequest,
    supported: Vec<SuggestionProviderKind>,
    settings: Option<&TerminalInlineSuggestionSettings>,
    runtime_available: bool,
) {
    let remote_enabled = runtime_available
        && request.target == CommandHistoryTarget::Ssh
        && request.remote_host_id.is_some()
        && settings.is_some_and(|settings| {
            settings.remote_probe_enabled
                && settings.remote_refresh == TerminalCommandSuggestionRemoteRefresh::Safe
        });
    let requested = request.providers.take().unwrap_or(supported);
    request.providers = Some(
        requested
            .into_iter()
            .filter(|provider| match provider {
                SuggestionProviderKind::RemotePath => {
                    remote_enabled
                        && settings.is_some_and(|settings| settings.providers.remote_path)
                }
                SuggestionProviderKind::RemoteCommand => {
                    remote_enabled
                        && settings.is_some_and(|settings| settings.providers.remote_command)
                }
                SuggestionProviderKind::Git => {
                    request.target == CommandHistoryTarget::Local
                        || (remote_enabled
                            && settings.is_some_and(|settings| settings.providers.git))
                }
                _ => true,
            })
            .collect(),
    );
}

#[cfg(test)]
#[path = "../tests/unit/suggestion_policy.rs"]
mod suggestion_policy_tests;

impl CommandsService {
    /// Returns the historical startup status of the subsystem, keeping track of the reasons for read-only recovery or SQLite initialization failures.
    pub fn history_availability(&self) -> CommandHistoryAvailability {
        self.history.availability()
    }

    /// Returns the independent cursor that manages the shared watcher. This cursor retains the behavior of reading from static directories, even when not used in combination with other cursors.
    pub fn subscribe_configuration_changes(&self) -> Option<ConfigurationChangeSubscription> {
        self.configuration_changes
            .as_ref()
            .map(ConfigurationChangeService::subscribe)
    }

    /// Read the current target metadata of the specified session. The UI is used to generate precise contextual recommendations, without inferring active tabs.
    pub async fn session_info(&self, session_id: SessionId) -> AppResult<SessionInfo> {
        self.sessions
            .list(SessionFilter::default())
            .await?
            .into_iter()
            .find(|session| session.session_id == session_id)
            .ok_or_else(|| AppError::not_found("指定终端会话不存在"))
    }

    /// Use the fixed version of the UUID to create new segments and workflows, ensuring that the generated IDs are stable and have no path-related semantics.
    pub fn new_definition_id(&self) -> String {
        uuid::Uuid::new_v4().to_string()
    }

    /// Only those split panes that are still running and owned by visible workpaces are returned, allowing users to explicitly construct broadcast target collections.
    pub async fn list_ui_sessions(&self) -> AppResult<Vec<SessionInfo>> {
        Ok(self
            .sessions
            .list(SessionFilter::default())
            .await?
            .into_iter()
            .filter(|session| {
                session.lifecycle == SessionLifecycle::Running
                    && matches!(&session.owner, SessionOwner::Ui { .. })
            })
            .collect())
    }

    /// Explicitly injects dependencies related to various context boundaries, preventing service locator mechanisms from obscuring boundaries related to configuration, storage, and terminal writes.
    pub fn new(
        history: Arc<dyn CommandHistoryRepository>,
        snippets: Arc<dyn SnippetRepository>,
        workflows: Arc<dyn WorkflowRepository>,
        suggestions: Arc<dyn CommandSuggestionProvider>,
        sessions: Arc<dyn SessionService>,
    ) -> Self {
        Self {
            history,
            snippets,
            workflows,
            suggestions,
            sessions,
            preferences: None,
            suggestion_feedback: None,
            snippet_preferences: None,
            configuration_changes: None,
            suggestion_settings_preview: SuggestionSettingsPreview::default(),
            command_coordinator: coordinator::SessionCommandCoordinator::default(),
        }
    }

    /// Reuse the shared watcher provided by the desktop environment, to avoid creating duplicate file listeners in the command panel.
    pub fn with_configuration_changes(mut self, service: ConfigurationChangeService) -> Self {
        self.configuration_changes = Some(service);
        self
    }

    /// Reuse the same use case; it is recommended to filter by persistence strategy. Terminal preview can be overridden by the Root individually.
    pub fn with_preferences(mut self, service: PreferencesService) -> Self {
        self.preferences = Some(service);
        self
    }

    /// It provides recommendations for the terminal bound to the UI based on the current snapshot in the settings panel, without changing the general or MCP query policies.
    pub fn update_suggestion_settings(&self, settings: &TerminalInlineSuggestionSettings) {
        self.suggestion_settings_preview.update(settings);
    }

    /// Allow the same command.sqlite repository to handle both providing suggestions and cleaning up outdated data.
    pub fn with_suggestion_feedback_repository(
        mut self,
        repository: Arc<dyn CommandSuggestionFeedbackRepository>,
    ) -> Self {
        self.suggestion_feedback = Some(repository);
        self
    }

    /// When querying historical data, the old default values and upper limits are used to prevent abnormal limit scans or returning too much data from the database.
    pub async fn list_history(
        &self,
        mut request: CommandHistoryListRequest,
    ) -> AppResult<Vec<CommandHistoryEntry>> {
        if request
            .query
            .as_ref()
            .is_some_and(|query| query.chars().count() > 4_000)
        {
            return Err(AppError::invalid("历史关键词超过长度限制"));
        }
        request.limit = Some(request.limit.unwrap_or(100).clamp(1, 500));
        self.history.list(request).await
    }

    /// First, standardize and verify the context, and filter out any sensitive commands. Then, use the stored port to ensure that credentials do not end up in SQLite.
    pub async fn record_history(
        &self,
        request: CommandHistoryRecordRequest,
    ) -> AppResult<CommandHistoryRecordResult> {
        if request.record == Some(false) {
            return Ok(skipped_history("当前会话已关闭历史记录"));
        }
        let normalized = NormalizedCommandHistory::new(&request.command)
            .map_err(|_| AppError::invalid("历史命令为空或超过长度限制"))?;
        validate_history_context(
            request.cwd.as_deref(),
            request.shell.as_deref(),
            &[
                request.session_id.as_ref().map(|value| value.as_str()),
                request.pane_id.as_ref().map(|value| value.as_str()),
                request.tab_id.as_ref().map(|value| value.as_str()),
                request.profile_id.as_deref(),
                request.remote_host_id.as_ref().map(|value| value.as_str()),
            ],
        )
        .map_err(|_| AppError::invalid("历史上下文超过长度限制"))?;
        if let Some(reason) = normalized.sensitive_skip_reason() {
            return Ok(skipped_history(reason));
        }
        let entry = self
            .history
            .append(CommandHistoryDraft {
                command: normalized.command,
                source: request.source,
                target: request.target,
                session_id: request.session_id,
                pane_id: request.pane_id,
                tab_id: request.tab_id,
                profile_id: request.profile_id,
                remote_host_id: request.remote_host_id,
                cwd: request.cwd,
                shell: request.shell,
            })
            .await?;
        Ok(CommandHistoryRecordResult {
            recorded: true,
            entry: Some(entry),
            skip_reason: None,
        })
    }

    /// When deleting a single historical record, only the ID of the record needs to be provided. It is not allowed to use concatenated conditions to execute any SQL queries.
    pub async fn delete_history(&self, entry_id: String) -> AppResult<bool> {
        if entry_id.is_empty()
            || entry_id.chars().count() > 160
            || entry_id.chars().any(char::is_control)
        {
            return Err(AppError::invalid("历史记录标识无效"));
        }
        self.history.delete(entry_id).await
    }

    /// Clean up historical data within the specified context, and report the number of items deleted. The UI can then verify the cleanup results.
    pub async fn clear_history(&self, request: CommandHistoryClearRequest) -> AppResult<u64> {
        self.history.clear(request).await
    }

    /// The query results include information about merged users and the built-in segment directory. If there are any file corruption issues at the underlying level, the repository will explicitly return an error message.
    pub async fn list_snippets(
        &self,
        request: SnippetCatalogListRequest,
    ) -> AppResult<Vec<SnippetCatalogItem>> {
        if request
            .query
            .as_ref()
            .is_some_and(|query| query.chars().count() > 256)
        {
            return Err(AppError::invalid("片段关键词超过长度限制"));
        }
        let mut request = request;
        request.limit = Some(
            request
                .limit
                .unwrap_or(100)
                .clamp(1, MAX_SNIPPET_TRANSFER_ITEMS),
        );
        let items = self.snippets.list(request).await?;
        snippet_catalog::decorate_catalog_preferences(self, items).await
    }

    /// Before saving user segments, perform domain validation for templates, variables, security policies, and context settings.
    pub async fn save_snippet(
        &self,
        definition: SnippetDefinition,
    ) -> AppResult<SnippetDefinition> {
        definition
            .validate()
            .map_err(|_| AppError::invalid("命令片段定义未通过校验"))?;
        self.snippets
            .save_user_versioned(definition, None)
            .await
            .map(|saved| saved.definition)
    }

    /// Reading user segment details; built-in segments are displayed as directories, and cannot be modified as user files.
    pub async fn get_user_snippet(
        &self,
        snippet_id: String,
    ) -> AppResult<Option<SnippetDefinition>> {
        validate_catalog_id(&snippet_id)?;
        self.snippets
            .get_user_versioned(snippet_id)
            .await
            .map(|result| result.map(|saved| saved.definition))
    }

    /// First, retrieve the revision information. After that, the adapter performs an atomic review on it before deleting it. This prevents outdated UI elements from deleting recently updated segments.
    pub async fn delete_snippet(&self, snippet_id: String) -> AppResult<bool> {
        validate_catalog_id(&snippet_id)?;
        let Some(current) = self.snippets.get_user_versioned(snippet_id.clone()).await? else {
            return Ok(false);
        };
        let revision = current
            .revision
            .ok_or_else(|| AppError::conflict("命令片段缺少 revision，无法安全删除"))?;
        self.snippets
            .delete_user_versioned(snippet_id, revision)
            .await
    }

    /// Querying workflow definitions; the returned values do not include information about the status of running instances. This helps to prevent conflicts between configuration objects and aggregate lifecycle processes.
    pub async fn list_workflows(
        &self,
        request: WorkflowListRequest,
    ) -> AppResult<Vec<CommandWorkflow>> {
        if request
            .query
            .as_ref()
            .is_some_and(|query| query.chars().count() > 256)
        {
            return Err(AppError::invalid("工作流关键词超过长度限制"));
        }
        self.workflows.list(request).await
    }

    /// Fallback is used for editing or executing individual workflow configurations. Unknown IDs will not be reverted to the first entry.
    pub async fn get_workflow(&self, workflow_id: String) -> AppResult<Option<CommandWorkflow>> {
        validate_catalog_id(&workflow_id)?;
        self.workflows
            .get_versioned(workflow_id)
            .await
            .map(|result| result.map(|saved| saved.definition))
    }

    /// Before saving, map the complete definitions to the domain input contract. Reject empty processes, overly long commands, and abnormal tags.
    pub async fn save_workflow(&self, workflow: CommandWorkflow) -> AppResult<CommandWorkflow> {
        let steps: Vec<_> = workflow
            .steps
            .iter()
            .map(|step| WorkflowStepInput {
                id: Some(step.id.clone()),
                title: step.title.clone(),
                command: step.command.clone(),
                description: step.description.clone(),
                scope: step.scope,
                requires_confirmation: step.requires_confirmation,
            })
            .collect();
        validate_workflow(
            &workflow.title,
            workflow.description.as_deref(),
            &workflow.tags,
            &steps,
        )
        .map_err(|_| AppError::invalid("工作流定义未通过校验"))?;
        self.workflows
            .save_versioned(workflow, None)
            .await
            .map(|saved| saved.definition)
    }

    /// The decision regarding which steps to retain during updates is made by the repository. All inputs are still subject to domain validation.
    pub async fn update_workflow(
        &self,
        request: WorkflowUpdateRequest,
    ) -> AppResult<CommandWorkflow> {
        validate_workflow(
            &request.title,
            request.description.as_deref(),
            &request.tags,
            &request.steps,
        )
        .map_err(|_| AppError::invalid("工作流定义未通过校验"))?;
        let current = self
            .workflows
            .get_versioned(request.id.clone())
            .await?
            .ok_or_else(|| AppError::not_found("工作流不存在"))?;
        if request.steps.iter().any(|input| {
            input
                .id
                .as_deref()
                .is_some_and(|id| !current.definition.steps.iter().any(|step| step.id == id))
        }) {
            return Err(AppError::invalid("工作流步骤标识不属于当前定义"));
        }
        let workflow = apply_workflow_update(current.definition, request)?;
        self.workflows
            .save_versioned(workflow, current.revision)
            .await
            .map(|saved| saved.definition)
    }

    /// It is defined as atomic deletion at the time of reading; the running instance is still bound to the activated snapshot.
    pub async fn delete_workflow(&self, workflow_id: String) -> AppResult<bool> {
        validate_catalog_id(&workflow_id)?;
        let Some(current) = self.workflows.get_versioned(workflow_id.clone()).await? else {
            return Ok(false);
        };
        let revision = current
            .revision
            .ok_or_else(|| AppError::conflict("工作流缺少 revision，无法安全删除"))?;
        self.workflows.delete_versioned(workflow_id, revision).await
    }

    /// Returns the recommended candidates from the explicit session. The remote source only filters based on persistent settings, without attempting to retrieve UI preview data.
    pub async fn suggestions(
        &self,
        mut request: CommandSuggestionRequest,
        cancellation: CancellationToken,
    ) -> AppResult<Vec<CommandSuggestionCandidate>> {
        if request.input.chars().count() > 4_000 {
            return Err(AppError::invalid("建议输入超过长度限制"));
        }

        if let Some(preferences) = &self.preferences {
            let supported = self.suggestions.supported_providers();
            if request_has_remote_provider(&request, &supported) {
                let runtime_available = preferences.recovery_state().mode
                    == kerminal_domain::preferences::ConfigurationMode::ReadWrite;
                let settings = if runtime_available {
                    Some(
                        preferences
                            .load_settings()
                            .await?
                            .settings
                            .terminal
                            .inline_suggestion,
                    )
                } else {
                    None
                };
                restrict_remote_providers_to_persisted_settings(
                    &mut request,
                    supported,
                    settings.as_ref(),
                    runtime_available,
                );
            }
        }
        self.suggestions.suggest(request, cancellation).await
    }

    /// Perform minimal feedback storage for candidates based on their origins. Only the identifier of the snippet should be stored; any extended content should not be persisted.
    pub async fn record_suggestion_feedback(
        &self,
        mut request: CommandSuggestionFeedbackRequest,
    ) -> AppResult<CommandSuggestionFeedbackOutcome> {
        if request.provider == SuggestionProviderKind::Snippet {
            let snippet_id = request
                .source_id
                .as_deref()
                .filter(|value| valid_feedback_source_id(value))
                .unwrap_or("unknown");
            request.input = "@snippet".to_owned();
            request.replacement_text = format!("@snippet:{snippet_id}");
        } else if input_is_sensitive(&request.input)
            || input_is_sensitive(&request.replacement_text)
        {
            return Ok(CommandSuggestionFeedbackOutcome::SkippedSensitive);
        }
        if request.input.chars().count() > 4_000
            || request.replacement_text.chars().count() > 4_000
            || request.input.contains('\0')
            || request.replacement_text.contains('\0')
        {
            return Ok(CommandSuggestionFeedbackOutcome::SkippedSensitive);
        }
        let repository = self
            .suggestion_feedback
            .as_ref()
            .ok_or_else(|| AppError::capability_not_supported("命令建议反馈存储未装配"))?;
        repository.record_feedback(request).await?;
        Ok(CommandSuggestionFeedbackOutcome::Recorded)
    }

    /// Clean up existing database records according to the current settings for feedback/audit retention, so that the use case can be executed once.
    pub async fn prune_suggestion_data(&self) -> AppResult<CommandSuggestionRetentionResult> {
        let preferences = self
            .preferences
            .as_ref()
            .ok_or_else(|| AppError::capability_not_supported("建议保留期未装配设置读取端口"))?;
        let repository = self
            .suggestion_feedback
            .as_ref()
            .ok_or_else(|| AppError::capability_not_supported("建议保留期未装配历史存储端口"))?;
        let settings = preferences
            .load_settings()
            .await?
            .settings
            .terminal
            .inline_suggestion;
        repository
            .prune_expired(
                settings.feedback_retention_days,
                settings.audit_retention_days,
            )
            .await
    }

    /// Directly invoke broadcasts using a single cancel token, and reuse a unified target-based orchestration and acknowledgment mechanism.
    ///
    /// @author kongweiguang
    pub async fn broadcast(
        &self,
        command: String,
        targets: Vec<BroadcastTarget>,
        bindings: Vec<BroadcastSessionBinding>,
        confirmed: bool,
        cancellation: CancellationToken,
    ) -> AppResult<BroadcastExecutionResult> {
        self.broadcast_inner(
            command,
            targets,
            BroadcastBindings::Stable(bindings),
            confirmed,
            &[cancellation],
            BroadcastMode {
                history_source: CommandHistorySource::Broadcast,
                sensitive: false,
            },
        )
        .await
    }

    /// Borrowing can cancel the reuse of single and multiple tokens for entry points; the UI fragment first rejects empty results using the trim function, then restores the original expanded text. For regular broadcasts, the existing trim semantics are retained.
    ///
    /// @author kongweiguang
    async fn broadcast_inner(
        &self,
        command: String,
        targets: Vec<BroadcastTarget>,
        bindings: BroadcastBindings,
        confirmed: bool,
        cancellations: &[CancellationToken],
        mode: BroadcastMode,
    ) -> AppResult<BroadcastExecutionResult> {
        let binding_count = match &bindings {
            BroadcastBindings::Stable(bindings) => bindings.len(),
            BroadcastBindings::Ui(bindings) => bindings.len(),
        };
        if targets.is_empty() || targets.len() > 64 || binding_count != targets.len() {
            return Err(AppError::invalid("广播目标数量无效"));
        }
        let mut analysis = BroadcastAnalysis::analyze(&command, targets);
        if !analysis.is_sendable() {
            return Err(AppError::invalid("广播命令或目标为空"));
        }
        if analysis.requires_confirmation && !confirmed {
            return Err(AppError::conflict("广播需要用户确认"));
        }
        if matches!(&bindings, BroadcastBindings::Ui(_)) {
            analysis.command = command;
            analysis.data = format!("{}\r", analysis.command);
        }
        validate_broadcast_binding_shape(&analysis, &bindings)?;
        let sessions = self.sessions.list(SessionFilter::default()).await?;
        let resolved = resolve_broadcast_targets(&analysis, &bindings, &sessions)?;
        self.deliver_broadcast_targets(BroadcastDeliveryPlan {
            analysis,
            targets: resolved,
            sessions: &sessions,
            cancellations,
            mode,
        })
        .await
    }

    /// Write each target individually, and share the cancellation, sensitive history, and partial failure semantics of regular broadcasts and segment transmissions.
    ///
    /// @author kongweiguang
    async fn deliver_broadcast_targets(
        &self,
        plan: BroadcastDeliveryPlan<'_>,
    ) -> AppResult<BroadcastExecutionResult> {
        let mut deliveries = Vec::with_capacity(plan.targets.len());
        for target in plan.targets {
            let cancelled = plan
                .cancellations
                .iter()
                .any(CancellationToken::is_cancelled);
            if cancelled {
                deliveries.push(BroadcastDeliveryResult {
                    pane_id: target.pane_id,
                    session_id: target.session_id,
                    attempted: false,
                    sent: false,
                    cancelled: true,
                    error_code: None,
                    history_recorded: None,
                    history_skip_reason: None,
                    history_error_code: None,
                });
                continue;
            }
            let session = plan
                .sessions
                .iter()
                .find(|session| session.session_id == target.session_id)
                .ok_or_else(|| AppError::not_found("广播终端会话不存在"))?;
            let result = match &target.ui_binding {
                Some(binding) => self
                    .sessions
                    .submit_ui_snippet_command_line(UiSnippetCommandLineRequest {
                        binding: binding.clone(),
                        command: plan.analysis.command.clone(),
                    })
                    .await
                    .map(|_| ()),
                None => {
                    self.sessions
                        .write(
                            target.session_id.clone(),
                            plan.analysis.data.as_bytes().to_vec(),
                        )
                        .await
                }
            };
            let (sent, error_code) = match result {
                Ok(()) => (true, None),
                Err(error) => (false, Some(error.public_code())),
            };
            let (history_recorded, history_skip_reason, history_error_code) =
                if sent && plan.mode.sensitive {
                    (
                        Some(false),
                        Some("敏感片段不会写入命令历史".to_owned()),
                        None,
                    )
                } else if sent {
                    match self
                        .record_history(CommandHistoryRecordRequest {
                            command: plan.analysis.command.clone(),
                            source: plan.mode.history_source,
                            target: execution::history_target(&session.target),
                            record: Some(true),
                            session_id: Some(session.session_id.clone()),
                            pane_id: execution::owner_pane(&session.owner),
                            tab_id: execution::owner_tab(&session.owner),
                            profile_id: None,
                            remote_host_id: execution::target_host(&session.target),
                            cwd: execution::target_cwd(&session.target),
                            shell: execution::local_shell(&session.target),
                        })
                        .await
                    {
                        Ok(result) => (Some(result.recorded), result.skip_reason, None),
                        Err(error) => (None, None, Some(error.public_code())),
                    }
                } else {
                    (None, None, None)
                };
            deliveries.push(BroadcastDeliveryResult {
                pane_id: target.pane_id,
                session_id: target.session_id,
                attempted: true,
                sent,
                cancelled: false,
                error_code,
                history_recorded,
                history_skip_reason,
                history_error_code,
            });
        }
        Ok(BroadcastExecutionResult {
            analysis: plan.analysis,
            deliveries,
        })
    }

    /// Unify the cancellation of users and the closure of applications, and review the original signals at each target boundary to eliminate race conditions during scheduling.
    ///
    /// @author kongweiguang
    pub async fn broadcast_with_cancellation(
        &self,
        command: String,
        targets: Vec<BroadcastTarget>,
        bindings: Vec<BroadcastSessionBinding>,
        confirmed: bool,
        user_cancellation: CancellationToken,
        application_cancellation: CancellationToken,
    ) -> AppResult<BroadcastExecutionResult> {
        let cancellation = CancellationToken::new();
        if user_cancellation.is_cancelled() || application_cancellation.is_cancelled() {
            cancellation.cancel();
        }
        let cancellation_sources = [
            cancellation.clone(),
            user_cancellation.clone(),
            application_cancellation.clone(),
        ];
        let mut operation = Box::pin(self.broadcast_inner(
            command,
            targets,
            BroadcastBindings::Stable(bindings),
            confirmed,
            &cancellation_sources,
            BroadcastMode {
                history_source: CommandHistorySource::Broadcast,
                sensitive: false,
            },
        ));
        tokio::select! {
            result = &mut operation => return result,
            _ = user_cancellation.cancelled() => {},
            _ = application_cancellation.cancelled() => {},
        }
        cancellation.cancel();
        operation.await
    }

    /// The “Segment” button itself represents the user’s action to send the message. Therefore, there will be no second confirmation step for risk assessment. The sensitive content will not be stored in the history.
    ///
    /// @author kongweiguang
    pub async fn broadcast_snippet_with_cancellation(
        &self,
        snippet: SnippetRenderResult,
        targets: Vec<BroadcastTarget>,
        bindings: Vec<UiSessionBinding>,
        user_cancellation: CancellationToken,
        application_cancellation: CancellationToken,
    ) -> AppResult<BroadcastExecutionResult> {
        let cancellation = CancellationToken::new();
        if user_cancellation.is_cancelled() || application_cancellation.is_cancelled() {
            cancellation.cancel();
        }
        let cancellation_sources = [
            cancellation.clone(),
            user_cancellation.clone(),
            application_cancellation.clone(),
        ];
        let mut operation = Box::pin(self.broadcast_inner(
            snippet.command,
            targets,
            BroadcastBindings::Ui(bindings),
            true,
            &cancellation_sources,
            BroadcastMode {
                history_source: CommandHistorySource::Snippet,
                sensitive: snippet.sensitive,
            },
        ));
        tokio::select! {
            result = &mut operation => return result,
            _ = user_cancellation.cancelled() => {},
            _ = application_cancellation.cancelled() => {},
        }
        cancellation.cancel();
        operation.await
    }
}

/// The system will explicitly skip any results that involve sensitive commands or context information, thereby preventing such data from being stored in the history.
fn skipped_history(reason: &str) -> CommandHistoryRecordResult {
    CommandHistoryRecordResult {
        recorded: false,
        entry: None,
        skip_reason: Some(reason.to_owned()),
    }
}

/// Rejects empty values, path separators, and control characters. This prevents the catalog ID from escaping out of the configuration directory.
fn validate_catalog_id(value: &str) -> AppResult<()> {
    if value.trim().is_empty()
        || value.chars().count() > 160
        || value
            .chars()
            .any(|character| character.is_control() || matches!(character, '/' | '\\'))
    {
        Err(AppError::invalid("目录标识无效"))
    } else {
        Ok(())
    }
}

/// Ensure that the triplet consisting of the broadcast target, session, and pane is exactly matching the target list used in the risk analysis.
fn validate_broadcast_bindings(
    analysis: &BroadcastAnalysis,
    bindings: &[BroadcastSessionBinding],
) -> AppResult<()> {
    for target in &analysis.targets {
        let count = bindings
            .iter()
            .filter(|binding| binding.pane_id == target.pane_id && binding.target == target.target)
            .count();
        if count != 1 {
            return Err(AppError::invalid("广播分屏绑定缺失或重复"));
        }
    }
    if bindings.iter().any(|binding| {
        !analysis
            .targets
            .iter()
            .any(|target| target.pane_id == binding.pane_id)
    }) {
        return Err(AppError::invalid("广播包含未分析的分屏"));
    }
    Ok(())
}

/// Reject any missing, duplicate, non-UI, or unselected segment target bindings before reading the session snapshot.
///
/// @author kongweiguang
fn validate_broadcast_binding_shape(
    analysis: &BroadcastAnalysis,
    bindings: &BroadcastBindings,
) -> AppResult<()> {
    match bindings {
        BroadcastBindings::Stable(bindings) => validate_broadcast_bindings(analysis, bindings),
        BroadcastBindings::Ui(bindings) => {
            if bindings
                .iter()
                .any(|binding| !matches!(&binding.owner, SessionOwner::Ui { .. }))
            {
                return Err(AppError::invalid("片段广播只能绑定可见 UI 分屏"));
            }
            for target in &analysis.targets {
                let count = bindings
                    .iter()
                    .filter(|binding| {
                        matches!(
                            &binding.owner,
                            SessionOwner::Ui { pane_id, .. } if pane_id == &target.pane_id
                        )
                    })
                    .count();
                if count != 1 {
                    return Err(AppError::invalid("片段广播分屏绑定缺失或重复"));
                }
            }
            if bindings.iter().any(|binding| {
                let SessionOwner::Ui { pane_id, .. } = &binding.owner else {
                    return true;
                };
                !analysis
                    .targets
                    .iter()
                    .any(|target| target.pane_id == *pane_id)
            }) {
                return Err(AppError::invalid("片段广播包含未选择的分屏"));
            }
            Ok(())
        }
    }
}

/// Confirm that the explicit session is still running and belongs to the same pane before performing any writes. The invalidated target will not automatically switch tabs.
fn resolve_broadcast_sessions(
    analysis: &BroadcastAnalysis,
    bindings: &[BroadcastSessionBinding],
    sessions: &[SessionInfo],
) -> AppResult<Vec<(PaneId, SessionId)>> {
    analysis
        .targets
        .iter()
        .map(|target| {
            let binding = bindings
                .iter()
                .find(|binding| binding.pane_id == target.pane_id)
                .ok_or_else(|| AppError::not_found("广播分屏绑定已失效"))?;
            let session = sessions
                .iter()
                .find(|session| session.session_id == binding.session_id)
                .ok_or_else(|| AppError::not_found("广播终端会话不存在"))?;
            let owned_by_pane = matches!(
                &session.owner,
                SessionOwner::Ui { pane_id, .. } if pane_id == &binding.pane_id
            );
            if !owned_by_pane
                || session.lifecycle != SessionLifecycle::Running
                || !target_matches_session(target.target, &session.target)
            {
                return Err(AppError::conflict("广播终端目标已经变化"));
            }
            Ok((binding.pane_id.clone(), binding.session_id.clone()))
        })
        .collect()
}

/// Parsing stable broadcasts or complete UI bindings is essential. The generation of segments is ultimately verified by a single session writer.
///
/// @author kongweiguang
fn resolve_broadcast_targets(
    analysis: &BroadcastAnalysis,
    bindings: &BroadcastBindings,
    sessions: &[SessionInfo],
) -> AppResult<Vec<ResolvedBroadcastTarget>> {
    match bindings {
        BroadcastBindings::Stable(bindings) => {
            resolve_broadcast_sessions(analysis, bindings, sessions).map(|targets| {
                targets
                    .into_iter()
                    .map(|(pane_id, session_id)| ResolvedBroadcastTarget {
                        pane_id,
                        session_id,
                        ui_binding: None,
                    })
                    .collect()
            })
        }
        BroadcastBindings::Ui(bindings) => analysis
            .targets
            .iter()
            .map(|target| {
                let binding = bindings
                    .iter()
                    .find(|binding| {
                        matches!(
                            &binding.owner,
                            SessionOwner::Ui { pane_id, .. } if pane_id == &target.pane_id
                        )
                    })
                    .ok_or_else(|| AppError::not_found("片段广播分屏绑定已失效"))?;
                let session = sessions
                    .iter()
                    .find(|session| session.session_id == binding.session_id)
                    .ok_or_else(|| AppError::not_found("片段广播终端会话不存在"))?;
                if session.owner != binding.owner
                    || session.lifecycle != SessionLifecycle::Running
                    || !target_matches_session(target.target, &session.target)
                {
                    return Err(AppError::conflict("片段广播终端目标已经变化"));
                }
                Ok(ResolvedBroadcastTarget {
                    pane_id: target.pane_id.clone(),
                    session_id: binding.session_id.clone(),
                    ui_binding: Some(binding.clone()),
                })
            })
            .collect(),
    }
}

/// Compare the protocol categories without considering the loss of local and remote host IDs, as this could lead to incorrect assumptions about the same operating target.
fn target_matches_session(expected: CommandHistoryTarget, actual: &SessionTarget) -> bool {
    matches!(
        (expected, actual),
        (CommandHistoryTarget::Local, SessionTarget::Local(_))
            | (CommandHistoryTarget::Ssh, SessionTarget::Ssh(_))
            | (CommandHistoryTarget::Telnet, SessionTarget::Telnet(_))
            | (CommandHistoryTarget::Serial, SessionTarget::Serial(_))
            | (CommandHistoryTarget::Container, SessionTarget::Container(_))
    )
}

/// Map the workflow update requests back to existing definitions. Keep the metadata intact, and reuse the time field based on the step ID.
fn apply_workflow_update(
    mut current: CommandWorkflow,
    request: WorkflowUpdateRequest,
) -> AppResult<CommandWorkflow> {
    let mut steps = Vec::with_capacity(request.steps.len());
    for (index, input) in request.steps.into_iter().enumerate() {
        let existing = input
            .id
            .as_deref()
            .and_then(|id| current.steps.iter().find(|step| step.id == id));
        let id = existing.map_or_else(|| uuid::Uuid::new_v4().to_string(), |step| step.id.clone());
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .to_string();
        steps.push(kerminal_domain::commands::CommandWorkflowStep {
            id,
            title: input.title,
            command: input.command,
            description: input.description,
            scope: input.scope,
            requires_confirmation: input.requires_confirmation,
            sort_order: index as i64,
            created_at: existing.map_or_else(|| now.clone(), |step| step.created_at.clone()),
            updated_at: now,
        });
    }
    current.title = request.title;
    current.description = request.description;
    current.tags = request.tags;
    current.scope = request.scope;
    current.sort_order = request.sort_order;
    current.steps = steps;
    current.updated_at = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .to_string();
    Ok(current)
}

/// For command rules that are sensitive to the field of application involved in the feedback, null values or invalid text will be treated as failures.
fn input_is_sensitive(input: &str) -> bool {
    match NormalizedCommandHistory::new(input) {
        Ok(normalized) => normalized.sensitive_skip_reason().is_some(),
        Err(_) => true,
    }
}

/// Only those sources that are stable, short in length, and do not contain any semantic information about paths are allowed to be included in the snippet feedback.
fn valid_feedback_source_id(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value.len() <= 160
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}
