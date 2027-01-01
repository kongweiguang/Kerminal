//! Migration gate shared by the desktop and headless maintenance entries; assembles no runtime business resources.
//!
//! @author kongweiguang

use std::{error::Error, fmt, path::Path, sync::Arc};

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

/// Injects the frozen host codec catalog; only performs initialization, read-only precheck, and isolated recovery for roots in the current format.
///
/// @author kongweiguang
pub(crate) fn migration_service(
    root: &Path,
    host_types: Arc<HostConfigurationCatalog>,
) -> DataMigrationService {
    let repository = FileDataMigrationRepository::new(root).with_host_types(host_types);
    DataMigrationService::new(Arc::new(repository))
}

/// Migration service and its final host codec; external plugin directories are only read after the root and marker pass the gate.
pub(crate) struct PreparedMigrationService {
    pub service: DataMigrationService,
    // The main binary reads these fields; MCP/migrate share the module via `#[path]` and mark dead_code in their own mod declarations.
    pub host_types: Arc<HostConfigurationCatalog>,
    pub inspection: Option<DataMigrationInspection>,
    pub inspection_error: Option<AppError>,
}

/// First run a read-only root/marker precheck with the built-in codec, then decide whether external plugin directories may be enumerated.
/// The repository's own inspect also follows root, marker, then plugin order; on failure, conservatively keep the built-in catalog,
/// so the subsequent formal migration barrier returns the original, richer error instead of masking the root cause with a plugin enumeration error.
///
/// @author kongweiguang
pub(crate) fn prepare_migration_service(root: &Path) -> AppResult<PreparedMigrationService> {
    let (_, builtin_host_types) = crate::plugin_catalogs::builtin_catalogs()?;
    let probe = migration_service(root, builtin_host_types.clone());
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
                        | DataMigrationBlocker::UnsupportedDataFormat { .. }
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
    let service = migration_service(root, host_types.clone());
    Ok(PreparedMigrationService {
        service,
        host_types,
        inspection,
        inspection_error,
    })
}

/// On startup migration failure, keep both the original error and the latest read-only precheck so the recovery window need not guess the root state.
/// If the precheck itself fails, keep `None`; the original migration error remains the sole failure cause and must not be overridden by a secondary read error.
///
/// @author kongweiguang
#[derive(Clone, Debug)]
pub(crate) struct StartupMigrationError {
    pub inspection: Option<DataMigrationInspection>,
    pub error: AppError,
}

impl StartupMigrationError {
    /// Return a display-ready sanitized error without expanding the underlying source that may contain paths or credentials.
    ///
    /// @author kongweiguang
    pub fn public_message(&self) -> &'static str {
        self.error.public_message()
    }
}

impl fmt::Display for StartupMigrationError {
    /// Show only safe business copy; the caller explicitly serializes the structured precheck into diagnostic fields.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.public_message())
    }
}

impl Error for StartupMigrationError {}

/// Execute the single automatic migration barrier; any failure carries a best-effort rich precheck, and transient lock or IO errors are never waived as success.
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

/// The legacy acceptance entry keeps its parameter shape to avoid unrelated feature changes, but the second parameter no longer has any waiver semantics.
/// New desktop and maintenance code should use `run_startup_migration` to preserve the full failure precheck.
///
/// @author kongweiguang
#[cfg(feature = "right-rail-acceptance")]
pub(crate) fn run_after_migration<T>(
    service: &DataMigrationService,
    _legacy_compatibility_argument: bool,
    start: impl FnOnce(DataMigrationReport) -> T,
) -> AppResult<T> {
    run_startup_migration(service)
        .map(start)
        .map_err(|failure| failure.error)
}

/// Headless MCP permits confirmed local non-blocking anomalies on a current root and may fall back to built-in plugins;
/// Legacy formats, future/unknown roots, and unconfirmed active transactions are still rejected for writes. When a Current root has structured local maintenance evidence,
/// the repository first archives or rolls forward under the lock and rechecks; Fresh re-reads state before writing so concurrent stale data is not treated as a fresh init.
///
/// @author kongweiguang
#[allow(dead_code)] // The desktop main binary does not use the headless gate; it is called by the kerminal-mcp binary and unit tests.
pub(crate) fn ensure_headless_ready(service: &DataMigrationService) -> AppResult<()> {
    let inspection = service.inspect()?;
    ensure_headless_inspection(service, inspection)
}

