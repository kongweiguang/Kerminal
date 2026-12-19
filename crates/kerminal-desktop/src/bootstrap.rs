//! 桌面与无窗口维护入口共享的迁移门禁，不装配任何运行态业务资源。
//!
//! @author kongweiguang

use std::{
    error::Error,
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
};

use kerminal_application::{
    AppError, AppResult,
    connections::host_types::HostConfigurationCatalog,
    data_migration::{
        DataMigrationBlocker, DataMigrationInspection, DataMigrationOutcome,
        DataMigrationReadiness, DataMigrationReport, DataMigrationService, StartupDisposition,
    },
};
use kerminal_infrastructure::data_migration::FileDataMigrationRepository;

use crate::config_root::ConfigRoot;

/// 两入口注入已冻结的 codec 目录；旧窗口读取权限与旧实例检查仍分别判断。
///
/// @author kongweiguang
pub(crate) fn migration_service(
    root: &Path,
    legacy_window_state: Option<&Path>,
    host_types: Arc<HostConfigurationCatalog>,
) -> DataMigrationService {
    let repository = FileDataMigrationRepository::new(root).with_host_types(host_types);
    let repository = match legacy_window_state {
        Some(path) => repository.with_legacy_window_state(path),
        None => repository,
    };
    let repository = if ConfigRoot::points_to_formal_default(root) {
        repository.with_legacy_instance_check()
    } else {
        repository
    };
    DataMigrationService::new(Arc::new(repository))
}

/// 迁移服务及其最终 host codec；外部插件目录只有根与 marker 通过门禁后才允许读取。
pub(crate) struct PreparedMigrationService {
    pub service: DataMigrationService,
    // 主程序读取该字段；MCP/migrate 通过 #[path = "../bootstrap.rs"] 共享本文件但只使用 service。
    #[allow(dead_code)]
    pub host_types: Arc<HostConfigurationCatalog>,
    #[allow(dead_code)]
    pub inspection: Option<DataMigrationInspection>,
    #[allow(dead_code)]
    pub inspection_error: Option<AppError>,
}

/// 先用内置 codec 做只读根/标记预检，再决定是否允许枚举外部插件目录。
/// 仓储的 inspect 自身也按根、marker、插件的顺序执行；失败时保守保留内置目录，
/// 让后续正式迁移屏障返回原始、丰富的错误而不是插件枚举错误掩盖根原因。
///
/// @author kongweiguang
pub(crate) fn prepare_migration_service(
    root: &Path,
    legacy_window_state: Option<&Path>,
) -> AppResult<PreparedMigrationService> {
    let (_, builtin_host_types) = crate::plugin_catalogs::builtin_catalogs()?;
    let probe = migration_service(root, legacy_window_state, builtin_host_types.clone());
    let (inspection, inspection_error) = match probe.inspect() {
        Ok(inspection) => (Some(inspection), None),
        Err(error) => (None, Some(error)),
    };
    let builtin_only = inspection.as_ref().is_none_or(|inspection| {
        inspection.readiness == DataMigrationReadiness::Fresh
            || inspection.readiness == DataMigrationReadiness::Blocked
            || inspection.requires_recovery()
            || inspection.blockers.iter().any(|blocker| {
                matches!(
                    blocker,
                    DataMigrationBlocker::FutureDataFormat { .. }
                        | DataMigrationBlocker::FutureMigrationContract { .. }
                        | DataMigrationBlocker::MarkerCorrupt
                        | DataMigrationBlocker::UnknownNonEmptyRoot
                )
            })
    });
    let host_types = if builtin_only {
        builtin_host_types
    } else {
        crate::plugin_catalogs::migration_catalogs(root)?.1
    };
    let service = migration_service(root, legacy_window_state, host_types.clone());
    Ok(PreparedMigrationService {
        service,
        host_types,
        inspection,
        inspection_error,
    })
}

