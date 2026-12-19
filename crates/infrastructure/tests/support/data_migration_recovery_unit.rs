//! `.kerminal-recovery/` 隔离引擎与显式恢复操作的核心回归测试。
//!
//! @author kongweiguang

use std::{fs, path::Path};

use kerminal_application::data_migration::{
    DataMigrationBlocker, DataMigrationOutcome, DataMigrationReadiness, DataMigrationRepository,
    DataMigrationSubsystem, RecoveryAction, RecoveryImpact, StartupDisposition,
    StartupRecoverySummary,
};
use serde_json::Value;

use crate::storage::{
    StorageCoordinator, StorageLockError, acquire_root_lease_exclusive, acquire_root_lease_shared,
    root_lease_path,
};

use super::super::{FileDataMigrationRepository, journal, marker};
use super::{
    QuarantineItemPlan, RECOVERY_DIRECTORY, copy_target_with_inventory, execute_quarantine,
    prepare_staging_path, remove_original_verified, stage_source_at_path,
};

/// 测试辅助：按受控相对路径写入文件并自动创建父目录。
fn write_file(root: &Path, relative: &str, bytes: &[u8]) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create fixture parent");
    }
    fs::write(path, bytes).expect("write fixture file");
}

const TEST_OPERATION_ID: &str = "123e4567-e89b-12d3-a456-426614174000";
const TEST_OPERATION_DIR: &str =
    ".kerminal-recovery/20260101T000000Z-123e4567-e89b-12d3-a456-426614174000";
const TEST_STAGING_ID: &str = "123e4567e89b12d3a456426614174000";

/// 写入结构合法的 EXDEV intent，并返回其受控 backup 相对路径。
fn write_staging_intent(
    root: &Path,
    operation_dir: &str,
    operation_id: &str,
    intent_name: &str,
    original_relative: &str,
    staging_relative: &str,
) -> String {
    let backup_relative = format!("{operation_dir}/originals/{original_relative}");
    let intent = serde_json::json!({
        "operationId": operation_id,
        "originalRelativePath": original_relative,
        "stagingRelativePath": staging_relative,
        "backupRelativePath": backup_relative,
    });
    write_file(
        root,
        &format!("{operation_dir}/{intent_name}"),
        &serde_json::to_vec(&intent).unwrap(),
    );
    backup_relative
}

/// 构造“完整 manifest/backup 已发布，但 staging 目录已删掉 a.txt”的崩溃现场。
/// `with_extra` 为 true 时再放入未备份的 c.txt，供拒绝路径复用同一Fixture。
fn write_published_directory_fixture(
    root: &Path,
    staging_relative: &str,
    original_relative: &str,
    intent_name: &str,
    with_extra: bool,
) -> String {
    let backup_relative = write_staging_intent(
        root,
        TEST_OPERATION_DIR,
        TEST_OPERATION_ID,
        intent_name,
        original_relative,
        staging_relative,
    );
    write_file(root, &format!("{staging_relative}/a.txt"), b"alpha");
    write_file(root, &format!("{staging_relative}/b.txt"), b"beta");
    let backup_path = root.join(&backup_relative);
    fs::create_dir_all(backup_path.parent().unwrap()).unwrap();
    let verified = copy_target_with_inventory(&root.join(staging_relative), &backup_path)
        .expect("完整目录备份可复制");
    // 模拟 remove_original_verified 已删除 A、尚未删除 B 时崩溃。
    fs::remove_file(root.join(staging_relative).join("a.txt")).unwrap();
    if with_extra {
        write_file(root, &format!("{staging_relative}/c.txt"), b"unbacked");
    }
    let manifest = serde_json::json!({
        "schema": 1,
        "operationId": TEST_OPERATION_ID,
        "createdAt": "2026-01-01T00:00:00Z",
        "entries": [{
            "subsystem": serde_json::to_value(DataMigrationSubsystem::LegacyTransaction).unwrap(),
            "originalRelativePath": original_relative,
            "backupRelativePath": backup_relative.clone(),
            "reasonCode": "interrupted_staging",
            "sha256": verified.sha256.clone(),
            "sizeBytes": verified.size_bytes,
        }]
    });
    write_file(
        root,
        &format!("{TEST_OPERATION_DIR}/manifest.json"),
        &serde_json::to_vec_pretty(&manifest).unwrap(),
    );
    backup_relative
}

/// 构造结构上合法的当前 profile-default 恢复 journal，供保留边界测试复用。
fn current_profile_default_journal() -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "schema_version": 1,
        "entries": [{
            "relative_path": "profiles/default.toml",
            "before_revision": "a".repeat(64),
            "after_source": "schema_version = 1\nid = \"default\"\nname = \"Default\"\n"
        }]
    }))
    .expect("encode profile journal")
}

/// 构造结构上合法的当前 host-group 恢复 journal，供保留边界测试复用。
fn current_host_group_journal() -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "schema_version": 1,
        "operation": {
            "deleted_group_id": "old-group",
            "destination_group_id": null,
            "delete_hosts": false
        },
        "entries": [{
            "relative_path": "hosts/groups.toml",
            "before_revision": "b".repeat(64),
            "after_source": "schema_version = 1\n"
        }]
    }))
    .expect("encode host group journal")
}

/// 构造单个普通文件的隔离计划，供重复使用同一参数形状。
fn file_plan(relative: &str, remove: bool) -> QuarantineItemPlan {
    QuarantineItemPlan {
        subsystem: DataMigrationSubsystem::Configuration,
        relative_path: relative.into(),
        reason_code: "corrupt_configuration".to_owned(),
        impact: RecoveryImpact::Notice,
        detail: Some("synthetic".to_owned()),
        remove_after_backup: remove,
    }
}

/// 隔离必须原子移动并校验、先写 manifest 再发布 receipt，并留下可解析恢复记录。
#[test]
fn quarantine_renames_verifies_manifest_and_removes_original() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    let bytes = b"schema_version = [broken\n";
    fs::write(root.path().join("broken.toml"), bytes).unwrap();
    let summary = execute_quarantine(
        root.path(),
        &[
            file_plan("broken.toml", true),
            file_plan("broken.toml", true),
        ],
    )
    .expect("隔离执行成功");
    let recovery_dir = summary
        .recovery_dir_relative_path
        .as_ref()
        .expect("返回恢复目录");
    assert!(recovery_dir.starts_with(RECOVERY_DIRECTORY));
    assert_eq!(summary.items.len(), 1, "重复路径应去重");
    let item = &summary.items[0];
    assert_eq!(item.original_relative_path, "broken.toml");
    assert_eq!(item.reason_code, "corrupt_configuration");
    assert_eq!(item.impact, RecoveryImpact::Notice);
    let backup = root.path().join(&item.backup_relative_path);
    assert_eq!(fs::read(&backup).expect("备份可读"), bytes);
    assert!(!root.path().join("broken.toml").exists());

    let operation_dir = root.path().join(recovery_dir);
    let manifest: Value = serde_json::from_slice(
        &fs::read(operation_dir.join("manifest.json")).expect("manifest 已写入"),
    )
    .expect("manifest 是 JSON");
    assert_eq!(manifest["schema"], 1);
    assert!(
        manifest["operationId"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
    assert!(
        manifest["createdAt"]
            .as_str()
            .is_some_and(|at| !at.is_empty())
    );
    let entry = &manifest["entries"][0];
    assert_eq!(entry["originalRelativePath"], "broken.toml");
    assert_eq!(
        entry["backupRelativePath"],
        item.backup_relative_path.as_str()
    );
    assert_eq!(entry["sha256"], journal::sha256(bytes).as_str());
    assert_eq!(entry["sizeBytes"], bytes.len() as u64);

    let receipt: Value = serde_json::from_slice(
        &fs::read(operation_dir.join("receipt.json")).expect("receipt 已写入"),
    )
    .expect("receipt 是 JSON");
    assert_eq!(receipt["schema"], 1);
    assert_eq!(receipt["completed"], true);
    assert_eq!(
        receipt["entries"][0]["sha256"],
        journal::sha256(bytes).as_str()
    );
}

/// 完全空的隔离入参必须保持无副作用，不创建恢复目录。
#[test]
fn empty_quarantine_is_noop() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    let summary = execute_quarantine(root.path(), &[]).expect("空隔离无错");
    assert!(summary.is_empty());
    assert!(!root.path().join(RECOVERY_DIRECTORY).exists());
}

