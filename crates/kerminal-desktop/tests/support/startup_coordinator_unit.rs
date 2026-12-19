//! 启动协调器的路径、身份与恢复展示回归。
//!
//! @author kongweiguang

use super::*;

use kerminal_application::{
    AppResult,
    connections::host_types::HostConfigurationCatalog,
    data_migration::{
        DataMigrationReadiness, DataMigrationRepository, DataMigrationService,
        PluginLayoutReadiness, StartupDisposition,
    },
    preferences::{InterfaceLanguage, ThemeMode},
};

fn test_inspection(recovery_pending: bool) -> DataMigrationInspection {
    DataMigrationInspection {
        readiness: if recovery_pending {
            DataMigrationReadiness::Current
        } else {
            DataMigrationReadiness::Blocked
        },
        data_format: Some(99),
        migration_contract: Some(5),
        blockers: Vec::new(),
        notices: Vec::new(),
        recovery_pending,
        plugin_layout: PluginLayoutReadiness::Current,
        disposition: if recovery_pending {
            StartupDisposition::MaintenanceRequired
        } else {
            StartupDisposition::RecoveryRequired
        },
        issues: Vec::new(),
        available_actions: Vec::new(),
    }
}

fn empty_report() -> DataMigrationReport {
    DataMigrationReport {
        outcome: kerminal_application::data_migration::DataMigrationOutcome::AlreadyCurrent,
        changed_file_count: 0,
        resumed: false,
        backup_relative_path: None,
        backup_relative_paths: Vec::new(),
        plugin_layout: None,
        recovery_summary: None,
    }
}

struct StubMigration;

impl DataMigrationRepository for StubMigration {
    fn inspect(&self) -> AppResult<DataMigrationInspection> {
        Err(AppError::unsupported("测试仓储不提供预检"))
    }

    fn migrate(&self) -> AppResult<DataMigrationReport> {
        Err(AppError::unsupported("测试仓储不提供迁移"))
    }
}

/// 相对恢复目录可以解析，父目录和绝对路径不能越过当前根。
///
/// @author kongweiguang
#[test]
fn backup_targets_stay_inside_their_allowed_parent() {
    let root = Path::new(if cfg!(windows) {
        r"C:\owned\root"
    } else {
        "/owned/root"
    });
    assert!(
        resolve_backup_target(
            root,
            &StartupRecoveryBackupTarget::RecoveryDirectory("recovery/item".to_owned())
        )
        .is_ok()
    );
    assert!(
        resolve_backup_target(
            root,
            &StartupRecoveryBackupTarget::RecoveryDirectory("../outside".to_owned())
        )
        .is_err()
    );
    assert!(
        resolve_backup_target(
            root,
            &StartupRecoveryBackupTarget::PreviousRootBackup("root-backup".to_owned())
        )
        .is_ok()
    );
    assert!(
        resolve_backup_target(
            root,
            &StartupRecoveryBackupTarget::PreviousRootBackup("../outside".to_owned())
        )
        .is_err()
    );
    assert!(
        resolve_backup_target(
            root,
            &StartupRecoveryBackupTarget::PreviousRootBackup("root".to_owned())
        )
        .is_err()
    );
}

/// 单实例身份计算对尚不存在的根只能读取父前缀，绝不能提前创建目录。
///
/// @author kongweiguang
#[test]
fn single_instance_id_never_creates_a_missing_root() {
    let fixture = tempfile::tempdir().expect("isolated instance identity fixture");
    let root = fixture.path().join("missing").join("nested");
    let _ = crate::single_instance_id(&root).expect("read-only instance identity");
    assert!(!root.exists());
    assert!(!fixture.path().join("missing").exists());
}

