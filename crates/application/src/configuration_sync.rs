//! The application use cases for end-to-end encryption configuration synchronization and storage ports.
//!
//! Responsible for unified gate management, single-flight mutual exclusion, parameter verification,
//! and result classification. The actual encryption, merging, and transmission via WebDAV/S3/Folder
//! are all handled by `kerminal-infrastructure`.
//!
//! @author kongweiguang

use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::{AppError, AppResult, PublicErrorCode};

pub mod auto_sync;
pub mod types;

pub use auto_sync::AutoSyncCoordinator;
pub use types::{
    DEFAULT_S3_PREFIX, DEFAULT_S3_REGION, DEFAULT_SYNC_INTERVAL_MINUTES,
    DEFAULT_WEBDAV_REMOTE_PATH, FolderBackendConfig, MAX_SYNC_INTERVAL_MINUTES,
    MIN_SYNC_INTERVAL_MINUTES, MIN_SYNC_PASSPHRASE_CHARS, S3BackendConfig, SyncBackendConfig,
    SyncBackendCredentials, SyncBackendKind, SyncConflictItem, SyncConflictResolution,
    SyncEntityCounts, SyncEntityKind, SyncOutcome, SyncPreferences, SyncProbeRequest,
    SyncProbeResult, SyncRunReport, SyncScheduleSettings, SyncScopeSettings, SyncSetupRequest,
    SyncStatusSnapshot, WebDavBackendConfig, validate_passphrase,
};

/// Infrastructure synchronization engine port; all network and disk-related operations are encapsulated through this trait.
#[async_trait]
pub trait ConfigurationSyncRepository: Send + Sync + 'static {
    /// Perform a read-only query of the local synchronization status snapshot, without initiating any network requests.
    async fn status(&self) -> AppResult<SyncStatusSnapshot>;

    /// Tests the connectivity and write permissions of the specified backend, and checks whether encrypted envelopes already exist on the remote side.
    ///
    /// The write permission check ensures that the remote base directory exists. After writing
    /// data, a temporary detection object is deleted immediately. No new `blobs/` business
    /// subdirectories are created, and no existing business files are modified.
    async fn probe(
        &self,
        request: SyncProbeRequest,
        cancellation: CancellationToken,
    ) -> AppResult<SyncProbeResult>;

    /// Save the connection configuration and credentials, establish or unlock end-to-end encrypted envelopes, and perform a full synchronization operation.
    async fn setup_and_enable(
        &self,
        request: SyncSetupRequest,
        cancellation: CancellationToken,
    ) -> AppResult<SyncRunReport>;

    /// Update the local synchronization range, enable/disable automatic synchronization, and change the device name. Do not modify the remote backend settings or password.
    async fn update_preferences(
        &self,
        preferences: SyncPreferences,
    ) -> AppResult<SyncStatusSnapshot>;

    /// Perform a end-to-end third-party merge synchronization (short lock snapshot -> lock-out transfer -> short lock atomic application).
    async fn synchronize(&self, cancellation: CancellationToken) -> AppResult<SyncRunReport>;

    /// Last time, during the synchronization process, `OutcomeUnknown` occurred. At that time, a read-only check was performed to prevent any accidental reexecution of write operations.
    async fn verify_unknown_outcome(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<SyncStatusSnapshot>;

    /// Resolve conflicts for individual entities based on the policies selected by users, while simultaneously updating the baseline.
    async fn resolve_conflict(
        &self,
        entity_id: String,
        resolution: SyncConflictResolution,
        cancellation: CancellationToken,
    ) -> AppResult<SyncRunReport>;

    /// After verifying the current synchronization password, use the new password to re-encrypt the key envelope and the encrypted payload with the remote server.
    async fn change_passphrase(
        &self,
        current_passphrase: Zeroizing<String>,
        new_passphrase: Zeroizing<String>,
        cancellation: CancellationToken,
    ) -> AppResult<SyncRunReport>;

    /// Disable local synchronization and clean up any locally stored credentials as needed. This will not affect any local configurations or remote files.
    async fn disable(&self, clear_credentials: bool) -> AppResult<SyncStatusSnapshot>;

    /// Disables the one-time transition warning that occurs when syncing from older versions of Git.
    async fn dismiss_legacy_git_notice(&self) -> AppResult<()>;

    /// Generate a 24-digit recovery code that is easy for humans to understand and read. This code should be high in entropy, such as `KRM1-XXXX-XXXX-XXXX-XXXX-XXXX`.
    async fn generate_recovery_code(&self) -> AppResult<Zeroizing<String>>;

    /// Open the system's native directory selector to select the synchronization folder; return to `Ok(None)` if there is no interface or cancel operation.
    async fn pick_sync_folder(&self) -> AppResult<Option<String>> {
        Ok(None)
    }
}

