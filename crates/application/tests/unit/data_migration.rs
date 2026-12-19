//! Data migration DTO serialization contract.
//!
//! @author kongweiguang

use std::{path::PathBuf, sync::Arc};

use crate::{
    AppError, AppResult,
    data_migration::{
        BackupAndInitializeReport, DataMigrationBlocker, DataMigrationInspection,
        DataMigrationIssue, DataMigrationOutcome, DataMigrationReadiness, DataMigrationReport,
        DataMigrationRepository, DataMigrationService, DataMigrationSubsystem,
        IsolatedWorkspaceReport, PluginLayoutReadiness, RecoveredItem, RecoveryAction,
        RecoveryImpact, StartupDisposition, StartupRecoverySummary,
    },
};

#[test]
/// 固定安全阻断码的字段序列化，避免桌面 API 把 snake_case 泄漏成另一份契约。
fn blocker_fields_serialize_as_camel_case() {
    let blocker = DataMigrationBlocker::UnsupportedCommandHistorySchema { schema_version: 2 };
    let value = serde_json::to_value(blocker).expect("blocker DTO must serialize");
    assert_eq!(
        value,
        serde_json::json!({
            "kind": "unsupportedCommandHistorySchema",
            "schemaVersion": 2
        })
    );
}

#[test]
/// 限定旧恢复材料提示只带受控相对路径，不序列化本机绝对根路径。
fn blocker_paths_serialize_as_camel_case() {
    let blocker = DataMigrationBlocker::PendingLegacyTransaction {
        relative_path: ".storage-transactions/profile-default.json".to_owned(),
    };
    let value = serde_json::to_value(blocker).expect("blocker DTO must serialize");
    assert_eq!(
        value,
        serde_json::json!({
            "kind": "pendingLegacyTransaction",
            "relativePath": ".storage-transactions/profile-default.json"
        })
    );
}

/// 构造当前格式、无任何问题的基线预检，供各策略测试只覆盖需要验证的字段。
fn current_inspection() -> DataMigrationInspection {
    DataMigrationInspection {
        readiness: DataMigrationReadiness::Current,
        data_format: Some(4),
        migration_contract: Some(5),
        blockers: Vec::new(),
        notices: Vec::new(),
        recovery_pending: false,
        plugin_layout: PluginLayoutReadiness::Current,
        disposition: StartupDisposition::Ready,
        issues: Vec::new(),
        available_actions: Vec::new(),
    }
}

/// 构造最小幂等回执，避免仓储桩重复展开字段。
fn already_current_report() -> DataMigrationReport {
    DataMigrationReport {
        outcome: DataMigrationOutcome::AlreadyCurrent,
        changed_file_count: 0,
        resumed: false,
        backup_relative_path: None,
        backup_relative_paths: Vec::new(),
        plugin_layout: None,
        recovery_summary: None,
    }
}

#[test]
/// 新增启动评估枚举和问题 DTO 使用稳定 camelCase 形状，且可选诊断字段缺省时不膨胀。
fn startup_assessment_contracts_serialize_as_camel_case() {
    let issue = DataMigrationIssue {
        code: "corrupt_command_history".to_owned(),
        subsystem: DataMigrationSubsystem::CommandHistory,
        impact: RecoveryImpact::FeatureUnavailable,
        relative_path: Some("data/command.sqlite".to_owned()),
        auto_recoverable: true,
        detail: Some("schema version 99".to_owned()),
        suggested_actions: vec![RecoveryAction::Retry, RecoveryAction::OpenDataDirectory],
    };
    let value = serde_json::to_value(&issue).expect("issue DTO must serialize");
    assert_eq!(
        value,
        serde_json::json!({
            "code": "corrupt_command_history",
            "subsystem": "commandHistory",
            "impact": "featureUnavailable",
            "relativePath": "data/command.sqlite",
            "autoRecoverable": true,
            "detail": "schema version 99",
            "suggestedActions": ["retry", "openDataDirectory"]
        })
    );
    let minimal = DataMigrationIssue {
        code: "plugin_legacy_residue".to_owned(),
        subsystem: DataMigrationSubsystem::Plugins,
        impact: RecoveryImpact::Notice,
        relative_path: None,
        auto_recoverable: true,
        detail: None,
        suggested_actions: Vec::new(),
    };
    let value = serde_json::to_value(minimal).expect("minimal issue DTO must serialize");
    assert!(value.get("relativePath").is_none());
    assert!(value.get("detail").is_none());
    assert!(value.get("suggestedActions").is_none());
    assert_eq!(
        serde_json::to_value(StartupDisposition::MaintenanceRequired).expect("disposition"),
        serde_json::json!("maintenanceRequired")
    );
    assert_eq!(
        serde_json::to_value(RecoveryImpact::ConfigurationReadOnly).expect("impact"),
        serde_json::json!("configurationReadOnly")
    );
    assert_eq!(
        serde_json::to_value(DataMigrationSubsystem::OperationalState).expect("subsystem"),
        serde_json::json!("operationalState")
    );
    assert_eq!(
        serde_json::to_value(RecoveryAction::OpenIsolatedWorkspace).expect("action"),
        serde_json::json!("openIsolatedWorkspace")
    );
}

