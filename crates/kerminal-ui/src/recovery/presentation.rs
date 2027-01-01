//! Launch the recovery window for visual presentation purposes only.
//!
//! Only the controlled DTOs are converted into human-readable bilingual descriptions. No access to the file system is required, and no new recovery strategies need to be derived.
//!
//! @author kongweiguang

use gpui_kit::{SharedString, assets::IconName};
use kerminal_application::data_migration::{
    DataMigrationBlocker, DataMigrationInspection, DataMigrationIssue, DataMigrationReadiness,
    DataMigrationSubsystem, PluginLayoutReadiness, RecoveryAction, RecoveryImpact,
    StartupDisposition,
};

use crate::locale::text;

use super::{StartupRecoveryBusyState, StartupRecoveryDataState, StartupRecoveryPresentation};

/// Restores the semantic tone of the window title area; colors are determined based on the current theme settings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RecoveryTone {
    Error,
    Warning,
    Accent,
}

/// Restore the human-readable description at the beginning of the window; the main text and the retention statement should be rendered separately to avoid using technical error codes as titles.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RecoveryHeadline {
    pub tone: RecoveryTone,
    pub title: SharedString,
    pub body: SharedString,
    pub reassurance: SharedString,
}

/// It’s a structured question listed in the technical details section. The path always undergoes relative path normalization.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RecoveryIssueRow {
    pub subsystem: SharedString,
    pub description: SharedString,
    pub relative_path: Option<String>,
}

/// The restoration actions are mapped to short interface labels. The actions related to confirmation steps are represented by single-character abbreviations.
///
/// @author kongweiguang
pub(crate) fn action_label(action: RecoveryAction) -> SharedString {
    match action {
        RecoveryAction::Retry => text("重新检查", "Retry"),
        RecoveryAction::ResumeTransaction => text("继续恢复", "Resume recovery"),
        RecoveryAction::OpenIsolatedWorkspace => text("使用新目录启动", "Start with new folder"),
        RecoveryAction::BackupAndInitialize => text("备份并全新启动…", "Back up and start fresh…"),
        RecoveryAction::OpenDataDirectory => text("打开数据目录", "Open data folder"),
        RecoveryAction::CopyDiagnostics => text("复制诊断信息", "Copy diagnostics"),
        RecoveryAction::Exit => text("退出", "Exit"),
    }
}

/// Each action is associated with a fixed Lucide icon. During loading, the same icon will be replaced with a spinning indicator, to prevent changes in the button’s width.
///
/// @author kongweiguang
pub(crate) fn action_icon(action: RecoveryAction) -> IconName {
    match action {
        RecoveryAction::Retry => IconName::RefreshCw,
        RecoveryAction::ResumeTransaction => IconName::RotateCcw,
        RecoveryAction::OpenIsolatedWorkspace => IconName::FolderPlus,
        RecoveryAction::BackupAndInitialize => IconName::ArchiveRestore,
        RecoveryAction::OpenDataDirectory => IconName::FolderOpen,
        RecoveryAction::CopyDiagnostics => IconName::Copy,
        RecoveryAction::Exit => IconName::LogOut,
    }
}

/// The busy status corresponding to the action being performed; directories, copying, and exiting do not occupy the busy state required for transaction recovery.
///
/// @author kongweiguang
pub(crate) fn busy_state_for_action(action: RecoveryAction) -> StartupRecoveryBusyState {
    match action {
        RecoveryAction::Retry => StartupRecoveryBusyState::Retrying,
        RecoveryAction::ResumeTransaction => StartupRecoveryBusyState::Resuming,
        RecoveryAction::OpenIsolatedWorkspace => StartupRecoveryBusyState::OpeningIsolated,
        RecoveryAction::BackupAndInitialize => StartupRecoveryBusyState::BackingUpAndInitializing,
        RecoveryAction::OpenDataDirectory
        | RecoveryAction::CopyDiagnostics
        | RecoveryAction::Exit => StartupRecoveryBusyState::Idle,
    }
}