/// `remove_after_backup=false` 只保留备份副本，原件继续留在活动根。
#[test]
fn backup_only_plan_keeps_original_in_place() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    fs::write(root.path().join("keep.toml"), b"keep").unwrap();
    let summary =
        execute_quarantine(root.path(), &[file_plan("keep.toml", false)]).expect("仅备份成功");
    assert_eq!(root.path().join("keep.toml"), root.path().join("keep.toml"));
    assert_eq!(fs::read(root.path().join("keep.toml")).unwrap(), b"keep");
    let backup = root.path().join(&summary.items[0].backup_relative_path);
    assert_eq!(fs::read(backup).unwrap(), b"keep");
}

/// 复制阶段失败时原文件与目录内容绝不被删除或覆盖，路径越界直接拒绝。
#[test]
fn failed_backup_preserves_original_and_rejects_escape() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    fs::write(root.path().join("original.toml"), b"original").unwrap();
    // 用同名普通文件占住 `.kerminal-recovery`，使恢复目录无法创建，模拟备份前失败。
    fs::write(root.path().join(RECOVERY_DIRECTORY), b"blocked").unwrap();
    assert!(execute_quarantine(root.path(), &[file_plan("original.toml", true)]).is_err());
    assert_eq!(
        fs::read(root.path().join("original.toml")).unwrap(),
        b"original"
    );
    assert_eq!(
        fs::read(root.path().join(RECOVERY_DIRECTORY)).unwrap(),
        b"blocked"
    );

    let escape = tempfile::tempdir().expect("根外目录可创建");
    let outside = escape.path().join("outside.toml");
    fs::write(&outside, b"outside").unwrap();
    let relative = format!(
        "../{}/outside.toml",
        escape.path().file_name().unwrap().to_string_lossy()
    );
    assert!(execute_quarantine(root.path(), &[file_plan(&relative, true)]).is_err());
    assert_eq!(fs::read(&outside).unwrap(), b"outside");

    let missing = tempfile::tempdir().expect("缺失目标根可创建");
    let summary = execute_quarantine(missing.path(), &[file_plan("missing.toml", true)])
        .expect("缺失目标安全跳过");
    assert!(summary.items.is_empty());
}

/// 显式“备份并全新启动”将原根完整重命名为兄弟目录并初始化当前格式。
#[test]
fn backup_and_initialize_preserves_old_root_and_creates_fresh_root() {
    let parent = tempfile::tempdir().expect("父目录可创建");
    let root = parent.path().join("profile-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("legacy-sentinel.txt"), b"old-data").unwrap();
    fs::write(
        root.join(marker::MARKER_FILE_NAME),
        b"data_format = 9\nmigration_contract = 5\n",
    )
    .unwrap();
    let repository = FileDataMigrationRepository::new(&root);
    let report = repository
        .backup_and_initialize()
        .expect("整根备份并初始化成功");
    let backup_dir = parent.path().join(&report.backup_directory_name);
    assert!(backup_dir.is_dir(), "备份兄弟目录必须存在");
    assert_eq!(
        fs::read(backup_dir.join("legacy-sentinel.txt")).unwrap(),
        b"old-data"
    );
    assert_eq!(
        fs::read(backup_dir.join(marker::MARKER_FILE_NAME)).unwrap(),
        b"data_format = 9\nmigration_contract = 5\n"
    );
    assert_eq!(
        report.migration_report.outcome,
        kerminal_application::data_migration::DataMigrationOutcome::Initialized
    );
    let summary = report
        .migration_report
        .recovery_summary
        .expect("返回备份摘要");
    assert_eq!(
        summary.previous_root_backup_name.as_deref(),
        Some(report.backup_directory_name.as_str())
    );
    assert_eq!(
        marker::read_marker(&root).expect("新根 marker 可读"),
        marker::MarkerRead::Current
    );
    assert!(!root.join("legacy-sentinel.txt").exists());
}

/// 不安全的相对路径与链接根必须被显式恢复操作拒绝，且不会破坏目标。
#[test]
fn explicit_recovery_rejects_relative_and_symlink_roots() {
    let relative = FileDataMigrationRepository::new("relative-root");
    assert!(relative.backup_and_initialize().is_err());
    assert!(!std::path::Path::new("relative-root").exists());

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let parent = tempfile::tempdir().unwrap();
        let real = parent.path().join("real-root");
        fs::create_dir(&real).unwrap();
        fs::write(real.join("keep.txt"), b"keep").unwrap();
        let link = parent.path().join("linked-root");
        symlink(&real, &link).unwrap();
        let repository = FileDataMigrationRepository::new(&link);
        assert!(repository.backup_and_initialize().is_err());
        assert_eq!(fs::read(real.join("keep.txt")).unwrap(), b"keep");
        assert_eq!(
            marker::read_marker(&real).unwrap(),
            marker::MarkerRead::Missing
        );
    }
}

/// “使用新目录启动”不读取/锁定原根，隔离根是独立初始化且原根保持原字节。
#[test]
fn isolated_workspace_does_not_touch_source_root() {
    let parent = tempfile::tempdir().expect("父目录可创建");
    let source = parent.path().join("source-root");
    fs::create_dir(&source).unwrap();
    let future_marker = b"data_format = 9\nmigration_contract = 5\nfuture = true\n";
    fs::write(source.join(marker::MARKER_FILE_NAME), future_marker).unwrap();
    fs::write(source.join("sentinel.txt"), b"untouched").unwrap();
    let before_entries = {
        let mut names = fs::read_dir(&source)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        names.sort();
        names
    };
    let repository = FileDataMigrationRepository::new(&source);
    let report = repository
        .create_isolated_workspace()
        .expect("隔离工作区可创建");
    assert_ne!(report.isolated_root, source);
    let isolated_name = report
        .isolated_root
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert!(isolated_name.starts_with("source-root-isolated-"));
    assert_eq!(
        marker::read_marker(&report.isolated_root).expect("隔离根 marker 可读"),
        marker::MarkerRead::Current
    );
    let summary = report
        .migration_report
        .recovery_summary
        .expect("返回隔离摘要");
    assert!(summary.isolated_workspace);
    assert_eq!(
        fs::read(source.join(marker::MARKER_FILE_NAME)).unwrap(),
        future_marker
    );
    assert_eq!(fs::read(source.join("sentinel.txt")).unwrap(), b"untouched");
    let after_entries = {
        let mut names = fs::read_dir(&source)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        names.sort();
        names
    };
    assert_eq!(after_entries, before_entries);
    assert!(!source.join(".kerminal-migration").exists());
}

