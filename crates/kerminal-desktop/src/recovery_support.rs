//! Pure state, read-only evidence, preferences, and bilingual text needed for recovery display.
//!
//! Holds no window or runtime services; callers must perform disk reads on the shared background executor.
//!
//! @author kongweiguang

use std::{
    fs::File,
    io::Read as _,
    path::{Component, Path, PathBuf},
};

use crate::recovery_text::{localized_app_error, read_recovery_preferences};
use kerminal_core::{
    AppError,
    data_migration::{DataMigrationInspection, DataMigrationOutcome, DataMigrationReport},
};
use kerminal_ui::{StartupRecoveryDataState, StartupRecoveryPresentation};

/// Desktop recovery facts retained across retries; recovery window display state derives from this evidence, never disguising unknown failures as unmodified.
///
/// @author kongweiguang
#[derive(Clone, Debug, Default)]
pub(crate) struct RecoveryContextState {
    pub mutation_attempted: bool,
    pub backup_attempted: bool,
    pub read_only_failure: bool,
    pub partial_backup_location: Option<String>,
    pub previous_root_backup_name: Option<String>,
}

impl RecoveryContextState {
    /// When the read-only precheck finds a pending recovery transaction, the transaction itself already proves intermediate changes may exist.
    ///
    /// @author kongweiguang
    pub fn observe_inspection(&mut self, inspection: &DataMigrationInspection) {
        if inspection.recovery_pending {
            self.mutation_attempted = true;
        }
    }

    /// Retain change location and old root backup name from successful receipts; empty receipts cannot clear existing recovery facts.
    ///
    /// @author kongweiguang
    pub fn observe_report(&mut self, report: &DataMigrationReport) {
        self.backup_attempted = false;
        let mut mutated = report.changed_file_count > 0
            || matches!(report.outcome, DataMigrationOutcome::Initialized)
            || report.resumed
            || report.backup_relative_path.is_some()
            || !report.backup_relative_paths.is_empty();
        if let Some(location) = report.backup_relative_path.as_deref() {
            self.partial_backup_location = Some(location.to_owned());
        }
        if let Some(summary) = report.recovery_summary.as_ref() {
            mutated |= !summary.is_empty();
            if let Some(location) = summary.recovery_dir_relative_path.as_deref() {
                self.partial_backup_location = Some(location.to_owned());
            }
            if let Some(name) = summary.previous_root_backup_name.as_deref() {
                self.previous_root_backup_name = Some(name.to_owned());
            }
        }
        if mutated {
            self.mutation_attempted = true;
        }
    }

    /// Supplement backup facts from controlled error details and pending recovery prechecks; never hand underlying error text directly to the UI.
    ///
    /// @author kongweiguang
    pub fn observe_error(
        &mut self,
        inspection: Option<&DataMigrationInspection>,
        error: &AppError,
    ) {
        if let Some(inspection) = inspection {
            self.observe_inspection(inspection);
        }
        if let Some(name) = backup_name_from_error(error) {
            self.previous_root_backup_name = Some(name);
        }
    }
}

pub(crate) fn presentation_for_parts_with_state(
    root: &Path,
    inspection: Option<DataMigrationInspection>,
    error: AppError,
    recovery_state: Option<&RecoveryContextState>,
) -> StartupRecoveryPresentation {
    let preferences = read_recovery_preferences(root);
    let data_state = recovery_data_state(root, inspection.as_ref(), &error, recovery_state);
    let diagnostic_json = serde_json::to_string_pretty(&serde_json::json!({
        "inspection": &inspection,
        "error": {
            "code": error.public_code().as_str(),
            "message": error.public_message(),
        }
    }))
    .unwrap_or_else(|_| "{\"error\":\"diagnostic serialization unavailable\"}".to_owned());
    StartupRecoveryPresentation {
        data_root_display: data_root_display(root),
        allow_backup_and_initialize: kerminal_storage::bootstrap::allow_backup_and_initialize(
            root,
            inspection.as_ref(),
        ),
        allow_isolated_workspace: writable_parent_directory(root),
        data_state,
        preferred_theme_mode: preferences.theme_mode,
        preferred_language: preferences.language,
        inspection,
        headline_error: Some(localized_app_error(&error, preferences.language)),
        diagnostic_json,
    }
}

pub(crate) const RECOVERY_DIRECTORY_NAME: &str = ".kerminal-recovery";
pub(crate) const MIGRATION_DIRECTORY_NAME: &str = ".kerminal-migration";
pub(crate) const PENDING_BACKUP_RECEIPT_NAME: &str = "previous-root-backup.json";
pub(crate) const MAX_RECOVERY_READ_BYTES: u64 = 64 * 1024;

#[derive(Default)]
struct RecoveryDiskEvidence {
    previous_root_backup_name: Option<String>,
    pending_backup_location: Option<String>,
    historical_backup_location: Option<String>,
    invalid_root: bool,
}