/// The main button fully follows the recommendations at the application level; it only falls back to the next available security action when the backup strategy is prohibited by the host.
///
/// @author kongweiguang
pub(crate) fn primary_action(presentation: &StartupRecoveryPresentation) -> RecoveryAction {
    let Some(inspection) = presentation.inspection.as_ref() else {
        return RecoveryAction::Retry;
    };
    let recommended = inspection.recommended_primary_action();
    if action_is_allowed(recommended, presentation) {
        return recommended;
    }
    inspection
        .available_actions
        .iter()
        .copied()
        .find(|action| action_is_allowed(*action, presentation))
        .unwrap_or(RecoveryAction::Retry)
}

/// The sequence of secondary actions remains stable: exit, recheck, and then provide a safety exit that isn’t already designated as the main button.
///
/// @author kongweiguang
pub(crate) fn secondary_actions(
    presentation: &StartupRecoveryPresentation,
    primary: RecoveryAction,
) -> Vec<RecoveryAction> {
    let mut actions = Vec::new();
    if primary != RecoveryAction::Exit {
        actions.push(RecoveryAction::Exit);
    }
    if primary != RecoveryAction::Retry {
        actions.push(RecoveryAction::Retry);
    }
    if primary != RecoveryAction::OpenIsolatedWorkspace
        && action_is_offered(presentation, RecoveryAction::OpenIsolatedWorkspace)
    {
        actions.push(RecoveryAction::OpenIsolatedWorkspace);
    }
    if primary != RecoveryAction::BackupAndInitialize
        && presentation.allow_backup_and_initialize
        && action_is_offered(presentation, RecoveryAction::BackupAndInitialize)
    {
        actions.push(RecoveryAction::BackupAndInitialize);
    }
    actions
}

/// The backup strategy is determined by the host based on the verification of the root directory ownership. If the ownership is not confirmed, no reset entry for backup will be provided.
///
/// @author kongweiguang
fn action_is_allowed(action: RecoveryAction, presentation: &StartupRecoveryPresentation) -> bool {
    match action {
        RecoveryAction::OpenIsolatedWorkspace => presentation.allow_isolated_workspace,
        RecoveryAction::BackupAndInitialize => presentation.allow_backup_and_initialize,
        _ => true,
    }
}

/// The independent directory is directly accessible through the host policy, and is not affected by any omissions in the pre-check list. All other actions still follow the pre-check declarations.
///
/// @author kongweiguang
fn action_is_offered(presentation: &StartupRecoveryPresentation, action: RecoveryAction) -> bool {
    if action == RecoveryAction::OpenIsolatedWorkspace {
        return presentation.allow_isolated_workspace;
    }
    if action == RecoveryAction::BackupAndInitialize && !presentation.allow_backup_and_initialize {
        return false;
    }
    presentation.inspection.as_ref().is_none_or(|inspection| {
        inspection.available_actions.is_empty() || inspection.available_actions.contains(&action)
    })
}

