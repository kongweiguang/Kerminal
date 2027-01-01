//! Regression testing for pure current format data, root guard, and security recovery.
//!
//! It covers the initialization of empty roots, allows idempotent processing for valid current
//! roots, protects against old/future-damaged/oversized tags and unknown directories,
//! `backup_and_initialize` returns a full-root backup receipt, `create_isolated_workspace` creates
//! a pollution-free isolated root, and ensures safe isolation of any remaining plugins under the
//! current root.
//!
//! @author kongweiguang

use std::{fs, path::Path};

use kerminal_application::data_migration::{
    DataMigrationBlocker, DataMigrationOutcome, DataMigrationReadiness, DataMigrationRepository,
    StartupDisposition,
};
use kerminal_infrastructure::data_migration::FileDataMigrationRepository;
use tempfile::tempdir;

fn write_bytes(root: &Path, relative: &str, bytes: &[u8]) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("创建父目录");
    }
    fs::write(path, bytes).expect("写入测试文件");
}

/// An empty root (or one containing only harmless system garbage) initializes the current format markers and guidelines. Repeating this process ensures idempotence.
///
/// @author kongweiguang
#[test]
fn fresh_or_os_junk_root_initializes_current_marker_and_is_idempotent() {
    let temp = tempdir().expect("创建临时根目录");
    write_bytes(temp.path(), ".DS_Store", b"junk");

    let repo = FileDataMigrationRepository::new(temp.path());
    let inspection = repo.inspect().expect("只读预检空根");
    assert_eq!(inspection.readiness, DataMigrationReadiness::Fresh);
    assert_eq!(
        inspection.effective_disposition(),
        StartupDisposition::MaintenanceRequired
    );
    assert!(!temp.path().join(".storage.lock").exists());

    let report = repo.migrate().expect("初始化空根");
    assert_eq!(report.outcome, DataMigrationOutcome::Initialized);
    assert_eq!(report.changed_file_count, 1);
    assert!(temp.path().join(".kerminal-format.toml").is_file());
    assert!(temp.path().join("kerminal-config.md").is_file());

    let second_inspect = repo.inspect().expect("初始化后再次预检");
    assert_eq!(second_inspect.readiness, DataMigrationReadiness::Current);
    assert_eq!(
        second_inspect.effective_disposition(),
        StartupDisposition::Ready
    );
    let second_report = repo.migrate().expect("幂等执行");
    assert_eq!(second_report.outcome, DataMigrationOutcome::AlreadyCurrent);
    assert_eq!(second_report.changed_file_count, 0);
}

/// All old formats, future formats, oversized formats, damaged files, and unknown directories containing non-empty data will be marked as “RecoveryRequired” and will not be written to at all.
///
/// @author kongweiguang
#[test]
fn non_current_or_unknown_roots_enter_recovery_without_modifying_files() {
    let cases: [(&str, Option<&[u8]>, DataMigrationBlocker); 6] = [
        (
            "unknown_non_empty",
            None,
            DataMigrationBlocker::UnknownNonEmptyRoot,
        ),
        (
            "legacy_contract_3",
            Some(b"data_format = 4\nmigration_contract = 3\n"),
            DataMigrationBlocker::UnsupportedDataFormat { data_format: 4 },
        ),
        (
            "legacy_data_format_3",
            Some(b"data_format = 3\nmigration_contract = 5\n"),
            DataMigrationBlocker::UnsupportedDataFormat { data_format: 3 },
        ),
        (
            "future_data_format",
            Some(b"data_format = 99\nmigration_contract = 5\nextra = true\n"),
            DataMigrationBlocker::FutureDataFormat { data_format: 99 },
        ),
        (
            "future_contract_overflow",
            Some(b"data_format = 4\nmigration_contract = 99999999999999999999999\n"),
            DataMigrationBlocker::FutureDataFormat { data_format: 4 },
        ),
        (
            "corrupt_marker",
            Some(b"[broken ="),
            DataMigrationBlocker::MarkerCorrupt,
        ),
    ];

    for (label, marker_bytes, expected_blocker) in cases {
        let temp = tempdir().expect("创建临时根");
        write_bytes(temp.path(), "user-note.txt", b"keep-me");
        if let Some(bytes) = marker_bytes {
            write_bytes(temp.path(), ".kerminal-format.toml", bytes);
        }

        let repo = FileDataMigrationRepository::new(temp.path());
        let inspection = repo.inspect().expect("只读预检");
        assert_eq!(
            inspection.readiness,
            DataMigrationReadiness::Blocked,
            "{label}"
        );
        assert_eq!(
            inspection.effective_disposition(),
            StartupDisposition::RecoveryRequired,
            "{label}"
        );
        assert!(
            inspection.blockers.contains(&expected_blocker),
            "{label}: {:?}",
            inspection.blockers
        );
        assert!(
            repo.migrate().is_err(),
            "{label}: 受保护根必须拒绝自动初始化或覆盖"
        );
        assert_eq!(
            fs::read(temp.path().join("user-note.txt")).expect("原文件完好"),
            b"keep-me",
            "{label}"
        );
        if let Some(bytes) = marker_bytes {
            assert_eq!(
                fs::read(temp.path().join(".kerminal-format.toml")).expect("原标记完好"),
                bytes,
                "{label}"
            );
        }
        assert!(!temp.path().join(".storage.lock").exists(), "{label}");
    }

    // Oversized markers must preserve the original root and enter `RecoveryRequired`, never auto-overwriting as corrupt.
    let oversized = tempdir().expect("创建超大标记临时根");
    let payload = format!(
        "data_format = 4\nmigration_contract = 9\n# {}\n",
        "x".repeat(5 * 1024)
    );
    write_bytes(
        oversized.path(),
        ".kerminal-format.toml",
        payload.as_bytes(),
    );
    let repo = FileDataMigrationRepository::new(oversized.path());
    let inspection = repo.inspect().expect("预检超大标记");
    assert_eq!(
        inspection.effective_disposition(),
        StartupDisposition::RecoveryRequired
    );
    assert_eq!(inspection.data_format, Some(4));
    assert_eq!(inspection.migration_contract, Some(9));
    assert!(repo.migrate().is_err());
}

