//! 桌面与无窗口维护入口共享的迁移门禁，不装配任何运行态业务资源。
//!
//! @author kongweiguang

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use kerminal_application::{
    AppError, AppResult,
    connections::host_types::HostConfigurationCatalog,
    data_migration::{
        DataMigrationOutcome, DataMigrationReadiness, DataMigrationReport, DataMigrationService,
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

/// 迁移成功后才调用后继动作，形成可验证的装配屏障；未知或失败结果不得创建任何运行态资源。
/// 仅非正式构建的隔离开发根保留契约 3 的旧测试入口；正式构建和维护工具不得跳过失败的迁移。
///
/// @author kongweiguang
#[allow(dead_code)] // 由桌面主程序与 kerminal-migrate 调用，无窗口 MCP 使用只读门禁 ensure_headless_ready。
pub(crate) fn run_after_migration<T>(
    service: &DataMigrationService,
    allow_beta_contract: bool,
    start: impl FnOnce(DataMigrationReport) -> T,
) -> AppResult<T> {
    match service.migrate() {
        Ok(report) => Ok(start(report)),
        Err(error) if allow_beta_contract => {
            let inspection = service.inspect()?;
            // 插件布局仍为 schema 1 或留有迁移 journal 时，beta 豁免也不能绕过迁移屏障。
            if inspection.migration_contract == Some(BETA_CONTRACT)
                && inspection.blockers.is_empty()
                && !inspection.recovery_pending
                && inspection.plugin_layout.is_settled()
            {
                return Ok(start(DataMigrationReport {
                    outcome: DataMigrationOutcome::AlreadyCurrent,
                    changed_file_count: 0,
                    resumed: false,
                    backup_relative_path: None,
                    backup_relative_paths: Vec::new(),
                    plugin_layout: None,
                }));
            }
            Err(error)
        }
        Err(error) => Err(error),
    }
}

/// 只为非正式构建保留已知测试数据的契约代次。
const BETA_CONTRACT: u32 = 3;

/// 无窗口 MCP 启动门禁：已就绪目录直接放行，全新空目录写入当前格式标记以防后续桌面触发
/// UnknownNonEmptyRoot；旧版待迁移、中断未恢复或损坏目录一律只读拒绝，绝不在后台静默改动旧数据。
///
/// @author kongweiguang
#[allow(dead_code)] // 由无窗口 kerminal-mcp 入口调用，桌面主程序沿用 run_after_migration。
pub(crate) fn ensure_headless_ready(
    service: &DataMigrationService,
    allow_beta_contract: bool,
) -> AppResult<()> {
    let inspection = service.inspect()?;
    if inspection.recovery_pending || !inspection.plugin_layout.is_settled() {
        return Err(AppError::conflict(
            "数据目录存在待完成的迁移或恢复事务，请先启动 Kerminal 桌面或运行 kerminal-migrate --apply",
        ));
    }
    match inspection.readiness {
        DataMigrationReadiness::Current if inspection.blockers.is_empty() => Ok(()),
        DataMigrationReadiness::Fresh if inspection.blockers.is_empty() => {
            // 空目录无旧数据需要转换；写入初始格式 marker，避免普通配置初始化后无 marker。
            service.migrate().map(|_| ())
        }
        DataMigrationReadiness::Legacy => Err(AppError::conflict(
            "检测到旧版数据格式，请先启动 Kerminal 桌面或运行 kerminal-migrate --apply 完成迁移",
        )),
        DataMigrationReadiness::Blocked
            if allow_beta_contract
                && inspection.migration_contract == Some(BETA_CONTRACT)
                && inspection.blockers.is_empty() =>
        {
            Ok(())
        }
        DataMigrationReadiness::Blocked
        | DataMigrationReadiness::Current
        | DataMigrationReadiness::Fresh => Err(AppError::conflict(
            "数据目录当前处于受保护或损坏状态，请先启动 Kerminal 桌面或运行 kerminal-migrate --dry-run 核对",
        )),
    }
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