/// Restored the text in the window title area. Only `Untouched` indicates that the original file has not been modified, so the internal code is not included in the title.
///
/// @author kongweiguang
pub(crate) fn headline(presentation: &StartupRecoveryPresentation) -> RecoveryHeadline {
    match &presentation.data_state {
        StartupRecoveryDataState::Untouched => {}
        StartupRecoveryDataState::PartialMutation { backup_location } => {
            let location = backup_location
                .as_deref()
                .map(str::trim)
                .filter(|location| !location.is_empty());
            let (body, reassurance) = if let Some(location) = location {
                (
                    text(
                        "自动恢复或事务执行中途失败，部分文件已移入恢复目录或仍处于中间状态。",
                        "Automatic recovery or a transaction stopped midway; some files were moved into the recovery folder or are still intermediate.",
                    ),
                    text(
                        format!("已备份的位置：{location}。请勿手动删除或覆盖任何文件。"),
                        format!(
                            "Backup location: {location}. Don't delete or overwrite any files manually."
                        ),
                    ),
                )
            } else {
                (
                    text(
                        "自动恢复或事务执行中途失败，部分文件可能已移入恢复目录或仍处于中间状态。",
                        "Automatic recovery or a transaction stopped midway; some files may have been moved into the recovery folder or may still be intermediate.",
                    ),
                    text(
                        "备份位置暂不可确认，请保留当前数据目录，不要手动删除或覆盖文件。",
                        "The backup location can't be confirmed yet. Keep the current data folder and don't delete or overwrite files manually.",
                    ),
                )
            };
            return RecoveryHeadline {
                tone: RecoveryTone::Warning,
                title: text(
                    "恢复中途失败，数据可能处于中间状态",
                    "Recovery was interrupted; data may be intermediate",
                ),
                body,
                reassurance,
            };
        }
        StartupRecoveryDataState::PreviousRootBackedUp {
            backup_directory_name,
        } => {
            let backup_directory_name = backup_directory_name.trim();
            let reassurance = if backup_directory_name.is_empty() {
                text(
                    "备份目录名称暂不可确认，请保留同级备份目录，再重试初始化。",
                    "The backup folder name can't be confirmed yet. Keep the sibling backup folder, then retry initialization.",
                )
            } else {
                text(
                    format!("备份目录：{backup_directory_name}。请先保留该目录，再重试初始化。"),
                    format!(
                        "Backup folder: {backup_directory_name}. Keep it, then retry initialization."
                    ),
                )
            };
            return RecoveryHeadline {
                tone: RecoveryTone::Warning,
                title: text(
                    "原目录已备份，初始化待完成",
                    "Original folder backed up; initialization incomplete",
                ),
                body: text(
                    "原目录已整体移至同级备份目录，但随后初始化新目录失败。",
                    "The original folder was moved to a sibling backup folder, but initializing the new folder then failed.",
                ),
                reassurance,
            };
        }
    }
    let reassurance = text(
        "原始文件未被修改，仍完整保留在数据目录中。",
        "Original files have not been modified and remain intact in the data folder.",
    );
    let Some(inspection) = presentation.inspection.as_ref() else {
        let body = presentation
            .headline_error
            .as_deref()
            .map(str::trim)
            .filter(|message| !message.is_empty())
            .map(|message| SharedString::from(message.to_owned()))
            .unwrap_or_else(|| {
                text(
                    "Kerminal 在检查数据目录时遇到问题。",
                    "Kerminal ran into a problem while checking the data folder.",
                )
            });
        return RecoveryHeadline {
            tone: RecoveryTone::Error,
            title: text(
                "无法完成数据目录检查",
                "Couldn't finish checking the data folder",
            ),
            body,
            reassurance,
        };
    };

    let future_version = inspection
        .blockers
        .iter()
        .any(|blocker| matches!(blocker, DataMigrationBlocker::FutureDataFormat { .. }))
        || inspection.issues.iter().any(|issue| {
            let code = issue.code.to_ascii_lowercase();
            code.contains("future")
        });
    let unsupported_format = inspection
        .blockers
        .iter()
        .any(|blocker| matches!(blocker, DataMigrationBlocker::UnsupportedDataFormat { .. }))
        || inspection.issues.iter().any(|issue| {
            let code = issue.code.to_ascii_lowercase();
            issue.subsystem == DataMigrationSubsystem::FormatMarker && code.contains("unsupported")
        });
    let unknown_root = inspection
        .blockers
        .iter()
        .any(|blocker| matches!(blocker, DataMigrationBlocker::UnknownNonEmptyRoot))
        || inspection
            .issues
            .iter()
            .any(|issue| issue.code.eq_ignore_ascii_case("unknown_non_empty_root"));
    if future_version {
        return RecoveryHeadline {
            tone: RecoveryTone::Warning,
            title: text(
                "数据来自更新版本的 Kerminal",
                "Your data is from a newer version of Kerminal",
            ),
            body: text(
                "当前版本无法安全读取这些数据，因此暂停了启动。",
                "This version can't safely read the data, so startup was paused.",
            ),
            reassurance,
        };
    }
    if unsupported_format {
        return RecoveryHeadline {
            tone: RecoveryTone::Warning,
            title: text(
                "数据格式不受当前版本支持",
                "This data format isn't supported by this version",
            ),
            body: text(
                "Kerminal 无法安全打开这些数据，因此暂停了启动。",
                "Kerminal can't open this data safely, so startup was paused.",
            ),
            reassurance,
        };
    }
    if unknown_root {
        return RecoveryHeadline {
            tone: RecoveryTone::Accent,
            title: text("无法确认这个数据目录", "This data folder can't be verified"),
            body: text(
                "这个目录不是空的，也不是 Kerminal 能识别的数据目录，因此已暂停启动。",
                "This folder isn't empty and isn't a recognized Kerminal data folder, so startup was paused.",
            ),
            reassurance,
        };
    }
    if inspection.recovery_pending {
        return RecoveryHeadline {
            tone: RecoveryTone::Warning,
            title: text("上次恢复尚未完成", "Recovery was interrupted"),
            body: text(
                "Kerminal 可以继续完成上次的恢复步骤。",
                "Kerminal can finish the interrupted recovery steps.",
            ),
            reassurance,
        };
    }
    if !inspection.blockers.is_empty()
        || !inspection.issues.is_empty()
        || inspection.requires_recovery()
    {
        return RecoveryHeadline {
            tone: RecoveryTone::Warning,
            title: text("部分数据文件需要检查", "Some data files need attention"),
            body: text(
                "Kerminal 暂停启动以避免覆盖或改写这些文件。",
                "Kerminal paused startup to avoid overwriting or changing these files.",
            ),
            reassurance,
        };
    }
    RecoveryHeadline {
        tone: RecoveryTone::Accent,
        title: text("需要确认数据目录", "Data folder needs confirmation"),
        body: text(
            "Kerminal 暂停启动以确认数据目录状态。",
            "Kerminal paused startup to confirm the data folder state.",
        ),
        reassurance,
    }
}

