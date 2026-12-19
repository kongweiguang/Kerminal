//! 迁移门禁、恢复策略与旧来源权限回归；不装配 runtime、日志、单实例或窗口。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use kerminal_application::{
    AppError, AppResult,
    data_migration::{
        DataMigrationBlocker, DataMigrationInspection, DataMigrationIssue, DataMigrationOutcome,
        DataMigrationReadiness, DataMigrationReport, DataMigrationRepository, DataMigrationService,
        DataMigrationSubsystem, PluginLayoutReadiness, RecoveryImpact, StartupDisposition,
    },
};

use super::{
    allow_backup_and_initialize, ensure_headless_ready, legacy_window_state_enabled,
    migration_service, run_startup_migration,
};

/// 构造完整的预检 DTO，避免测试缺字段时意外依赖 serde 默认值。
///
/// @author kongweiguang
fn inspection(
    readiness: DataMigrationReadiness,
    migration_contract: Option<u32>,
    recovery_pending: bool,
    disposition: StartupDisposition,
) -> DataMigrationInspection {
    DataMigrationInspection {
        readiness,
        data_format: Some(4),
        migration_contract,
        blockers: Vec::new(),
        notices: Vec::new(),
        recovery_pending,
        plugin_layout: PluginLayoutReadiness::Current,
        disposition,
        issues: Vec::new(),
        available_actions: Vec::new(),
    }
}

/// 构造完整迁移回执，重点保留 outcome 以区分真实迁移和旧豁免伪造的 AlreadyCurrent。
///
/// @author kongweiguang
fn report(outcome: DataMigrationOutcome) -> DataMigrationReport {
    DataMigrationReport {
        outcome,
        changed_file_count: usize::from(outcome != DataMigrationOutcome::AlreadyCurrent),
        resumed: outcome == DataMigrationOutcome::Resumed,
        backup_relative_path: None,
        backup_relative_paths: Vec::new(),
        plugin_layout: None,
        recovery_summary: None,
    }
}

struct RejectingMigration {
    called: Arc<AtomicBool>,
    error: AppError,
    inspection: DataMigrationInspection,
}

impl DataMigrationRepository for RejectingMigration {
    /// 失败后允许启动屏障读取丰富预检，但不能把这次读取当成迁移成功。
    ///
    /// @author kongweiguang
    fn inspect(&self) -> AppResult<DataMigrationInspection> {
        Ok(self.inspection.clone())
    }

    /// 精确保留仓储的确定失败、冲突或未知分类。
    ///
    /// @author kongweiguang
    fn migrate(&self) -> AppResult<DataMigrationReport> {
        self.called.store(true, Ordering::SeqCst);
        Err(self.error.clone())
    }
}

struct ContractThreeMigration {
    called: Arc<AtomicBool>,
}

impl DataMigrationRepository for ContractThreeMigration {
    /// 契约 3 是已知 PreviousSupported，预检应明确属于 Legacy。
    ///
    /// @author kongweiguang
    fn inspect(&self) -> AppResult<DataMigrationInspection> {
        Ok(inspection(
            DataMigrationReadiness::Legacy,
            Some(3),
            false,
            StartupDisposition::MaintenanceRequired,
        ))
    }

    /// 真实仓储执行升级；启动层不得再合成无变更回执。
    ///
    /// @author kongweiguang
    fn migrate(&self) -> AppResult<DataMigrationReport> {
        self.called.store(true, Ordering::SeqCst);
        Ok(report(DataMigrationOutcome::Migrated))
    }
}

/// 任一隔离条件都禁止查询旧 Tauri 来源，不需要修改进程环境或接触真实用户目录来测试。
///
/// @author kongweiguang
#[test]
fn legacy_source_is_only_enabled_for_the_formal_default_root() {
    for formal_build in [false, true] {
        for explicit_root in [false, true] {
            for environment_override in [false, true] {
                for formal_root in [false, true] {
                    assert_eq!(
                        legacy_window_state_enabled(
                            formal_build,
                            explicit_root,
                            environment_override,
                            formal_root
                        ),
                        formal_root && formal_build && !explicit_root && !environment_override,
                    );
                }
            }
        }
    }
}