/// 损坏 marker 先备份隔离，再在保留未知文件的同时初始化当前格式。
#[test]
fn corrupt_marker_is_quarantined_and_fresh_root_initialized_alongside_unknown_files() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    let broken_marker = b"not = [valid";
    fs::write(root.path().join(marker::MARKER_FILE_NAME), broken_marker).unwrap();
    fs::write(root.path().join("foreign-notes.txt"), b"keep me").unwrap();
    let repository = FileDataMigrationRepository::new(root.path());
    let inspection = repository.inspect().expect("只读预检");
    assert!(inspection.blockers.is_empty());
    assert!(!inspection.issues.is_empty());
    assert_eq!(
        inspection.disposition,
        StartupDisposition::MaintenanceRequired
    );
    assert_eq!(inspection.readiness, DataMigrationReadiness::Fresh);

    let report = repository.migrate().expect("损坏 marker 不阻断初始化");
    assert_eq!(
        report.outcome,
        kerminal_application::data_migration::DataMigrationOutcome::Initialized
    );
    let summary = report.recovery_summary.expect("返回 marker 隔离摘要");
    assert_eq!(
        summary.items[0].original_relative_path,
        ".kerminal-format.toml"
    );
    let backup = root.path().join(&summary.items[0].backup_relative_path);
    assert_eq!(fs::read(backup).unwrap(), broken_marker);
    assert_eq!(
        fs::read(root.path().join("foreign-notes.txt")).unwrap(),
        b"keep me"
    );
    assert_eq!(
        marker::read_marker(root.path()).unwrap(),
        marker::MarkerRead::Current
    );
}

/// 未来版本带新增字段仍优先按未来格式阻断，且不探测插件或启动迁移。
#[test]
fn future_marker_with_unknown_fields_blocks_before_plugin_probe() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    let future_marker = b"data_format = 9\nmigration_contract = 5\nfuture_field = true\n";
    fs::write(root.path().join(marker::MARKER_FILE_NAME), future_marker).unwrap();
    fs::create_dir_all(root.path().join("plugins")).unwrap();
    fs::write(root.path().join("plugins/state.toml"), b"not-plugin-state").unwrap();
    let repository = FileDataMigrationRepository::new(root.path());
    let inspection = repository.inspect().expect("未来格式预检");
    assert_eq!(inspection.readiness, DataMigrationReadiness::Blocked);
    assert_eq!(
        inspection.blockers,
        vec![
            kerminal_application::data_migration::DataMigrationBlocker::FutureDataFormat {
                data_format: 9
            }
        ]
    );
    assert_eq!(inspection.data_format, Some(9));
    assert_eq!(inspection.migration_contract, Some(5));
    assert_eq!(inspection.disposition, StartupDisposition::RecoveryRequired);
    assert!(inspection.requires_recovery());
    assert_eq!(inspection.issues.len(), 1);
    assert_eq!(inspection.issues[0].impact, RecoveryImpact::RootProtected);
    assert_eq!(inspection.issues[0].code, "future_data_format");
    assert_eq!(
        inspection.available_actions.first(),
        Some(&RecoveryAction::OpenIsolatedWorkspace)
    );
    assert!(repository.migrate().is_err());
    assert_eq!(
        fs::read(root.path().join(marker::MARKER_FILE_NAME)).unwrap(),
        future_marker
    );
}

/// 当前根损坏 active 与孤儿目录在锁内隔离后继续正常当前格式。
#[test]
fn corrupt_active_and_orphan_journal_are_quarantined_without_blocking() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    fs::write(
        root.path().join(marker::MARKER_FILE_NAME),
        marker::current_marker_bytes(),
    )
    .unwrap();
    let migration = root.path().join(".kerminal-migration");
    fs::create_dir_all(migration.join("not-a-uuid")).unwrap();
    fs::write(migration.join("active.json"), b"{invalid").unwrap();
    fs::write(migration.join("not-a-uuid/keep.txt"), b"orphan").unwrap();
    let repository = FileDataMigrationRepository::new(root.path());
    let inspection = repository.inspect().expect("当前根预检");
    assert!(inspection.blockers.is_empty());
    assert!(!inspection.requires_recovery());
    assert!(!inspection.issues.is_empty());
    let report = repository.migrate().expect("隔离损坏 journal 后正常返回");
    assert_eq!(
        report.outcome,
        kerminal_application::data_migration::DataMigrationOutcome::AlreadyCurrent
    );
    let summary = report.recovery_summary.expect("返回隔离摘要");
    let original_paths = summary
        .items
        .iter()
        .map(|item| item.original_relative_path.as_str())
        .collect::<Vec<_>>();
    assert!(original_paths.contains(&".kerminal-migration/active.json"));
    assert!(original_paths.contains(&".kerminal-migration/not-a-uuid"));
    assert!(!migration.join("active.json").exists());
    assert!(!migration.join("not-a-uuid").exists());
    for item in &summary.items {
        assert!(root.path().join(&item.backup_relative_path).exists());
    }
}

/// 当前快速路径忽略历史完成存档内容，即使收据损坏也不阻断或触发隔离。
#[test]
fn current_fast_path_skips_corrupt_historical_committed_receipt() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    fs::write(
        root.path().join(marker::MARKER_FILE_NAME),
        marker::current_marker_bytes(),
    )
    .unwrap();
    let history = root
        .path()
        .join(".kerminal-migration")
        .join(uuid::Uuid::new_v4().to_string());
    fs::create_dir_all(&history).unwrap();
    fs::write(history.join("committed.json"), b"{corrupt").unwrap();
    let repository = FileDataMigrationRepository::new(root.path());
    let inspection = repository.inspect().expect("当前预检");
    assert_eq!(inspection.readiness, DataMigrationReadiness::Current);
    assert!(inspection.issues.is_empty());
    let report = repository.migrate().expect("快速路径幂等返回");
    assert!(report.recovery_summary.is_none());
    assert_eq!(
        fs::read(history.join("committed.json")).unwrap(),
        b"{corrupt"
    );
}

/// 历史展示型备份回执损坏时只忽略，不让启动 fail closed。
#[test]
fn corrupt_pending_backup_receipt_is_ignored_without_blocking_startup() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    fs::write(
        root.path().join(marker::MARKER_FILE_NAME),
        marker::current_marker_bytes(),
    )
    .unwrap();
    fs::create_dir_all(root.path().join(".kerminal-recovery")).unwrap();
    let corrupt = b"{broken historical receipt";
    fs::write(
        root.path()
            .join(".kerminal-recovery/previous-root-backup.json"),
        corrupt,
    )
    .unwrap();
    let repository = FileDataMigrationRepository::new(root.path());
    let inspection = repository.inspect().expect("损坏展示回执不影响只读预检");
    assert_eq!(inspection.readiness, DataMigrationReadiness::Current);
    assert!(!inspection.requires_recovery());
    let report = repository
        .migrate()
        .expect("损坏的备份展示回执不得阻断启动");
    assert_eq!(report.outcome, DataMigrationOutcome::AlreadyCurrent);
    assert_eq!(
        fs::read(
            root.path()
                .join(".kerminal-recovery/previous-root-backup.json")
        )
        .unwrap(),
        corrupt
    );
}

/// 无关联的孤立 staging 文件属于无害残留，不得被误判为陌生非空根。
#[test]
fn orphan_staging_residue_is_ignored_without_root_protection() {
    let orphan_name = format!(".kerminal-quarantine-{TEST_STAGING_ID}.staging");
    let current = tempfile::tempdir().expect("隔离根可创建");
    fs::write(
        current.path().join(marker::MARKER_FILE_NAME),
        marker::current_marker_bytes(),
    )
    .unwrap();
    write_file(current.path(), &orphan_name, b"orphan staging");
    let current_repo = FileDataMigrationRepository::new(current.path());
    assert_eq!(
        current_repo.inspect().unwrap().readiness,
        DataMigrationReadiness::Current
    );
    assert_eq!(
        current_repo
            .migrate()
            .expect("孤立 staging 不阻断当前根")
            .outcome,
        DataMigrationOutcome::AlreadyCurrent
    );
    assert!(current.path().join(&orphan_name).exists());

    let fresh = tempfile::tempdir().expect("隔离根可创建");
    write_file(fresh.path(), &orphan_name, b"orphan staging");
    let fresh_repo = FileDataMigrationRepository::new(fresh.path());
    let inspection = fresh_repo.inspect().expect("孤立 staging 不触发根保护");
    assert_eq!(inspection.readiness, DataMigrationReadiness::Fresh);
    assert!(!inspection.requires_recovery());
    assert_eq!(
        fresh_repo
            .migrate()
            .expect("保留孤立残留并初始化新根")
            .outcome,
        DataMigrationOutcome::Initialized
    );
    assert!(fresh.path().join(&orphan_name).exists());
}