/// Combine cross-retry state, pending recovery receipts, and directory evidence to avoid labeling unknown or partial changes as Untouched.
///
/// @author kongweiguang
fn recovery_data_state(
    root: &Path,
    inspection: Option<&DataMigrationInspection>,
    error: &AppError,
    recovery_state: Option<&RecoveryContextState>,
) -> StartupRecoveryDataState {
    let default_state = RecoveryContextState::default();
    let state = recovery_state.unwrap_or(&default_state);
    let disk = read_recovery_disk_evidence(root);
    let previous_root_backup_name = disk
        .previous_root_backup_name
        .clone()
        .or_else(|| backup_name_from_error(error))
        .or_else(|| state.previous_root_backup_name.clone());
    if let Some(backup_directory_name) = previous_root_backup_name {
        return StartupRecoveryDataState::PreviousRootBackedUp {
            backup_directory_name,
        };
    }

    let mutation_evidence = inspection.is_some_and(inspection_has_mutation_evidence);
    let artifact_present = disk.pending_backup_location.is_some();
    let blocked_read_only = inspection.is_some_and(|inspection| {
        inspection.is_blocked() && !inspection_has_mutation_evidence(inspection)
    });
    let pre_mutation_conflict = recovery_state
        .is_some_and(|state| !state.mutation_attempted && !state.backup_attempted)
        && error.public_code() == kerminal_core::PublicErrorCode::Conflict;
    let confirmed_untouched = !mutation_evidence
        && !artifact_present
        && ((state.read_only_failure && !state.mutation_attempted && !state.backup_attempted)
            || blocked_read_only
            || disk.invalid_root
            || pre_mutation_conflict);
    if confirmed_untouched {
        return StartupRecoveryDataState::Untouched;
    }
    if state.mutation_attempted
        || state.backup_attempted
        || mutation_evidence
        || artifact_present
        || state.partial_backup_location.is_some()
        || inspection.is_none()
    {
        return StartupRecoveryDataState::PartialMutation {
            backup_location: state
                .partial_backup_location
                .clone()
                .or(disk.pending_backup_location)
                .or(disk.historical_backup_location),
        };
    }
    if recovery_state.is_none() && !blocked_read_only && !disk.invalid_root {
        return StartupRecoveryDataState::PartialMutation {
            backup_location: disk
                .pending_backup_location
                .or(disk.historical_backup_location),
        };
    }
    StartupRecoveryDataState::Untouched
}

/// Structured journal/staging/orphan issues are also partial-change evidence; ordinary future-format blocking does not belong here.
///
/// @author kongweiguang
fn inspection_has_mutation_evidence(inspection: &DataMigrationInspection) -> bool {
    inspection.recovery_pending
        || inspection.issues.iter().any(|issue| {
            let code = issue.code.to_ascii_lowercase();
            code.contains("journal")
                || code.contains("staging")
                || code.contains("orphan")
                || code.contains("quarantine")
                || code.contains("recovery")
        })
}

/// Read-only scans known recovery directories and .pending backup receipts without creating, modifying, or recursively reading user data.
///
/// @author kongweiguang
fn read_recovery_disk_evidence(root: &Path) -> RecoveryDiskEvidence {
    let invalid_root = std::fs::symlink_metadata(root)
        .is_ok_and(|metadata| metadata.file_type().is_symlink() || !metadata.is_dir());
    let recovery_root = root.join(RECOVERY_DIRECTORY_NAME);
    let migration_root = root.join(MIGRATION_DIRECTORY_NAME);
    let recovery_present = std::fs::symlink_metadata(&recovery_root).is_ok();
    let migration_present = std::fs::symlink_metadata(&migration_root).is_ok();
    let historical_backup_location = if recovery_present {
        Some(RECOVERY_DIRECTORY_NAME.to_owned())
    } else if migration_present {
        Some(MIGRATION_DIRECTORY_NAME.to_owned())
    } else {
        None
    };
    let pending_backup_location = if recovery_has_pending_material(root) {
        Some(RECOVERY_DIRECTORY_NAME.to_owned())
    } else if migration_has_pending_material(root) {
        Some(MIGRATION_DIRECTORY_NAME.to_owned())
    } else {
        None
    };
    RecoveryDiskEvidence {
        previous_root_backup_name: read_pending_backup_receipt(root),
        pending_backup_location,
        historical_backup_location,
        invalid_root,
    }
}

/// Only unfinished active/staging material counts as interruption evidence; committed journals are no longer misreported as partial changes.
///
/// @author kongweiguang
fn migration_has_pending_material(root: &Path) -> bool {
    let migration_root = root.join(MIGRATION_DIRECTORY_NAME);
    let Ok(metadata) = std::fs::symlink_metadata(&migration_root) else {
        return false;
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return true;
    }
    let Ok(entries) = std::fs::read_dir(&migration_root) else {
        return true;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return true;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "active.json" {
            let Some(bytes) = read_bounded_regular_file(&entry.path(), MAX_RECOVERY_READ_BYTES)
            else {
                return true;
            };
            let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
                return true;
            };
            if value.get("state").and_then(serde_json::Value::as_str) != Some("committed") {
                return true;
            }
        } else if name.starts_with(".active-") && name.ends_with(".tmp") {
            return true;
        }
    }
    false
}

