//! 插件目录的只读预检门禁与自愈隔离入口。
//!
//! 分类规则统一收口在 `crates/infrastructure/src/plugins/inspection.rs`：
//! `schema = 2` 状态由 `PluginStore` 原地升级，旧版残留、崩溃临时文件、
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

/// 锁内检查插件布局门禁；只有显式阻断项才停止后续迁移，可恢复材料在此完成隔离。
///
/// @author kongweiguang
pub fn migrate_locked(root: &Path) -> AppResult<PluginLayoutReport> {
    let inspection = inspect(root)?;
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