/// 当前根仅有可静默跳过的局部提示时保持 Ready，不制造维护或恢复阻断。
#[test]
fn current_informational_issue_stays_ready_without_blocking() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    fs::write(
        root.path().join(marker::MARKER_FILE_NAME),
        marker::current_marker_bytes(),
    )
    .unwrap();
    fs::create_dir_all(root.path().join("data/transfer-recovery.json")).unwrap();
    let repository = FileDataMigrationRepository::new(root.path());
    let inspection = repository.inspect().expect("局部路径异常只转为提示");
    assert_eq!(inspection.readiness, DataMigrationReadiness::Current);
    assert!(inspection.blockers.is_empty());
    assert!(!inspection.issues.is_empty());
    assert_eq!(inspection.disposition, StartupDisposition::Ready);
    assert!(!inspection.requires_recovery());
    assert!(!inspection.is_blocked());
    assert_eq!(
        repository.migrate().expect("提示类问题不阻断").outcome,
        DataMigrationOutcome::AlreadyCurrent
    );
}

/// 完全陌生且非空的目录必须保留根保护，不误接管用户其它目录。
#[test]
fn unknown_non_empty_root_is_root_protected_and_untouched() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    fs::write(root.path().join("notes.txt"), b"foreign").unwrap();
    fs::write(root.path().join(".DS_Store"), b"mac-junk").unwrap();
    let repository = FileDataMigrationRepository::new(root.path());
    let inspection = repository.inspect().expect("未知根预检");
    assert_eq!(inspection.readiness, DataMigrationReadiness::Blocked);
    assert_eq!(inspection.disposition, StartupDisposition::RecoveryRequired);
    assert!(inspection.requires_recovery());
    assert_eq!(
        inspection.blockers,
        vec![DataMigrationBlocker::UnknownNonEmptyRoot]
    );
    assert!(
        inspection
            .issues
            .iter()
            .any(|issue| issue.impact == RecoveryImpact::RootProtected)
    );
    assert!(repository.migrate().is_err());
    assert_eq!(fs::read(root.path().join("notes.txt")).unwrap(), b"foreign");
    assert_eq!(
        fs::read(root.path().join(".DS_Store")).unwrap(),
        b"mac-junk"
    );
    assert!(!root.path().join(marker::MARKER_FILE_NAME).exists());
    assert!(!root.path().join(RECOVERY_DIRECTORY).exists());
}

/// 损坏旧存储清单与存档材料在迁移前隔离备份，不再阻断且保留恢复证据。
#[test]
fn corrupt_legacy_storage_transaction_is_quarantined_and_migrates() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    let manifest = b"schema_version = 99\n[[change_sets]]\nid = \"\"\n";
    fs::write(root.path().join("storage-manifest.toml"), manifest).unwrap();
    let bad_change = root.path().join(".storage-transactions/broken-change");
    fs::create_dir_all(&bad_change).unwrap();
    fs::write(bad_change.join("pending.toml"), b"preserve").unwrap();
    let repository = FileDataMigrationRepository::new(root.path());
    let inspection = repository.inspect().expect("旧事务预检");
    assert!(inspection.blockers.is_empty());
    assert!(!inspection.requires_recovery());
    let report = repository.migrate().expect("旧事务隔离后迁移");
    let summary = report.recovery_summary.expect("返回旧事务隔离摘要");
    let original_paths = summary
        .items
        .iter()
        .map(|item| item.original_relative_path.as_str())
        .collect::<Vec<_>>();
    assert!(original_paths.contains(&"storage-manifest.toml"));
    assert!(original_paths.contains(&".storage-transactions/broken-change"));
    assert_eq!(
        fs::read(root.path().join(&summary.items[0].backup_relative_path)).unwrap(),
        manifest
    );
    let bad_backup = root.path().join(format!(
        "{}/originals/.storage-transactions/broken-change/pending.toml",
        summary.recovery_dir_relative_path.as_deref().unwrap()
    ));
    assert_eq!(fs::read(bad_backup).unwrap(), b"preserve");
    assert!(!root.path().join("storage-manifest.toml").exists());
    assert!(!bad_change.exists());
    assert_eq!(
        marker::read_marker(root.path()).unwrap(),
        marker::MarkerRead::Current
    );
}

/// 无待隔离项时保持零写入，不再构造纯降级声明或空恢复目录。
#[test]
fn empty_quarantine_summary_has_no_degraded_marker() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    let summary = execute_quarantine(root.path(), &[]).expect("空隔离可返回");
    assert!(summary.is_empty());
    assert!(summary.recovery_dir_relative_path.is_none());
    assert!(summary.items.is_empty());
    assert!(!root.path().join(RECOVERY_DIRECTORY).exists());
}

/// Current 根的 live `.storage-transactions/` 由运行态独占，inspect/migrate 都必须 100% 保留。
#[test]
fn current_root_live_storage_transactions_are_left_untouched() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    write_file(
        root.path(),
        marker::MARKER_FILE_NAME,
        &marker::current_marker_bytes(),
    );
    let files = vec![
        (
            ".storage-transactions/sync-apply.json",
            br#"{"schemaVersion":1,"operationId":"op","writes":[],"deletes":[]}"#.to_vec(),
        ),
        (
            ".storage-transactions/profile-default.json",
            current_profile_default_journal(),
        ),
        (
            ".storage-transactions/host-group.json",
            current_host_group_journal(),
        ),
        (
            ".storage-transactions/local-host-environment.json",
            br#"{"schemaVersion":1,"operationId":"op","hostId":"host"}"#.to_vec(),
        ),
        (
            ".storage-transactions/local-host-operation.lock",
            b"lock".to_vec(),
        ),
        (
            ".storage-transactions/snippet-import/active.json",
            br#"{"schemaVersion":1,"batchId":"batch"}"#.to_vec(),
        ),
        ("storage-manifest.toml", b"not = [manifest".to_vec()),
    ];
    for (relative, bytes) in &files {
        write_file(root.path(), relative, bytes);
    }

    let repository = FileDataMigrationRepository::new(root.path());
    let inspection = repository.inspect().expect("current 根预检");
    assert_eq!(inspection.readiness, DataMigrationReadiness::Current);
    assert!(inspection.blockers.is_empty());
    assert!(!inspection.requires_recovery());
    assert!(inspection.issues.is_empty());
    let report = repository.migrate().expect("current 根应幂等返回");
    assert_eq!(report.outcome, DataMigrationOutcome::AlreadyCurrent);
    assert!(report.recovery_summary.is_none());
    assert!(!root.path().join(RECOVERY_DIRECTORY).exists());
    for (relative, bytes) in files {
        assert_eq!(
            fs::read(root.path().join(relative)).unwrap(),
            bytes,
            "{relative}"
        );
    }
}

