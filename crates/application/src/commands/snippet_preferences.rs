//! Application port for managing clip collections and tracking usage statistics.
//!
//! @author kongweiguang

use async_trait::async_trait;
use kerminal_domain::commands::{
    SnippetPreference, SnippetPreferenceKey, SnippetUsageClearResult, SnippetUsageReceipt,
    SnippetUsageRecordRequest,
};

use super::{AppError, AppResult, CommandsService, validate_catalog_id};

/// The preference for storage status is independent of directory reading operations. When this feature is unavailable, the UI can still be used to browse segments, but any attempts to write data will fail explicitly.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SnippetPreferenceAvailability {
    Available,
    Unavailable {
        reason: SnippetPreferenceUnavailableReason,
    },
}

/// Expose only stable fault categories, without revealing configuration paths, SQL statements, or local data.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SnippetPreferenceUnavailableReason {
    NotConfigured,
    UnsupportedSchemaVersion(u32),
    CorruptDatabase,
    StorageUnavailable,
    BackupFailed,
    StorageLockUnavailable,
}

/// The SQLite v3 adapter is responsible for handling operations on this port. Each operation is performed on a limited dataset and results are returned through the async port.
#[async_trait]
pub trait SnippetPreferenceRepository: Send + Sync + 'static {
    /// Return to a stable and available state as initially established, thereby avoiding misidentifying storage failures as simply an empty collection list.
    fn availability(&self) -> SnippetPreferenceAvailability;

    /// Batch querying is performed using the stable key of the current page in the directory. Database rows that are missing will be interpreted by the caller as default preferences.
    async fn list(&self, keys: Vec<SnippetPreferenceKey>) -> AppResult<Vec<SnippetPreference>>;

    /// The collection status is determined based on the origin and ID used for upserting. It cannot overwrite existing usage counts or recent actions.
    async fn set_favorite(
        &self,
        key: SnippetPreferenceKey,
        favorite: bool,
    ) -> AppResult<SnippetPreference>;

    /// Idempotent writes are performed based on the caller's stability. Repeated requests do not increase the second count.
    async fn record_usage(
        &self,
        request: SnippetUsageRecordRequest,
    ) -> AppResult<SnippetUsageReceipt>;

    /// The atomic cleanup process uses the receipt information and resets the statistics, but retains all items in the “favorite” state.
    async fn clear_usage(&self) -> AppResult<SnippetUsageClearResult>;
}

impl CommandsService {
    /// Return the storage status of the reclaimed/used statistics, so that the entry can display that the directory is available, while indicating the reasons for the downgrade of the unavailable preference.
    pub fn snippet_preference_availability(&self) -> SnippetPreferenceAvailability {
        self.snippet_preferences.as_ref().map_or(
            SnippetPreferenceAvailability::Unavailable {
                reason: SnippetPreferenceUnavailableReason::NotConfigured,
            },
            |repository| repository.availability(),
        )
    }

    /// The preferences are stored in the same SQLite instance as the command history. There is no need to create a second connection or use local caching.
    pub fn with_snippet_preference_repository(
        mut self,
        repository: std::sync::Arc<dyn SnippetPreferenceRepository>,
    ) -> Self {
        self.snippet_preferences = Some(repository);
        self
    }

    /// Only records the state when users explicitly choose to bookmark items. Any storage errors will be reported as visible errors, rather than being falsely reported as successful results.
    pub async fn set_snippet_favorite(
        &self,
        key: SnippetPreferenceKey,
        favorite: bool,
    ) -> AppResult<SnippetPreference> {
        validate_catalog_id(&key.snippet_id)?;
        let repository = self.require_snippet_preferences()?;
        if !self
            .snippets
            .catalog_identity_exists(key.origin, key.snippet_id.clone())
            .await?
        {
            return Err(AppError::not_found("命令片段目录身份不存在"));
        }
        repository.set_favorite(key, favorite).await
    }

    /// Records the completed Insert/Run/CopyRendered actions. The caller should call these functions only after receiving an ACK or success message, and reuse the receipt objects thereafter.
    pub async fn record_snippet_usage(
        &self,
        request: SnippetUsageRecordRequest,
    ) -> AppResult<SnippetUsageReceipt> {
        validate_catalog_id(&request.key.snippet_id)?;
        if request.receipt_id.is_empty()
            || request.receipt_id.chars().count() > 160
            || request.receipt_id.chars().any(char::is_control)
        {
            return Err(AppError::invalid("片段使用回执标识无效"));
        }
        let repository = self.require_snippet_preferences()?;
        if !self
            .snippets
            .catalog_identity_exists(request.key.origin, request.key.snippet_id.clone())
            .await?
        {
            return Err(AppError::not_found("命令片段目录身份不存在"));
        }
        repository.record_usage(request).await
    }

    /// When clearing usage statistics, it’s necessary to retain the information about favorited items. This helps to ensure that the actual number of items deleted or reset is accurate.
    pub async fn clear_snippet_usage(&self) -> AppResult<SnippetUsageClearResult> {
        self.require_snippet_preferences()?.clear_usage().await
    }

    /// Collect or count warehouses for which write requirements have been configured and are available. No actions will be taken for those warehouses where adapters are missing.
    fn require_snippet_preferences(&self) -> AppResult<&dyn SnippetPreferenceRepository> {
        let repository = self
            .snippet_preferences
            .as_deref()
            .ok_or_else(|| AppError::infrastructure("片段收藏与使用统计存储未配置"))?;
        if repository.availability() != SnippetPreferenceAvailability::Available {
            return Err(AppError::infrastructure("片段收藏与使用统计当前不可用"));
        }
        Ok(repository)
    }
}
