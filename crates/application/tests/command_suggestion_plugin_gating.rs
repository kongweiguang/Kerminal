//! It is recommended to verify the `::` segment both when it is injected into the built-in registry and when it is not injected into the registry. This ensures that it remains a valid candidate for selection.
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
        CommandHistoryRepository, CommandSuggestionProvider, HistoryCommandSuggestionProvider,
        SnippetImportBatchRequest, SnippetImportBatchState, SnippetRepository,
        VersionedCommandDefinition,
    },
    plugins::PluginRegistry,
};
use kerminal_domain::{
    commands::{
        CommandHistoryEntry, CommandHistoryListRequest, CommandHistoryTarget,
        CommandSuggestionRequest, SnippetCatalogItem, SnippetCatalogListRequest,
        SnippetCatalogOrigin, SnippetDefaultAction, SnippetDefinition, SnippetRisk, SnippetScope,
        SuggestionProviderKind, SuggestionQueryMode,
    },
    preferences::ConfigRevision,
};
use tokio_util::sync::CancellationToken;

/// Explicit failures are reported for any command ports that are not involved in the operation, thereby preventing any potential masking of additional dependencies through fake indications.
///
/// @author kongweiguang
fn unused_port<T>() -> AppResult<T> {
    Err(AppError::unsupported(
        "command suggestion plugin gating fixture received an unrelated port call",
    ))
}

/// The snippet gate test only checks the source of the snippet; historical ports should not be accessed.
struct UnusedHistory;

#[async_trait]
impl CommandHistoryRepository for UnusedHistory {
    /// The gate test does not rely on historical storage status; a fixed report of availability is sufficient.
    ///
    /// @author kongweiguang
    fn availability(&self) -> CommandHistoryAvailability {
        CommandHistoryAvailability::Available
    }

    /// The request has limited the source of Snippets. Once historical enumeration occurs, it indicates that the gate has expanded its scope.
    ///
    /// @author kongweiguang
    async fn list(
        &self,
        _request: CommandHistoryListRequest,
    ) -> AppResult<Vec<CommandHistoryEntry>> {
        unused_port()
    }

    /// It is recommended not to write the history information in the query results.
    ///
    /// @author kongweiguang
    async fn append(&self, _draft: CommandHistoryDraft) -> AppResult<CommandHistoryEntry> {
        unused_port()
    }

    /// It is recommended not to delete historical records during queries.
    ///
    /// @author kongweiguang
    async fn delete(&self, _entry_id: String) -> AppResult<bool> {
        unused_port()
    }

    /// It is recommended not to clean up historical data.
    ///
    /// @author kongweiguang
    async fn clear(&self, _request: CommandHistoryClearRequest) -> AppResult<u64> {
        unused_port()
    }
}

/// Count the number of times the directory is read. This helps to demonstrate that it is recommended to avoid accessing the storage mechanism when commands are disabled.
struct CountingSnippets {
    lists: AtomicUsize,
}

impl CountingSnippets {
    /// Starting from zero, the test only focuses on whether the query successfully reaches the warehouse.
    ///
    /// @author kongweiguang
    fn new() -> Self {
        Self {
            lists: AtomicUsize::new(0),
        }
    }

