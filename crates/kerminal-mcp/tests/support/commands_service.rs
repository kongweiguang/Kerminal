//! Wire command use cases only for the HTTP lifecycle test, avoiding touching real config or the
//! history database.
//!
//! @author kongweiguang

use std::sync::Arc;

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

struct UnusedHistoryRepository;
struct UnusedCommandCatalog;
struct UnusedSuggestions;

/// Build a CommandsService that does not access disk; the fake session provides no trusted
/// prompt, so the history repository is never called.
pub fn empty_commands_service(sessions: Arc<dyn SessionService>) -> CommandsService {
    CommandsService::new(
        Arc::new(UnusedHistoryRepository),
        Arc::new(UnusedCommandCatalog),
        Arc::new(UnusedCommandCatalog),
        Arc::new(UnusedSuggestions),
        sessions,
    )
}

#[async_trait]
impl CommandHistoryRepository for UnusedHistoryRepository {
    /// Mark the fake repository as available; any history submission would still hit the append
    /// assertion boundary.
    fn availability(&self) -> CommandHistoryAvailability {
        CommandHistoryAvailability::Available
    }

    /// This HTTP lifecycle does not verify history queries and rejects to avoid unexpectedly
    /// widening test scope.
    async fn list(
        &self,
        _request: CommandHistoryListRequest,
    ) -> AppResult<Vec<CommandHistoryEntry>> {
        Err(AppError::unsupported(
            "history storage is not used in this test",
        ))
    }

    /// The lifecycle fixture provides no trusted prompt; if history is accidentally recorded it
    /// explicitly exposes the error.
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
    /// The HTTP lifecycle does not read the snippet catalog, preventing tests from touching
    /// configuration files.
    async fn list(
        &self,
        _request: SnippetCatalogListRequest,
    ) -> AppResult<Vec<SnippetCatalogItem>> {
        Err(AppError::unsupported(
            "snippet catalog is not used in this test",
        ))
    }

    /// The lifecycle test does not verify catalog identity; it rejects rather than fabricating
    /// "not found", avoiding masking accidental calls.
    async fn catalog_identity_exists(
        &self,
        _origin: SnippetCatalogOrigin,
        _snippet_id: String,
    ) -> AppResult<bool> {
        Err(AppError::unsupported(
            "snippet catalog is not used in this test",
        ))
    }

    /// This test does not perform snippet batch import, leaving files and journals completely
    /// untouched.
    async fn commit_import_batch(
        &self,
        _request: SnippetImportBatchRequest,
    ) -> AppResult<SnippetImportBatchState> {
        Err(AppError::unsupported(
            "snippet import is not used in this test",
        ))
    }

    /// This test does not query snippet import status, avoiding faking a status result from an
    /// unwired import service.
    async fn import_batch_status(&self, _batch_id: String) -> AppResult<SnippetImportBatchState> {
        Err(AppError::unsupported(
            "snippet import is not used in this test",
        ))
    }

    /// The HTTP lifecycle does not read user snippet definitions.
    async fn get_user(&self, _snippet_id: String) -> AppResult<Option<SnippetDefinition>> {
        Err(AppError::unsupported(
            "snippet catalog is not used in this test",
        ))
    }

    /// The HTTP lifecycle does not save snippet definitions.
    async fn save_user(&self, _definition: SnippetDefinition) -> AppResult<SnippetDefinition> {
        Err(AppError::unsupported(
            "snippet catalog is not used in this test",
        ))
    }

    /// The HTTP lifecycle does not delete snippet definitions.
    async fn delete_user(&self, _snippet_id: String) -> AppResult<bool> {
        Err(AppError::unsupported(
            "snippet catalog is not used in this test",
        ))
    }

    /// The HTTP lifecycle does not read snippet version snapshots.
    async fn get_user_versioned(
        &self,
        _snippet_id: String,
    ) -> AppResult<Option<VersionedCommandDefinition<SnippetDefinition>>> {
        Err(AppError::unsupported(
            "snippet catalog is not used in this test",
        ))
    }

    /// The HTTP lifecycle does not perform versioned snippet saves.
    async fn save_user_versioned(
        &self,
        _definition: SnippetDefinition,
        _expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedCommandDefinition<SnippetDefinition>> {
        Err(AppError::unsupported(
            "snippet catalog is not used in this test",
        ))
    }

    /// The HTTP lifecycle does not perform versioned snippet deletes.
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
    /// The HTTP lifecycle does not read the workflow catalog.
    async fn list(&self, _request: WorkflowListRequest) -> AppResult<Vec<CommandWorkflow>> {
        Err(AppError::unsupported(
            "workflow catalog is not used in this test",
        ))
    }

    /// The HTTP lifecycle does not read workflow definitions.
    async fn get(&self, _workflow_id: String) -> AppResult<Option<CommandWorkflow>> {
        Err(AppError::unsupported(
            "workflow catalog is not used in this test",
        ))
    }

    /// The HTTP lifecycle does not save workflow definitions.
    async fn save(&self, _workflow: CommandWorkflow) -> AppResult<CommandWorkflow> {
        Err(AppError::unsupported(
            "workflow catalog is not used in this test",
        ))
    }

    /// The HTTP lifecycle does not delete workflow definitions.
    async fn delete(&self, _workflow_id: String) -> AppResult<bool> {
        Err(AppError::unsupported(
            "workflow catalog is not used in this test",
        ))
    }

    /// The HTTP lifecycle does not read workflow version snapshots.
    async fn get_versioned(
        &self,
        _workflow_id: String,
    ) -> AppResult<Option<VersionedCommandDefinition<CommandWorkflow>>> {
        Err(AppError::unsupported(
            "workflow catalog is not used in this test",
        ))
    }

    /// The HTTP lifecycle does not perform versioned workflow saves.
    async fn save_versioned(
        &self,
        _workflow: CommandWorkflow,
        _expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedCommandDefinition<CommandWorkflow>> {
        Err(AppError::unsupported(
            "workflow catalog is not used in this test",
        ))
    }

    /// The HTTP lifecycle does not perform versioned workflow deletes.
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
    /// Declare no candidate sources, avoiding starting suggestion providers in test runs.
    fn supported_providers(&self) -> Vec<SuggestionProviderKind> {
        Vec::new()
    }

    /// The HTTP lifecycle does not execute command suggestion queries.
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
