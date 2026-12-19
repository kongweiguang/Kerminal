//! 启动恢复窗口与工作台自愈提示的纯展示投影。
//!
//! 只把受控 DTO 转成人类可读的双语说明，不访问文件系统，也不推导新的恢复策略。
//!
//! @author kongweiguang

use gpui_kit::{SharedString, assets::IconName};
use kerminal_application::data_migration::{
    DataMigrationBlocker, DataMigrationInspection, DataMigrationIssue, DataMigrationReadiness,
    DataMigrationSubsystem, PluginLayoutReadiness, RecoveryAction, RecoveryImpact,
    StartupDisposition, StartupRecoverySummary,
};

use crate::locale::text;

use super::{
    StartupRecoveryBackupTarget, StartupRecoveryBusyState, StartupRecoveryDataState,
    StartupRecoveryPresentation,
};

/// 恢复窗口标题区的语义语气；颜色只从当前主题令牌解析。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RecoveryTone {
    Error,
    Warning,
    Accent,
}

/// 恢复窗口头部的人话说明；正文与保留声明分开渲染，避免把技术错误码当标题。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RecoveryHeadline {
    pub tone: RecoveryTone,
    pub title: SharedString,
    pub body: SharedString,
    pub reassurance: SharedString,
}

/// 技术详情中的一条结构化问题；路径始终经过相对路径净化。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RecoveryIssueRow {
    pub subsystem: SharedString,
    pub description: SharedString,
    pub relative_path: Option<String>,
}

/// 工作台自愈提示的展示投影，不持有任何文件系统或窗口能力。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WorkbenchRecoveryNotice {
    pub lines: Vec<SharedString>,
    pub degraded: Option<SharedString>,
    pub backup_name: Option<String>,
    pub backup_target: Option<StartupRecoveryBackupTarget>,
}

/// 将恢复动作映射为界面短标签；打开确认步骤的动作保留单字符省略号。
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

/// 每个动作绑定固定 Lucide 图标；加载时同一图标槽位替换为旋转指示器，避免按钮宽度跳动。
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

/// 动作对应的忙状态；目录、复制与退出不占用恢复事务忙态。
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

/// 主按钮完全服从应用层推荐动作；仅在备份策略被宿主禁止时回退到下一个可用安全动作。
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

/// 次级动作保持稳定顺序：退出、重新检查，再提供未成为主按钮的安全出口。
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

/// 备份策略由宿主根据根目录归属校验；未确认归属时不提供备份重置入口。
///
/// @author kongweiguang
fn action_is_allowed(action: RecoveryAction, presentation: &StartupRecoveryPresentation) -> bool {
    match action {
        RecoveryAction::OpenIsolatedWorkspace => presentation.allow_isolated_workspace,
        RecoveryAction::BackupAndInitialize => presentation.allow_backup_and_initialize,
        _ => true,
    }
}

/// 独立目录由宿主策略直接开放，不受预检清单漏列影响；其余动作仍遵循预检声明。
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

/// 从受控摘要解析桌面宿主应打开的备份目标；备份重置优先指向同级旧根备份。
///
/// @author kongweiguang
pub(crate) fn backup_target(
    summary: &StartupRecoverySummary,
) -> Option<StartupRecoveryBackupTarget> {
    if let Some(name) = summary
        .previous_root_backup_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        return Some(StartupRecoveryBackupTarget::PreviousRootBackup(
            name.to_owned(),
        ));
    }
    summary
        .recovery_dir_relative_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(|path| StartupRecoveryBackupTarget::RecoveryDirectory(path.to_owned()))
}