/// 损坏、未来格式、锁冲突和未知提交都必须保留原始错误及预检，且不能启动后继资源。
///
/// @author kongweiguang
#[test]
fn failed_or_unknown_migration_never_starts_desktop_resources() {
    for error in [
        AppError::configuration_corrupt("迁移测试"),
        AppError::unsupported("未来数据格式"),
        AppError::conflict("迁移锁正忙"),
        AppError::outcome_unknown("迁移提交待确认"),
    ] {
        let called = Arc::new(AtomicBool::new(false));
        let expected_code = error.public_code();
        let expected_message = error.public_message();
        let service = DataMigrationService::new(Arc::new(RejectingMigration {
            called: Arc::clone(&called),
            error,
            inspection: inspection(
                DataMigrationReadiness::Blocked,
                Some(3),
                false,
                StartupDisposition::RecoveryRequired,
            ),
        }));
        let failure =
            run_startup_migration(&service).expect_err("migration failure must stop startup");
        assert!(called.load(Ordering::SeqCst));
        assert_eq!(failure.public_code(), expected_code);
        assert_eq!(failure.public_message(), expected_message);
        assert_eq!(
            failure
                .inspection
                .as_ref()
                .and_then(|inspection| inspection.migration_contract),
            Some(3),
            "rich inspection must survive the original failure"
        );
    }
}

/// 契约 3 必须走真实迁移，旧的 beta 豁免不能把失败或升级伪装成 AlreadyCurrent。
///
/// @author kongweiguang
#[test]
fn contract_three_migrates_cleanly_without_an_exemption() {
    let called = Arc::new(AtomicBool::new(false));
    let service = DataMigrationService::new(Arc::new(ContractThreeMigration {
        called: Arc::clone(&called),
    }));
    let report =
        run_startup_migration(&service).expect("contract 3 is a supported previous format");
    assert!(called.load(Ordering::SeqCst));
    assert_eq!(report.outcome, DataMigrationOutcome::Migrated);
    assert_eq!(report.changed_file_count, 1);
}

/// 即使调用方保留旧兼容参数，瞬时冲突也不能被吞掉；待恢复事务必须仍然可见。
///
/// @author kongweiguang
#[test]
fn pending_recovery_and_transient_errors_are_never_swallowed() {
    let called = Arc::new(AtomicBool::new(false));
    let service = DataMigrationService::new(Arc::new(RejectingMigration {
        called: Arc::clone(&called),
        error: AppError::conflict("迁移锁正忙"),
        inspection: inspection(
            DataMigrationReadiness::Current,
            Some(3),
            true,
            StartupDisposition::MaintenanceRequired,
        ),
    }));
    let failure = run_startup_migration(&service).expect_err("pending recovery must block");
    assert_eq!(failure.public_code(), AppError::conflict("x").public_code());
    assert!(
        failure
            .inspection
            .is_some_and(|inspection| inspection.recovery_pending)
    );
}

/// 成功屏障必须先把真实临时根提交为 Current，再允许调用方进入普通桌面装配。
///
/// @author kongweiguang
#[test]
fn successful_migration_commits_before_the_start_callback() {
    let fixture = tempfile::tempdir().expect("isolated bootstrap fixture");
    let root = fixture.path().join("new-current-root");
    let (_, host_types) = crate::plugin_catalogs::builtin_catalogs().expect("冻结内置目录");
    let service = migration_service(&root, None, host_types);
    let report = run_startup_migration(&service).expect("migration succeeded");
    assert_eq!(report.outcome, DataMigrationOutcome::Initialized);
    assert_eq!(
        service
            .inspect()
            .expect("committed migration inspection")
            .readiness,
        DataMigrationReadiness::Current,
    );
}

/// 已安装提供方的 codec 必须进入迁移预检；缺失提供方时保留同一份原文。
///
/// @author kongweiguang
#[test]
fn migration_service_uses_the_supplied_host_catalog() {
    use kerminal_application::connections::host_types::HostConfigurationType;
    use kerminal_infrastructure::configuration::host_configuration_catalog;

    let fixture = tempfile::tempdir().expect("隔离配置根");
    let hosts = fixture.path().join("hosts");
    std::fs::create_dir(&hosts).expect("创建主机目录");
    let path = hosts.join("migration-host.toml");
    let raw = "schema_version = 3\nid = \"migration-host\"\nprotocol = \"example-host\"\nprovider_id = \"example.plugin\"\nname = \"Migration\"\nsort_order = 0\nconfiguration_version = 1\ncreated_at = \"2026-01-01T00:00:00Z\"\nupdated_at = \"2026-01-01T00:00:00Z\"\n\n[configuration]\naddress = \"\"\n";
    std::fs::write(&path, raw).expect("写入插件主机");
    let unknown = host_configuration_catalog(Vec::new()).expect("内置目录");
    let codec = unknown
        .get("kerminal", "ssh")
        .expect("内置 codec")
        .codec
        .clone();
    let extension =
        HostConfigurationType::new("example.plugin", "example-host", codec).expect("扩展类型");
    let known = host_configuration_catalog(vec![extension]).expect("扩展目录");

    let known_inspection = migration_service(fixture.path(), None, known)
        .inspect()
        .expect("已安装预检");
    let unknown_inspection = migration_service(fixture.path(), None, unknown)
        .inspect()
        .expect("缺失提供方预检");
    assert_ne!(
        known_inspection, unknown_inspection,
        "the supplied codec must change migration planning"
    );
    assert_eq!(std::fs::read_to_string(path).expect("原文未改写"), raw);
}

