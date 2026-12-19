//! 0.4 用户数据格式迁移用例与安全结果契约。
//!
//! @author kongweiguang

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::{Deserialize, Serialize};

use crate::AppResult;

/// 用受控分类描述迁移预检阻断原因；相对路径仅由 adapter 使用固定 Kerminal 路径填充。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum DataMigrationBlocker {
    MarkerCorrupt,
    FutureDataFormat {
        data_format: u32,
    },
    UnsupportedDataFormat {
        data_format: u32,
    },
    FutureMigrationContract {
        migration_contract: u32,
    },
    UnsupportedMigrationContract {
        migration_contract: u32,
    },
    UnknownNonEmptyRoot,
    PendingLegacyTransaction {
        relative_path: String,
    },
    CorruptLegacyTransaction {
        relative_path: String,
    },
    CorruptMigrationJournal,
    InputConflict {
        relative_path: String,
    },
    ManagedDataInvalid {
        relative_path: String,
    },
    ConfigurationNotMigratable,
    AgentWorkspaceNotMigratable,
    WindowStateNotMigratable,
    UnsupportedWorkspaceSessionSchema {
        version: Option<u32>,
    },
    UnsupportedCommandHistorySchema {
        schema_version: u32,
    },
    CorruptCommandHistoryDatabase,
    OrphanedMigrationData,
    /// 发现无法归类或不足以安全迁移的插件材料，原文件必须保留。
    PluginLayoutUnsupportedMaterial,
    /// 状态文件、清单或目录身份不一致；不覆盖原状态。
    PluginLayoutStateInvalid {
        schema: Option<u32>,
    },
    /// 残留未证明归属的恢复或未知材料，不能盲删。
    PluginLayoutResidualMaterial,
}

/// 只回报不会单独阻断迁移的范围提示；WAL 会使主库头部版本仅作提示，完整校验留给 apply。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DataMigrationNotice {
    SqliteWalPresent,
}

/// 插件布局与数据格式分开预检，桌面屏障据此决定能否冻结插件目录。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PluginLayoutReadiness {
    /// 数据根尚无插件目录或目录为空。
    #[default]
    Fresh,
    /// 当前插件布局（schema 2 可平滑升级 / schema 3）且没有阻断恢复材料。
    Current,
    /// 未知、不安全或损坏状态，必须保留现场。
    Blocked,
}

impl PluginLayoutReadiness {
    /// 只有已确认的当前/空布局才允许放行启动；Fresh 没有待迁移材料。
    ///
    /// @author kongweiguang
    pub fn is_settled(self) -> bool {
        matches!(self, Self::Fresh | Self::Current)
    }
}

/// 插件布局检查回执（保留兼容性结构，不再搬运 schema 1 目录）。
///
/// @author kongweiguang
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginLayoutReport {
    pub outcome: PluginLayoutOutcome,
}

/// 区分当前格式幂等回执。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PluginLayoutOutcome {
    AlreadyCurrent,
}

/// 启动入口的三种分流结论；UI 与桌面屏障只消费该判定，不再各自解释底层阻断字段。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StartupDisposition {
    /// 无需维护或恢复，直接打开工作台。
    #[default]
    Ready,
    /// 可在后台安全执行迁移、自愈隔离或事务前滚，不阻塞用户进入工作台。
    MaintenanceRequired,
    /// 根目录受保护、未来格式或严重安全边界，必须进入原生恢复窗口由用户显式选择。
    RecoveryRequired,
}

/// 单个问题对启动能力和用户体验的影响等级，用于恢复窗口排序与工作台降级提示。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecoveryImpact {
    /// 非关键文件已自愈或隔离，应用正常启动并展示可关闭提示。
    Notice,
    /// 特定可选功能降级，例如外部插件仅内置模式或命令历史不可用。
    FeatureUnavailable,
    /// 单个损坏配置已保留现场，工作台进入只读配置恢复态。
    ConfigurationReadOnly,
    /// 无法安全自动打开或改写该根目录，必须由用户在恢复窗口显式选择。
    RootProtected,
}

impl RecoveryImpact {
    /// 为多个问题共存的预检提供稳定的严重度顺序，避免依赖 Vec 插入顺序决定主动作。
    fn recovery_priority(self) -> u8 {
        match self {
            Self::RootProtected => 3,
            Self::ConfigurationReadOnly => 2,
            Self::FeatureUnavailable => 1,
            Self::Notice => 0,
        }
    }
}

