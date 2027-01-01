//! Assemble command use cases only for workbench host tests, avoiding touching real configuration or the history database.
//!
//! @author kongweiguang

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    commands::{
        CommandHistoryAvailability, CommandHistoryClearRequest, CommandHistoryDraft,
        CommandHistoryRepository, CommandSuggestionProvider, CommandsService,
        SnippetImportBatchRequest, SnippetImportBatchState, SnippetRepository,
        VersionedCommandDefinition, WorkflowRepository,
    },
    sessions::SessionService,
};
use kerminal_domain::{
    commands::{
        CommandHistoryEntry, CommandHistoryListRequest, CommandSuggestionCandidate,
        CommandSuggestionRequest, CommandWorkflow, SnippetCatalogItem, SnippetCatalogListRequest,
        SnippetCatalogOrigin, SnippetDefinition, SuggestionProviderKind, WorkflowListRequest,
    },
    preferences::ConfigRevision,
};
use tokio_util::sync::CancellationToken;

struct UnusedHistoryRepository {
    calls: Arc<CatalogCalls>,
}
struct UnusedCommandCatalog {
    calls: Arc<CatalogCalls>,
}
struct UnusedSuggestions;

/// Snippet/workflow directory read counters; count only the corresponding repository's list calls, the two counters never affecting each other.
#[derive(Default)]
pub struct CatalogCalls {
    pub snippet_lists: AtomicUsize,
    pub workflow_lists: AtomicUsize,
    /// History list counter lets right-pane wiring tests distinguish "empty result success" from "query never issued".
    pub history_lists: AtomicUsize,
}

/// Expose the snippet directory read count so host tests can confirm switching terminals does not restart the global directory.
pub fn empty_commands_service_with_calls(
    sessions: Arc<dyn SessionService>,
) -> (CommandsService, Arc<CatalogCalls>) {
    let calls = Arc::new(CatalogCalls::default());
    let service = build_commands_service(
        Arc::new(UnusedHistoryRepository {
            calls: calls.clone(),
        }),
        sessions,
        calls.clone(),
    );
    (service, calls)
}

/// Inject a history repository with scripts or gating while reusing the isolated empty directory and session ports.
/// This support file is compiled by multiple `#[path]` test modules, but only the right-pane wiring tests use this entry;
/// the unused warning is allowed per-function here instead of module-level suppression that would mask other real issues.
///
/// @author kongweiguang
#[allow(dead_code)]
pub fn commands_service_with_history(
    history: Arc<dyn CommandHistoryRepository>,
    sessions: Arc<dyn SessionService>,
) -> (CommandsService, Arc<CatalogCalls>) {
    let calls = Arc::new(CatalogCalls::default());
    let service = build_commands_service(history, sessions, calls.clone());
    (service, calls)
}

/// The directory counter is held by the caller; the history repository is injected by different tests as needed.
fn build_commands_service(
    history: Arc<dyn CommandHistoryRepository>,
    sessions: Arc<dyn SessionService>,
    calls: Arc<CatalogCalls>,
) -> CommandsService {
    CommandsService::new(
        history,
        Arc::new(UnusedCommandCatalog {
            calls: calls.clone(),
        }),
        Arc::new(UnusedCommandCatalog {
            calls: calls.clone(),
        }),
        Arc::new(UnusedSuggestions),
        sessions,
    )
}

#[async_trait]
impl CommandHistoryRepository for UnusedHistoryRepository {
    /// Mark the fake repository as usable; once a history commit occurs it still enters the append assertion boundary.
    fn availability(&self) -> CommandHistoryAvailability {
        CommandHistoryAvailability::Available
    }

    /// Empty history lets the real view finish initial loading while recording query counts to rule out zero-request false success.
    async fn list(
        &self,
        _request: CommandHistoryListRequest,
    ) -> AppResult<Vec<CommandHistoryEntry>> {
        self.calls.history_lists.fetch_add(1, Ordering::AcqRel);
        Ok(Vec::new())
    }

    /// The lifecycle fixture provides no trusted prompt; unexpected history recording is surfaced as an explicit error.
    async fn append(&self, _draft: CommandHistoryDraft) -> AppResult<CommandHistoryEntry> {
        Err(AppError::unsupported(
            "history storage is not used in this test",
        ))
    }

    /// This test does not cover the delete-history tool.
    async fn delete(&self, _entry_id: String) -> AppResult<bool> {
        Err(AppError::unsupported(
            "history storage is not used in this test",
        ))
    }

    /// This test does not cover the clear-history tool.
    async fn clear(&self, _request: CommandHistoryClearRequest) -> AppResult<u64> {
        Err(AppError::unsupported(
            "history storage is not used in this test",
        ))
    }
}

#[async_trait]
impl SnippetRepository for UnusedCommandCatalog {
    /// An empty in-memory directory lets the real view finish loading, avoiding tests reading user configuration files.
    async fn list(
        &self,
        _request: SnippetCatalogListRequest,
    ) -> AppResult<Vec<SnippetCatalogItem>> {
        self.calls.snippet_lists.fetch_add(1, Ordering::AcqRel);
        Ok(Vec::new())
    }