struct SequenceMigration {
    inspections: Mutex<VecDeque<DataMigrationInspection>>,
    migrate_called: Arc<AtomicBool>,
}

impl DataMigrationRepository for SequenceMigration {
    ///依次返回预检，模拟 Fresh 检查后的并发状态变化。
    ///
    /// @author kongweiguang
    fn inspect(&self) -> AppResult<DataMigrationInspection> {
        let mut inspections = self.inspections.lock().expect("inspection queue");
        inspections
            .pop_front()
            .or_else(|| inspections.front().cloned())
            .ok_or_else(|| AppError::infrastructure("missing test inspection"))
    }

    /// 重检发现 Legacy 后不应调用此方法。
    ///
    /// @author kongweiguang
    fn migrate(&self) -> AppResult<DataMigrationReport> {
        self.migrate_called.store(true, Ordering::SeqCst);
        Ok(report(DataMigrationOutcome::Migrated))
    }
}

/// Fresh 必须重检；并发出现的旧数据不能被无头入口静默当成全新根迁移。
///
/// @author kongweiguang
#[test]
fn headless_fresh_recheck_rejects_concurrent_legacy_mutation() {
    let migrate_called = Arc::new(AtomicBool::new(false));
    let service = DataMigrationService::new(Arc::new(SequenceMigration {
        inspections: Mutex::new(VecDeque::from([
            inspection(
                DataMigrationReadiness::Fresh,
                None,
                false,
                StartupDisposition::MaintenanceRequired,
            ),
            inspection(
                DataMigrationReadiness::Legacy,
                Some(3),
                false,
                StartupDisposition::MaintenanceRequired,
            ),
        ])),
        migrate_called: Arc::clone(&migrate_called),
    }));
    let error = ensure_headless_ready(&service).expect_err("legacy recheck must be rejected");
    assert_eq!(error.public_code(), AppError::conflict("x").public_code());
    assert!(!migrate_called.load(Ordering::SeqCst));
}

/// Current 的非根维护标记不会让 MCP 反复初始化，真正的 RecoveryRequired 仍会拒绝。
///
/// @author kongweiguang
#[test]
fn headless_current_allows_non_recovery_maintenance() {
    let migrate_called = Arc::new(AtomicBool::new(false));
    let service = DataMigrationService::new(Arc::new(SequenceMigration {
        inspections: Mutex::new(VecDeque::from([inspection(
            DataMigrationReadiness::Current,
            Some(5),
            false,
            StartupDisposition::MaintenanceRequired,
        )])),
        migrate_called: Arc::clone(&migrate_called),
    }));
    ensure_headless_ready(&service).expect("harmless current maintenance is readable");
    assert!(!migrate_called.load(Ordering::SeqCst));
}

/// 当前根的单文件异常与插件布局异常不再拒绝无头启动，也不触发迁移写入。
///
/// @author kongweiguang
#[test]
fn headless_current_allows_local_issues_without_writing() {
    let migrate_called = Arc::new(AtomicBool::new(false));
    let mut local = inspection(
        DataMigrationReadiness::Current,
        Some(5),
        false,
        StartupDisposition::MaintenanceRequired,
    );
    local.plugin_layout = PluginLayoutReadiness::Blocked;
    local
        .blockers
        .push(DataMigrationBlocker::ManagedDataInvalid {
            relative_path: "settings.toml".to_owned(),
        });
    local.issues.push(DataMigrationIssue {
        code: "plugin_future_schema".to_owned(),
        subsystem: DataMigrationSubsystem::Plugins,
        impact: RecoveryImpact::FeatureUnavailable,
        relative_path: Some("plugins/state.toml".to_owned()),
        auto_recoverable: false,
        detail: None,
        suggested_actions: Vec::new(),
    });
    let service = DataMigrationService::new(Arc::new(SequenceMigration {
        inspections: Mutex::new(VecDeque::from([local])),
        migrate_called: Arc::clone(&migrate_called),
    }));
    ensure_headless_ready(&service).expect("local issues must not block headless startup");
    assert!(!migrate_called.load(Ordering::SeqCst));
}