/// 受保护根内的稳定数据子系统分类，供问题定位、自愈摘要和降级提示复用同一份枚举。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DataMigrationSubsystem {
    Root,
    FormatMarker,
    MigrationJournal,
    LegacyTransaction,
    Plugins,
    Configuration,
    Vault,
    Workspace,
    WindowState,
    OperationalState,
    Agents,
    CommandHistory,
    Sync,
}

/// 恢复窗口允许用户显式触发的动作集合；自动分支只消费 `recommended_primary_action`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecoveryAction {
    Retry,
    ResumeTransaction,
    OpenIsolatedWorkspace,
    BackupAndInitialize,
    OpenDataDirectory,
    CopyDiagnostics,
    Exit,
}

/// 安全、可序列化的单条启动问题；相对路径只能是受控数据根内路径，禁止携带宿主机绝对路径或秘密。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataMigrationIssue {
    pub code: String,
    pub subsystem: DataMigrationSubsystem,
    pub impact: RecoveryImpact,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relative_path: Option<String>,
    pub auto_recoverable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggested_actions: Vec<RecoveryAction>,
}

/// 描述格式标记与迁移可行性预检；不承诺 SQLite 全面健康，`recovery_pending` 表示可按原 journal 前滚。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataMigrationInspection {
    pub readiness: DataMigrationReadiness,
    pub data_format: Option<u32>,
    pub migration_contract: Option<u32>,
    pub blockers: Vec<DataMigrationBlocker>,
    pub notices: Vec<DataMigrationNotice>,
    pub recovery_pending: bool,
    /// 插件布局单独分类；旧插件留在旧目录时数据格式也不能被认为已完整当前。
    #[serde(default)]
    pub plugin_layout: PluginLayoutReadiness,
    /// 结构化启动分流结论；旧 JSON 缺省为 Ready，有效判定仍会结合旧阻断字段保守升级。
    #[serde(default)]
    pub disposition: StartupDisposition,
    /// 安全分类的问题列表；仅携带受控相对路径和稳定诊断码。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<DataMigrationIssue>,
    /// 当前恢复窗口可提供的动作清单，顺序表示建议优先级。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_actions: Vec<RecoveryAction>,
}

impl DataMigrationInspection {
    /// 计算真实启动分流：只有根目录安全底线（未来格式、受保护根/标记、无法自动恢复的活跃未知事务）
    /// 才进入 RecoveryRequired；普通 issues、局部可跳过异常和旧阻断字段只表示需要自动维护。
    /// 旧 JSON 缺少 `disposition` 时结合 readiness/blocker 字段保守推导，避免误放行受保护根。
    ///
    /// @author kongweiguang
    pub fn effective_disposition(&self) -> StartupDisposition {
        if self.has_root_protected_signal() {
            return StartupDisposition::RecoveryRequired;
        }
        if self.disposition == StartupDisposition::MaintenanceRequired
            || self.readiness != DataMigrationReadiness::Current
            || self.recovery_pending
            || !self.blockers.is_empty()
            || self.plugin_layout == PluginLayoutReadiness::Blocked
        {
            return StartupDisposition::MaintenanceRequired;
        }
        StartupDisposition::Ready
    }

    /// 只有根目录安全底线才视为被阻断；局部数据问题由自动维护或跳过处理，不再阻断启动。
    ///
    /// @author kongweiguang
    pub fn is_blocked(&self) -> bool {
        self.requires_recovery()
    }

    /// 只有真正需要用户显式处理的受保护根才要求恢复窗口，自动维护与事务前滚不算恢复阻断。
    ///
    /// @author kongweiguang
    pub fn requires_recovery(&self) -> bool {
        self.effective_disposition() == StartupDisposition::RecoveryRequired
    }

    /// 判定旧阻断字段或结构化问题是否属于不可自动触碰的根目录底线。
    ///
    /// 大号不可分类 marker 由结构化的 `RootProtected` 问题表达；旧 JSON 缺少 issues 时
    /// 只有 readiness=Blocked 与 MarkerCorrupt 组合仍被视为无法排除未来格式的受保护标记。
    ///
    /// @author kongweiguang
    fn has_root_protected_signal(&self) -> bool {
        self.disposition == StartupDisposition::RecoveryRequired
            || self
                .issues
                .iter()
                .any(|issue| issue.impact == RecoveryImpact::RootProtected)
            || self.blockers.iter().any(|blocker| {
                matches!(
                    blocker,
                    DataMigrationBlocker::UnknownNonEmptyRoot
                        | DataMigrationBlocker::FutureDataFormat { .. }
                        | DataMigrationBlocker::FutureMigrationContract { .. }
                )
            })
            || (self.readiness == DataMigrationReadiness::Blocked
                && self
                    .blockers
                    .iter()
                    .any(|blocker| matches!(blocker, DataMigrationBlocker::MarkerCorrupt)))
    }

