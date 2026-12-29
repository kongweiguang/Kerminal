//! 端到端加密配置同步的应用用例与仓储端口。
//!
//! 负责统一前置门禁、单飞互斥、参数校验与结果分类；具体加密、合并与
//! WebDAV/S3/Folder 传输均由 `kerminal-infrastructure` 实现。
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

/// 基础设施同步引擎端口；所有网络和磁盘持久化均由此 trait 封装。
#[async_trait]
pub trait ConfigurationSyncRepository: Send + Sync + 'static {
    /// 只读查询本机同步状态快照，不发起网络请求。
    async fn status(&self) -> AppResult<SyncStatusSnapshot>;

    /// 测试指定后端的连通性与写权限，并探测远端是否已存在加密信封。
    ///
    /// 写权限检查会按需确保远端基础目录存在，并写入后立即删除一个临时探测对象；
    /// 不会创建 `blobs/` 业务子目录，也不会修改任何已有业务文件。
    async fn probe(
        &self,
        request: SyncProbeRequest,
        cancellation: CancellationToken,
    ) -> AppResult<SyncProbeResult>;

    /// 保存连接配置与凭据、建立或解锁端到端加密信封，并执行首次全量对齐同步。
    async fn setup_and_enable(
        &self,
        request: SyncSetupRequest,
        cancellation: CancellationToken,
    ) -> AppResult<SyncRunReport>;

    /// 更新本机同步范围、自动同步开关与设备名称，不改变远端后端或口令。
    async fn update_preferences(
        &self,
        preferences: SyncPreferences,
    ) -> AppResult<SyncStatusSnapshot>;

    /// 执行一次端到端三方合并同步（短锁快照 -> 锁外传输 -> 短锁原子应用）。
    async fn synchronize(&self, cancellation: CancellationToken) -> AppResult<SyncRunReport>;

    /// 上次同步出现 `OutcomeUnknown` 时执行只读核对，不盲目重放写操作。
    async fn verify_unknown_outcome(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<SyncStatusSnapshot>;

    /// 按用户选定策略解决单条实体冲突并同步推进基线。
    async fn resolve_conflict(
        &self,
        entity_id: String,
        resolution: SyncConflictResolution,
        cancellation: CancellationToken,
    ) -> AppResult<SyncRunReport>;

    /// 校验当前同步口令后，用新口令重新包裹密钥信封与远端加密载荷。
    async fn change_passphrase(
        &self,
        current_passphrase: Zeroizing<String>,
        new_passphrase: Zeroizing<String>,
        cancellation: CancellationToken,
    ) -> AppResult<SyncRunReport>;

    /// 停用本机同步并按需清理本机保存的远端认证凭据，不影响任何本地配置或远端文件。
    async fn disable(&self, clear_credentials: bool) -> AppResult<SyncStatusSnapshot>;

    /// 关闭从旧版 Git 同步迁移而来的一次性过渡提示。
    async fn dismiss_legacy_git_notice(&self) -> AppResult<()>;

    /// 生成一条高熵、人类易读的 24 位分组恢复码（如 `KRM1-XXXX-XXXX-XXXX-XXXX-XXXX`）。
    async fn generate_recovery_code(&self) -> AppResult<Zeroizing<String>>;

    /// 打开系统原生目录选择器以选取同步文件夹；无界面或取消时返回 `Ok(None)`。
    async fn pick_sync_folder(&self) -> AppResult<Option<String>> {
        Ok(None)
    }
}

/// 桌面 UI 与后台自动同步共用的应用服务句柄，内置写操作单飞互斥门禁。
#[derive(Clone)]
pub struct ConfigurationSyncService {
    repository: Arc<dyn ConfigurationSyncRepository>,
    operation_gate: Arc<Mutex<()>>,
}

impl ConfigurationSyncService {
    /// 注入统一同步仓储，使界面手动操作与后台自动同步共享同一单飞锁与状态口径。
    pub fn new(repository: Arc<dyn ConfigurationSyncRepository>) -> Self {
        Self {
            repository,
            operation_gate: Arc::new(Mutex::new(())),
        }
    }

    /// 读取权威同步状态快照，不阻塞于后台同步锁。
    pub async fn status(&self) -> AppResult<SyncStatusSnapshot> {
        self.repository.status().await
    }

    /// 校验参数后探测远端连通性与是否已有加密同步空间。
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

    /// 校验配置、口令与本地可写门禁后启用同步并完成首次对齐。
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

    /// 更新同步偏好设置；不中断正在进行的读取，但与同步写操作串行避免基线竞争。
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

    /// 显式执行一次完整同步；在只读、未启用、存在冲突或结果未知时拦截并返回清晰原因。
    ///
    /// @author kongweiguang
    pub async fn synchronize(&self, cancellation: CancellationToken) -> AppResult<SyncRunReport> {
        let _guard = self.operation_gate.lock().await;
        self.synchronize_locked(cancellation).await
    }

    /// 供后台自动同步使用的非阻塞入口；若已有手动同步在途则立即让出而不排队堆积。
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

    /// 在结果未知状态执行只读回读核对，确认远端与本地一致后才解除写入封锁。
    ///
    /// @author kongweiguang
    pub async fn verify_unknown_outcome(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<SyncStatusSnapshot> {
        let _guard = self.operation_gate.lock().await;
        self.repository.verify_unknown_outcome(cancellation).await
    }

    /// 按用户显式选择解决单条并发冲突。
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

    /// 修改同步口令并重新包裹远端加密信封。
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

    /// 停用同步；不删除本机业务数据，也不删除远端已有备份。
    pub async fn disable(&self, clear_credentials: bool) -> AppResult<SyncStatusSnapshot> {
        let _guard = self.operation_gate.lock().await;
        self.repository.disable(clear_credentials).await
    }

    /// 关闭老 Git 同步迁移后的一次性过渡提示。
    pub async fn dismiss_legacy_git_notice(&self) -> AppResult<()> {
        self.repository.dismiss_legacy_git_notice().await
    }

    /// 生成新的高熵 24 位分组恢复码。
    pub async fn generate_recovery_code(&self) -> AppResult<Zeroizing<String>> {
        self.repository.generate_recovery_code().await
    }

    /// 调用系统目录选择器选取本地同步文件夹。
    pub async fn pick_sync_folder(&self) -> AppResult<Option<String>> {
        self.repository.pick_sync_folder().await
    }

    /// 在持有单飞互斥锁的情况下完成前置门禁检查与同步执行。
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