/// PreviousSupported 根同样不得把运行态 `.storage-transactions/` 当作旧事务扫描。
#[test]
fn previous_supported_root_leaves_storage_transactions_untouched() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    write_file(
        root.path(),
        marker::MARKER_FILE_NAME,
        &marker::previous_marker_bytes(),
    );
    let files = vec![
        ("storage-manifest.toml", b"not = [manifest".to_vec()),
        (
            ".storage-transactions/legacy-change/pending.toml",
            b"legacy".to_vec(),
        ),
        (
            ".storage-transactions/sync-apply.json",
            br#"{"schemaVersion":1,"operationId":"op","writes":[],"deletes":[]}"#.to_vec(),
        ),
    ];
    for (relative, bytes) in &files {
        write_file(root.path(), relative, bytes);
    }

    let repository = FileDataMigrationRepository::new(root.path());
    let inspection = repository.inspect().expect("上一契约根预检");
    assert_eq!(inspection.readiness, DataMigrationReadiness::Legacy);
    assert!(!inspection.issues.iter().any(|issue| {
        issue
            .relative_path
            .as_deref()
            .is_some_and(|path| path.contains("storage"))
    }));
    let report = repository.migrate().expect("上一契约根应正常升级");
    assert!(report.recovery_summary.is_none());
    for (relative, bytes) in files {
        assert_eq!(
            fs::read(root.path().join(relative)).unwrap(),
            bytes,
            "{relative}"
        );
    }
}

/// 无 marker 旧根只隔离真正的 legacy manifest/archive，当前运行态恢复文件全部保留。
#[test]
fn unmarked_root_preserves_current_runtime_transactions_and_quarantines_legacy_only() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    let preserved = vec![
        (
            ".storage-transactions/sync-apply.json",
            br#"{"schemaVersion":1,"operationId":"op","writes":[],"deletes":[]}"#.to_vec(),
        ),
        (
            ".storage-transactions/profile-default.json",
            current_profile_default_journal(),
        ),
        (
            ".storage-transactions/host-group.json",
            current_host_group_journal(),
        ),
        (
            ".storage-transactions/local-host-environment.json",
            br#"{"schemaVersion":1,"operationId":"op","hostId":"host"}"#.to_vec(),
        ),
        (
            ".storage-transactions/local-host-operation.lock",
            b"lock".to_vec(),
        ),
        (
            ".storage-transactions/snippet-import/active.json",
            br#"{"schemaVersion":1,"batchId":"batch"}"#.to_vec(),
        ),
    ];
    for (relative, bytes) in &preserved {
        write_file(root.path(), relative, bytes);
    }
    write_file(root.path(), "storage-manifest.toml", b"not = [manifest");
    write_file(
        root.path(),
        ".storage-transactions/legacy-change/pending.toml",
        b"legacy",
    );

    let repository = FileDataMigrationRepository::new(root.path());
    let inspection = repository.inspect().expect("无 marker 旧根预检");
    assert!(inspection.blockers.is_empty());
    assert!(!inspection.requires_recovery());
    let report = repository.migrate().expect("旧根应自愈并完成迁移");
    let summary = report.recovery_summary.expect("返回隔离摘要");
    let paths = summary
        .items
        .iter()
        .map(|item| item.original_relative_path.as_str())
        .collect::<Vec<_>>();
    assert!(paths.contains(&"storage-manifest.toml"));
    assert!(paths.contains(&".storage-transactions/legacy-change"));
    assert!(!root.path().join("storage-manifest.toml").exists());
    assert!(
        !root
            .path()
            .join(".storage-transactions/legacy-change")
            .exists()
    );
    for (relative, bytes) in preserved {
        assert_eq!(
            fs::read(root.path().join(relative)).unwrap(),
            bytes,
            "{relative}"
        );
    }
    assert_eq!(
        marker::read_marker(root.path()).unwrap(),
        marker::MarkerRead::Current
    );
}

/// rename-first 隔离会原子搬走整棵目录，目录内并发 sibling 也必须随备份一起保留。
#[test]
fn quarantine_rename_moves_whole_tree_and_preserves_siblings() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    write_file(root.path(), "live/original.txt", b"original");
    write_file(root.path(), "live/concurrent.txt", b"concurrent");
    let summary =
        execute_quarantine(root.path(), &[file_plan("live", true)]).expect("目录隔离成功");
    assert!(!root.path().join("live").exists());
    let originals = root
        .path()
        .join(summary.recovery_dir_relative_path.as_deref().unwrap())
        .join("originals/live");
    assert_eq!(
        fs::read(originals.join("original.txt")).unwrap(),
        b"original"
    );
    assert_eq!(
        fs::read(originals.join("concurrent.txt")).unwrap(),
        b"concurrent"
    );
}

/// 跨卷暂存后外部写者可重建 live path，但验证删除只针对 detached staging，新文件必须幸存。
#[test]
fn cross_volume_staging_never_deletes_recreated_live_path() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    let live = root.path().join("live.txt");
    fs::write(&live, b"original").unwrap();
    let staging = prepare_staging_path(&live).expect("同父目录暂存路径可用");
    stage_source_at_path(&live, &staging).expect("同父目录暂存成功");
    assert!(!live.exists());
    assert!(staging.exists());

    let backup = root.path().join("backup");
    fs::create_dir(&backup).unwrap();
    let verified = copy_target_with_inventory(&staging, &backup.join("live.txt"))
        .expect("从 detached staging 复制");
    // 模拟 hash/copy 与删除之间的外部写者：live path 已经是新文件，不再是暂存源。
    fs::write(&live, b"new-live-writer").unwrap();
    remove_original_verified(&staging, &verified).expect("只删除已校验 staging");

    assert!(!staging.exists());
    assert_eq!(fs::read(&live).unwrap(), b"new-live-writer");
    assert_eq!(fs::read(backup.join("live.txt")).unwrap(), b"original");
}

/// 普通 pre-manifest 回滚恢复 live 源后，必须同时清理对应 intent。
#[test]
fn rollback_restores_staged_source_and_removes_intent() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    let live = root.path().join("live.txt");
    fs::write(&live, b"original").unwrap();
    let staging = prepare_staging_path(&live).expect("同父目录暂存路径可用");
    let staging_relative = staging.file_name().unwrap().to_string_lossy().into_owned();
    let intent_relative = format!("{TEST_OPERATION_DIR}/staging-intent-rollback.json");
    write_staging_intent(
        root.path(),
        TEST_OPERATION_DIR,
        TEST_OPERATION_ID,
        "staging-intent-rollback.json",
        "live.txt",
        &staging_relative,
    );
    stage_source_at_path(&live, &staging).expect("同父目录暂存成功");
    let mut sources = vec![(
        staging.clone(),
        live.clone(),
        root.path().join(&intent_relative),
    )];

    super::rollback_staged_sources(&mut sources);

    assert_eq!(fs::read(&live).unwrap(), b"original");
    assert!(!staging.exists());
    assert!(!root.path().join(&intent_relative).exists());
}

/// EXDEV 退化删除前必须复核完整 inventory；新增或修改文件都会中止且原文件保留。
#[test]
fn verified_removal_refuses_extra_or_modified_files() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    write_file(root.path(), "live/a.txt", b"a");
    let backup = root.path().join("backup");
    fs::create_dir(&backup).unwrap();
    let expected = copy_target_with_inventory(&root.path().join("live"), &backup.join("live"))
        .expect("复制 inventory");

    write_file(root.path(), "live/extra.txt", b"extra");
    assert!(remove_original_verified(&root.path().join("live"), &expected).is_err());
    assert!(root.path().join("live/a.txt").exists());
    assert!(root.path().join("live/extra.txt").exists());

    fs::remove_file(root.path().join("live/extra.txt")).unwrap();
    fs::write(root.path().join("live/a.txt"), b"changed").unwrap();
    assert!(remove_original_verified(&root.path().join("live"), &expected).is_err());
    assert_eq!(
        fs::read(root.path().join("live/a.txt")).unwrap(),
        b"changed"
    );

    fs::write(root.path().join("live/a.txt"), b"a").unwrap();
    remove_original_verified(&root.path().join("live"), &expected).expect("库存一致可删除");
    assert!(!root.path().join("live").exists());
    assert_eq!(fs::read(backup.join("live/a.txt")).unwrap(), b"a");
}