    /// 由预检字段统一推导恢复窗口主按钮：优先保留事务前滚，再选最高严重度问题建议动作，
    /// 其次采用仓储声明的可用动作顺序，最后提供安全回退动作，避免界面各自硬编码策略。
    ///
    /// @author kongweiguang
    pub fn recommended_primary_action(&self) -> RecoveryAction {
        let disposition = self.effective_disposition();
        if disposition == StartupDisposition::MaintenanceRequired && self.recovery_pending {
            return RecoveryAction::ResumeTransaction;
        }
        let mut best: Option<(u8, RecoveryAction)> = None;
        for issue in &self.issues {
            let Some(action) = issue.suggested_actions.first().copied() else {
                continue;
            };
            let priority = issue.impact.recovery_priority();
            if best.is_none_or(|(current, _)| priority > current) {
                best = Some((priority, action));
            }
        }
        if let Some((_, action)) = best {
            return action;
        }
        if let Some(action) = self.available_actions.first().copied() {
            return action;
        }
        match disposition {
            StartupDisposition::RecoveryRequired => RecoveryAction::OpenDataDirectory,
            StartupDisposition::MaintenanceRequired | StartupDisposition::Ready => {
                RecoveryAction::Retry
            }
        }
    }
}

/// 标记当前数据代、已知旧数据、干净新根或必须人工处理的安全状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DataMigrationReadiness {
    Fresh,
    Current,
    Legacy,
    Blocked,
}

/// 单条被自愈隔离文件的恢复记录；只保留受控相对路径和分类码，供工作台摘要展示。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveredItem {
    pub subsystem: DataMigrationSubsystem,
    pub original_relative_path: String,
    pub backup_relative_path: String,
    pub reason_code: String,
    pub impact: RecoveryImpact,
}

/// 进入工作台后展示的自愈摘要；隔离启动与备份重启也复用该结构。
/// 历史 JSON 中已移除的 `degradedSubsystems` 字段按默认未知字段忽略，保持旧回执可解码。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartupRecoverySummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_dir_relative_path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<RecoveredItem>,
    #[serde(default)]
    pub isolated_workspace: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_root_backup_name: Option<String>,
}

impl StartupRecoverySummary {
    /// 摘要只承载需要展示的恢复信息，避免空对象在工作台制造无意义提示。
    ///
    /// @author kongweiguang
    pub fn is_empty(&self) -> bool {
        self.recovery_dir_relative_path.is_none()
            && self.items.is_empty()
            && !self.isolated_workspace
            && self.previous_root_backup_name.is_none()
    }
}

/// 迁移回执只返回变更数量和根目录内的恢复材料相对路径，不回传文件正文或绝对路径。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataMigrationReport {
    pub outcome: DataMigrationOutcome,
    pub changed_file_count: usize,
    pub resumed: bool,
    pub backup_relative_path: Option<String>,
    /// 连续恢复旧事务再升级新契约时保留全部恢复目录；旧单路径字段继续指向最后一份。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub backup_relative_paths: Vec<String>,
    /// 本次调用同时完成的插件布局步骤；纯数据迁移或幂等读回时缺省。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_layout: Option<PluginLayoutReport>,
    /// 自愈隔离或用户确认恢复后的摘要；普通迁移与幂等读回缺省以保持旧 JSON 形状。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_summary: Option<StartupRecoverySummary>,
}

/// 预演仅暴露数量和是否需要更新密文，不包含配置正文、路径或凭据。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileImportPreview {
    pub source_profiles: usize,
    pub new_profiles: usize,
    pub new_hosts: usize,
    pub groups_changed: bool,
    pub vault_changed: bool,
}

/// 用有限结果区分空根初始化、旧数据转换、重启前滚与当前格式幂等回执。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DataMigrationOutcome {
    AlreadyCurrent,
    Initialized,
    Migrated,
    Resumed,
}

