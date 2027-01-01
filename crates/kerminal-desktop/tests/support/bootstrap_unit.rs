//! Migration gate, recovery policy, and legacy source permission regressions; assembles no runtime, logging, single-instance, or windows.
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
    allow_backup_and_initialize, ensure_headless_ready, migration_service, run_startup_migration,
};

/// Construct a full precheck DTO, avoiding tests accidentally depending on serde defaults when fields are missing.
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

/// Construct a full migration receipt, keeping outcome to distinguish real migration from fake AlreadyCurrent exemptions.
///
/// @author kongweiguang
fn report(outcome: DataMigrationOutcome) -> DataMigrationReport {
    DataMigrationReport {
        outcome,
        changed_file_count: usize::from(outcome != DataMigrationOutcome::AlreadyCurrent),
        resumed: false,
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
    /// After failure the startup barrier may read the rich precheck, but that read must not count as migration success.
    ///
    /// @author kongweiguang
    fn inspect(&self) -> AppResult<DataMigrationInspection> {
        Ok(self.inspection.clone())
    }

    /// Preserve the repository's definite failure, conflict, or unknown classification exactly.
    ///
    /// @author kongweiguang
    fn migrate(&self) -> AppResult<DataMigrationReport> {
        self.called.store(true, Ordering::SeqCst);
        Err(self.error.clone())
    }
}

struct CurrentRootMigration {
    called: Arc<AtomicBool>,
}

impl DataMigrationRepository for CurrentRootMigration {
    /// An empty root is Fresh under the pure current-format gate, returning Initialized after init.
    ///
    /// @author kongweiguang
    fn inspect(&self) -> AppResult<DataMigrationInspection> {
        Ok(inspection(
            DataMigrationReadiness::Fresh,
            None,
            false,
            StartupDisposition::MaintenanceRequired,
        ))
    }

    /// The real repository performs initialization; the startup layer must not synthesize a no-change receipt.
    ///
    /// @author kongweiguang
    fn migrate(&self) -> AppResult<DataMigrationReport> {
        self.called.store(true, Ordering::SeqCst);
        Ok(report(DataMigrationOutcome::Initialized))
    }
}

/// Corruption, future formats, lock conflicts, and unknown commits must keep original errors and prechecks and start no successor resources.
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
        assert_eq!(failure.error.public_code(), expected_code);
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

/// New root initialization must use the real repository and not be disguised as AlreadyCurrent by the startup layer.
///
/// @author kongweiguang
#[test]
fn fresh_root_initializes_cleanly_without_an_exemption() {
    let called = Arc::new(AtomicBool::new(false));
    let service = DataMigrationService::new(Arc::new(CurrentRootMigration {
        called: Arc::clone(&called),
    }));
    let report = run_startup_migration(&service).expect("fresh root initializes cleanly");
    assert!(called.load(Ordering::SeqCst));
    assert_eq!(report.outcome, DataMigrationOutcome::Initialized);
    assert_eq!(report.changed_file_count, 1);
}

/// Even when callers keep legacy compat parameters, transient conflicts cannot be swallowed; pending recovery transactions must stay visible.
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
    assert_eq!(
        failure.error.public_code(),
        AppError::conflict("x").public_code()
    );
    assert!(
        failure
            .inspection
            .is_some_and(|inspection| inspection.recovery_pending)
    );
}

/// A successful barrier must first commit the real temp root as Current before allowing ordinary desktop assembly.
///
/// @author kongweiguang
#[test]
fn successful_migration_commits_before_the_start_callback() {
    let fixture = tempfile::tempdir().expect("isolated bootstrap fixture");
    let root = fixture.path().join("new-current-root");
    let (_, host_types) = crate::plugin_catalogs::builtin_catalogs().expect("冻结内置目录");
    let service = migration_service(&root, host_types);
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

/// Under the pure current-format root gate, a non-empty directory lacking `.kerminal-format.toml`, with any codec,
/// must conservatively resolve to `Blocked([UnknownNonEmptyRoot])` and never read or rewrite original files.
///
/// @author kongweiguang
#[test]
fn root_guard_blocks_unmarked_host_directory_without_modifying_files() {
    use kerminal_application::{
        connections::host_types::HostConfigurationType, data_migration::DataMigrationBlocker,
    };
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

    for inspection in [
        migration_service(fixture.path(), known)
            .inspect()
            .expect("已安装预检"),
        migration_service(fixture.path(), unknown)
            .inspect()
            .expect("缺失提供方预检"),
    ] {
        assert_eq!(inspection.readiness, DataMigrationReadiness::Blocked);
        assert!(
            inspection
                .blockers
                .contains(&DataMigrationBlocker::UnknownNonEmptyRoot),
            "unmarked non-empty root must report UnknownNonEmptyRoot: {inspection:?}"
        );
    }
    assert_eq!(std::fs::read_to_string(path).expect("原文未改写"), raw);
}

struct SequenceMigration {
    inspections: Mutex<VecDeque<DataMigrationInspection>>,
    migrate_called: Arc<AtomicBool>,
}

impl DataMigrationRepository for SequenceMigration {
    /// Return prechecks in sequence, simulating concurrent state changes after the Fresh check.
    ///
    /// @author kongweiguang
    fn inspect(&self) -> AppResult<DataMigrationInspection> {
        let mut inspections = self.inspections.lock().expect("inspection queue");
        inspections
            .pop_front()
            .or_else(|| inspections.front().cloned())
            .ok_or_else(|| AppError::infrastructure("missing test inspection"))
    }

    /// Do not call this method after recheck finds Blocked.
    ///
    /// @author kongweiguang
    fn migrate(&self) -> AppResult<DataMigrationReport> {
        self.migrate_called.store(true, Ordering::SeqCst);
        Ok(report(DataMigrationOutcome::Initialized))
    }
}

/// Fresh must recheck; concurrently appearing protected/incompatible data cannot be silently initialized as a fresh root by headless entries.
///
/// @author kongweiguang
#[test]
fn headless_fresh_recheck_rejects_concurrent_blocked_mutation() {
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
                DataMigrationReadiness::Blocked,
                Some(3),
                false,
                StartupDisposition::RecoveryRequired,
            ),
        ])),
        migrate_called: Arc::clone(&migrate_called),
    }));
    let error = ensure_headless_ready(&service).expect_err("blocked recheck must be rejected");
    assert_eq!(error.public_code(), AppError::conflict("x").public_code());
    assert!(!migrate_called.load(Ordering::SeqCst));
}

/// Non-root maintenance markers on Current do not make MCP re-initialize, while real RecoveryRequired is still rejected.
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

/// Single-file and plugin layout anomalies on the current root no longer reject headless startup or trigger migration writes.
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

/// Pending with structured local maintenance evidence is converged by the repository first, then rechecked on the current root, never passed directly into ordinary write services.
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

/// Unconfirmable active transactions still reject headless write services; pending cannot be treated as an ordinary local notice.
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

/// Whole-root backup is open only to ordinary directories with Kerminal ownership evidence; foreign directories and file paths are rejected.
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