    /// Lifecycle tests do not verify directory identity; reject rather than forge "not found", avoiding masking unexpected calls.
    async fn catalog_identity_exists(
        &self,
        _origin: SnippetCatalogOrigin,
        _snippet_id: String,
    ) -> AppResult<bool> {
        Err(AppError::unsupported(
            "snippet catalog is not used in this test",
        ))
    }

    /// This test does not run snippet batch import, keeping files and journal completely untouched.
    async fn commit_import_batch(
        &self,
        _request: SnippetImportBatchRequest,
    ) -> AppResult<SnippetImportBatchState> {
        Err(AppError::unsupported(
            "snippet import is not used in this test",
        ))
    }

    /// This test does not query snippet import status, avoiding disguising an unwired import service as a status result.
    async fn import_batch_status(&self, _batch_id: String) -> AppResult<SnippetImportBatchState> {
        Err(AppError::unsupported(
            "snippet import is not used in this test",
        ))
    }

    /// Workbench host tests do not read user snippet definitions.
    async fn get_user(&self, _snippet_id: String) -> AppResult<Option<SnippetDefinition>> {
        Err(AppError::unsupported(
            "snippet catalog is not used in this test",
        ))
    }

    /// Workbench host tests do not save snippet definitions.
    async fn save_user(&self, _definition: SnippetDefinition) -> AppResult<SnippetDefinition> {
        Err(AppError::unsupported(
            "snippet catalog is not used in this test",
        ))
    }

    /// Workbench host tests do not delete snippet definitions.
    async fn delete_user(&self, _snippet_id: String) -> AppResult<bool> {
        Err(AppError::unsupported(
            "snippet catalog is not used in this test",
        ))
    }

    /// Workbench host tests do not read snippet version snapshots.
    async fn get_user_versioned(
        &self,
        _snippet_id: String,
    ) -> AppResult<Option<VersionedCommandDefinition<SnippetDefinition>>> {
        Err(AppError::unsupported(
            "snippet catalog is not used in this test",
        ))
    }

    /// Workbench host tests do not perform versioned snippet saves.
    async fn save_user_versioned(
        &self,
        _definition: SnippetDefinition,
        _expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedCommandDefinition<SnippetDefinition>> {
        Err(AppError::unsupported(
            "snippet catalog is not used in this test",
        ))
    }

    /// Workbench host tests do not perform versioned snippet deletes.
    async fn delete_user_versioned(
        &self,
        _snippet_id: String,
        _expected_revision: ConfigRevision,
    ) -> AppResult<bool> {
        Err(AppError::unsupported(
            "snippet catalog is not used in this test",
        ))
    }
}

#[async_trait]
impl WorkflowRepository for UnusedCommandCatalog {
    /// An empty workflow directory lets tests switch to workflows before locating snippets.
    async fn list(&self, _request: WorkflowListRequest) -> AppResult<Vec<CommandWorkflow>> {
        self.calls.workflow_lists.fetch_add(1, Ordering::AcqRel);
        Ok(Vec::new())
    }

    /// Workbench host tests do not read workflow definitions.
    async fn get(&self, _workflow_id: String) -> AppResult<Option<CommandWorkflow>> {
        Err(AppError::unsupported(
            "workflow catalog is not used in this test",
        ))
    }

    /// Workbench host tests do not save workflow definitions.
    async fn save(&self, _workflow: CommandWorkflow) -> AppResult<CommandWorkflow> {
        Err(AppError::unsupported(
            "workflow catalog is not used in this test",
        ))
    }

    /// Workbench host tests do not delete workflow definitions.
    async fn delete(&self, _workflow_id: String) -> AppResult<bool> {
        Err(AppError::unsupported(
            "workflow catalog is not used in this test",
        ))
    }

    /// Workbench host tests do not read workflow version snapshots.
    async fn get_versioned(
        &self,
        _workflow_id: String,
    ) -> AppResult<Option<VersionedCommandDefinition<CommandWorkflow>>> {
        Err(AppError::unsupported(
            "workflow catalog is not used in this test",
        ))
    }

    /// Workbench host tests do not perform versioned workflow saves.
    async fn save_versioned(
        &self,
        _workflow: CommandWorkflow,
        _expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedCommandDefinition<CommandWorkflow>> {
        Err(AppError::unsupported(
            "workflow catalog is not used in this test",
        ))
    }

    /// Workbench host tests do not perform versioned workflow deletes.
    async fn delete_versioned(
        &self,
        _workflow_id: String,
        _expected_revision: ConfigRevision,
    ) -> AppResult<bool> {
        Err(AppError::unsupported(
            "workflow catalog is not used in this test",
        ))
    }
}

#[async_trait]
impl CommandSuggestionProvider for UnusedSuggestions {
    /// Declare no candidate sources, avoiding starting suggestion providers while tests run.
    fn supported_providers(&self) -> Vec<SuggestionProviderKind> {
        Vec::new()
    }

    /// Workbench host tests do not execute command suggestion queries.
    async fn suggest(
        &self,
        _request: CommandSuggestionRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<Vec<CommandSuggestionCandidate>> {
        Err(AppError::unsupported(
            "suggestions are not used in this test",
        ))
    }
}