/// The title icons correspond precisely to their semantic tones; errors, warnings, and prompts all use corresponding thematic colors.
///
/// @author kongweiguang
pub(crate) fn tone_icon(tone: RecoveryTone) -> IconName {
    match tone {
        RecoveryTone::Error => IconName::ShieldAlert,
        RecoveryTone::Warning => IconName::TriangleAlert,
        RecoveryTone::Accent => IconName::Info,
    }
}

/// The first screen only displays information that users need to know about the current state of the system. Formatting and internal subsystem details are kept in the collapsed diagnostic section.
///
/// @author kongweiguang
pub(crate) fn status_summary(presentation: &StartupRecoveryPresentation) -> SharedString {
    let Some(inspection) = presentation.inspection.as_ref() else {
        return text("目录检查尚未完成", "Folder check is incomplete");
    };
    if inspection.recovery_pending {
        return text(
            "上次恢复尚未完成，可以继续",
            "Previous recovery is unfinished; you can continue",
        );
    }
    if !inspection.blockers.is_empty()
        || !inspection.issues.is_empty()
        || inspection.requires_recovery()
    {
        return if matches!(
            &presentation.data_state,
            StartupRecoveryDataState::Untouched
        ) {
            text(
                "部分数据需要确认，原文件已保留",
                "Some data needs confirmation; original files are preserved",
            )
        } else {
            text(
                "部分数据需要确认，请保留当前目录",
                "Some data needs confirmation; keep the current folder intact",
            )
        };
    }
    text("数据目录需要确认", "Data folder needs confirmation")
}

/// The technical diagnosis of the folded contract retains the format version, migration contract, and affected scope, which can be expanded as needed for troubleshooting purposes.
///
/// @author kongweiguang
pub(crate) fn technical_summary(inspection: &DataMigrationInspection) -> SharedString {
    let mut parts = Vec::new();
    if let Some(format) = inspection.data_format {
        parts.push(text(
            format!("数据格式 {format}"),
            format!("Data format {format}"),
        ));
    }
    if let Some(contract) = inspection.migration_contract {
        parts.push(text(
            format!("迁移契约 {contract}"),
            format!("Migration contract {contract}"),
        ));
    }
    if inspection.recovery_pending {
        parts.push(text("恢复待完成", "Recovery pending"));
    }
    let subsystems = affected_subsystems(inspection);
    if !subsystems.is_empty() {
        let zh = subsystems
            .iter()
            .map(|subsystem| subsystem_label_pair(*subsystem).0)
            .collect::<Vec<_>>()
            .join("、");
        let en = subsystems
            .iter()
            .map(|subsystem| subsystem_label_pair(*subsystem).1)
            .collect::<Vec<_>>()
            .join(", ");
        parts.push(text(format!("受影响：{zh}"), format!("Affected: {en}")));
    }
    if parts.is_empty() {
        parts.push(text("暂无额外技术摘要", "No additional technical summary"));
    }
    parts
        .into_iter()
        .map(|part| part.to_string())
        .collect::<Vec<_>>()
        .join(" · ")
        .into()
}