/// 启动迁移失败同时保留原错误和最近一次只读预检，恢复窗口因此不必猜测根目录状态。
/// 预检本身失败时保留 `None`，原始迁移错误仍是唯一失败原因，不能被二次读取错误覆盖。
///
/// @author kongweiguang
#[allow(dead_code)]
// 主程序与维护 bin 各自编译这份共享模块，部分字段只由桌面恢复窗口消费。
#[derive(Clone, Debug)]
pub(crate) struct StartupMigrationError {
    pub inspection: Option<DataMigrationInspection>,
    pub error: AppError,
}

#[allow(dead_code)]
impl StartupMigrationError {
    /// 保留稳定错误码与安全文案，让 CLI 和桌面入口共用同一份失败契约。
    ///
    /// @author kongweiguang
    pub fn public_code(&self) -> kerminal_application::PublicErrorCode {
        self.error.public_code()
    }

    /// 返回可直接展示的脱敏错误，不展开可能包含路径或凭据的底层 source。
    ///
    /// @author kongweiguang
    pub fn public_message(&self) -> &'static str {
        self.error.public_message()
    }
}

impl fmt::Display for StartupMigrationError {
    /// 只显示安全业务文案；结构化预检由调用方显式序列化到诊断字段。
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.public_message())
    }
}

impl Error for StartupMigrationError {}

/// 执行唯一的自动迁移屏障；任何失败都附带尽力取得的丰富预检，绝不把瞬时锁或 IO 错误豁免成成功。
///
/// @author kongweiguang
pub(crate) fn run_startup_migration(
    service: &DataMigrationService,
) -> Result<DataMigrationReport, Box<StartupMigrationError>> {
    service.migrate().map_err(|error| {
        Box::new(StartupMigrationError {
            inspection: service.inspect().ok(),
            error,
        })
    })
}

/// 旧验收入口保留参数形状以避免无关特性改动，但第二个参数不再具有任何豁免语义。
/// 新桌面与维护代码应使用 `run_startup_migration` 以保留完整失败预检。
///
/// @author kongweiguang
#[allow(dead_code)]
pub(crate) fn run_after_migration<T>(
    service: &DataMigrationService,
    _legacy_compatibility_argument: bool,
    start: impl FnOnce(DataMigrationReport) -> T,
) -> AppResult<T> {
    run_startup_migration(service)
        .map(start)
        .map_err(|failure| failure.error)
}

/// 无窗口 MCP 允许已确认当前根的局部非阻断异常，并可由调用方退回内置插件；
/// 旧格式、未来/未知根和无法确认的活动事务仍拒绝写入。Current 根有结构化局部维护证据时，
/// 先由仓储在锁内归档或前滚再重检；Fresh 在写入前再次读取状态，避免把并发旧数据当成全新初始化。
///
/// @author kongweiguang
#[allow(dead_code)] // 桌面主程序不使用无头门禁，维护 bin 仍共享同一份源码。
pub(crate) fn ensure_headless_ready(service: &DataMigrationService) -> AppResult<()> {
    let inspection = service.inspect()?;
    ensure_headless_inspection(service, inspection)
}