    /// Returns the number of directory enumeration events that have occurred, for use in gate assertions.
    ///
    /// @author kongweiguang
    fn list_count(&self) -> usize {
        self.lists.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl SnippetRepository for CountingSnippets {
    /// Record the process of reading the directory and returning the user segments that match `::de`.
    ///
    /// @author kongweiguang
    async fn list(
        &self,
        _request: SnippetCatalogListRequest,
    ) -> AppResult<Vec<SnippetCatalogItem>> {
        self.lists.fetch_add(1, Ordering::SeqCst);
        Ok(vec![catalog_item()])
    }

    /// It is recommended to query fragment collection without verifying the identity.
    ///
    /// @author kongweiguang
    async fn catalog_identity_exists(
        &self,
        _origin: SnippetCatalogOrigin,
        _snippet_id: String,
    ) -> AppResult<bool> {
        unused_port()
    }

    /// It is recommended to avoid importing segment batches.
    ///
    /// @author kongweiguang
    async fn commit_import_batch(
        &self,
        _request: SnippetImportBatchRequest,
    ) -> AppResult<SnippetImportBatchState> {
        unused_port()
    }

    /// It is recommended not to read the import confirmation message during the query process.
    ///
    /// @author kongweiguang
    async fn import_batch_status(&self, _batch_id: String) -> AppResult<SnippetImportBatchState> {
        unused_port()
    }

    /// It is recommended not to read the editable segments during the query process.
    ///
    /// @author kongweiguang
    async fn get_user(&self, _snippet_id: String) -> AppResult<Option<SnippetDefinition>> {
        unused_port()
    }

    /// It is recommended not to save any fragments during the query process.
    ///
    /// @author kongweiguang
    async fn save_user(&self, _definition: SnippetDefinition) -> AppResult<SnippetDefinition> {
        unused_port()
    }

    /// It is recommended not to delete the segments during the query process.
    ///
    /// @author kongweiguang
    async fn delete_user(&self, _snippet_id: String) -> AppResult<bool> {
        unused_port()
    }

    /// It is recommended not to read versioned segments during queries.
    ///
    /// @author kongweiguang
    async fn get_user_versioned(
        &self,
        _snippet_id: String,
    ) -> AppResult<Option<VersionedCommandDefinition<SnippetDefinition>>> {
        unused_port()
    }

    /// It is recommended not to write any versioned segments during the query process.
    ///
    /// @author kongweiguang
    async fn save_user_versioned(
        &self,
        _definition: SnippetDefinition,
        _expected_revision: Option<ConfigRevision>,
    ) -> AppResult<VersionedCommandDefinition<SnippetDefinition>> {
        unused_port()
    }

    /// It is recommended to query versioned segments without deleting them.
    ///
    /// @author kongweiguang
    async fn delete_user_versioned(
        &self,
        _snippet_id: String,
        _expected_revision: ConfigRevision,
    ) -> AppResult<bool> {
        unused_port()
    }
}

/// The unique directory entry only provides the title and stable ID required by the gate assertion. All other fields remain neutral.
///
/// @author kongweiguang
fn catalog_item() -> SnippetCatalogItem {
    SnippetCatalogItem {
        id: "user-deploy".to_owned(),
        origin: SnippetCatalogOrigin::User,
        title: "deploy".to_owned(),
        description: "部署".to_owned(),
        template: "deploy {{env}}".to_owned(),
        category: String::new(),
        pack: String::new(),
        tags: Vec::new(),
        scope: SnippetScope::Any,
        platforms: Vec::new(),
        shells: Vec::new(),
        capabilities: Vec::new(),
        risk: SnippetRisk::Inspect,
        sensitive: false,
        duration: String::new(),
        default_action: SnippetDefaultAction::Insert,
        variables: Vec::new(),
        context_bindings: Vec::new(),
        derived_from: None,
        catalog_version: None,
        command_spec: None,
        owner: None,
        tested_version: None,
        source_name: None,
        source_url: None,
        deprecated: false,
        favorite: false,
        use_count: 0,
        last_used_at_unix_ms: None,
        sort_order: 0,
        updated_at: String::new(),
    }
}

/// The value is fixed as `::de`. Only the source of the Snippet is requested, to avoid interference from historical queries on storage counts.
///
/// @author kongweiguang
fn request() -> CommandSuggestionRequest {
    CommandSuggestionRequest {
        input: "::de".to_owned(),
        cursor: 4,
        target: CommandHistoryTarget::Local,
        session_id: None,
        pane_id: None,
        profile_id: None,
        remote_host_id: None,
        cwd: None,
        shell: None,
        providers: Some(vec![SuggestionProviderKind::Snippet]),
        limit: Some(20),
        mode: SuggestionQueryMode::Inline,
        generation: Some(1),
        context_key: Some("context".to_owned()),
    }
}

/// When injecting a unique registration key, it is necessary to maintain the existing candidate segments and directory querying mechanisms.
///
/// @author kongweiguang
#[tokio::test]
async fn enabled_commands_keep_snippet_candidates() {
    let snippets = Arc::new(CountingSnippets::new());
    let registry = Arc::new(PluginRegistry::builtin().expect("内置声明应可冻结"));
    let provider = HistoryCommandSuggestionProvider::new(
        Arc::new(UnusedHistory),
        Arc::clone(&snippets) as Arc<dyn SnippetRepository>,
    )
    .with_plugins(registry);

    let candidates = provider
        .suggest(request(), CancellationToken::new())
        .await
        .expect("注入内置目录时片段建议应正常返回");

    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].id, "snippet:user-deploy");
    assert_eq!(candidates[0].display_text, "deploy");
    assert_eq!(snippets.list_count(), 1);
}

/// Offline/old test configurations that have not been injected into the registry will continue to behave as they did before, and will not be affected by the actions taken by the gate.
///
/// @author kongweiguang
#[tokio::test]
async fn provider_without_registry_keeps_legacy_snippet_candidates() {
    let snippets = Arc::new(CountingSnippets::new());
    let provider = HistoryCommandSuggestionProvider::new(
        Arc::new(UnusedHistory),
        Arc::clone(&snippets) as Arc<dyn SnippetRepository>,
    );

    let candidates = provider
        .suggest(request(), CancellationToken::new())
        .await
        .expect("未注入 registry 时保持原有建议行为");

    assert_eq!(candidates.len(), 1);
    assert_eq!(snippets.list_count(), 1);
}