/// All issues and old blocking records are covered based on their severity. At the same time, the order in which they appear is maintained to ensure stability of the summary.
///
/// @author kongweiguang
fn affected_subsystems(inspection: &DataMigrationInspection) -> Vec<DataMigrationSubsystem> {
    let mut subsystems = Vec::new();
    for issue in &inspection.issues {
        if !subsystems.contains(&issue.subsystem) {
            subsystems.push(issue.subsystem);
        }
    }
    for blocker in &inspection.blockers {
        let subsystem = blocker_subsystem(blocker);
        if !subsystems.contains(&subsystem) {
            subsystems.push(subsystem);
        }
    }
    if inspection.plugin_layout == PluginLayoutReadiness::Blocked
        && !subsystems.contains(&DataMigrationSubsystem::Plugins)
    {
        subsystems.push(DataMigrationSubsystem::Plugins);
    }
    if subsystems.is_empty()
        && inspection.effective_disposition() == StartupDisposition::RecoveryRequired
    {
        subsystems.push(DataMigrationSubsystem::Root);
    }
    subsystems
}

/// Technical details: Merge the list of new issues with the existing blocked fields, eliminating duplicates. This ensures that both types of inputs can be understood by humans.
///
/// @author kongweiguang
pub(crate) fn issue_rows(inspection: &DataMigrationInspection) -> Vec<RecoveryIssueRow> {
    let mut rows = Vec::new();
    for issue in &inspection.issues {
        push_issue_row(
            &mut rows,
            RecoveryIssueRow {
                subsystem: subsystem_label(issue.subsystem),
                description: issue_description(issue),
                relative_path: issue
                    .relative_path
                    .as_deref()
                    .and_then(sanitize_relative_path),
            },
        );
    }
    for blocker in &inspection.blockers {
        push_issue_row(
            &mut rows,
            RecoveryIssueRow {
                subsystem: subsystem_label(blocker_subsystem(blocker)),
                description: blocker_description(blocker),
                relative_path: blocker_relative_path(blocker).and_then(sanitize_relative_path),
            },
        );
    }
    if rows.is_empty() && inspection.plugin_layout == PluginLayoutReadiness::Blocked {
        push_issue_row(
            &mut rows,
            RecoveryIssueRow {
                subsystem: subsystem_label(DataMigrationSubsystem::Plugins),
                description: text(
                    "插件数据布局需要检查，原文件已保留。",
                    "The plugin data layout needs attention; original files are preserved.",
                ),
                relative_path: None,
            },
        );
    }
    if rows.is_empty() && inspection.readiness == DataMigrationReadiness::Blocked {
        push_issue_row(
            &mut rows,
            RecoveryIssueRow {
                subsystem: subsystem_label(DataMigrationSubsystem::Root),
                description: text(
                    "数据目录受到保护，原始文件未被修改。",
                    "The data folder is protected; original files are untouched.",
                ),
                relative_path: None,
            },
        );
    }
    rows
}

/// Only one description and path can be retained at a time, to avoid duplicate entries when both old and new pre-checks result in blocking actions.
///
/// @author kongweiguang
fn push_issue_row(rows: &mut Vec<RecoveryIssueRow>, row: RecoveryIssueRow) {
    if rows.iter().any(|existing| {
        existing.subsystem == row.subsystem
            && existing.description == row.description
            && existing.relative_path == row.relative_path
    }) {
        return;
    }
    rows.push(row);
}