/// `backup_and_initialize` Copies the entire root directory to a sibling directory, then recreates the current root directory from scratch. Finally, it returns the name of the backup directory.
///
/// @author kongweiguang
#[test]
fn backup_and_initialize_preserves_original_root_and_creates_current_root() {
    let parent = tempdir().expect("创建父目录");
    let root = parent.path().join("data-root");
    fs::create_dir_all(&root).expect("创建数据根");
    write_bytes(&root, "user-note.txt", b"original-data");
    write_bytes(
        &root,
        ".kerminal-format.toml",
        b"data_format = 3\nmigration_contract = 1\n",
    );

    let repo = FileDataMigrationRepository::new(&root);
    let result = repo.backup_and_initialize().expect("执行整根备份并初始化");
    let backup_path = parent.path().join(&result.backup_directory_name);
    assert!(backup_path.is_dir());
    assert_eq!(
        fs::read(backup_path.join("user-note.txt")).expect("备份保留原文件"),
        b"original-data"
    );
    assert!(!root.join("user-note.txt").exists());
    assert_eq!(
        result.migration_report.outcome,
        DataMigrationOutcome::Initialized
    );
    assert_eq!(
        result
            .migration_report
            .recovery_summary
            .as_ref()
            .and_then(|summary| summary.previous_root_backup_name.as_deref()),
        Some(result.backup_directory_name.as_str())
    );
    let inspection = repo.inspect().expect("新根预检");
    assert_eq!(inspection.readiness, DataMigrationReadiness::Current);
    assert_eq!(
        inspection.effective_disposition(),
        StartupDisposition::Ready
    );
}

/// `create_isolated_workspace` creates a new root node, completely avoiding any interference with the protected original root.
///
/// @author kongweiguang
#[test]
fn create_isolated_workspace_leaves_original_root_untouched() {
    let parent = tempdir().expect("创建父目录");
    let root = parent.path().join("protected-root");
    fs::create_dir_all(&root).expect("创建受保护原根");
    write_bytes(&root, "secret.txt", b"untouched");
    write_bytes(
        &root,
        ".kerminal-format.toml",
        b"data_format = 99\nmigration_contract = 1\n",
    );

    let repo = FileDataMigrationRepository::new(&root);
    let result = repo.create_isolated_workspace().expect("创建隔离工作区");
    assert_ne!(result.isolated_root, root);
    assert!(result.isolated_root.join(".kerminal-format.toml").is_file());
    assert_eq!(
        result.migration_report.outcome,
        DataMigrationOutcome::Initialized
    );
    assert_eq!(
        result
            .migration_report
            .recovery_summary
            .as_ref()
            .map(|summary| summary.isolated_workspace),
        Some(true)
    );
    assert_eq!(
        fs::read(root.join("secret.txt")).expect("原根未被修改"),
        b"untouched"
    );
    assert!(!root.join(".storage.lock").exists());
}
