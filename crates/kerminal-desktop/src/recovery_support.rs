//! 恢复展示所需的纯状态、只读证据、偏好与双语文本。
//!
//! 不持有窗口或运行时服务；调用方必须在共享后台执行器中完成磁盘读取。
//!
//! @author kongweiguang

use std::{
    fs::File,
    io::Read as _,
    path::{Component, Path, PathBuf},
};

use crate::recovery_text::{localized_app_error, read_recovery_preferences};
use kerminal_application::{
    AppError,
    data_migration::{DataMigrationInspection, DataMigrationOutcome, DataMigrationReport},
};
use kerminal_ui::{StartupRecoveryDataState, StartupRecoveryPresentation};

/// 跨重试保留的桌面恢复事实；恢复窗口展示状态由这些证据推导，不把未知失败伪装成未修改。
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
    /// 只读预检发现待恢复事务时，事务本身已经证明可能存在中间变更。
    ///
    /// @author kongweiguang
    pub fn observe_inspection(&mut self, inspection: &DataMigrationInspection) {
        if inspection.recovery_pending {
            self.mutation_attempted = true;
        }
    }

    /// 从成功回执保留变更位置和旧根备份名；空回执不能清除已有恢复事实。
    ///
    /// @author kongweiguang
    pub fn observe_report(&mut self, report: &DataMigrationReport) {
        self.backup_attempted = false;
        let mut mutated = report.changed_file_count > 0
            || matches!(
                report.outcome,
                DataMigrationOutcome::Initialized
                    | DataMigrationOutcome::Migrated
                    | DataMigrationOutcome::Resumed
            )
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

    /// 从受控错误详情和待恢复预检补充备份事实，绝不把底层错误正文直接交给界面。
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
        allow_backup_and_initialize: crate::bootstrap::allow_backup_and_initialize(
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

/// 综合跨重试状态、待恢复回执和目录证据，避免把未知或部分变更标成 Untouched。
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
        && error.public_code() == kerminal_application::PublicErrorCode::Conflict;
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

/// 结构化 journal/staging/orphan 问题也是部分变更证据；普通未来格式阻断不在此列。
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

/// 只读扫描已知恢复目录和.pending 备份回执，不创建、修改或递归读取用户数据。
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

/// 只把未完成 active/staging 材料视为中断证据，已提交 journal 不再误报部分变更。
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

/// 恢复目录中的 staging intent 或缺少完成回执的操作目录都属于待确认现场。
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

/// 读取有界、普通、非链接的.pending 备份回执；损坏或未来格式只返回保守未知。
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

/// 从受控 detail 或错误源链提取备份名，底层路径和其它 source 文本绝不进入展示。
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

/// 父目录存在、可读且非只读时始终保留独立目录逃生入口；此检查不创建测试文件。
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

/// 读取有界普通文件；大小超限、链接、非文件和读取失败统统按不可用处理。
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

/// 优先展示 `~` 的根目录文本；无法 strip 的路径原样显示，不为了美化而访问磁盘。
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

/// 将配置根转为词法绝对路径后再做 containment 检查；该过程不创建目录，也不解析用户摘要中的链接。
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
    Ok(crate::config_root::normalize_path(&absolute))
}

/// 目录打开策略只接受普通目录，防止摘要中的链接把操作带到数据根之外。
///
/// @author kongweiguang
pub(crate) fn is_plain_directory(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink())
}