/// Subsystems use a standardized set of product terms. This ensures that both the summary of recovery status and the detailed lists are presented using the same dictionary.
///
/// @author kongweiguang
fn subsystem_label_pair(subsystem: DataMigrationSubsystem) -> (&'static str, &'static str) {
    match subsystem {
        DataMigrationSubsystem::Root => ("数据目录", "Data folder"),
        DataMigrationSubsystem::FormatMarker => ("数据格式标记", "Format marker"),
        DataMigrationSubsystem::Plugins => ("插件", "Plugins"),
        DataMigrationSubsystem::Configuration => ("设置", "Settings"),
        DataMigrationSubsystem::Vault => ("凭据库", "Credential vault"),
        DataMigrationSubsystem::Workspace => ("工作区", "Workspace"),
        DataMigrationSubsystem::WindowState => ("窗口状态", "Window state"),
        DataMigrationSubsystem::OperationalState => ("运维配置", "Operations config"),
        DataMigrationSubsystem::Agents => ("Agent", "Agents"),
        DataMigrationSubsystem::CommandHistory => ("命令历史", "Command history"),
        DataMigrationSubsystem::Sync => ("配置同步", "Config sync"),
    }
}

/// Only the current language tag is returned to the outside world, preventing the caller from having to handle locale settings separately.
///
/// @author kongweiguang
pub(crate) fn subsystem_label(subsystem: DataMigrationSubsystem) -> SharedString {
    let (zh, en) = subsystem_label_pair(subsystem);
    text(zh, en)
}

/// For new codes, readable explanations are provided; for unknown codes, conservative and reassuring explanations are given based on the level of impact. Internal codes are not displayed.
///
/// @author kongweiguang
pub(crate) fn issue_description(issue: &DataMigrationIssue) -> SharedString {
    let code = issue.code.trim().to_ascii_lowercase();
    match code.as_str() {
        "future_data_format" | "future_migration_contract" | "future_version" => text(
            "数据来自更新版本的 Kerminal，原文件未被修改。",
            "The data is from a newer version of Kerminal; original files are untouched.",
        ),
        "unsupported_data_format" | "unsupported_migration_contract" => text(
            "数据格式不受当前版本支持，原文件未被修改。",
            "The data format isn't supported by this version; original files are untouched.",
        ),
        "corrupt_settings" | "settings_corrupt" | "malformed_settings" => text(
            "设置文件格式异常，原文件已保留。",
            "The settings file is malformed; the original is preserved.",
        ),
        "corrupt_command_history" | "command_history_corrupt" => text(
            "命令历史数据库无法读取，原文件已保留。",
            "The command history database couldn't be read; the original is preserved.",
        ),
        "plugin_legacy_residue"
        | "plugin_layout_unsupported"
        | "plugin_layout_state_invalid"
        | "plugin_layout_residual" => text(
            "插件数据需要检查，原文件已保留。",
            "Plugin data needs attention; original files are preserved.",
        ),
        "corrupt_marker" | "format_marker_corrupt" => text(
            "数据格式标记损坏，原文件已保留。",
            "The data format marker is damaged; the original is preserved.",
        ),
        "corrupt_migration_journal" | "orphaned_migration_data" => text(
            "迁移记录不完整，原文件已保留。",
            "The migration journal is incomplete; original files are preserved.",
        ),
        "pending_legacy_transaction" | "legacy_transaction_pending" => text(
            "旧版数据迁移尚未完成，可以继续恢复，原文件未被修改。",
            "The legacy data migration was interrupted and can be resumed; original files are untouched.",
        ),
        "corrupt_legacy_transaction" => text(
            "旧版迁移材料损坏，原文件已保留。",
            "Legacy migration material is damaged; original files are preserved.",
        ),
        "unknown_non_empty_root" => text(
            "目录不是空的，且不是可识别的 Kerminal 数据目录，原文件未被修改。",
            "The folder is non-empty and isn't a recognized Kerminal data folder; original files are untouched.",
        ),
        "managed_data_invalid" | "input_conflict" => text(
            "已有数据文件需要检查，原文件未被修改。",
            "Existing data files need attention; originals are untouched.",
        ),
        "unsupported_workspace_session_schema" | "workspace_session_schema" => text(
            "工作区文件版本不受支持，原文件已保留。",
            "The workspace file version is unsupported; the original is preserved.",
        ),
        "unsupported_command_history_schema" => text(
            "命令历史版本不受支持，原文件已保留。",
            "The command history version is unsupported; the original is preserved.",
        ),
        "configuration_not_migratable" => text(
            "设置文件无法自动迁移，原文件已保留。",
            "Settings couldn't be migrated automatically; originals are preserved.",
        ),
        "agent_workspace_not_migratable" => text(
            "Agent 工作区无法自动迁移，原文件已保留。",
            "The Agent workspace couldn't be migrated automatically; originals are preserved.",
        ),
        "window_state_not_migratable" => text(
            "窗口状态无法自动迁移，原文件已保留。",
            "The window state couldn't be migrated automatically; the original is preserved.",
        ),
        _ => fallback_issue_description(issue),
    }
}