#[test]
/// 旧预检与迁移回执 JSON 不含新增字段时仍可解码，且空新增字段不会改写旧 JSON 形状。
fn old_inspection_and_report_json_remain_decodable() {
    let old_inspection = r#"{
        "readiness": "blocked",
        "dataFormat": null,
        "migrationContract": null,
        "blockers": [{"kind": "futureDataFormat", "dataFormat": 9}],
        "notices": [],
        "recoveryPending": false
    }"#;
    let inspection: DataMigrationInspection =
        serde_json::from_str(old_inspection).expect("旧预检可解码");
    assert_eq!(inspection.disposition, StartupDisposition::Ready);
    assert!(inspection.issues.is_empty());
    assert!(inspection.available_actions.is_empty());
    assert_eq!(inspection.plugin_layout, PluginLayoutReadiness::Fresh);
    assert_eq!(
        inspection.effective_disposition(),
        StartupDisposition::RecoveryRequired
    );
    assert!(inspection.requires_recovery());
    assert!(inspection.is_blocked());

    let old_report = r#"{"outcome":"alreadyCurrent","changedFileCount":0,"resumed":false,"backupRelativePath":null}"#;
    let report: DataMigrationReport = serde_json::from_str(old_report).expect("旧回执可解码");
    assert!(report.recovery_summary.is_none());
    let encoded = serde_json::to_value(&report).expect("旧回执可编码");
    assert!(encoded.get("recoverySummary").is_none());
    assert!(encoded.get("disposition").is_none());
}

#[test]
/// 启动分流由单一 helper 统一推导：就绪、自动维护与受保护恢复窗口互不混淆。
fn effective_disposition_covers_startup_paths() {
    let ready = current_inspection();
    assert_eq!(ready.effective_disposition(), StartupDisposition::Ready);
    assert!(!ready.requires_recovery());
    assert!(!ready.is_blocked());
    assert_eq!(ready.recommended_primary_action(), RecoveryAction::Retry);

    let mut fresh = current_inspection();
    fresh.readiness = DataMigrationReadiness::Fresh;
    assert_eq!(
        fresh.effective_disposition(),
        StartupDisposition::MaintenanceRequired
    );
    assert!(!fresh.requires_recovery());

    let mut legacy = current_inspection();
    legacy.readiness = DataMigrationReadiness::Legacy;
    assert_eq!(
        legacy.effective_disposition(),
        StartupDisposition::MaintenanceRequired
    );

    let mut pending = current_inspection();
    pending.readiness = DataMigrationReadiness::Legacy;
    pending.recovery_pending = true;
    assert_eq!(
        pending.effective_disposition(),
        StartupDisposition::MaintenanceRequired
    );
    assert_eq!(
        pending.recommended_primary_action(),
        RecoveryAction::ResumeTransaction
    );

    let mut blocked = current_inspection();
    blocked.readiness = DataMigrationReadiness::Blocked;
    blocked
        .blockers
        .push(DataMigrationBlocker::FutureDataFormat { data_format: 9 });
    assert_eq!(
        blocked.effective_disposition(),
        StartupDisposition::RecoveryRequired
    );
    assert!(blocked.requires_recovery());
    assert!(blocked.is_blocked());
    assert_eq!(
        blocked.recommended_primary_action(),
        RecoveryAction::OpenDataDirectory
    );

    let mut plugin_blocked = current_inspection();
    plugin_blocked.plugin_layout = PluginLayoutReadiness::Blocked;
    assert_eq!(
        plugin_blocked.effective_disposition(),
        StartupDisposition::MaintenanceRequired
    );
    assert!(!plugin_blocked.requires_recovery());

    let mut explicit_maintenance = current_inspection();
    explicit_maintenance.disposition = StartupDisposition::MaintenanceRequired;
    assert_eq!(
        explicit_maintenance.effective_disposition(),
        StartupDisposition::MaintenanceRequired
    );

    let mut explicit_recovery = current_inspection();
    explicit_recovery.disposition = StartupDisposition::RecoveryRequired;
    assert_eq!(
        explicit_recovery.effective_disposition(),
        StartupDisposition::RecoveryRequired
    );
}