/// 租约文件位于每用户私有目录，根创建前后身份一致，且不会在根父目录留下兄弟文件。
#[test]
fn root_lease_path_is_private_and_stable_before_root_creation() {
    let parent = tempfile::tempdir().expect("父目录可创建");
    let root = parent.path().join("missing/child/root");
    let before = root_lease_path(&root).expect("根尚未创建时派生租约路径");
    assert!(!before.starts_with(parent.path()));
    let file_name = before
        .file_name()
        .and_then(|name| name.to_str())
        .expect("租约文件名是 UTF-8");
    let hash = file_name
        .strip_prefix("root-lease-")
        .and_then(|name| name.strip_suffix(".lock"))
        .expect("租约文件名格式");
    assert_eq!(hash.len(), 64);

    fs::create_dir_all(&root).unwrap();
    let after = root_lease_path(&root).expect("根创建后派生租约路径");
    assert_eq!(before, after);
    let guard = acquire_root_lease_shared(&root).expect("创建私有租约目录");
    assert!(before.is_file());
    assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let lease_directory = before.parent().expect("租约父目录");
        let mode = fs::metadata(lease_directory).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }
    drop(guard);
    let _ = fs::remove_file(before);
}

/// 已有 symlink 前缀必须先于后续 `..` 解析，避免把 alias/../root 错误映射到 alias 父目录。
#[cfg(unix)]
#[test]
fn root_lease_identity_resolves_symlink_before_parent_components() {
    let fixture = tempfile::tempdir().expect("symlink fixture 可创建");
    let base = fixture.path().join("base");
    let other = fixture.path().join("other");
    fs::create_dir_all(&base).unwrap();
    fs::create_dir_all(other.join("child")).unwrap();
    std::os::unix::fs::symlink(other.join("child"), base.join("alias")).expect("创建测试 symlink");

    let via_alias = base.join("alias/../root");
    let direct = other.join("root");
    assert_eq!(
        root_lease_path(&via_alias).expect("symlink 路径身份"),
        root_lease_path(&direct).expect("直接路径身份")
    );
}

/// Windows 下尚不存在后缀的大小写和扩展命名空间差异不能产生两把不同的根租约。
#[cfg(windows)]
#[test]
fn root_lease_identity_normalizes_windows_case_and_namespace() {
    let parent = tempfile::tempdir().expect("父目录可创建");
    let upper = parent.path().join("NEW-ROOT");
    let lower = parent.path().join("new-root");
    assert!(!upper.exists() && !lower.exists());
    let expected = root_lease_path(&upper).expect("大写路径身份");
    assert_eq!(expected, root_lease_path(&lower).expect("小写路径身份"));

    let verbatim = std::path::PathBuf::from(format!("\\\\?\\{}", upper.to_string_lossy()));
    assert_eq!(expected, root_lease_path(&verbatim).expect("扩展路径身份"));
}

/// 外部操作锁或 storage 锁被持有时，整根备份必须干净拒绝且不移动原根。
#[test]
fn backup_and_initialize_refuses_when_locks_are_held() {
    let parent = tempfile::tempdir().expect("父目录可创建");
    let root = parent.path().join("external-locked");
    fs::create_dir(&root).unwrap();
    write_file(&root, "sentinel.txt", b"keep");
    let external = acquire_root_lease_exclusive(&root).expect("持有外部独占租约");
    let repository = FileDataMigrationRepository::new(&root);
    assert!(repository.backup_and_initialize().is_err());
    assert!(root.exists());
    assert_eq!(fs::read(root.join("sentinel.txt")).unwrap(), b"keep");
    drop(external);

    let storage_root = parent.path().join("storage-locked");
    fs::create_dir(&storage_root).unwrap();
    write_file(&storage_root, "sentinel.txt", b"keep");
    let storage = StorageCoordinator::new(&storage_root);
    let _guard = storage.lock().expect("持有 storage 锁");
    let repository = FileDataMigrationRepository::new(&storage_root);
    assert!(repository.backup_and_initialize().is_err());
    assert!(storage_root.exists());
    assert_eq!(
        fs::read(storage_root.join("sentinel.txt")).unwrap(),
        b"keep"
    );

    // 独占根租约持有期间，普通 StorageCoordinator 连共享租约都不能取得，且不得留下 .storage.lock。
    let exclusive_root = parent.path().join("exclusive-locked");
    fs::create_dir(&exclusive_root).unwrap();
    let exclusive = acquire_root_lease_exclusive(&exclusive_root).expect("持有独占根租约");
    let storage = StorageCoordinator::new(&exclusive_root);
    assert!(matches!(storage.lock(), Err(StorageLockError::Locked)));
    assert!(!exclusive_root.join(".storage.lock").exists());
    drop(exclusive);
    let guard = storage.lock().expect("独占租约释放后可取得存储锁");
    drop(guard);
}

/// 共享根租约可并存，独占租约与任意共享持有者互斥；释放后才能再次获取。
#[test]
fn root_lease_shared_and_exclusive_exclusion_is_symmetric() {
    let parent = tempfile::tempdir().expect("父目录可创建");
    let root = parent.path().join("lease-root");
    fs::create_dir(&root).unwrap();
    let first = acquire_root_lease_shared(&root).expect("第一个共享租约");
    let second = acquire_root_lease_shared(&root).expect("第二个共享租约");
    assert!(acquire_root_lease_exclusive(&root).is_err());
    drop(first);
    drop(second);

    let exclusive = acquire_root_lease_exclusive(&root).expect("共享释放后取得独占租约");
    assert!(acquire_root_lease_shared(&root).is_err());
    drop(exclusive);
    let shared = acquire_root_lease_shared(&root).expect("独占释放后恢复共享租约");
    drop(shared);
}

/// 超大 marker 必须进入 RootProtected 恢复窗口，migrate 拒绝且根目录字节完全不变。
#[test]
fn oversized_marker_is_protected_and_root_untouched() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    let mut marker_bytes = b"data_format = 5\nmigration_contract = 5\n".to_vec();
    marker_bytes.extend_from_slice(&vec![b'#'; 5000]);
    marker_bytes.push(b'\n');
    write_file(root.path(), marker::MARKER_FILE_NAME, &marker_bytes);
    write_file(root.path(), "sentinel.txt", b"keep");

    let repository = FileDataMigrationRepository::new(root.path());
    let inspection = repository.inspect().expect("超大 marker 预检");
    assert!(inspection.requires_recovery());
    assert_eq!(inspection.disposition, StartupDisposition::RecoveryRequired);
    assert!(inspection.issues.iter().any(|issue| {
        issue.code == "protected_marker" && issue.impact == RecoveryImpact::RootProtected
    }));
    assert!(repository.migrate().is_err());
    assert_eq!(
        fs::read(root.path().join(marker::MARKER_FILE_NAME)).unwrap(),
        marker_bytes
    );
    assert_eq!(fs::read(root.path().join("sentinel.txt")).unwrap(), b"keep");
    assert!(!root.path().join(RECOVERY_DIRECTORY).exists());
}