/// The application service handle used for both the desktop UI and the background automatic synchronization is designed to ensure exclusive access during write operations.
#[derive(Clone)]
pub struct ConfigurationSyncService {
    repository: Arc<dyn ConfigurationSyncRepository>,
    operation_gate: Arc<Mutex<()>>,
}

impl ConfigurationSyncService {
    /// Data is synchronized into the unified storage system, ensuring that both manual interface operations and backend automatic processes use the same lock mechanism and status indicators.
    pub fn new(repository: Arc<dyn ConfigurationSyncRepository>) -> Self {
        Self {
            repository,
            operation_gate: Arc::new(Mutex::new(())),
        }
    }

    /// Read the snapshot of the authoritative synchronization status without blocking the background synchronization lock.
    pub async fn status(&self) -> AppResult<SyncStatusSnapshot> {
        self.repository.status().await
    }

    /// After verifying the parameters, check whether remote connectivity is established and whether there is already an encrypted synchronization space available.
    ///
    /// @author kongweiguang
    pub async fn probe(
        &self,
        request: SyncProbeRequest,
        cancellation: CancellationToken,
    ) -> AppResult<SyncProbeResult> {
        let backend = request.backend.validated()?;
        self.repository
            .probe(
                SyncProbeRequest {
                    backend,
                    credentials: request.credentials,
                },
                cancellation,
            )
            .await
    }

    /// After verifying the configuration, password settings, and enabling the writable local gate, synchronization can be completed, and the initial alignment is achieved.
    ///
    /// @author kongweiguang
    pub async fn setup_and_enable(
        &self,
        request: SyncSetupRequest,
        cancellation: CancellationToken,
    ) -> AppResult<SyncRunReport> {
        let backend = request.backend.validated()?;
        let preferences = request.preferences.validated()?;
        if let Some(passphrase) = request.passphrase.as_ref() {
            validate_passphrase(passphrase.as_str())?;
        }
        let _guard = self.operation_gate.lock().await;
        let status = self.repository.status().await?;
        if !status.writable {
            return Ok(SyncRunReport::blocked(
                "当前配置处于只读恢复状态，请先修复配置后再启用同步。",
            ));
        }
        if !status.configured && request.passphrase.is_none() {
            return Err(AppError::invalid("首次启用同步必须设置同步口令或恢复码"));
        }
        match self
            .repository
            .setup_and_enable(
                SyncSetupRequest {
                    backend,
                    credentials: request.credentials,
                    passphrase: request.passphrase,
                    preferences,
                },
                cancellation,
            )
            .await
        {
            Ok(report) => Ok(report),
            Err(error) if error.public_code() == PublicErrorCode::Cancelled => {
                Ok(SyncRunReport::cancelled("已取消同步配置与首次同步。"))
            }
            Err(error) => Err(error),
        }
    }

    /// Update synchronization preferences. This does not interrupt ongoing reads, but ensures that synchronization write operations are executed in a serial manner to avoid conflicts with existing data.
    ///
    /// @author kongweiguang
    pub async fn update_preferences(
        &self,
        preferences: SyncPreferences,
    ) -> AppResult<SyncStatusSnapshot> {
        let preferences = preferences.validated()?;
        let _guard = self.operation_gate.lock().await;
        self.repository.update_preferences(preferences).await
    }

    /// Explicitly performs a full synchronization operation. Intercepts and returns detailed error messages when the operation is read-only, not enabled, involves conflicts, or the result is unknown.
    ///
    /// @author kongweiguang
    pub async fn synchronize(&self, cancellation: CancellationToken) -> AppResult<SyncRunReport> {
        let _guard = self.operation_gate.lock().await;
        self.synchronize_locked(cancellation).await
    }