/// 恢复展示保留完整预检、公开错误和诊断 JSON，并把备份策略绑定到同一根。
///
/// @author kongweiguang
#[test]
fn recovery_presentation_preserves_inspection_and_error_context() {
    use kerminal_application::data_migration::{
        DataMigrationReadiness, PluginLayoutReadiness, StartupDisposition,
    };

    let fixture = tempfile::tempdir().expect("isolated presentation fixture");
    std::fs::write(
        fixture.path().join("settings.toml"),
        "[appearance]\ninterfaceLanguage = \"zhCn\"\n",
    )
    .expect("write isolated language preference");
    let inspection = DataMigrationInspection {
        readiness: DataMigrationReadiness::Blocked,
        data_format: Some(99),
        migration_contract: Some(5),
        blockers: Vec::new(),
        notices: Vec::new(),
        recovery_pending: false,
        plugin_layout: PluginLayoutReadiness::Current,
        disposition: StartupDisposition::RecoveryRequired,
        issues: Vec::new(),
        available_actions: Vec::new(),
    };
    let presentation = presentation_for_parts(
        fixture.path(),
        Some(inspection.clone()),
        AppError::unsupported("未来数据格式"),
    );
    assert_eq!(presentation.inspection, Some(inspection));
    assert_eq!(presentation.headline_error.as_deref(), Some("未来数据格式"));
    assert!(presentation.allow_backup_and_initialize);
    assert!(presentation.diagnostic_json.contains("unsupported"));
    assert!(presentation.diagnostic_json.contains("dataFormat"));
}

/// 偏好读取有界且只读，明确英语偏好同时驱动恢复标题本地化。
///
/// @author kongweiguang
#[test]
fn recovery_preferences_are_read_only_and_drive_localized_copy() {
    let fixture = tempfile::tempdir().expect("preference fixture");
    let settings = fixture.path().join("settings.toml");
    let source = b"themeMode = \"light\"\n[appearance]\ninterfaceLanguage = \"enUs\"\n";
    std::fs::write(&settings, source).expect("write preference fixture");
    let presentation = presentation_for_parts(
        fixture.path(),
        Some(test_inspection(false)),
        AppError::conflict("数据目录需要确认"),
    );
    assert_eq!(presentation.preferred_theme_mode, Some(ThemeMode::Light));
    assert_eq!(
        presentation.preferred_language,
        Some(InterfaceLanguage::EnUs)
    );
    assert_eq!(
        presentation.headline_error.as_deref(),
        Some("The data folder needs confirmation.")
    );
    assert!(presentation.allow_isolated_workspace);
    assert_eq!(
        std::fs::read(&settings).expect("read preference fixture"),
        source
    );
    assert_eq!(
        std::fs::read_dir(fixture.path())
            .expect("read fixture directory")
            .count(),
        1,
        "presentation construction must not create recovery files"
    );
    assert_eq!(
        localized_app_error(
            &AppError::infrastructure("恢复后台任务意外终止"),
            Some(InterfaceLanguage::EnUs),
        ),
        "The recovery background task stopped unexpectedly."
    );
}

/// pending 事务和 recovery artifact 必须显示部分变更，不能宣称原文件未修改。
///
/// @author kongweiguang
#[test]
fn recovery_data_state_marks_pending_transaction_as_partial_mutation() {
    let fixture = tempfile::tempdir().expect("partial mutation fixture");
    let root = fixture.path().join("root");
    std::fs::create_dir(&root).expect("create root");
    std::fs::create_dir(root.join(MIGRATION_DIRECTORY_NAME)).expect("create migration artifact");
    let presentation = presentation_for_parts(
        &root,
        Some(test_inspection(true)),
        AppError::outcome_unknown("迁移提交后尚未达到完整当前契约"),
    );
    match presentation.data_state {
        StartupRecoveryDataState::PartialMutation { backup_location } => {
            assert_eq!(backup_location.as_deref(), Some(MIGRATION_DIRECTORY_NAME));
        }
        other => panic!("expected partial mutation, got {other:?}"),
    }
}