/// Apply the headless gate to a single precheck result; the recheck branch only accepts states still provably safe.
///
/// @author kongweiguang
#[allow(dead_code)] // Used only by the kerminal-mcp headless gate.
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
                // Pending with local maintenance evidence is handed to the repository to confirm and converge under the lock; bare pending is still rejected at the entry gate.
                // Migration failure keeps the original cause; public errors uniformly point to the explicit maintenance entry without pretending recovery succeeded.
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
            // If the second precheck is now Current with no pending, another entry completed a harmless initialization; reuse it directly.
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
            // Allow initialization only after both prechecks prove Fresh; the repository rescans under the lock and returns failures as-is.
            let report = service.migrate()?;
            match report.outcome {
                DataMigrationOutcome::Initialized | DataMigrationOutcome::AlreadyCurrent => Ok(()),
            }
        }
        DataMigrationReadiness::Blocked => Err(headless_recovery_conflict()),
    }
}

/// Headless writes trust only the root safety baseline and do not re-escalate plugin or single-file issues into whole-root blocking.
/// Local issue/blocker on the current root are absorbed by the repository's read-only, default-config, and built-in plugin policies;
/// Bare pending without any structured maintenance evidence cannot distinguish plugin residue from an active transaction and must be conservatively rejected.
///
/// @author kongweiguang
fn headless_inspection_is_readable(inspection: &DataMigrationInspection) -> bool {
    if inspection.effective_disposition() == StartupDisposition::RecoveryRequired
        || headless_pending_lacks_maintenance_evidence(inspection)
        || matches!(inspection.readiness, DataMigrationReadiness::Blocked)
    {
        return false;
    }
    !inspection
        .blockers
        .iter()
        .any(headless_blocker_requires_recovery)
}

/// Treat only "pending with no issue and no blocker" as unconfirmable; with structured evidence, the repository may verify further.
/// This judgment does not replace the rescan under the migration lock and never waives an active transaction on its own.
///
/// @author kongweiguang
fn headless_pending_lacks_maintenance_evidence(inspection: &DataMigrationInspection) -> bool {
    inspection.recovery_pending && inspection.issues.is_empty() && inspection.blockers.is_empty()
}

/// Among legacy fields, only root format, ownership, and transaction blockers still apply to the headless write gate;
/// Plugin layout and single-file conflicts are handled by built-in mode, safe defaults, and repository protection.
///
/// @author kongweiguang
fn headless_blocker_requires_recovery(blocker: &DataMigrationBlocker) -> bool {
    matches!(
        blocker,
        DataMigrationBlocker::MarkerCorrupt
            | DataMigrationBlocker::FutureDataFormat { .. }
            | DataMigrationBlocker::UnsupportedDataFormat { .. }
            | DataMigrationBlocker::UnknownNonEmptyRoot
    )
}

/// Headless errors for protected roots or unconfirmable transactions uniformly point to the explicit maintenance command, leaving stdout for JSON-RPC.
///
/// @author kongweiguang
#[allow(dead_code)] // Used only by the kerminal-mcp headless gate.
fn headless_recovery_conflict() -> AppError {
    AppError::conflict(
        "数据目录存在受保护、未来格式或无法确认的活动事务，请启动 Kerminal 桌面并通过恢复窗口处理（备份到 .kerminal-recovery/ 后初始化或使用隔离工作区）",
    )
}

/// Allow whole-root backup only for ordinary directories provably owned by Kerminal, avoiding renaming misconfigured directories such as Documents.
/// Either the default root or existing format/Kerminal file evidence is required; symlinks, filesystem roots, and non-directories are rejected.
///
/// @author kongweiguang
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

/// Recognize only Kerminal-specific file and directory structures; generic file names or arbitrary non-empty directories are not ownership evidence.
///
/// @author kongweiguang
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

#[cfg(test)]
#[path = "../tests/support/bootstrap_unit.rs"]
mod tests;
