//! The plugin directory has read-only pre-checking for gate operations and self-healing isolation entries.
//!
//! Classification rules are unified and confined to
//! `crates/kerminal-storage/src/plugin_store/inspection.rs`: only the current `PLUGIN_STORE_SCHEMA` (3)
//! state is accepted. Older states, residual files, crash-related temporary files, damaged files,
//! and records that can be proven to have been restored will be kept in `.kerminal-recovery/`
//! during the maintenance phase before being removed. Future schema changes, unsafe paths, and
//! bifurcation recovery records will remain as they are, with the built-in mode still being
//! activated.
//!
//! @author kongweiguang

use std::path::Path;

use kerminal_application::{
    AppError, AppResult,
    data_migration::{PluginLayoutOutcome, PluginLayoutReport},
};

pub use crate::plugin_store::inspection::{
    PluginLayoutClass, PluginLayoutInspection, PluginQuarantineEntry, PluginQuarantineReport,
    QuarantinedPluginItem, inspect, reconcile_with_quarantine,
};

/// The plugin used for data migration in the gate system: The partial failure of directory enumeration is downgraded to the built-in mode, rather than premature termination of pre-checking.
pub fn inspect_for_migration(root: &Path) -> PluginLayoutInspection {
    inspect_for_migration_with(root, inspect)
}

/// The classifier is configured as a boundary mechanism. Realistic read-only scans are used during production operations. Tests can accurately verify the effectiveness of the I/O degradation strategy.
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
            crate::plugin_store::inspection::builtin_fallback_inspection(root)
        }
    }
}

/// The layout of the gate inspection plugin is set up for gate control purposes. Only those explicitly blocked items will stop subsequent migration, and the materials that can be restored are isolated here.
///
/// @author kongweiguang
pub fn migrate_locked(root: &Path) -> AppResult<PluginLayoutReport> {
    let inspection = inspect_for_migration(root);
    if !inspection.blockers.is_empty() {
        return Err(AppError::conflict("插件布局预检存在阻断项"));
    }
    // The protected layout must remain with zero writes; recoverable materials can be removed after maintaining copies during the maintenance phase.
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