/// For unknown issue codes, only the impacts and consequences related to the affected subsystems should be noted. This helps prevent the original internal code from becoming part of the user’s main documentation.
///
/// @author kongweiguang
fn fallback_issue_description(issue: &DataMigrationIssue) -> SharedString {
    let (zh_subsystem, en_subsystem) = subsystem_label_pair(issue.subsystem);
    match issue.impact {
        RecoveryImpact::RootProtected => text(
            "数据目录受到保护，原始文件未被修改。",
            "The data folder is protected; original files are untouched.",
        ),
        RecoveryImpact::ConfigurationReadOnly => text(
            "设置处于只读恢复状态，原文件已保留。",
            "Settings are in read-only recovery; original files are preserved.",
        ),
        RecoveryImpact::FeatureUnavailable => text(
            format!("{zh_subsystem}暂时不可用，原文件已保留。"),
            format!("{en_subsystem} is temporarily unavailable; original files are preserved."),
        ),
        RecoveryImpact::Notice => text(
            format!("{zh_subsystem}有需要留意的项目，原文件已保留。"),
            format!("{en_subsystem} has an item to review; original files are preserved."),
        ),
    }
}

/// All the blocking items identified by the current format checker have been replaced with explanatory notes. Each branch still retains the information that the original file was not deleted or overwritten.
///
/// @author kongweiguang
pub(crate) fn blocker_description(blocker: &DataMigrationBlocker) -> SharedString {
    match blocker {
        DataMigrationBlocker::MarkerCorrupt => text(
            "数据格式标记损坏，原文件已保留。",
            "The data format marker is damaged; the original is preserved.",
        ),
        DataMigrationBlocker::FutureDataFormat { data_format } => text(
            format!("数据来自更新版本的 Kerminal（数据格式 {data_format}），原文件未被修改。"),
            format!(
                "The data is from a newer version of Kerminal (data format {data_format}); original files are untouched."
            ),
        ),
        DataMigrationBlocker::UnsupportedDataFormat { data_format } => text(
            format!("数据格式 {data_format} 不受当前版本支持，原文件未被修改。"),
            format!(
                "Data format {data_format} isn't supported by this version; original files are untouched."
            ),
        ),
        DataMigrationBlocker::UnknownNonEmptyRoot => text(
            "目录不是空的，且不是可识别的 Kerminal 数据目录，原文件未被修改。",
            "The folder is non-empty and isn't a recognized Kerminal data folder; original files are untouched.",
        ),
        DataMigrationBlocker::ManagedDataInvalid { .. } => text(
            "已有数据文件无法读取或校验，原文件未被修改。",
            "Existing data couldn't be read or verified; originals are untouched.",
        ),
        DataMigrationBlocker::PluginLayoutUnsupportedMaterial => text(
            "发现无法安全识别的插件文件，原文件已保留。",
            "Plugin files that can't be handled safely were found; originals are preserved.",
        ),
        DataMigrationBlocker::PluginLayoutStateInvalid { schema } => match schema {
            Some(schema) => text(
                format!("插件状态版本 {schema} 无效，原文件已保留。"),
                format!("Plugin state schema {schema} is invalid; originals are preserved."),
            ),
            None => text(
                "插件状态无效，原文件已保留。",
                "Plugin state is invalid; originals are preserved.",
            ),
        },
        DataMigrationBlocker::PluginLayoutResidualMaterial => text(
            "发现归属不明确的插件恢复材料，原文件已保留。",
            "Unclassified plugin recovery material was found; originals are preserved.",
        ),
    }
}