/// A staging intent in the recovery directory or an operation directory missing a completion receipt is an unconfirmed scene.
///
/// @author kongweiguang
fn recovery_has_pending_material(root: &Path) -> bool {
    let recovery_root = root.join(RECOVERY_DIRECTORY_NAME);
    let Ok(metadata) = std::fs::symlink_metadata(&recovery_root) else {
        return false;
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return true;
    }
    let Ok(entries) = std::fs::read_dir(&recovery_root) else {
        return true;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return true;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("staging-intent-") && name.ends_with(".json") {
            return true;
        }
        let Ok(file_type) = entry.file_type() else {
            return true;
        };
        if file_type.is_dir()
            && !file_type.is_symlink()
            && !std::fs::symlink_metadata(entry.path().join("receipt.json"))
                .is_ok_and(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
        {
            return true;
        }
    }
    false
}

/// Read bounded, regular, non-link .pending backup receipts; corruption or future formats return only a conservative unknown.
///
/// @author kongweiguang
fn read_pending_backup_receipt(root: &Path) -> Option<String> {
    if !is_plain_directory(root) {
        return None;
    }
    let recovery_root = root.join(RECOVERY_DIRECTORY_NAME);
    if !is_plain_directory(&recovery_root) {
        return None;
    }
    let bytes = read_bounded_regular_file(
        &recovery_root.join(PENDING_BACKUP_RECEIPT_NAME),
        MAX_RECOVERY_READ_BYTES,
    )?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let name = value.get("backupDirectoryName")?.as_str()?;
    valid_backup_directory_name(name).then(|| name.to_owned())
}

/// Extract backup names from controlled details or the error source chain; underlying paths and other source text never reach display.
///
/// @author kongweiguang
fn backup_name_from_error(error: &AppError) -> Option<String> {
    if let Some(name) = error
        .diagnostic_detail()
        .and_then(parse_backup_directory_detail)
    {
        return Some(name);
    }
    let mut source = std::error::Error::source(error);
    while let Some(current) = source {
        if let Some(name) = parse_backup_directory_detail(&current.to_string()) {
            return Some(name);
        }
        source = current.source();
    }
    None
}

fn parse_backup_directory_detail(detail: &str) -> Option<String> {
    let name = detail.strip_prefix("previous_root_backup_name=")?;
    valid_backup_directory_name(name).then(|| name.to_owned())
}

pub(crate) fn valid_backup_directory_name(name: &str) -> bool {
    let mut components = Path::new(name).components();
    !name.is_empty()
        && !name.contains(['/', '\\', ':'])
        && matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none()
}

/// Keep the standalone directory escape entry whenever the parent exists, is readable, and is not read-only; this check creates no test files.
///
/// @author kongweiguang
fn writable_parent_directory(root: &Path) -> bool {
    let Ok(absolute) = normalized_active_root(root) else {
        return false;
    };
    let Some(parent) = absolute.parent() else {
        return false;
    };
    std::fs::symlink_metadata(parent).is_ok_and(|metadata| {
        metadata.is_dir()
            && !metadata.file_type().is_symlink()
            && !metadata.permissions().readonly()
    })
}

/// Read bounded regular files; oversized, links, non-files, and read failures all count as unavailable.
///
/// @author kongweiguang
pub(crate) fn read_bounded_regular_file(path: &Path, maximum_bytes: u64) -> Option<Vec<u8>> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.file_type().is_symlink() || metadata.len() > maximum_bytes {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(maximum_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= maximum_bytes).then_some(bytes)
}

/// Prefer root text with `~`; display paths that cannot be stripped as-is without touching disk for cosmetics.
///
/// @author kongweiguang
pub(crate) fn data_root_display(root: &Path) -> String {
    if let Some(home) = dirs::home_dir()
        && let Ok(relative) = root.strip_prefix(&home)
    {
        return format!("~/{}", relative.to_string_lossy().replace('\\', "/"));
    }
    root.to_string_lossy().into_owned()
}

/// Convert the config root to a lexical absolute path before the containment check; this creates no directory and resolves no links in user summaries.
///
/// @author kongweiguang
pub(crate) fn normalized_active_root(root: &Path) -> Result<PathBuf, String> {
    let absolute = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|_| "无法解析当前数据根的绝对路径".to_owned())?
            .join(root)
    };
    Ok(kerminal_storage::config_root::normalize_path(&absolute))
}

/// The directory open policy accepts only ordinary directories, preventing links in summaries from taking the action outside the data root.
///
/// @author kongweiguang
pub(crate) fn is_plain_directory(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink())
}