/// 超大普通 manifest 不能让 inspect 失败；它必须走 verified quarantine 并允许后续初始化。
#[test]
fn oversized_storage_manifest_is_quarantined_and_migration_completes() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    let manifest_path = root.path().join("storage-manifest.toml");
    let file = fs::File::create(&manifest_path).unwrap();
    file.set_len(16 * 1024 * 1024 + 1).unwrap();
    drop(file);

    let repository = FileDataMigrationRepository::new(root.path());
    let inspection = repository.inspect().expect("超大 manifest 仍可预检");
    assert!(!inspection.requires_recovery());
    let report = repository
        .migrate()
        .expect("超大 manifest 应隔离后完成迁移");
    let summary = report.recovery_summary.expect("返回 manifest 隔离摘要");
    assert!(
        summary
            .items
            .iter()
            .any(|item| item.original_relative_path == "storage-manifest.toml")
    );
    let item = summary
        .items
        .iter()
        .find(|item| item.original_relative_path == "storage-manifest.toml")
        .unwrap();
    assert_eq!(
        fs::metadata(root.path().join(&item.backup_relative_path))
            .unwrap()
            .len(),
        16 * 1024 * 1024 + 1
    );
    assert!(!manifest_path.exists());
    assert_eq!(
        marker::read_marker(root.path()).unwrap(),
        marker::MarkerRead::Current
    );
}

/// 模拟 EXDEV detach 后、manifest 尚未完成的崩溃；启动预检必须续传、验证并交付备份。
#[test]
fn interrupted_staging_intent_is_reconciled_before_migration() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    let operation = TEST_OPERATION_DIR;
    let staging_relative = format!(".kerminal-quarantine-{TEST_STAGING_ID}.staging");
    write_file(root.path(), &staging_relative, b"original-exdev-bytes");
    let backup_relative = write_staging_intent(
        root.path(),
        operation,
        TEST_OPERATION_ID,
        "staging-intent-test.json",
        "legacy.txt",
        &staging_relative,
    );
    assert!(super::has_staging_intents(root.path()).unwrap());

    let report = FileDataMigrationRepository::new(root.path())
        .migrate()
        .expect("启动应先完成暂存恢复再初始化");
    let summary = report.recovery_summary.expect("返回暂存恢复摘要");
    assert_eq!(summary.items.len(), 1);
    assert_eq!(summary.items[0].original_relative_path, "legacy.txt");
    assert_eq!(summary.items[0].backup_relative_path, backup_relative);
    assert_eq!(
        fs::read(root.path().join(&backup_relative)).unwrap(),
        b"original-exdev-bytes"
    );
    assert!(!root.path().join(staging_relative).exists());
    assert!(
        !root
            .path()
            .join(format!("{operation}/staging-intent-test.json"))
            .exists()
    );
    assert!(!super::has_staging_intents(root.path()).unwrap());
    let receipt: Value = serde_json::from_slice(
        &fs::read(root.path().join(format!("{operation}/receipt.json"))).unwrap(),
    )
    .unwrap();
    assert_eq!(receipt["completed"], true);
    assert_eq!(
        marker::read_marker(root.path()).unwrap(),
        marker::MarkerRead::Current
    );
}

/// future root 即使有可恢复 intent 也必须在锁和 reconciler 之前零写入拒绝。
#[test]
fn future_root_with_staging_intent_is_rejected_before_any_lock_or_write() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    let future_marker = b"data_format = 9\nmigration_contract = 5\nfuture_field = true\n";
    write_file(root.path(), marker::MARKER_FILE_NAME, future_marker);
    write_file(root.path(), "sentinel.txt", b"keep");
    let staging_relative = format!(".kerminal-quarantine-{TEST_STAGING_ID}.staging");
    write_file(root.path(), &staging_relative, b"must-survive");
    let backup_relative = write_staging_intent(
        root.path(),
        TEST_OPERATION_DIR,
        TEST_OPERATION_ID,
        "staging-intent-future.json",
        "legacy.txt",
        &staging_relative,
    );
    let intent_relative = format!("{TEST_OPERATION_DIR}/staging-intent-future.json");
    let lease_path = root_lease_path(root.path()).expect("派生根租约路径");
    assert!(!lease_path.exists());

    assert!(
        FileDataMigrationRepository::new(root.path())
            .migrate()
            .is_err()
    );

    assert!(!root.path().join(".storage.lock").exists());
    assert!(!lease_path.exists(), "protected root 不应创建根外租约");
    assert!(root.path().join(&intent_relative).is_file());
    assert_eq!(
        fs::read(root.path().join(&staging_relative)).unwrap(),
        b"must-survive"
    );
    assert!(!root.path().join(&backup_relative).exists());
    assert!(
        !root
            .path()
            .join(format!("{TEST_OPERATION_DIR}/manifest.json"))
            .exists()
    );
    assert!(
        !root
            .path()
            .join(format!("{TEST_OPERATION_DIR}/receipt.json"))
            .exists()
    );
    assert_eq!(
        fs::read(root.path().join(marker::MARKER_FILE_NAME)).unwrap(),
        future_marker
    );
    assert_eq!(fs::read(root.path().join("sentinel.txt")).unwrap(), b"keep");
}

/// 畸形 intent 不能把任意 live 文件当 staging，验证失败前不得复制或删除。
#[test]
fn malformed_staging_intent_never_touches_live_settings() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    write_file(root.path(), "settings.toml", b"live-settings");
    let backup_relative = write_staging_intent(
        root.path(),
        TEST_OPERATION_DIR,
        TEST_OPERATION_ID,
        "staging-intent-malformed.json",
        "legacy.txt",
        "settings.toml",
    );
    let intent_relative = format!("{TEST_OPERATION_DIR}/staging-intent-malformed.json");

    assert!(super::reconcile_staging_intents(root.path()).is_err());
    let lease_path = root_lease_path(root.path()).expect("派生根租约路径");
    assert!(
        FileDataMigrationRepository::new(root.path())
            .migrate()
            .is_err()
    );
    assert!(!root.path().join(".storage.lock").exists());
    assert!(!lease_path.exists());

    assert_eq!(
        fs::read(root.path().join("settings.toml")).unwrap(),
        b"live-settings"
    );
    assert!(root.path().join(&intent_relative).is_file());
    assert!(!root.path().join(&backup_relative).exists());
    assert!(!root.path().join("legacy.txt").exists());
}

/// detach 尚未发生或已经回滚时，original 存在即可干净清理 stale intent。
#[test]
fn unstarted_staging_intent_is_removed_without_touching_original() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    write_file(root.path(), "legacy.txt", b"original-still-live");
    let staging_relative = format!(".kerminal-quarantine-{TEST_STAGING_ID}.staging");
    let backup_relative = write_staging_intent(
        root.path(),
        TEST_OPERATION_DIR,
        TEST_OPERATION_ID,
        "staging-intent-unstarted.json",
        "legacy.txt",
        &staging_relative,
    );
    let intent_relative = format!("{TEST_OPERATION_DIR}/staging-intent-unstarted.json");

    let summary = super::reconcile_staging_intents(root.path()).expect("stale intent 可清理");

    assert!(summary.is_empty());
    assert_eq!(
        fs::read(root.path().join("legacy.txt")).unwrap(),
        b"original-still-live"
    );
    assert!(!root.path().join(&intent_relative).exists());
    assert!(!root.path().join(&backup_relative).exists());
    assert!(
        !root
            .path()
            .join(format!("{TEST_OPERATION_DIR}/manifest.json"))
            .exists()
    );
    assert!(
        !root
            .path()
            .join(format!("{TEST_OPERATION_DIR}/receipt.json"))
            .exists()
    );
}