#[test]
/// RootProtected 问题始终强制恢复窗口，其他问题按影响分级并可用建议动作驱动主按钮。
fn issues_escalate_disposition_and_recommend_primary_action() {
    let mut degraded = current_inspection();
    degraded.disposition = StartupDisposition::MaintenanceRequired;
    degraded.issues.push(DataMigrationIssue {
        code: "plugin_legacy_residue".to_owned(),
        subsystem: DataMigrationSubsystem::Plugins,
        impact: RecoveryImpact::Notice,
        relative_path: Some("plugins/state.json".to_owned()),
        auto_recoverable: true,
        detail: None,
        suggested_actions: vec![RecoveryAction::Retry],
    });
    assert_eq!(
        degraded.effective_disposition(),
        StartupDisposition::MaintenanceRequired
    );
    assert_eq!(degraded.recommended_primary_action(), RecoveryAction::Retry);

    let mut config_read_only = current_inspection();
    config_read_only.issues.push(DataMigrationIssue {
        code: "corrupt_settings".to_owned(),
        subsystem: DataMigrationSubsystem::Configuration,
        impact: RecoveryImpact::ConfigurationReadOnly,
        relative_path: Some("settings.toml".to_owned()),
        auto_recoverable: true,
        detail: None,
        suggested_actions: vec![RecoveryAction::Retry, RecoveryAction::OpenDataDirectory],
    });
    // 无待执行隔离计划的局部问题只作展示，不阻断 Ready 启动；
    // 真有待隔离项时由 adapter 显式给出 MaintenanceRequired。
    assert_eq!(
        config_read_only.effective_disposition(),
        StartupDisposition::Ready
    );
    assert_eq!(
        config_read_only.recommended_primary_action(),
        RecoveryAction::Retry
    );

    let mut protected = current_inspection();
    protected.issues.push(DataMigrationIssue {
        code: "future_data_format".to_owned(),
        subsystem: DataMigrationSubsystem::FormatMarker,
        impact: RecoveryImpact::RootProtected,
        relative_path: None,
        auto_recoverable: false,
        detail: Some("detected data format 9".to_owned()),
        suggested_actions: vec![
            RecoveryAction::BackupAndInitialize,
            RecoveryAction::OpenIsolatedWorkspace,
        ],
    });
    assert_eq!(
        protected.effective_disposition(),
        StartupDisposition::RecoveryRequired
    );
    assert_eq!(
        protected.recommended_primary_action(),
        RecoveryAction::BackupAndInitialize
    );

    let mut available = current_inspection();
    available.disposition = StartupDisposition::RecoveryRequired;
    available.available_actions = vec![
        RecoveryAction::OpenIsolatedWorkspace,
        RecoveryAction::CopyDiagnostics,
    ];
    assert_eq!(
        available.recommended_primary_action(),
        RecoveryAction::OpenIsolatedWorkspace
    );
}

#[test]
/// 恢复摘要默认视为空，插件降级以子系统列表表达，序列化保持受控相对路径与 camelCase。
fn recovery_summary_contract_round_trips() {
    let empty = StartupRecoverySummary::default();
    assert!(empty.is_empty());

    let summary = StartupRecoverySummary {
        recovery_dir_relative_path: Some(
            ".kerminal-recovery/20261218T143000Z-00000000-0000-0000-0000-000000000000"
                .to_owned(),
        ),
        items: vec![RecoveredItem {
            subsystem: DataMigrationSubsystem::Plugins,
            original_relative_path: "plugins/legacy-state.json".to_owned(),
            backup_relative_path:
                ".kerminal-recovery/20261218T143000Z-00000000-0000-0000-0000-000000000000/plugins/legacy-state.json"
                    .to_owned(),
            reason_code: "plugin_legacy_residue".to_owned(),
            impact: RecoveryImpact::FeatureUnavailable,
        }],
        isolated_workspace: true,
        previous_root_backup_name: Some(
            ".kerminal-backup-20261218T143000Z-00000000-0000-0000-0000-000000000000".to_owned(),
        ),
    };
    assert!(!summary.is_empty());
    let value = serde_json::to_value(&summary).expect("summary must serialize");
    assert_eq!(value["isolatedWorkspace"], true);
    assert!(value.get("degradedSubsystems").is_none());
    assert_eq!(
        value["items"][0]["originalRelativePath"],
        "plugins/legacy-state.json"
    );
    assert_eq!(value["items"][0]["reasonCode"], "plugin_legacy_residue");
    assert_eq!(value["items"][0]["impact"], "featureUnavailable");
    assert_eq!(
        value["previousRootBackupName"],
        ".kerminal-backup-20261218T143000Z-00000000-0000-0000-0000-000000000000"
    );
    let decoded: StartupRecoverySummary =
        serde_json::from_value(value).expect("summary round trip");
    assert_eq!(decoded, summary);
    let minimal: StartupRecoverySummary =
        serde_json::from_str("{}").expect("minimal summary decodes");
    assert_eq!(minimal, StartupRecoverySummary::default());

    let mut report = already_current_report();
    report.recovery_summary = Some(summary.clone());
    let value = serde_json::to_value(&report).expect("report with summary must serialize");
    assert!(value["recoverySummary"].get("degradedSubsystems").is_none());

    // 历史回执携带已移除的 degradedSubsystems 字段时仍可安全解码。
    let legacy: StartupRecoverySummary = serde_json::from_str(
        r#"{"recoveryDirRelativePath":".kerminal-recovery/a","items":[],"degradedSubsystems":["plugins"],"isolatedWorkspace":false}"#,
    )
    .expect("历史降级字段应被忽略");
    assert_eq!(
        legacy.recovery_dir_relative_path.as_deref(),
        Some(".kerminal-recovery/a")
    );
    assert!(legacy.items.is_empty());
    assert!(!legacy.is_empty());
}