/// 有结构化局部维护证据的 pending 先由仓储收敛，再重检当前根，不能直接带进普通写服务。
///
/// @author kongweiguang
#[test]
fn headless_current_resolves_structured_local_pending_before_starting() {
    let migrate_called = Arc::new(AtomicBool::new(false));
    let mut pending = inspection(
        DataMigrationReadiness::Current,
        Some(5),
        true,
        StartupDisposition::MaintenanceRequired,
    );
    pending.issues.push(DataMigrationIssue {
        code: "plugin_legacy_residue".to_owned(),
        subsystem: DataMigrationSubsystem::Plugins,
        impact: RecoveryImpact::Notice,
        relative_path: Some("plugins/.migration".to_owned()),
        auto_recoverable: true,
        detail: None,
        suggested_actions: Vec::new(),
    });
    let clean = inspection(
        DataMigrationReadiness::Current,
        Some(5),
        false,
        StartupDisposition::Ready,
    );
    let service = DataMigrationService::new(Arc::new(SequenceMigration {
        inspections: Mutex::new(VecDeque::from([pending, clean])),
        migrate_called: Arc::clone(&migrate_called),
    }));
    ensure_headless_ready(&service).expect("structured local maintenance must converge first");
    assert!(migrate_called.load(Ordering::SeqCst));
}

/// 无法确认的活动事务仍然拒绝无头写服务，不能把 pending 当成普通局部提示。
///
/// @author kongweiguang
#[test]
fn headless_current_rejects_unconfirmed_active_transaction() {
    let migrate_called = Arc::new(AtomicBool::new(false));
    let service = DataMigrationService::new(Arc::new(SequenceMigration {
        inspections: Mutex::new(VecDeque::from([inspection(
            DataMigrationReadiness::Current,
            Some(5),
            true,
            StartupDisposition::MaintenanceRequired,
        )])),
        migrate_called: Arc::clone(&migrate_called),
    }));
    let error = ensure_headless_ready(&service).expect_err("active transaction must fail closed");
    assert_eq!(error.public_code(), AppError::conflict("x").public_code());
    assert!(!migrate_called.load(Ordering::SeqCst));
}

/// 整根备份只开放给有 Kerminal 归属证据的普通目录，外国目录和文件路径一律拒绝。
///
/// @author kongweiguang
#[test]
fn backup_initialization_requires_verified_root_ownership() {
    let fixture = tempfile::tempdir().expect("isolated backup policy fixture");
    let foreign = fixture.path().join("Documents");
    std::fs::create_dir(&foreign).expect("foreign directory");
    std::fs::write(foreign.join("notes.txt"), b"foreign").expect("foreign file");
    assert!(!allow_backup_and_initialize(&foreign, None));

    let generic_settings = fixture.path().join("generic-settings");
    std::fs::create_dir(&generic_settings).expect("generic settings directory");
    std::fs::write(generic_settings.join("settings.toml"), b"theme = 'system'")
        .expect("generic settings file");
    assert!(!allow_backup_and_initialize(&generic_settings, None));

    let owned = fixture.path().join("owned");
    std::fs::create_dir_all(owned.join("hosts")).expect("owned directory");
    std::fs::write(owned.join("hosts/groups.toml"), b"groups = []").expect("Kerminal file");
    assert!(allow_backup_and_initialize(&owned, None));

    let formatted = fixture.path().join("formatted");
    std::fs::create_dir(&formatted).expect("formatted directory");
    let mut formatted_inspection = inspection(
        DataMigrationReadiness::Current,
        Some(5),
        false,
        StartupDisposition::Ready,
    );
    formatted_inspection.data_format = Some(4);
    assert!(allow_backup_and_initialize(
        &formatted,
        Some(&formatted_inspection)
    ));

    let file = fixture.path().join("not-a-directory");
    std::fs::write(&file, b"file").expect("file fixture");
    assert!(!allow_backup_and_initialize(
        &file,
        Some(&formatted_inspection)
    ));
    assert!(!allow_backup_and_initialize(
        Path::new("/"),
        Some(&formatted_inspection)
    ));
}

#[cfg(unix)]
#[test]
fn backup_initialization_rejects_symlink_roots() {
    let fixture = tempfile::tempdir().expect("isolated symlink policy fixture");
    let target = fixture.path().join("target");
    std::fs::create_dir(&target).expect("target directory");
    std::fs::create_dir_all(target.join("hosts")).expect("ownership directory");
    std::fs::write(target.join("hosts/groups.toml"), b"groups = []").expect("ownership file");
    let link = fixture.path().join("link");
    std::os::unix::fs::symlink(&target, &link).expect("directory symlink");
    assert!(!allow_backup_and_initialize(&link, None));
}