/// 崩溃留下部分 backup 时，必须从 intact staging 删除旧副本、重复制并校验。
#[test]
fn partial_backup_is_replaced_from_verified_staging() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    let staging_relative = format!(".kerminal-quarantine-{TEST_STAGING_ID}.staging");
    write_file(root.path(), &staging_relative, b"complete-staging-bytes");
    let backup_relative = write_staging_intent(
        root.path(),
        TEST_OPERATION_DIR,
        TEST_OPERATION_ID,
        "staging-intent-partial.json",
        "legacy.txt",
        &staging_relative,
    );
    write_file(root.path(), &backup_relative, b"partial");
    let intent_relative = format!("{TEST_OPERATION_DIR}/staging-intent-partial.json");

    let summary = super::reconcile_staging_intents(root.path()).expect("部分备份可续传");

    assert_eq!(summary.items.len(), 1);
    assert_eq!(
        fs::read(root.path().join(&backup_relative)).unwrap(),
        b"complete-staging-bytes"
    );
    assert!(!root.path().join(&staging_relative).exists());
    assert!(!root.path().join(&intent_relative).exists());
    let manifest: Value = serde_json::from_slice(
        &fs::read(
            root.path()
                .join(format!("{TEST_OPERATION_DIR}/manifest.json")),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["entries"].as_array().unwrap().len(), 1);
    assert_eq!(
        manifest["entries"][0]["sha256"],
        journal::sha256(b"complete-staging-bytes")
    );
    let receipt: Value = serde_json::from_slice(
        &fs::read(
            root.path()
                .join(format!("{TEST_OPERATION_DIR}/receipt.json")),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(receipt["completed"], true);
}

/// 同一操作的多个 intent 必须合并成一份完整 manifest，再统一清理和发布回执。
#[test]
fn multiple_intents_in_one_operation_publish_one_complete_manifest() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    let first_staging = ".kerminal-quarantine-11111111111111111111111111111111.staging";
    let second_staging = ".kerminal-quarantine-22222222222222222222222222222222.staging";
    write_file(root.path(), first_staging, b"first");
    write_file(root.path(), second_staging, b"second");
    let first_backup = write_staging_intent(
        root.path(),
        TEST_OPERATION_DIR,
        TEST_OPERATION_ID,
        "staging-intent-first.json",
        "first.txt",
        first_staging,
    );
    let second_backup = write_staging_intent(
        root.path(),
        TEST_OPERATION_DIR,
        TEST_OPERATION_ID,
        "staging-intent-second.json",
        "second.txt",
        second_staging,
    );

    let summary = super::reconcile_staging_intents(root.path()).expect("同操作多 intent 可恢复");

    assert_eq!(summary.items.len(), 2);
    assert_eq!(fs::read(root.path().join(first_backup)).unwrap(), b"first");
    assert_eq!(
        fs::read(root.path().join(second_backup)).unwrap(),
        b"second"
    );
    assert!(!root.path().join(first_staging).exists());
    assert!(!root.path().join(second_staging).exists());
    let manifest: Value = serde_json::from_slice(
        &fs::read(
            root.path()
                .join(format!("{TEST_OPERATION_DIR}/manifest.json")),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["entries"].as_array().unwrap().len(), 2);
    let receipt: Value = serde_json::from_slice(
        &fs::read(
            root.path()
                .join(format!("{TEST_OPERATION_DIR}/receipt.json")),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(receipt["entries"].as_array().unwrap().len(), 2);
    assert!(!super::has_staging_intents(root.path()).unwrap());
}

/// 已发布 manifest 后，目录内部分删除的 staging 必须按备份子集续删并完成回执。
#[test]
fn published_manifest_resumes_partially_deleted_staging_directory() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    let staging_relative = format!(".kerminal-quarantine-{TEST_STAGING_ID}.staging");
    let intent_relative = format!("{TEST_OPERATION_DIR}/staging-intent-directory.json");
    let backup_relative = write_published_directory_fixture(
        root.path(),
        &staging_relative,
        "legacy-dir",
        "staging-intent-directory.json",
        false,
    );

    let summary = super::reconcile_staging_intents(root.path()).expect("目录子集可续删");

    assert_eq!(summary.items.len(), 1);
    assert!(!root.path().join(&staging_relative).exists());
    assert!(!root.path().join(&intent_relative).exists());
    let backup = root.path().join(&backup_relative);
    assert_eq!(fs::read(backup.join("a.txt")).unwrap(), b"alpha");
    assert_eq!(fs::read(backup.join("b.txt")).unwrap(), b"beta");
    let receipt: Value = serde_json::from_slice(
        &fs::read(
            root.path()
                .join(format!("{TEST_OPERATION_DIR}/receipt.json")),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(receipt["completed"], true);
}

/// 已发布 manifest 不能把额外未备份文件当作可删除的目录子集。
#[test]
fn published_manifest_rejects_extra_staging_file_without_cleanup() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    let staging_relative = format!(".kerminal-quarantine-{TEST_STAGING_ID}.staging");
    let intent_relative = format!("{TEST_OPERATION_DIR}/staging-intent-directory-extra.json");
    let backup_relative = write_published_directory_fixture(
        root.path(),
        &staging_relative,
        "legacy-dir",
        "staging-intent-directory-extra.json",
        true,
    );

    let error = super::reconcile_staging_intents(root.path()).expect_err("额外文件必须冲突");

    assert!(matches!(
        error,
        kerminal_application::AppError::Conflict { .. }
    ));
    assert!(root.path().join(&staging_relative).join("b.txt").is_file());
    assert!(root.path().join(&staging_relative).join("c.txt").is_file());
    assert!(root.path().join(&intent_relative).is_file());
    assert!(
        !root
            .path()
            .join(format!("{TEST_OPERATION_DIR}/receipt.json"))
            .exists()
    );
    let backup = root.path().join(&backup_relative);
    assert_eq!(fs::read(backup.join("a.txt")).unwrap(), b"alpha");
    assert_eq!(fs::read(backup.join("b.txt")).unwrap(), b"beta");
    assert!(!backup.join("c.txt").exists());
}

/// 上次整根备份已 rename 但初始化失败时，重试必须交付并清除 pending backup receipt。
#[test]
fn pending_backup_receipt_is_delivered_and_cleared_on_retry() {
    let root = tempfile::tempdir().expect("隔离根可创建");
    write_file(
        root.path(),
        marker::MARKER_FILE_NAME,
        &marker::current_marker_bytes(),
    );
    write_file(
        root.path(),
        ".kerminal-recovery/previous-root-backup.json",
        br#"{"backupDirectoryName":"root-backup-123"}"#,
    );

    let report = FileDataMigrationRepository::new(root.path())
        .migrate()
        .expect("pending receipt 不应阻断当前根幂等迁移");
    let summary = report.recovery_summary.expect("返回待交付备份回执");
    assert_eq!(
        summary.previous_root_backup_name.as_deref(),
        Some("root-backup-123")
    );
    assert!(
        !root
            .path()
            .join(".kerminal-recovery/previous-root-backup.json")
            .exists()
    );
}

/// 多批次隔离目录并存时，摘要必须指向 `.kerminal-recovery` 公共父目录。
#[test]
fn multi_round_recovery_summary_uses_common_parent() {
    let mut target = None;
    super::super::merge_recovery_summary(
        &mut target,
        StartupRecoverySummary {
            recovery_dir_relative_path: Some(".kerminal-recovery/batch-a".to_owned()),
            ..StartupRecoverySummary::default()
        },
    );
    super::super::merge_recovery_summary(
        &mut target,
        StartupRecoverySummary {
            recovery_dir_relative_path: Some(".kerminal-recovery/batch-b".to_owned()),
            ..StartupRecoverySummary::default()
        },
    );
    assert_eq!(
        target
            .and_then(|summary| summary.recovery_dir_relative_path)
            .as_deref(),
        Some(RECOVERY_DIRECTORY)
    );
}