/// 未实现显式恢复操作的仓储用于验证默认端口返回明确 Unsupported 而不是伪成功。
struct UnsupportedRecoveryRepository;

impl DataMigrationRepository for UnsupportedRecoveryRepository {
    fn inspect(&self) -> AppResult<DataMigrationInspection> {
        Ok(current_inspection())
    }

    fn migrate(&self) -> AppResult<DataMigrationReport> {
        Ok(already_current_report())
    }
}

/// 显式恢复仓储用于验证 service 原样转发结果与新报告 DTO 字段。
struct ExplicitRecoveryRepository;

impl DataMigrationRepository for ExplicitRecoveryRepository {
    fn inspect(&self) -> AppResult<DataMigrationInspection> {
        Ok(current_inspection())
    }

    fn migrate(&self) -> AppResult<DataMigrationReport> {
        Ok(already_current_report())
    }

    fn backup_and_initialize(&self) -> AppResult<BackupAndInitializeReport> {
        Ok(BackupAndInitializeReport {
            backup_directory_name: ".kerminal-backup-20261218T143000Z-test".to_owned(),
            migration_report: already_current_report(),
        })
    }

    fn create_isolated_workspace(&self) -> AppResult<IsolatedWorkspaceReport> {
        Ok(IsolatedWorkspaceReport {
            isolated_root: PathBuf::from("isolated-root"),
            migration_report: already_current_report(),
        })
    }
}

#[test]
/// 默认恢复端口必须明确拒绝，避免尚未接线的仓储让界面误以为已完成备份或隔离启动。
fn repository_recovery_operations_default_to_unsupported() {
    let service = DataMigrationService::new(Arc::new(UnsupportedRecoveryRepository));
    let backup = service
        .backup_and_initialize()
        .expect_err("默认端口不支持备份并初始化");
    assert_eq!(
        backup.public_code(),
        AppError::unsupported("x").public_code()
    );
    let isolated = service
        .create_isolated_workspace()
        .expect_err("默认端口不支持隔离工作区");
    assert_eq!(
        isolated.public_code(),
        AppError::unsupported("x").public_code()
    );
}

#[test]
/// 显式恢复操作通过 service 原样转发，报告以 camelCase 携带相邻备份名和独立隔离根。
fn service_forwards_explicit_recovery_operations() {
    let service = DataMigrationService::new(Arc::new(ExplicitRecoveryRepository));
    let backup = service
        .backup_and_initialize()
        .expect("备份并初始化应返回结构化回执");
    assert_eq!(
        backup.backup_directory_name,
        ".kerminal-backup-20261218T143000Z-test"
    );
    assert_eq!(
        backup.migration_report.outcome,
        DataMigrationOutcome::AlreadyCurrent
    );
    let value = serde_json::to_value(&backup).expect("backup report must serialize");
    assert_eq!(
        value["backupDirectoryName"],
        ".kerminal-backup-20261218T143000Z-test"
    );
    assert_eq!(value["migrationReport"]["outcome"], "alreadyCurrent");

    let isolated = service
        .create_isolated_workspace()
        .expect("隔离工作区应返回结构化回执");
    assert_eq!(isolated.isolated_root, PathBuf::from("isolated-root"));
    let value = serde_json::to_value(&isolated).expect("isolated report must serialize");
    assert_eq!(value["isolatedRoot"], "isolated-root");
    assert_eq!(value["migrationReport"]["outcome"], "alreadyCurrent");
}