/// The subsystems involved in the blocking process are classified according to controlled categories. The path is used only for distinguishing between different settings, workpaces, and other existing areas.
///
/// @author kongweiguang
fn blocker_subsystem(blocker: &DataMigrationBlocker) -> DataMigrationSubsystem {
    match blocker {
        DataMigrationBlocker::MarkerCorrupt
        | DataMigrationBlocker::FutureDataFormat { .. }
        | DataMigrationBlocker::UnsupportedDataFormat { .. } => {
            DataMigrationSubsystem::FormatMarker
        }
        DataMigrationBlocker::UnknownNonEmptyRoot => DataMigrationSubsystem::Root,
        DataMigrationBlocker::ManagedDataInvalid { relative_path } => {
            subsystem_for_path(relative_path).unwrap_or(DataMigrationSubsystem::Root)
        }
        DataMigrationBlocker::PluginLayoutUnsupportedMaterial
        | DataMigrationBlocker::PluginLayoutStateInvalid { .. }
        | DataMigrationBlocker::PluginLayoutResidualMaterial => DataMigrationSubsystem::Plugins,
    }
}

/// The controlled relative path is used only for selecting which categories to display. If no category can be assigned, the item will be placed in the data directory itself.
///
/// @author kongweiguang
fn subsystem_for_path(relative_path: &str) -> Option<DataMigrationSubsystem> {
    let normalized = relative_path.replace('\\', "/").trim().to_ascii_lowercase();
    if normalized.starts_with("plugins/") || normalized == "plugins" {
        Some(DataMigrationSubsystem::Plugins)
    } else if normalized.starts_with("profiles/")
        || normalized.starts_with("hosts/")
        || normalized.starts_with("snippets/")
        || normalized.starts_with("workflows/")
        || normalized == "settings.toml"
        || normalized.starts_with("settings")
        || normalized.starts_with("config")
    {
        Some(DataMigrationSubsystem::Configuration)
    } else if normalized.contains("vault") {
        Some(DataMigrationSubsystem::Vault)
    } else if normalized.contains("workspace") {
        Some(DataMigrationSubsystem::Workspace)
    } else if normalized.contains("command") || normalized.contains("history") {
        Some(DataMigrationSubsystem::CommandHistory)
    } else if normalized.contains("window") {
        Some(DataMigrationSubsystem::WindowState)
    } else if normalized.contains("agent") {
        Some(DataMigrationSubsystem::Agents)
    } else if normalized.contains("sync") {
        Some(DataMigrationSubsystem::Sync)
    } else if normalized.contains("operation") || normalized.contains("forward") {
        Some(DataMigrationSubsystem::OperationalState)
    } else {
        None
    }
}

/// Only a few blocking items use relative paths; the rest return None, indicating that no fake locations are created.
///
/// @author kongweiguang
fn blocker_relative_path(blocker: &DataMigrationBlocker) -> Option<&str> {
    match blocker {
        DataMigrationBlocker::ManagedDataInvalid { relative_path } => Some(relative_path),
        _ => None,
    }
}

/// Rejects absolute paths, drive letters, and parent directory references. Only the relative paths within the data root are displayed to users.
///
/// @author kongweiguang
pub(crate) fn sanitize_relative_path(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed.contains(':')
        || trimmed.chars().any(char::is_control)
    {
        return None;
    }
    let components = trimmed
        .split(['/', '\\'])
        .filter(|component| !component.is_empty())
        .collect::<Vec<_>>();
    if components.is_empty()
        || components
            .iter()
            .any(|component| matches!(*component, "." | ".."))
    {
        return None;
    }
    Some(components.join("/"))
}