/// pending 整根备份回执优先于普通部分变更，并保留准确的兄弟目录名。
///
/// @author kongweiguang
#[test]
fn recovery_data_state_reads_pending_previous_root_backup_receipt() {
    let fixture = tempfile::tempdir().expect("backup receipt fixture");
    let root = fixture.path().join("root");
    let recovery = root.join(RECOVERY_DIRECTORY_NAME);
    std::fs::create_dir_all(&recovery).expect("create recovery fixture");
    std::fs::write(
        recovery.join(PENDING_BACKUP_RECEIPT_NAME),
        "{\"backupDirectoryName\":\"root-backup-2026\"}",
    )
    .expect("write receipt fixture");
    let presentation = presentation_for_parts(
        &root,
        Some(test_inspection(true)),
        AppError::infrastructure("新根初始化失败，备份目录已保留"),
    );
    match presentation.data_state {
        StartupRecoveryDataState::PreviousRootBackedUp {
            backup_directory_name,
        } => assert_eq!(backup_directory_name, "root-backup-2026"),
        other => panic!("expected previous-root backup, got {other:?}"),
    }
}

/// 即使.pending 回执已清除，context 中的备份名仍可进入后续 Workbench 报告。
///
/// @author kongweiguang
#[test]
fn previous_backup_name_survives_retry_and_reaches_workbench_summary() {
    let fixture = tempfile::tempdir().expect("backup context fixture");
    let root = fixture.path().join("root");
    std::fs::create_dir(&root).expect("create root");
    let mut context = StartupContext::new(
        ConfigRoot::from_path(root),
        DataMigrationService::new(Arc::new(StubMigration)),
        None,
        Arc::new(HostConfigurationCatalog::default()),
    );
    let error = AppError::infrastructure_with_detail(
        "新根初始化失败，备份目录已保留",
        "previous_root_backup_name=root-backup-retry".to_owned(),
        std::io::Error::other("isolated witness"),
    );
    context.recovery_state.observe_error(None, &error);
    let presentation = presentation_for_context(&context, None, error);
    assert!(matches!(
        presentation.data_state,
        StartupRecoveryDataState::PreviousRootBackedUp { .. }
    ));
    let mut report = empty_report();
    context.preserve_report_summary(&mut report);
    assert_eq!(
        report
            .recovery_summary
            .and_then(|summary| summary.previous_root_backup_name)
            .as_deref(),
        Some("root-backup-retry")
    );
}

/// 已提交的历史 journal 不能单独把后续只读阻断包装成中途变更。
///
/// @author kongweiguang
#[test]
fn committed_history_does_not_force_partial_mutation() {
    let fixture = tempfile::tempdir().expect("committed history fixture");
    let root = fixture.path().join("root");
    let migration = root.join(MIGRATION_DIRECTORY_NAME);
    std::fs::create_dir_all(&migration).expect("create migration fixture");
    std::fs::write(migration.join("active.json"), "{\"state\":\"committed\"}")
        .expect("write committed journal");
    let presentation = presentation_for_parts(
        &root,
        Some(test_inspection(false)),
        AppError::unsupported("未来数据格式"),
    );
    assert_eq!(presentation.data_state, StartupRecoveryDataState::Untouched);
}

/// 幂等 AlreadyCurrent 回执不能给健康根制造不存在的变更状态。
///
/// @author kongweiguang
#[test]
fn already_current_report_preserves_untouched_healthy_context() {
    let fixture = tempfile::tempdir().expect("healthy context fixture");
    let mut context = StartupContext::new(
        ConfigRoot::from_path(fixture.path().to_path_buf()),
        DataMigrationService::new(Arc::new(StubMigration)),
        None,
        Arc::new(HostConfigurationCatalog::default()),
    );
    context.observe_report(&empty_report());
    let mut inspection = test_inspection(false);
    inspection.readiness = DataMigrationReadiness::Current;
    inspection.disposition = StartupDisposition::Ready;
    let presentation = presentation_for_context(
        &context,
        Some(inspection),
        AppError::infrastructure("工作台窗口打开失败"),
    );
    assert_eq!(presentation.data_state, StartupRecoveryDataState::Untouched);
}