/// 用户确认“备份并全新启动”后的安全回执；仅暴露相邻备份目录名与初始化报告。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupAndInitializeReport {
    pub backup_directory_name: String,
    pub migration_report: DataMigrationReport,
}

/// 用户确认“使用新目录启动”后的结果；隔离根是新建的独立私有数据根，不改写原根。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IsolatedWorkspaceReport {
    pub isolated_root: PathBuf,
    pub migration_report: DataMigrationReport,
}

/// 桌面与 console 共用的同步迁移入口；检查和迁移在 runtime 服务装配前执行。
pub trait DataMigrationRepository: Send + Sync + 'static {
    /// 只读取根目录和格式状态，禁止创建目录、锁、日志、备份或 SQLite 辅助文件。
    fn inspect(&self) -> AppResult<DataMigrationInspection>;

    /// 在 adapter 的共享根锁内重新检查输入 revision，再按 journal 执行或恢复迁移。
    fn migrate(&self) -> AppResult<DataMigrationReport>;

    /// 导入预演不写来源或目标，旧测试端口默认明确报告未实现。
    fn preview_legacy_profiles(&self, _source_root: &Path) -> AppResult<ProfileImportPreview> {
        Err(crate::AppError::unsupported(
            "当前数据仓储不支持旧 Profile 导入",
        ))
    }

    /// 显式导入使用目标当前契约的独立事务；不允许自动选择来源。
    fn import_legacy_profiles(&self, _source_root: &Path) -> AppResult<DataMigrationReport> {
        Err(crate::AppError::unsupported(
            "当前数据仓储不支持旧 Profile 导入",
        ))
    }

    /// 仅由用户显式确认后执行备份原根并初始化全新数据根；默认端口明确返回未实现。
    fn backup_and_initialize(&self) -> AppResult<BackupAndInitializeReport> {
        Err(crate::AppError::unsupported(
            "当前数据仓储不支持备份并全新初始化",
        ))
    }

    /// 仅由用户显式确认后创建独立隔离根；默认端口明确返回未实现，避免伪成功。
    fn create_isolated_workspace(&self) -> AppResult<IsolatedWorkspaceReport> {
        Err(crate::AppError::unsupported(
            "当前数据仓储不支持创建隔离工作区",
        ))
    }
}

/// desktop/console 共用的用例 facade；磁盘事务细节留在 repository adapter。
#[derive(Clone)]
pub struct DataMigrationService {
    repository: Arc<dyn DataMigrationRepository>,
}

impl DataMigrationService {
    /// 注入同一数据根的迁移 adapter，避免 application 直接访问文件系统或 SQLite。
    pub fn new(repository: Arc<dyn DataMigrationRepository>) -> Self {
        Self { repository }
    }

    /// 预检只返回安全 DTO；启动入口据 readiness 决定继续迁移还是进入可见恢复状态。
    pub fn inspect(&self) -> AppResult<DataMigrationInspection> {
        self.repository.inspect()
    }

    /// 执行一次迁移或幂等读回；结果未知时 adapter 保留 journal 供后续安全前滚。
    pub fn migrate(&self) -> AppResult<DataMigrationReport> {
        self.repository.migrate()
    }

    /// 只读计算导入影响，供命令行或界面在执行前展示真实数量。
    pub fn preview_legacy_profiles(&self, source_root: &Path) -> AppResult<ProfileImportPreview> {
        self.repository.preview_legacy_profiles(source_root)
    }

    /// 由已选择的源根触发导入；冲突和结果未知分类由唯一仓储原样返回。
    pub fn import_legacy_profiles(&self, source_root: &Path) -> AppResult<DataMigrationReport> {
        self.repository.import_legacy_profiles(source_root)
    }

    /// 转发用户确认的“备份并全新启动”，由唯一仓储在共享锁内完成备份、校验和初始化。
    pub fn backup_and_initialize(&self) -> AppResult<BackupAndInitializeReport> {
        self.repository.backup_and_initialize()
    }

    /// 转发用户确认的“使用新目录启动”，隔离根创建与初始化细节留在基础设施 adapter。
    pub fn create_isolated_workspace(&self) -> AppResult<IsolatedWorkspaceReport> {
        self.repository.create_isolated_workspace()
    }
}

#[cfg(test)]
#[path = "../tests/unit/data_migration.rs"]
mod tests;