/// 恢复窗口标题区文案；只有 `Untouched` 才声明原始文件未被修改，不把内部代码放进标题。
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

    let future_version = inspection.blockers.iter().any(|blocker| {
        matches!(
            blocker,
            DataMigrationBlocker::FutureDataFormat { .. }
                | DataMigrationBlocker::FutureMigrationContract { .. }
        )
    }) || inspection.issues.iter().any(|issue| {
        let code = issue.code.to_ascii_lowercase();
        code.contains("future")
    });
    let unsupported_format = inspection.blockers.iter().any(|blocker| {
        matches!(
            blocker,
            DataMigrationBlocker::UnsupportedDataFormat { .. }
                | DataMigrationBlocker::UnsupportedMigrationContract { .. }
        )
    }) || inspection.issues.iter().any(|issue| {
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
    let plugin_layout = inspection.plugin_layout == PluginLayoutReadiness::Blocked
        || inspection.blockers.iter().any(|blocker| {
            matches!(
                blocker,
                DataMigrationBlocker::PluginLayoutUnsupportedMaterial
                    | DataMigrationBlocker::PluginLayoutStateInvalid { .. }
                    | DataMigrationBlocker::PluginLayoutResidualMaterial
            )
        })
        || inspection
            .issues
            .iter()
            .any(|issue| issue.subsystem == DataMigrationSubsystem::Plugins);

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
    if plugin_layout {
        return RecoveryHeadline {
            tone: RecoveryTone::Warning,
            title: text("插件数据需要检查", "Plugin data needs attention"),
            body: text(
                "部分插件文件无法安全迁移或归属不明确，Kerminal 已暂停启动。",
                "Some plugin files can't be migrated safely or have unclear ownership, so startup was paused.",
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

/// 标题图标与语义语气一一对应；错误、警告与提示各自使用主题语义色。
///
/// @author kongweiguang
pub(crate) fn tone_icon(tone: RecoveryTone) -> IconName {
    match tone {
        RecoveryTone::Error => IconName::ShieldAlert,
        RecoveryTone::Warning => IconName::TriangleAlert,
        RecoveryTone::Accent => IconName::Info,
    }
}

/// 状态摘要只使用人类可读的格式编号与受影响子系统，不暴露内部错误码。
///
/// @author kongweiguang
pub(crate) fn status_summary(presentation: &StartupRecoveryPresentation) -> SharedString {
    let Some(inspection) = presentation.inspection.as_ref() else {
        return text("检查未完成", "Check incomplete");
    };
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
        parts.push(text("需要检查", "Needs review"));
    }
    parts
        .into_iter()
        .map(|part| part.to_string())
        .collect::<Vec<_>>()
        .join(" · ")
        .into()
}

/// 按严重度覆盖全部问题与旧阻断字段，同时保持首次出现顺序以稳定摘要。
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

/// 技术详情把新问题列表与旧阻断字段合并去重，确保两类输入都能被人话解释。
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

/// 同一描述与路径只保留一条，避免新旧预检同时携带阻断时重复堆叠。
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

/// 子系统使用统一产品术语，和状态摘要、详情列表、工作台降级提示共用同一词典。
///
/// @author kongweiguang
fn subsystem_label_pair(subsystem: DataMigrationSubsystem) -> (&'static str, &'static str) {
    match subsystem {
        DataMigrationSubsystem::Root => ("数据目录", "Data folder"),
        DataMigrationSubsystem::FormatMarker => ("数据格式标记", "Format marker"),
        DataMigrationSubsystem::MigrationJournal => ("迁移记录", "Migration journal"),
        DataMigrationSubsystem::LegacyTransaction => ("旧版数据迁移", "Legacy migration"),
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

/// 对外只返回当前语言标签，避免调用方各自判断 locale。
///
/// @author kongweiguang
pub(crate) fn subsystem_label(subsystem: DataMigrationSubsystem) -> SharedString {
    let (zh, en) = subsystem_label_pair(subsystem);
    text(zh, en)
}

/// 新问题码翻译为可读说明；未知码按影响等级给出保守、安抚性的解释，不回显内部码。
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

/// 未知问题码只按影响与子系统说明后果，避免原始内部码成为用户主文案。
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

/// 旧阻断字段全部映射为安抚性说明；每个分支都保留原文件未被删除或覆盖的事实。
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
        DataMigrationBlocker::FutureMigrationContract { migration_contract } => text(
            format!(
                "数据来自更新版本的 Kerminal（迁移契约 {migration_contract}），原文件未被修改。"
            ),
            format!(
                "The data is from a newer version of Kerminal (migration contract {migration_contract}); original files are untouched."
            ),
        ),
        DataMigrationBlocker::UnsupportedMigrationContract { migration_contract } => text(
            format!("迁移契约 {migration_contract} 不受当前版本支持，原文件未被修改。"),
            format!(
                "Migration contract {migration_contract} isn't supported by this version; original files are untouched."
            ),
        ),
        DataMigrationBlocker::UnknownNonEmptyRoot => text(
            "目录不是空的，且不是可识别的 Kerminal 数据目录，原文件未被修改。",
            "The folder is non-empty and isn't a recognized Kerminal data folder; original files are untouched.",
        ),
        DataMigrationBlocker::PendingLegacyTransaction { .. } => text(
            "上次旧版数据迁移尚未完成，可以继续恢复，原文件未被修改。",
            "The last legacy data migration was interrupted and can be resumed; original files are untouched.",
        ),
        DataMigrationBlocker::CorruptLegacyTransaction { .. } => text(
            "旧版迁移材料损坏，原文件已保留。",
            "Legacy migration material is damaged; the original is preserved.",
        ),
        DataMigrationBlocker::CorruptMigrationJournal => text(
            "迁移记录损坏，原文件已保留。",
            "The migration journal is damaged; original files are preserved.",
        ),
        DataMigrationBlocker::InputConflict { .. } => text(
            "已有文件与迁移目标冲突，原文件未被修改。",
            "An existing file conflicts with the migration target; originals are untouched.",
        ),
        DataMigrationBlocker::ManagedDataInvalid { .. } => text(
            "已有数据文件无法读取或校验，原文件未被修改。",
            "Existing data couldn't be read or verified; originals are untouched.",
        ),
        DataMigrationBlocker::ConfigurationNotMigratable => text(
            "设置文件无法自动迁移，原文件已保留。",
            "Settings couldn't be migrated automatically; originals are preserved.",
        ),
        DataMigrationBlocker::AgentWorkspaceNotMigratable => text(
            "Agent 工作区无法自动迁移，原文件已保留。",
            "The Agent workspace couldn't be migrated automatically; originals are preserved.",
        ),
        DataMigrationBlocker::WindowStateNotMigratable => text(
            "窗口状态无法自动迁移，原文件已保留。",
            "The window state couldn't be migrated automatically; the original is preserved.",
        ),
        DataMigrationBlocker::UnsupportedWorkspaceSessionSchema { version } => match version {
            Some(version) => text(
                format!("工作区文件版本 v{version} 不受支持，原文件已保留。"),
                format!(
                    "Workspace file version v{version} is unsupported; the original is preserved."
                ),
            ),
            None => text(
                "工作区文件结构无效，原文件已保留。",
                "The workspace file structure is invalid; the original is preserved.",
            ),
        },
        DataMigrationBlocker::UnsupportedCommandHistorySchema { schema_version } => text(
            format!("命令历史版本 {schema_version} 不受支持，原文件已保留。"),
            format!(
                "Command history schema {schema_version} is unsupported; the original is preserved."
            ),
        ),
        DataMigrationBlocker::CorruptCommandHistoryDatabase => text(
            "命令历史数据库损坏，原文件已保留。",
            "The command history database is damaged; the original is preserved.",
        ),
        DataMigrationBlocker::OrphanedMigrationData => text(
            "发现未完成的迁移残留，原文件已保留。",
            "Incomplete migration leftovers were found; original files are preserved.",
        ),
        DataMigrationBlocker::PluginLayoutUnsupportedMaterial => text(
            "发现无法安全迁移的插件文件，原文件已保留。",
            "Plugin files that can't be migrated safely were found; originals are preserved.",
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

/// 阻断所属子系统按受控分类推导，路径只用于区分设置、工作区等已有领域。
///
/// @author kongweiguang
fn blocker_subsystem(blocker: &DataMigrationBlocker) -> DataMigrationSubsystem {
    match blocker {
        DataMigrationBlocker::MarkerCorrupt
        | DataMigrationBlocker::FutureDataFormat { .. }
        | DataMigrationBlocker::UnsupportedDataFormat { .. }
        | DataMigrationBlocker::FutureMigrationContract { .. }
        | DataMigrationBlocker::UnsupportedMigrationContract { .. } => {
            DataMigrationSubsystem::FormatMarker
        }
        DataMigrationBlocker::UnknownNonEmptyRoot => DataMigrationSubsystem::Root,
        DataMigrationBlocker::PendingLegacyTransaction { .. }
        | DataMigrationBlocker::CorruptLegacyTransaction { .. } => {
            DataMigrationSubsystem::LegacyTransaction
        }
        DataMigrationBlocker::CorruptMigrationJournal
        | DataMigrationBlocker::OrphanedMigrationData => DataMigrationSubsystem::MigrationJournal,
        DataMigrationBlocker::InputConflict { relative_path }
        | DataMigrationBlocker::ManagedDataInvalid { relative_path } => {
            subsystem_for_path(relative_path).unwrap_or(DataMigrationSubsystem::Root)
        }
        DataMigrationBlocker::ConfigurationNotMigratable => DataMigrationSubsystem::Configuration,
        DataMigrationBlocker::AgentWorkspaceNotMigratable => DataMigrationSubsystem::Agents,
        DataMigrationBlocker::WindowStateNotMigratable => DataMigrationSubsystem::WindowState,
        DataMigrationBlocker::UnsupportedWorkspaceSessionSchema { .. } => {
            DataMigrationSubsystem::Workspace
        }
        DataMigrationBlocker::UnsupportedCommandHistorySchema { .. }
        | DataMigrationBlocker::CorruptCommandHistoryDatabase => {
            DataMigrationSubsystem::CommandHistory
        }
        DataMigrationBlocker::PluginLayoutUnsupportedMaterial
        | DataMigrationBlocker::PluginLayoutStateInvalid { .. }
        | DataMigrationBlocker::PluginLayoutResidualMaterial => DataMigrationSubsystem::Plugins,
    }
}

/// 受控相对路径只用于选择展示分类；无法归类时归入数据目录本身。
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
    } else if normalized.contains("legacy") || normalized.contains("transaction") {
        Some(DataMigrationSubsystem::LegacyTransaction)
    } else if normalized.contains("journal") || normalized.contains("migration") {
        Some(DataMigrationSubsystem::MigrationJournal)
    } else {
        None
    }
}

/// 仅少数旧阻断携带相对路径，其余返回 None 不伪造位置。
///
/// @author kongweiguang
fn blocker_relative_path(blocker: &DataMigrationBlocker) -> Option<&str> {
    match blocker {
        DataMigrationBlocker::PendingLegacyTransaction { relative_path }
        | DataMigrationBlocker::CorruptLegacyTransaction { relative_path }
        | DataMigrationBlocker::InputConflict { relative_path }
        | DataMigrationBlocker::ManagedDataInvalid { relative_path } => Some(relative_path),
        _ => None,
    }
}

/// 拒绝绝对路径、盘符与父目录逃逸，只把数据根内受控相对路径展示给用户。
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

/// 工作台自愈提示把隔离、独立目录、备份重启与降级子系统合并为一条安静摘要。
///
/// @author kongweiguang
pub(crate) fn workbench_notice(summary: &StartupRecoverySummary) -> WorkbenchRecoveryNotice {
    let mut lines = Vec::new();
    if summary
        .previous_root_backup_name
        .as_deref()
        .is_some_and(|name| !name.trim().is_empty())
    {
        lines.push(text(
            "已备份原数据并初始化全新工作区",
            "Original data was backed up and a fresh workspace was initialized",
        ));
    }
    if summary.isolated_workspace {
        lines.push(text(
            "已使用独立数据目录启动，原有目录保持原位。",
            "Started with a separate data folder; the original folder remains in place.",
        ));
    }
    if !summary.items.is_empty() {
        let count = summary.items.len();
        lines.push(text(
            format!("已自动隔离 {count} 个异常文件，原文件已安全保留"),
            if count == 1 {
                "Quarantined 1 abnormal file; the original is safely preserved".to_owned()
            } else {
                format!("Quarantined {count} abnormal files; originals are safely preserved")
            },
        ));
    }
    let mut degraded = if summary.degraded_subsystems.is_empty() {
        None
    } else if summary.uses_builtin_plugins_only() && summary.degraded_subsystems.len() == 1 {
        Some(text(
            "外部插件已停用，仅使用内置插件",
            "External plugins are disabled; built-in plugins only",
        ))
    } else {
        let zh = summary
            .degraded_subsystems
            .iter()
            .map(|subsystem| subsystem_label_pair(*subsystem).0)
            .collect::<Vec<_>>()
            .join("、");
        let en = summary
            .degraded_subsystems
            .iter()
            .map(|subsystem| subsystem_label_pair(*subsystem).1)
            .collect::<Vec<_>>()
            .join(", ");
        Some(text(
            format!("部分功能已降级：{zh}"),
            format!("Some features are degraded: {en}"),
        ))
    };
    if lines.is_empty() {
        if let Some(degraded_line) = degraded.take() {
            lines.push(degraded_line);
        } else {
            lines.push(text(
                "已自动恢复启动数据",
                "Startup data was recovered automatically",
            ));
        }
    }
    let backup_name = summary
        .previous_root_backup_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    WorkbenchRecoveryNotice {
        lines,
        degraded,
        backup_name,
        backup_target: backup_target(summary),
    }
}