/// 对单次预检结果执行无头门禁，重新检查分支只接受仍可证明安全的状态。
///
/// @author kongweiguang
#[allow(dead_code)]
fn ensure_headless_inspection(
    service: &DataMigrationService,
    inspection: DataMigrationInspection,
) -> AppResult<()> {
    if !headless_inspection_is_readable(&inspection) {
        return Err(headless_recovery_conflict());
    }
    match inspection.readiness {
        DataMigrationReadiness::Current => {
            if inspection.recovery_pending {
                // 有局部维护证据的 pending 交给仓储在锁内确认和收敛；裸 pending 仍在入口门禁拒绝。
                // 迁移失败保留原始 cause，公开错误统一指向显式维护入口，不伪装成已恢复。
                service
                    .migrate()
                    .map_err(|error| headless_recovery_conflict().with_source(error))?;
                let recheck = service.inspect()?;
                if recheck.readiness != DataMigrationReadiness::Current
                    || recheck.recovery_pending
                    || !headless_inspection_is_readable(&recheck)
                {
                    return Err(headless_recovery_conflict());
                }
            }
            Ok(())
        }
        DataMigrationReadiness::Fresh => {
            // 第二次预检若已变为无 pending 的 Current，说明另一个入口完成了无害初始化，直接复用即可。
            let recheck = service.inspect()?;
            if recheck.readiness == DataMigrationReadiness::Current
                && !recheck.recovery_pending
                && headless_inspection_is_readable(&recheck)
            {
                return Ok(());
            }
            if recheck.readiness != DataMigrationReadiness::Fresh
                || !headless_inspection_is_readable(&recheck)
            {
                return Err(headless_recovery_conflict());
            }
            // 仅在两次均证明 Fresh 后才允许初始化；仓储会在锁内再次重扫，失败原样返回。
            let report = service.migrate()?;
            match report.outcome {
                DataMigrationOutcome::Initialized | DataMigrationOutcome::AlreadyCurrent => Ok(()),
                DataMigrationOutcome::Migrated | DataMigrationOutcome::Resumed => {
                    Err(AppError::conflict(
                        "数据目录在初始化前发生变化，请先运行 kerminal-migrate --dry-run 核对后再处理",
                    ))
                }
            }
        }
        DataMigrationReadiness::Legacy => Err(AppError::conflict(
            "检测到旧版数据格式，请先启动 Kerminal 桌面或运行 kerminal-migrate --apply 完成迁移",
        )),
        DataMigrationReadiness::Blocked => Err(headless_recovery_conflict()),
    }
}

/// 无头写入只信任根安全底线，不把插件或单文件 issue 重新升级为整根阻断。
/// 当前根的局部 issue/blocker 由仓储的只读、默认配置和内置插件策略吸收；
/// 没有任何结构化维护证据的裸 pending 无法区分插件残留与活动事务，必须保守拒绝。
///
/// @author kongweiguang
fn headless_inspection_is_readable(inspection: &DataMigrationInspection) -> bool {
    if inspection.effective_disposition() == StartupDisposition::RecoveryRequired
        || headless_pending_lacks_maintenance_evidence(inspection)
        || matches!(
            inspection.readiness,
            DataMigrationReadiness::Legacy | DataMigrationReadiness::Blocked
        )
    {
        return false;
    }
    !inspection
        .blockers
        .iter()
        .any(headless_blocker_requires_recovery)
}

/// 只把“没有 issue 也没有 blocker 的 pending”视为无法确认；有结构化证据时才允许仓储进一步核实。
/// 该判断不替代迁移锁内重扫，也不会自行放行活动事务。
///
/// @author kongweiguang
fn headless_pending_lacks_maintenance_evidence(inspection: &DataMigrationInspection) -> bool {
    inspection.recovery_pending && inspection.issues.is_empty() && inspection.blockers.is_empty()
}

/// 旧字段中只有根格式、归属和事务类阻断仍适用于无头写门禁；
/// 插件布局及单文件冲突交给内置模式、安全默认和仓储保护处理。
///
/// @author kongweiguang
fn headless_blocker_requires_recovery(blocker: &DataMigrationBlocker) -> bool {
    matches!(
        blocker,
        DataMigrationBlocker::MarkerCorrupt
            | DataMigrationBlocker::FutureDataFormat { .. }
            | DataMigrationBlocker::UnsupportedDataFormat { .. }
            | DataMigrationBlocker::FutureMigrationContract { .. }
            | DataMigrationBlocker::UnsupportedMigrationContract { .. }
            | DataMigrationBlocker::UnknownNonEmptyRoot
            | DataMigrationBlocker::PendingLegacyTransaction { .. }
            | DataMigrationBlocker::CorruptLegacyTransaction { .. }
            | DataMigrationBlocker::CorruptMigrationJournal
            | DataMigrationBlocker::OrphanedMigrationData
    )
}

