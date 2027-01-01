//! 插件目录的只读预检门禁与自愈隔离入口。
//!
//! 分类规则统一收口在 `crates/infrastructure/src/plugins/inspection.rs`：
//! 仅接受当前 `PLUGIN_STORE_SCHEMA` (3) 状态；旧版状态、残留、崩溃临时文件、
//! 损坏状态与可证明的恢复记录在维护阶段先保留到 `.kerminal-recovery/`
//! 再移除；未来 schema、不安全路径与分叉恢复记录保持原样并触发内置模式。
//!
//! @author kongweiguang

use std::path::Path;

use kerminal_application::{
    AppError, AppResult,
    data_migration::{PluginLayoutOutcome, PluginLayoutReport},
};

pub use crate::plugins::inspection::{
    PluginLayoutClass, PluginLayoutInspection, PluginQuarantineEntry, PluginQuarantineReport,
    QuarantinedPluginItem, inspect, reconcile_with_quarantine,
};

/// 数据迁移使用的插件门禁：目录枚举的局部失败降级为内置模式，而不是提前终止预检。
pub fn inspect_for_migration(root: &Path) -> PluginLayoutInspection {
    inspect_for_migration_with(root, inspect)
}

/// 将分类器注入为边界，生产使用真实只读扫描，测试可精确验证 I/O 降级策略。
fn inspect_for_migration_with(
    root: &Path,
    inspect_impl: impl FnOnce(&Path) -> AppResult<PluginLayoutInspection>,
) -> PluginLayoutInspection {
    match inspect_impl(root) {
        Ok(inspection) => inspection,
        Err(error) => {
            tracing::warn!(
                error_code = error.public_code().as_str(),
                message = error.public_message(),
                "插件布局预检局部失败，已切换内置模式"
            );
            crate::plugins::inspection::builtin_fallback_inspection(root)
        }
    }
}

/// 锁内检查插件布局门禁；只有显式阻断项才停止后续迁移，可恢复材料在此完成隔离。
///
/// @author kongweiguang
pub fn migrate_locked(root: &Path) -> AppResult<PluginLayoutReport> {
    let inspection = inspect_for_migration(root);
    if !inspection.blockers.is_empty() {
        return Err(AppError::conflict("插件布局预检存在阻断项"));
    }
    // 受保护布局必须保持零写入；可恢复材料在维护阶段保留副本后移除原项。
    if !inspection.requires_builtin_only() {
        inspection.reconcile_with_quarantine()?;
    }
    Ok(PluginLayoutReport {
        outcome: PluginLayoutOutcome::AlreadyCurrent,
    })
}

#[cfg(test)]
#[path = "../../tests/support/plugin_layout_migration_unit.rs"]
mod tests;