    /// It serves as a non-blocking entry point for automatic synchronization at the backend. If there is already a manual synchronization process in progress, this entry point will be immediately released without causing any delays or delays in the synchronization process.
    ///
    /// @author kongweiguang
    pub async fn try_background_synchronize(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<Option<SyncRunReport>> {
        let Ok(_guard) = self.operation_gate.try_lock() else {
            return Ok(None);
        };
        let report = self.synchronize_locked(cancellation).await?;
        Ok(Some(report))
    }

    /// Perform read-back in the unknown result state. Only after confirming that the remote and local states are consistent can the write lock be lifted.
    ///
    /// @author kongweiguang
    pub async fn verify_unknown_outcome(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<SyncStatusSnapshot> {
        let _guard = self.operation_gate.lock().await;
        self.repository.verify_unknown_outcome(cancellation).await
    }

    /// You can explicitly choose to resolve individual concurrency conflicts based on user selection.
    ///
    /// @author kongweiguang
    pub async fn resolve_conflict(
        &self,
        entity_id: String,
        resolution: SyncConflictResolution,
        cancellation: CancellationToken,
    ) -> AppResult<SyncRunReport> {
        if entity_id.trim().is_empty() {
            return Err(AppError::invalid("冲突条目标识不能为空"));
        }
        let _guard = self.operation_gate.lock().await;
        let status = self.repository.status().await?;
        if !status.writable {
            return Ok(SyncRunReport::blocked(
                "当前配置处于只读恢复状态，无法应用冲突裁决。",
            ));
        }
        if status.outcome_unknown {
            return Ok(SyncRunReport::blocked(
                "上次同步结果尚未核实，请先核对状态再处理冲突。",
            ));
        }
        self.repository
            .resolve_conflict(entity_id, resolution, cancellation)
            .await
    }

    /// Modify the synchronization password and re-wrap the encrypted envelope for transmission.
    ///
    /// @author kongweiguang
    pub async fn change_passphrase(
        &self,
        current_passphrase: Zeroizing<String>,
        new_passphrase: Zeroizing<String>,
        cancellation: CancellationToken,
    ) -> AppResult<SyncRunReport> {
        validate_passphrase(current_passphrase.as_str())?;
        validate_passphrase(new_passphrase.as_str())?;
        if current_passphrase.as_str() == new_passphrase.as_str() {
            return Err(AppError::invalid("新同步口令不能与当前口令相同"));
        }
        let _guard = self.operation_gate.lock().await;
        let status = self.repository.status().await?;
        if !status.enabled {
            return Ok(SyncRunReport::blocked("同步尚未启用，无法修改口令。"));
        }
        if !status.writable {
            return Ok(SyncRunReport::blocked(
                "当前配置处于只读恢复状态，无法修改同步口令。",
            ));
        }
        if status.outcome_unknown {
            return Ok(SyncRunReport::blocked(
                "上次同步结果尚未核实，请先核对状态再修改口令。",
            ));
        }
        self.repository
            .change_passphrase(current_passphrase, new_passphrase, cancellation)
            .await
    }

    /// Synchronization will be disabled. Neither the local business data nor the existing backups on the remote server will be deleted.
    pub async fn disable(&self, clear_credentials: bool) -> AppResult<SyncStatusSnapshot> {
        let _guard = self.operation_gate.lock().await;
        self.repository.disable(clear_credentials).await
    }

    /// Closed the one-time transition prompt that appeared after the old Git synchronization migration was completed.
    pub async fn dismiss_legacy_git_notice(&self) -> AppResult<()> {
        self.repository.dismiss_legacy_git_notice().await
    }

    /// A new 24-bit group recovery code with high entropy is generated.
    pub async fn generate_recovery_code(&self) -> AppResult<Zeroizing<String>> {
        self.repository.generate_recovery_code().await
    }

    /// Call the system directory selector to select the local synchronization folder.
    pub async fn pick_sync_folder(&self) -> AppResult<Option<String>> {
        self.repository.pick_sync_folder().await
    }

    /// Complete the pre-gate checks and synchronous execution while holding the single-threaded mutual exclusion lock.
    async fn synchronize_locked(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<SyncRunReport> {
        let status = self.repository.status().await?;
        if !status.enabled {
            return Ok(SyncRunReport::blocked("尚未启用数据同步。"));
        }
        if !status.writable {
            return Ok(SyncRunReport::blocked(
                "配置处于只读恢复状态，同步已暂停以防止损坏数据上传。",
            ));
        }
        if status.outcome_unknown {
            return Ok(SyncRunReport::blocked(
                "上次同步结果未知，请先执行状态核对再重试。",
            ));
        }
        if !status.conflicts.is_empty() {
            return Ok(SyncRunReport {
                outcome: SyncOutcome::Conflict,
                summary: format!(
                    "存在 {} 项待处理的并发冲突，请先在下方选择保留方案。",
                    status.conflicts.len()
                ),
                uploaded_count: 0,
                downloaded_count: 0,
                deleted_count: 0,
                conflict_count: status.conflicts.len(),
                revision: status.last_revision,
                conflicts: status.conflicts,
            });
        }
        match self.repository.synchronize(cancellation).await {
            Ok(report) => Ok(report),
            Err(error) if error.public_code() == PublicErrorCode::Cancelled => {
                Ok(SyncRunReport::cancelled("已取消本次同步。"))
            }
            Err(error) => Err(error),
        }
    }
}