/// 受保护根或无法确认事务的无头错误统一指向显式维护命令，stdout 仍留给 JSON-RPC。
///
/// @author kongweiguang
#[allow(dead_code)]
fn headless_recovery_conflict() -> AppError {
    AppError::conflict(
        "数据目录存在受保护、未来格式或无法确认的活动事务，请先启动 Kerminal 桌面，或运行 kerminal-migrate --dry-run 核对、--apply 显式迁移",
    )
}

/// 只有可证明属于 Kerminal 的普通目录才允许整根备份，避免把误配置的 Documents 等目录改名。
/// 默认根与已有格式/Kerminal 文件证据二选一；符号链接、文件系统根和非目录一律拒绝。
///
/// @author kongweiguang
#[allow(dead_code)] // 仅桌面恢复窗口使用，MCP/migrate 编译共享模块时不引入 UI 策略。
pub(crate) fn allow_backup_and_initialize(
    root: &Path,
    inspection: Option<&DataMigrationInspection>,
) -> bool {
    let absolute = if root.is_absolute() {
        root.to_path_buf()
    } else {
        let Ok(current) = std::env::current_dir() else {
            return false;
        };
        current.join(root)
    };
    let absolute = crate::config_root::normalize_path(&absolute);
    if absolute.parent().is_none() {
        return false;
    }
    let Ok(metadata) = std::fs::symlink_metadata(&absolute) else {
        return false;
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return false;
    }
    if ConfigRoot::points_to_default(&absolute) {
        return true;
    }
    if inspection.is_some_and(|inspection| inspection.data_format.is_some()) {
        return true;
    }
    has_kerminal_ownership_evidence(&absolute)
}

/// 仅识别 Kerminal 特有的文件与目录结构，通用文件名或任意非空目录不构成所有权证据。
///
/// @author kongweiguang
#[allow(dead_code)]
fn has_kerminal_ownership_evidence(root: &Path) -> bool {
    const OWNERSHIP_FILES: &[&str] = &[
        ".kerminal-format.toml",
        "hosts/groups.toml",
        "plugins/state.toml",
        "plugins/.boot.toml",
        "vault/vault.json",
        "workspace/workspace.json",
    ];
    OWNERSHIP_FILES.iter().any(|relative| {
        std::fs::symlink_metadata(root.join(relative))
            .is_ok_and(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
    })
}

/// GPUI 默认测试根不读取旧 Tauri 窗口资料，避免旧版仍在运行时共享其状态文件。
/// 正式根的原有来源限制保留，显式 CLI 根和环境隔离根也不查询该来源。
///
/// @author kongweiguang
pub(crate) fn legacy_window_state_path(explicit_root: bool) -> Option<PathBuf> {
    if !legacy_window_state_enabled(
        ConfigRoot::uses_formal_default(),
        explicit_root,
        std::env::var_os("KERMINAL_CONFIG_ROOT").is_some(),
        ConfigRoot::resolve()
            .ok()
            .is_some_and(|root| ConfigRoot::points_to_formal_default(root.as_path())),
    ) {
        return None;
    }
    dirs::config_dir().map(|directory| {
        directory
            .join("io.github.kongweiguang.kerminal")
            .join(".window-state.json")
    })
}

/// 只有正式默认启动可读旧系统窗口资料；即使显式试验根指回正式目录也不隐式选取外部来源。
///
/// @author kongweiguang
fn legacy_window_state_enabled(
    formal_build: bool,
    explicit_root: bool,
    environment_override: bool,
    formal_root: bool,
) -> bool {
    formal_build && formal_root && !explicit_root && !environment_override
}

#[cfg(test)]
#[path = "../tests/support/bootstrap_unit.rs"]
mod tests;
