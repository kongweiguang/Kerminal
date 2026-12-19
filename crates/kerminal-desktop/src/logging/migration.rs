//! 数据迁移结果的脱敏日志投影。
//!
//! 只消费应用层回执中的计数、子系统枚举和稳定原因码，绝不读取或输出用户文件正文、凭据及完整路径。
//!
//! @author kongweiguang

use kerminal_application::data_migration::{DataMigrationReport, DataMigrationSubsystem};

const SAFE_SUBSYSTEMS: &[&str] = &[
    "root",
    "format_marker",
    "migration_journal",
    "legacy_transaction",
    "plugins",
    "configuration",
    "vault",
    "workspace",
    "window_state",
    "operational_state",
    "agents",
    "command_history",
    "sync",
];

#[derive(Clone, Copy)]
struct MigrationLogCounts {
    changed_file_count: u64,
    resumed_count: u64,
    backup_count: u64,
    recovery_item_count: u64,
    recovery_directory_count: u64,
    isolated_workspace_count: u64,
    previous_root_backup_count: u64,
}

impl MigrationLogCounts {
    /// 只从回执提取数量，路径、备份名、正文和凭据永远不进入日志投影。
    /// 新版备份列表已包含旧单路径字段指向的最后一份，计数时不能把同一份备份重复计算。
    fn from_report(report: &DataMigrationReport) -> Self {
        let summary = report.recovery_summary.as_ref();
        Self {
            changed_file_count: log_count(report.changed_file_count),
            resumed_count: if report.resumed { 1 } else { 0 },
            backup_count: log_count(if report.backup_relative_paths.is_empty() {
                usize::from(report.backup_relative_path.is_some())
            } else {
                report.backup_relative_paths.len()
            }),
            recovery_item_count: summary.map_or(0, |summary| log_count(summary.items.len())),
            recovery_directory_count: bool_count(summary.is_some_and(|summary| {
                summary
                    .recovery_dir_relative_path
                    .as_deref()
                    .is_some_and(|path| !path.trim().is_empty())
            })),
            isolated_workspace_count: bool_count(
                summary.is_some_and(|summary| summary.isolated_workspace),
            ),
            previous_root_backup_count: bool_count(summary.is_some_and(|summary| {
                summary
                    .previous_root_backup_name
                    .as_deref()
                    .is_some_and(|name| !name.trim().is_empty())
            })),
        }
    }

    fn has_recovery(self) -> bool {
        self.recovery_item_count > 0
            || self.recovery_directory_count > 0
            || self.isolated_workspace_count > 0
            || self.previous_root_backup_count > 0
            || self.backup_count > 0
    }
}

/// 将布尔事实投影为仅供计数的 0/1，避免日志格式器记录任意布尔 Debug 内容。
fn bool_count(value: bool) -> u64 {
    if value { 1 } else { 0 }
}

/// 将整数计数统一收敛到日志字段类型；超出表示范围时保留饱和值而不是 panic。
fn log_count(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

/// 迁移完成后只输出脱敏统计；文件日志不可用时使用相同的固定字段回退到 stderr。
///
/// @author kongweiguang
#[allow(dead_code)] // 无窗口 MCP 编译共享日志模块，但只有桌面主程序输出迁移摘要。
pub(crate) fn report_migration(report: &DataMigrationReport, tracing_ready: bool) {
    let counts = MigrationLogCounts::from_report(report);
    let summary = report.recovery_summary.as_ref();
    if tracing_ready {
        if counts.has_recovery() {
            tracing::warn!(
                event = "DATA_MIGRATION_RECOVERY_SUMMARY",
                changed_file_count = counts.changed_file_count,
                resumed_count = counts.resumed_count,
                backup_count = counts.backup_count,
                recovery_item_count = counts.recovery_item_count,
                recovery_directory_count = counts.recovery_directory_count,
                isolated_workspace_count = counts.isolated_workspace_count,
                previous_root_backup_count = counts.previous_root_backup_count,
            );
        } else {
            tracing::info!(
                event = "DATA_MIGRATION_SUMMARY",
                changed_file_count = counts.changed_file_count,
                resumed_count = counts.resumed_count,
                backup_count = counts.backup_count,
                recovery_item_count = counts.recovery_item_count,
                recovery_directory_count = counts.recovery_directory_count,
                isolated_workspace_count = counts.isolated_workspace_count,
                previous_root_backup_count = counts.previous_root_backup_count,
            );
        }
        if let Some(summary) = summary {
            for item in &summary.items {
                tracing::warn!(
                    event = "DATA_MIGRATION_RECOVERY_ITEM",
                    subsystem = migration_subsystem_code(item.subsystem),
                    reason_code = sanitize_reason_code(&item.reason_code),
                );
            }
        }
        return;
    }

    let event = if counts.has_recovery() {
        "DATA_MIGRATION_RECOVERY_SUMMARY"
    } else {
        "DATA_MIGRATION_SUMMARY"
    };
    eprintln!(
        "{event} changed_file_count={} resumed_count={} backup_count={} recovery_item_count={} recovery_directory_count={} isolated_workspace_count={} previous_root_backup_count={}",
        counts.changed_file_count,
        counts.resumed_count,
        counts.backup_count,
        counts.recovery_item_count,
        counts.recovery_directory_count,
        counts.isolated_workspace_count,
        counts.previous_root_backup_count,
    );
    if let Some(summary) = summary {
        for item in &summary.items {
            eprintln!(
                "DATA_MIGRATION_RECOVERY_ITEM subsystem={} reason_code={}",
                migration_subsystem_code(item.subsystem),
                sanitize_reason_code(&item.reason_code),
            );
        }
    }
}

/// 子系统枚举映射到固定 ASCII 码，避免 Debug 格式或调用方字符串扩大日志边界。
fn migration_subsystem_code(subsystem: DataMigrationSubsystem) -> &'static str {
    match subsystem {
        DataMigrationSubsystem::Root => "root",
        DataMigrationSubsystem::FormatMarker => "format_marker",
        DataMigrationSubsystem::MigrationJournal => "migration_journal",
        DataMigrationSubsystem::LegacyTransaction => "legacy_transaction",
        DataMigrationSubsystem::Plugins => "plugins",
        DataMigrationSubsystem::Configuration => "configuration",
        DataMigrationSubsystem::Vault => "vault",
        DataMigrationSubsystem::Workspace => "workspace",
        DataMigrationSubsystem::WindowState => "window_state",
        DataMigrationSubsystem::OperationalState => "operational_state",
        DataMigrationSubsystem::Agents => "agents",
        DataMigrationSubsystem::CommandHistory => "command_history",
        DataMigrationSubsystem::Sync => "sync",
    }
}

/// 供父级脱敏 formatter 复用的子系统白名单判定。
pub(crate) fn is_safe_subsystem(value: &str) -> bool {
    SAFE_SUBSYSTEMS.contains(&value)
}

/// reason_code 只接受短稳定 token；路径、空白、控制符和超长内容统一替换为 invalid。
fn sanitize_reason_code(value: &str) -> &str {
    let value = value.trim();
    if is_safe_reason_code(value) {
        value
    } else {
        "invalid"
    }
}

/// 供父级脱敏 formatter 复用的原因码白名单判定。
pub(crate) fn is_safe_reason_code(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}
