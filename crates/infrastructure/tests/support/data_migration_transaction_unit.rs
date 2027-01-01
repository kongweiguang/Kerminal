//! 迁移文件事务故障注入、恢复与 Fresh 初始化测试。
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
};

use crate::storage::{StorageCoordinator, commit_staged_file};
use kerminal_application::{AppError, data_migration::DataMigrationOutcome};
use rusqlite::{Connection, OpenFlags};
use uuid::Uuid;

use super::super::{DataMigrationRepository, FileDataMigrationRepository};
use super::*;
use crate::data_migration::workspace::outcome::AgentBatch;

const PREVIOUS_GUIDE_V6: &str =
    include_str!("../../../../tests/fixtures/configuration/config-guide-v6.md");
const LEGACY_V1_SCHEMA: &str = include_str!("../../../../tests/fixtures/command_history/v1.sql");
const LEGACY_V2_MIGRATION: &str =
    include_str!("../../../../tests/fixtures/command_history/v2-from-v1.sql");

/// 构造 schema 2 旧库，供 active SQLite journal 恢复测试使用。
fn create_schema_two_database(path: &Path) {
    fs::create_dir_all(path.parent().expect("database parent")).expect("create database parent");
    let connection = Connection::open(path).expect("create legacy database");
    connection
        .execute_batch(LEGACY_V1_SCHEMA)
        .expect("create schema 1");
    connection
        .execute_batch(LEGACY_V2_MIGRATION)
        .expect("migrate fixture to schema 2");
    connection
        .pragma_update(None, "user_version", 2_u32)
        .expect("mark schema 2");
}

/// 按 SQLite 的固定后缀构造 sidecar 路径，不解析或 canonicalize 用户路径。
fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

/// 复制带未 checkpoint WAL 的旧库，确保恢复测试经过真实 SQLite sidecar 状态。
fn create_uncheckpointed_wal_database(root: &Path) {
    let live = root.join("live-writer/command.sqlite");
    create_schema_two_database(&live);
    let writer = Connection::open(&live).expect("open live WAL source");
    writer
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .expect("enable WAL");
    writer
        .execute(
            "INSERT INTO command_history(id, command, source, target) VALUES ('wal-only-row', 'printf wal-marker', 'user', 'local')",
            [],
        )
        .expect("insert WAL-only row");
    let target = root.join("data/command.sqlite");
    fs::create_dir_all(target.parent().expect("target parent")).expect("create target parent");
    fs::copy(&live, &target).expect("copy main database");
    for suffix in ["-wal", "-shm"] {
        fs::copy(sidecar_path(&live, suffix), sidecar_path(&target, suffix)).expect("copy sidecar");
    }
    drop(writer);
    fs::remove_dir_all(root.join("live-writer")).expect("remove live writer fixture");
}

/// 创建一个可真实恢复的 settings 变更，并在提交前发布同一 journal。
fn prepared_transaction(root: &Path) -> MigrationJournal {
    fs::create_dir_all(root).expect("迁移根可创建");
    let before = b"theme = \"system\"\n".to_vec();
    fs::write(root.join("settings.toml"), &before).expect("源设置可写入");
    let operation_id = Uuid::new_v4().to_string();
    let operation_dir = journal::operation_directory(root, &operation_id);
    journal::ensure_directory(root, &operation_dir).expect("操作目录可创建");
    let journal_value = prepare_file_journal(
        root,
        &operation_id,
        vec![
            FileEdit {
                relative_path: "settings.toml".into(),
                before: Some(before),
                after: b"theme = \"dark\"\n".to_vec(),
            },
            FileEdit {
                relative_path: marker::MARKER_FILE_NAME.into(),
                before: None,
                after: marker::current_marker_bytes(),
            },
        ],
        None,
    )
    .expect("文件 staging 和 before 备份可准备");
    journal::write_journal(root, &journal_value, true).expect("prepared journal 可原子发布");
    journal_value
}

/// 在独立的相对路径根完成清理，验证 `./` 与中文目录名不被 private 写入器误拒绝。
struct RelativeRoot(PathBuf);

impl Drop for RelativeRoot {
    /// 测试退出时只移除本测试 UUID 目录，不碰工作区其它数据。
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Windows ACL 接口必须接受长相对路径，否则 Fresh 根中的标准 Profile 无法暂存。
#[cfg(windows)]
#[test]
fn migration_staging_protects_long_relative_paths() {
    let relative = RelativeRoot(PathBuf::from(format!(
        "./.kerminal-migration-acl-test-{}",
        Uuid::new_v4().simple()
    )));
    let path = relative
        .0
        .join(".kerminal-migration")
        .join(Uuid::new_v4().to_string())
        .join("staged/managed/profiles")
        .join(format!("standard-{}.toml", "a".repeat(64)));
    let absolute = std::env::current_dir()
        .expect("读取测试工作目录")
        .join(&path);
    assert!(absolute.as_os_str().len() > 260);
    journal::write_new_file(Path::new("."), &path, b"isolated test data")
        .expect("长路径文件可建立私有 ACL");
    assert_eq!(
        fs::read(&path).expect("已保护文件可读"),
        b"isolated test data"
    );
}

/// 当前数据根的显式导入中断后必须沿原 journal 前滚，保留已有组并避免二次创建。
#[test]
fn interrupted_profile_import_resumes_original_plan_and_is_idempotent() {
    let parent = tempfile::tempdir().expect("创建隔离来源和目标");
    let source = parent.path().join("source");
    let target = parent.path().join("target");
    fs::create_dir_all(source.join("profiles")).unwrap();
    fs::create_dir_all(source.join("hosts")).unwrap();
    fs::create_dir_all(target.join("hosts")).unwrap();
    let marker_bytes = marker::current_marker_bytes();
    fs::write(target.join(marker::MARKER_FILE_NAME), &marker_bytes).unwrap();
    let original_groups = concat!(
        "schema_version = 1\n[[groups]]\nid = \"existing\"\nname = \"Existing\"\n",
        "sort_order = 0\ncreated_at = \"1\"\nupdated_at = \"2\"\n",
    );
    fs::write(target.join("hosts/groups.toml"), original_groups).unwrap();
    fs::write(
        source.join("hosts/groups.toml"),
        concat!(
            "schema_version = 1\n[[groups]]\nid = \"ops\"\nname = \"Ops\"\n",
            "sort_order = 1\ncreated_at = \"1\"\nupdated_at = \"2\"\n",
        ),
    )
    .unwrap();
    let original_profile = concat!(
        "schema_version = 1\nid = \"work\"\nname = \"Work\"\nshell = \"cmd.exe\"\n",
        "args = []\nenv = { PASSWORD = \"isolated-secret\" }\nis_default = true\n",
        "sidebar_group_id = \"ops\"\nsort_order = 0\ncreated_at = \"1\"\nupdated_at = \"2\"\n",
    );
    fs::write(source.join("profiles/work.toml"), original_profile).unwrap();
    let plan = super::super::profile_import::plan_profile_import(&source, &target)
        .expect("完整来源可规划");
    assert_eq!(plan.preview.new_profiles, 1);
    assert_eq!(plan.preview.new_hosts, 1);
    assert!(plan.preview.groups_changed && plan.preview.vault_changed);
    let mut edits = plan.edits;
    edits.push(FileEdit {
        relative_path: marker::MARKER_FILE_NAME.into(),
        before: Some(marker_bytes.clone()),
        after: marker_bytes.clone(),
    });
    let operation_id = Uuid::new_v4().to_string();
    let operation_dir = journal::operation_directory(&target, &operation_id);
    journal::ensure_directory(&target, &operation_dir).unwrap();
    secure_operation_directory(&target, &operation_dir).unwrap();
    let mut active =
        prepare_file_journal(&target, &operation_id, edits, None).expect("真实导入计划可暂存");
    journal::write_journal(&target, &active, true).unwrap();
    let interrupted = resume_journal_with_hook(&target, &mut active, |point| {
        if point == FaultPoint::AfterManagedFile(0) {
            Err(AppError::conflict("注入导入中断"))
        } else {
            Ok(())
        }
    });
    assert!(interrupted.is_err());
    let repository = FileDataMigrationRepository::new(&target);
    assert!(repository.inspect().unwrap().recovery_pending);
    assert!(repository.import_legacy_profiles(&source).is_err());

    let resumed = repository.migrate().expect("按原导入计划恢复");
    assert_eq!(resumed.outcome, DataMigrationOutcome::Resumed);
    assert!(resumed.resumed);
    assert_eq!(
        fs::read(target.join(marker::MARKER_FILE_NAME)).unwrap(),
        marker_bytes
    );
    assert_eq!(
        fs::read_to_string(operation_dir.join("before/managed/hosts/groups.toml")).unwrap(),
        original_groups
    );
    let groups: toml::Value =
        toml::from_str(&fs::read_to_string(target.join("hosts/groups.toml")).unwrap()).unwrap();
    let group_ids = groups["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|group| group["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(group_ids, vec!["existing", "ops"]);
    assert_eq!(
        fs::read_to_string(source.join("profiles/work.toml")).unwrap(),
        original_profile
    );
    assert_eq!(
        repository.import_legacy_profiles(&source).unwrap().outcome,
        DataMigrationOutcome::AlreadyCurrent
    );
    assert_eq!(fs::read_dir(target.join("hosts")).unwrap().count(), 2);
}

/// pending sibling 已发布但目标仍为 before 时，重入应复用 pending 并完成 marker 最后提交。
#[test]
fn interrupted_after_pending_resumes_without_rebuilding_stage() {
    let root = tempfile::tempdir().expect("隔离迁移根可创建");
    let mut journal_value = prepared_transaction(root.path());
    let result = resume_journal_with_hook(root.path(), &mut journal_value, |point| {
        if point == FaultPoint::AfterManagedPending(0) {
            Err(AppError::conflict("测试注入的中断"))
        } else {
            Ok(())
        }
    });

    assert!(matches!(result, Err(AppError::Conflict { .. })));
    assert_eq!(
        fs::read(root.path().join("settings.toml")).expect("before 保留"),
        b"theme = \"system\"\n"
    );
    assert!(matches!(
        marker::read_marker(root.path()).expect("marker 可读"),
        marker::MarkerRead::Missing
    ));
    let recovered = journal::read_active_journal(root.path())
        .expect("active journal 可读")
        .expect("恢复 journal 保留");
    let stage = staged_path(
        &journal::operation_directory(root.path(), &recovered.operation_id),
        "settings.toml",
    )
    .expect("stage 路径固定");
    assert!(!stage.exists());

    resume_journal(root.path(), recovered).expect("pending 可恢复提交");
    assert_eq!(
        fs::read(root.path().join("settings.toml")).expect("after 已提交"),
        b"theme = \"dark\"\n"
    );
    assert!(matches!(
        marker::read_marker(root.path()).expect("marker 可读"),
        marker::MarkerRead::Current
    ));
    assert_eq!(
        journal::read_active_journal(root.path())
            .expect("active journal 可读")
            .expect("已提交 journal 保留")
            .state,
        JournalState::Committed
    );
}

/// 普通文件已提交但 marker 尚未提交时，重入应识别 after 并只补齐 marker 与 journal。
#[test]
fn interrupted_after_managed_commit_resumes_marker_last() {
    let root = tempfile::tempdir().expect("隔离迁移根可创建");
    let mut journal_value = prepared_transaction(root.path());
    let result = resume_journal_with_hook(root.path(), &mut journal_value, |point| {
        if point == FaultPoint::AfterManagedFile(0) {
            Err(AppError::conflict("测试注入的中断"))
        } else {
            Ok(())
        }
    });

    assert!(matches!(result, Err(AppError::Conflict { .. })));
    assert_eq!(
        fs::read(root.path().join("settings.toml")).expect("业务文件已提交"),
        b"theme = \"dark\"\n"
    );
    assert!(matches!(
        marker::read_marker(root.path()).expect("marker 可读"),
        marker::MarkerRead::Missing
    ));
    let recovered = journal::read_active_journal(root.path())
        .expect("active journal 可读")
        .expect("恢复 journal 保留");
    resume_journal(root.path(), recovered).expect("marker 可恢复提交");

    assert!(matches!(
        marker::read_marker(root.path()).expect("marker 可读"),
        marker::MarkerRead::Current
    ));
    assert_eq!(
        journal::read_active_journal(root.path())
            .expect("active journal 可读")
            .expect("已提交 journal 保留")
            .state,
        JournalState::Committed
    );
}

/// 外部第三值不属于 CAS 的 before/after，恢复必须阻断并保留 marker 未提交与备份。
#[test]
fn third_value_blocks_resume_and_preserves_evidence() {
    let root = tempfile::tempdir().expect("隔离迁移根可创建");
    let mut journal_value = prepared_transaction(root.path());
    let _ = resume_journal_with_hook(root.path(), &mut journal_value, |point| {
        if point == FaultPoint::AfterManagedPending(0) {
            Err(AppError::conflict("测试注入的中断"))
        } else {
            Ok(())
        }
    });
    fs::write(root.path().join("settings.toml"), b"theme = \"external\"\n")
        .expect("模拟并发外部写入");
    let recovered = journal::read_active_journal(root.path())
        .expect("active journal 可读")
        .expect("恢复 journal 保留");
    let operation_id = recovered.operation_id.clone();

    assert!(matches!(
        resume_journal(root.path(), recovered),
        Err(AppError::Conflict { .. })
    ));
    assert!(matches!(
        marker::read_marker(root.path()).expect("marker 可读"),
        marker::MarkerRead::Missing
    ));
    let backup = backup_path(
        &journal::operation_directory(root.path(), &operation_id),
        "settings.toml",
    )
    .expect("before 路径固定");
    assert_eq!(
        fs::read(backup).expect("before 备份保留"),
        b"theme = \"system\"\n"
    );
}

/// marker 已提交而 journal 状态写回前中断时，重入完整回读后收敛为 Committed。
#[test]
fn interrupted_after_marker_commit_is_confirmed_on_resume() {
    let root = tempfile::tempdir().expect("隔离迁移根可创建");
    let mut journal_value = prepared_transaction(root.path());
    let result = resume_journal_with_hook(root.path(), &mut journal_value, |point| {
        if point == FaultPoint::AfterMarkerCommit {
            Err(AppError::conflict("测试注入的中断"))
        } else {
            Ok(())
        }
    });

    assert!(matches!(result, Err(AppError::Conflict { .. })));
    assert!(matches!(
        marker::read_marker(root.path()).expect("marker 可读"),
        marker::MarkerRead::Current
    ));
    let recovered = journal::read_active_journal(root.path())
        .expect("active journal 可读")
        .expect("恢复 journal 保留");
    assert_eq!(recovered.state, JournalState::Committing);
    resume_journal(root.path(), recovered).expect("已提交 marker 可确认收敛");
    assert_eq!(
        journal::read_active_journal(root.path())
            .expect("active journal 可读")
            .expect("已提交 journal 保留")
            .state,
        JournalState::Committed
    );
}

/// journal 发布结果未知时保留其 staging/backup，确定未发布时才清理本次 UUID 目录。
#[test]
fn uncertain_journal_publish_preserves_recovery_material() {
    let uncertain_root = tempfile::tempdir().expect("隔离迁移根可创建");
    let journal_value = prepared_transaction(uncertain_root.path());
    let operation_dir =
        journal::operation_directory(uncertain_root.path(), &journal_value.operation_id);
    let stage = staged_path(&operation_dir, "settings.toml").expect("stage 路径固定");
    let backup = backup_path(&operation_dir, "settings.toml").expect("backup 路径固定");

    let error = handle_journal_publish_error(
        uncertain_root.path(),
        &journal_value.operation_id,
        AppError::outcome_unknown("测试注入的 journal 回读未知"),
    );
    assert!(matches!(error, AppError::OutcomeUnknown { .. }));
    assert!(
        journal::read_active_journal(uncertain_root.path())
            .expect("已发布 journal 仍可读")
            .is_some()
    );
    assert_eq!(
        fs::read(stage).expect("未知结果 stage 保留"),
        b"theme = \"dark\"\n"
    );
    assert_eq!(
        fs::read(backup).expect("未知结果 backup 保留"),
        b"theme = \"system\"\n"
    );

    let unpublished_root = tempfile::tempdir().expect("另一隔离迁移根可创建");
    let before = b"theme = \"system\"\n".to_vec();
    fs::write(unpublished_root.path().join("settings.toml"), &before).expect("源设置可写入");
    let operation_id = Uuid::new_v4().to_string();
    let operation_dir = journal::operation_directory(unpublished_root.path(), &operation_id);
    journal::ensure_directory(unpublished_root.path(), &operation_dir)
        .expect("未发布操作目录可创建");
    let _ = prepare_file_journal(
        unpublished_root.path(),
        &operation_id,
        vec![
            FileEdit {
                relative_path: "settings.toml".into(),
                before: Some(before),
                after: b"theme = \"dark\"\n".to_vec(),
            },
            FileEdit {
                relative_path: marker::MARKER_FILE_NAME.into(),
                before: None,
                after: marker::current_marker_bytes(),
            },
        ],
        None,
    )
    .expect("未发布 staging 可准备");
    let error = handle_journal_publish_error(
        unpublished_root.path(),
        &operation_id,
        AppError::infrastructure("测试注入的确定未提交"),
    );
    assert!(matches!(error, AppError::Infrastructure { .. }));
    assert!(!operation_dir.exists());
}

/// 新的相对中文数据根应完成完整 Fresh 初始化，第二次调用只返回幂等回执。
#[test]
fn fresh_root_migrates_and_then_is_idempotent() {
    let relative = RelativeRoot(PathBuf::from(format!(
        "./.kerminal-migration-test-{}",
        Uuid::new_v4().simple()
    )));
    fs::create_dir_all(&relative.0).expect("相对中文根可创建");
    let repository = FileDataMigrationRepository::new(relative.0.as_path());

    let first = <FileDataMigrationRepository as DataMigrationRepository>::migrate(&repository)
        .expect("Fresh 根可初始化");
    assert_eq!(first.outcome, DataMigrationOutcome::Initialized);
    let profiles_dir = relative.0.join("profiles");
    let mut default_count = 0;
    let mut profile_count = 0;
    if profiles_dir.exists() {
        for entry in fs::read_dir(profiles_dir).expect("已发现的标准 Profile 可读取") {
            let entry = entry.expect("Profile 条目可读取");
            let value: toml::Value =
                toml::from_str(&fs::read_to_string(entry.path()).expect("Profile 可读"))
                    .expect("Profile 是有效 TOML");
            default_count +=
                usize::from(value.get("is_default").and_then(toml::Value::as_bool) == Some(true));
            profile_count += 1;
        }
    }
    assert_eq!(default_count, usize::from(profile_count > 0));
    assert_eq!(first.changed_file_count, 1 + profile_count);
    assert!(
        first
            .backup_relative_path
            .as_deref()
            .is_some_and(|path| { path.starts_with(journal::MIGRATION_DIRECTORY) })
    );
    assert!(matches!(
        marker::read_marker(&relative.0).expect("marker 可读"),
        marker::MarkerRead::Current
    ));

    let second = <FileDataMigrationRepository as DataMigrationRepository>::migrate(&repository)
        .expect("当前格式重入幂等");
    assert_eq!(second.outcome, DataMigrationOutcome::AlreadyCurrent);
    assert_eq!(second.changed_file_count, 0);
}

/// 未完成的事务目录丢失时进入根保护，恢复入口绝不能新建空目录或归档证据伪装可恢复。
#[test]
fn missing_operation_directory_is_not_recreated_by_resume() {
    let root = tempfile::tempdir().expect("隔离迁移根可创建");
    let journal_value = prepared_transaction(root.path());
    let operation_id = journal_value.operation_id.clone();
    let operation_dir = journal::operation_directory(root.path(), &operation_id);
    fs::remove_dir_all(&operation_dir).expect("模拟恢复材料丢失");

    let scan = journal::inspect_journals(root.path()).expect("journal scanner 返回状态");
    assert!(scan.blockers.is_empty());
    assert!(scan.has_root_protected());
    assert!(scan.quarantine_plans.is_empty());
    assert!(matches!(
        resume_journal(root.path(), journal_value),
        Err(AppError::Conflict { .. })
    ));
    assert!(!operation_dir.exists());
}

/// 当前 marker 下即使另一实例持有根锁，也应在无锁快速路径返回幂等结果。
#[test]
fn current_marker_fast_path_does_not_require_a_storage_lock() {
    let root = tempfile::tempdir().expect("隔离迁移根可创建");
    fs::write(
        root.path().join(marker::MARKER_FILE_NAME),
        marker::current_marker_bytes(),
    )
    .expect("当前 marker 可写入");
    let storage = StorageCoordinator::new(root.path());
    let _held_lock = storage.lock().expect("已持有同一用户数据根锁");
    let repository = FileDataMigrationRepository::new(root.path());
    let report = <FileDataMigrationRepository as DataMigrationRepository>::migrate(&repository)
        .expect("current fastpath 不等待或重入存储锁");
    assert_eq!(report.outcome, DataMigrationOutcome::AlreadyCurrent);
    assert_eq!(report.changed_file_count, 0);
}

/// Current roots update only a frozen guide and keep their format marker and unrelated settings intact.
///
/// @author kongweiguang
#[test]
fn current_contract_root_updates_frozen_guide_and_then_is_idempotent() {
    let root = tempfile::tempdir().expect("隔离迁移根可创建");
    let marker_bytes = marker::current_marker_bytes();
    let settings = b"schema_version = 99\nuser_extension = \"untouched\"\n";
    fs::write(root.path().join(marker::MARKER_FILE_NAME), &marker_bytes)
        .expect("current marker 可写入");
    fs::write(root.path().join("kerminal-config.md"), PREVIOUS_GUIDE_V6).expect("冻结旧指南可写入");
    fs::write(root.path().join("settings.toml"), settings).expect("用户设置可写入");
    let repository = FileDataMigrationRepository::new(root.path());

    let updated = repository.migrate().expect("current 根仅更新冻结指南");
    assert_eq!(updated.outcome, DataMigrationOutcome::Migrated);
    assert_eq!(updated.changed_file_count, 1);
    assert!(!updated.resumed);
    assert_eq!(
        fs::read(root.path().join("kerminal-config.md")).expect("新指南可读"),
        crate::configuration::managed_config_guide()
    );
    assert_eq!(
        fs::read(root.path().join(marker::MARKER_FILE_NAME)).expect("marker 原文保留"),
        marker_bytes
    );
    assert_eq!(
        fs::read(root.path().join("settings.toml")).expect("用户设置保留"),
        settings
    );
    let backup = root.path().join(
        updated
            .backup_relative_path
            .as_deref()
            .expect("指南备份回执"),
    );
    assert_eq!(
        fs::read(backup.join("before/managed/kerminal-config.md")).expect("冻结指南 before 有备份"),
        PREVIOUS_GUIDE_V6.as_bytes()
    );

    let repeated = repository.migrate().expect("再次调用保持幂等");
    assert_eq!(repeated.outcome, DataMigrationOutcome::AlreadyCurrent);
    assert_eq!(repeated.changed_file_count, 0);
    assert!(!repeated.resumed);
}

/// User-edited or unrecognized guide bytes remain caller-owned even when the root marker is current.
///
/// @author kongweiguang
#[test]
fn current_contract_root_preserves_user_edited_guide() {
    let root = tempfile::tempdir().expect("隔离迁移根可创建");
    let marker_bytes = marker::current_marker_bytes();
    let custom = format!("{PREVIOUS_GUIDE_V6}\n## My notes\nkeep this text\n");
    fs::write(root.path().join(marker::MARKER_FILE_NAME), &marker_bytes)
        .expect("current marker 可写入");
    fs::write(root.path().join("kerminal-config.md"), &custom).expect("用户指南可写入");
    let repository = FileDataMigrationRepository::new(root.path());

    let report = repository.migrate().expect("用户指南不阻断 current 根");
    assert_eq!(report.outcome, DataMigrationOutcome::AlreadyCurrent);
    assert_eq!(report.changed_file_count, 0);
    assert_eq!(
        fs::read(root.path().join("kerminal-config.md")).expect("用户指南仍可读"),
        custom.as_bytes()
    );
    assert_eq!(
        fs::read(root.path().join(marker::MARKER_FILE_NAME)).expect("marker 原文保留"),
        marker_bytes
    );
    assert!(!root.path().join(journal::MIGRATION_DIRECTORY).exists());
}

/// Noncanonical current markers (CRLF/comments) are preserved while the frozen guide updates.
///
/// @author kongweiguang
#[test]
fn current_guide_update_preserves_noncanonical_marker_exact_bytes() {
    for suffix in [
        b"# keep user marker formatting\n".as_slice(),
        b"\r\n# crlf comment\r\n".as_slice(),
    ] {
        let root = tempfile::tempdir().expect("隔离迁移根可创建");
        let mut marker_bytes = b"migration_contract = 5\r\ndata_format = 4\r\n".to_vec();
        marker_bytes.extend_from_slice(suffix);
        fs::write(root.path().join(marker::MARKER_FILE_NAME), &marker_bytes)
            .expect("带注释 current marker 可写入");
        fs::write(root.path().join("kerminal-config.md"), PREVIOUS_GUIDE_V6)
            .expect("冻结旧指南可写入");
        let repository = FileDataMigrationRepository::new(root.path());

        let report = repository
            .migrate()
            .expect("非规范 current marker 也应更新指南");
        assert_eq!(report.outcome, DataMigrationOutcome::Migrated);
        assert_eq!(report.changed_file_count, 1);
        assert_eq!(
            fs::read(root.path().join(marker::MARKER_FILE_NAME)).expect("原 marker 保留"),
            marker_bytes
        );
        assert_eq!(
            fs::read(root.path().join("kerminal-config.md")).expect("指南已更新"),
            crate::configuration::managed_config_guide()
        );
        let repeated = repository.migrate().expect("再次调用幂等");
        assert_eq!(repeated.outcome, DataMigrationOutcome::AlreadyCurrent);
        assert_eq!(
            fs::read(root.path().join(marker::MARKER_FILE_NAME)).expect("marker 仍保留"),
            marker_bytes
        );
    }
}

/// A current-marker guide journal interrupted after publishing its pending sibling resumes in place.
///
/// @author kongweiguang
#[test]
fn current_guide_transaction_recovers_after_pending_publish_interruption() {
    let root = tempfile::tempdir().expect("隔离迁移根可创建");
    let marker_bytes = marker::current_marker_bytes();
    fs::write(root.path().join(marker::MARKER_FILE_NAME), &marker_bytes)
        .expect("current marker 可写入");
    fs::write(root.path().join("kerminal-config.md"), PREVIOUS_GUIDE_V6).expect("冻结旧指南可写入");
    let guide_edit = super::super::configuration::plan_current_config_guide_edit(root.path())
        .expect("current 指南 planner 可读")
        .expect("冻结指南具有更新计划");
    let operation_id = Uuid::new_v4().to_string();
    let operation_dir = journal::operation_directory(root.path(), &operation_id);
    journal::ensure_directory(root.path(), &operation_dir).expect("操作目录可创建");
    let journal_value = prepare_file_journal(
        root.path(),
        &operation_id,
        vec![
            guide_edit,
            FileEdit {
                relative_path: marker::MARKER_FILE_NAME.into(),
                before: Some(marker_bytes.clone()),
                after: marker_bytes.clone(),
            },
        ],
        None,
    )
    .expect("current same-value marker sentinel 可记录");
    // 同值 marker 不能借道恢复其它业务文件，也不能伪造原本缺失的指南。
    let mut unrelated_file = journal_value.clone();
    unrelated_file.files[0].relative_path = "settings.toml".to_owned();
    assert!(verify_marker_before(root.path(), &operation_dir, &unrelated_file).is_err());
    let mut missing_guide_before = journal_value.clone();
    missing_guide_before.files[0].before_sha256 = None;
    assert!(verify_marker_before(root.path(), &operation_dir, &missing_guide_before).is_err());
    journal::write_journal(root.path(), &journal_value, true).expect("journal 可发布");
    let mut interrupted_journal = journal_value.clone();
    let interrupted = resume_journal_with_hook(root.path(), &mut interrupted_journal, |point| {
        if point == FaultPoint::AfterManagedPending(0) {
            Err(AppError::conflict("注入指南 pending 中断"))
        } else {
            Ok(())
        }
    });
    assert!(matches!(interrupted, Err(AppError::Conflict { .. })));

    let repository = FileDataMigrationRepository::new(root.path());
    let resumed = repository.migrate().expect("current 根只恢复原指南事务");
    assert_eq!(resumed.outcome, DataMigrationOutcome::Resumed);
    assert_eq!(resumed.changed_file_count, 1);
    assert!(resumed.resumed);
    assert_eq!(
        fs::read(root.path().join("kerminal-config.md")).expect("原指南 after 完成"),
        crate::configuration::managed_config_guide()
    );
    assert_eq!(
        fs::read(root.path().join(marker::MARKER_FILE_NAME)).expect("current marker 保持不变"),
        marker_bytes
    );
}

/// 契约 3 的在途计划先按原 after 前滚，再另立聚合事务，不能用新 planner 替换旧恢复材料。
/// @author kongweiguang
#[test]
fn interrupted_file_tabs_contract_resumes_then_aggregates_with_both_backups() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("workspace")).unwrap();
    let before = serde_json::to_vec(&serde_json::json!({
        "version":3,"sidebarMachines":[],"terminalPanes":[],"activeTabId":"b","focusedPaneId":"",
        "terminalTabs":[
            {"kind":"workspaceFile","id":"a","title":"A","machineId":"host:server","target":{"kind":"ssh","hostId":"server"},"path":"/etc/a","access":"editable","source":"sftp"},
            {"kind":"workspaceFile","id":"b","title":"B","machineId":"host:server","target":{"kind":"ssh","hostId":"server"},"path":"/etc/b","access":"readonly","source":"composeYaml"}
        ]
    })).unwrap();
    fs::write(root.path().join("workspace/session.json"), &before).unwrap();
    let mut original_after: serde_json::Value = serde_json::from_slice(&before).unwrap();
    original_after["oldJournalEvidence"] = serde_json::json!({"keep":true});
    let after = serde_json::to_vec(&original_after).unwrap();
    let operation_id = Uuid::new_v4().to_string();
    journal::ensure_directory(
        root.path(),
        &journal::operation_directory(root.path(), &operation_id),
    )
    .unwrap();
    let mut previous = prepare_file_journal(
        root.path(),
        &operation_id,
        vec![
            FileEdit {
                relative_path: "workspace/session.json".into(),
                before: Some(before.clone()),
                after: after.clone(),
            },
            FileEdit {
                relative_path: marker::MARKER_FILE_NAME.into(),
                before: None,
                after: marker::file_tabs_marker_bytes(),
            },
        ],
        None,
    )
    .unwrap();
    journal::write_journal(root.path(), &previous, true).unwrap();
    assert!(
        resume_journal_with_hook(root.path(), &mut previous, |point| {
            if point == FaultPoint::AfterManagedPending(0) {
                Err(AppError::conflict("注入契约 3 中断"))
            } else {
                Ok(())
            }
        })
        .is_err()
    );
    assert_eq!(
        journal::inspect_journals(root.path())
            .unwrap()
            .target_migration_contract,
        Some(3)
    );
    let repository = FileDataMigrationRepository::new(root.path());
    let report = repository.migrate().expect("旧事务恢复后升级聚合契约");
    assert!(report.resumed);
    assert_eq!(report.backup_relative_paths.len(), 2);
    assert_eq!(
        fs::read(
            root.path()
                .join(&report.backup_relative_paths[0])
                .join("before/managed/workspace/session.json")
        )
        .unwrap(),
        before
    );
    assert_eq!(
        fs::read(
            root.path()
                .join(&report.backup_relative_paths[1])
                .join("before/managed/workspace/session.json")
        )
        .unwrap(),
        after
    );
    let current: serde_json::Value =
        serde_json::from_slice(&fs::read(root.path().join("workspace/session.json")).unwrap())
            .unwrap();
    assert_eq!(current["terminalTabs"].as_array().unwrap().len(), 1);
    assert_eq!(current["terminalTabs"][0]["id"], "b");
    assert_eq!(
        current["terminalTabs"][0]["state"]["sourceTabIds"],
        serde_json::json!(["a", "b"])
    );
    assert_eq!(current["oldJournalEvidence"]["keep"], true);
    assert_eq!(
        repository.inspect().unwrap().readiness,
        DataMigrationReadiness::Current
    );
    assert_eq!(
        repository.migrate().unwrap().outcome,
        DataMigrationOutcome::AlreadyCurrent
    );
}

/// 工作区 CAS 冲突保留第三方改动与原 journal，不能发布 marker 冒称聚合完成。
/// @author kongweiguang
#[test]
fn file_workspace_transaction_cas_conflict_preserves_external_bytes_and_journal() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("workspace")).unwrap();
    let before =
        br#"{"version":3,"sidebarMachines":[],"terminalPanes":[],"terminalTabs":[]}"#.to_vec();
    fs::write(root.path().join("workspace/session.json"), &before).unwrap();
    let operation_id = Uuid::new_v4().to_string();
    journal::ensure_directory(
        root.path(),
        &journal::operation_directory(root.path(), &operation_id),
    )
    .unwrap();
    let active = prepare_file_journal(root.path(), &operation_id, vec![
        FileEdit { relative_path:"workspace/session.json".into(), before:Some(before), after:br#"{"version":3,"sidebarMachines":[],"terminalPanes":[],"terminalTabs":[],"planned":true}"#.to_vec() },
        FileEdit { relative_path:marker::MARKER_FILE_NAME.into(), before:None, after:marker::current_marker_bytes() },
    ], None).unwrap();
    journal::write_journal(root.path(), &active, true).unwrap();
    let third = b"third-party workspace bytes";
    fs::write(root.path().join("workspace/session.json"), third).unwrap();
    assert!(resume_journal(root.path(), active).is_err());
    assert_eq!(
        fs::read(root.path().join("workspace/session.json")).unwrap(),
        third
    );
    assert!(!root.path().join(marker::MARKER_FILE_NAME).exists());
    assert!(journal::read_active_journal(root.path()).unwrap().is_some());
}

/// 使用完整有效配置准备 contract 1 原计划，避免新版 planner 替代中断事务已经发布的 after。
fn previous_contract_transaction(root: &Path) -> MigrationJournal {
    fs::create_dir_all(root).expect("创建隔离迁移根");
    let before = b"schema_version = 1\n# before previous migration\n".to_vec();
    fs::write(root.join("settings.toml"), &before).expect("写入旧配置原文");
    let operation_id = Uuid::new_v4().to_string();
    journal::ensure_directory(root, &journal::operation_directory(root, &operation_id))
        .expect("创建旧操作目录");
    let journal_value = prepare_file_journal(
        root,
        &operation_id,
        vec![
            FileEdit {
                relative_path: "settings.toml".into(),
                before: Some(before),
                after: b"schema_version = 1\n# original contract one after\n".to_vec(),
            },
            FileEdit {
                relative_path: marker::MARKER_FILE_NAME.into(),
                before: None,
                after: marker::previous_marker_bytes(),
            },
        ],
        None,
    )
    .expect("旧契约原计划可准备");
    journal::write_journal(root, &journal_value, true).expect("发布旧 active");
    journal_value
}

/// 先按旧 journal 前滚，再在同一 repository 调用升级到 contract 2，回执保留两份备份与累计数量。
#[test]
fn previous_pending_journal_resumes_then_upgrades_before_returning() {
    let root = tempfile::tempdir().expect("创建隔离根");
    let mut previous = previous_contract_transaction(root.path());
    let interrupted = resume_journal_with_hook(root.path(), &mut previous, |point| {
        if point == FaultPoint::AfterManagedPending(0) {
            Err(AppError::conflict("注入旧契约中断"))
        } else {
            Ok(())
        }
    });
    assert!(interrupted.is_err());
    let repository = FileDataMigrationRepository::new(root.path());
    let report = repository.migrate().expect("旧计划恢复后继续新契约升级");

    assert!(report.resumed);
    assert_eq!(report.outcome, DataMigrationOutcome::Resumed);
    assert_eq!(report.changed_file_count, 3);
    assert_eq!(report.backup_relative_paths.len(), 2);
    assert_eq!(
        report.backup_relative_path.as_ref(),
        report.backup_relative_paths.last()
    );
    assert_eq!(
        fs::read(root.path().join("settings.toml")).expect("原 after 保留"),
        b"schema_version = 1\n# original contract one after\n",
    );
    let first_backup = root.path().join(&report.backup_relative_paths[0]);
    assert_eq!(
        fs::read(first_backup.join("before/managed/settings.toml")).expect("旧 before 备份保留"),
        b"schema_version = 1\n# before previous migration\n",
    );
    assert!(first_backup.join("committed.json").is_file());
    let second_backup = root.path().join(&report.backup_relative_paths[1]);
    assert_eq!(
        fs::read(second_backup.join("before/managed/.kerminal-format.toml"))
            .expect("旧 marker 原文备份保留"),
        marker::previous_marker_bytes(),
    );
    assert!(matches!(
        marker::read_marker(root.path()).expect("最终 marker 可读"),
        marker::MarkerRead::Current
    ));
    assert_eq!(
        repository.inspect().expect("最终预检可读").readiness,
        DataMigrationReadiness::Current
    );
}

/// 支持旧 marker 的注释和换行精确 CAS，重复执行不能再生成一套迁移备份。
#[test]
fn previous_marker_upgrade_backs_up_exact_source_and_is_idempotent() {
    let root = tempfile::tempdir().expect("创建隔离根");
    let original = b"# previous candidate\r\nmigration_contract = 1\r\ndata_format = 4\r\n";
    fs::write(root.path().join(marker::MARKER_FILE_NAME), original).expect("写入旧 marker");
    let repository = FileDataMigrationRepository::new(root.path());
    let inspection = repository.inspect().expect("旧契约可预检");
    assert_eq!(inspection.readiness, DataMigrationReadiness::Legacy);
    assert_eq!(inspection.migration_contract, Some(1));
    let report = repository.migrate().expect("显式升级旧契约");
    assert_eq!(report.outcome, DataMigrationOutcome::Migrated);
    assert_eq!(report.changed_file_count, 1);
    assert_eq!(report.backup_relative_paths.len(), 1);
    assert_eq!(
        fs::read(
            root.path()
                .join(&report.backup_relative_paths[0])
                .join("before/managed/.kerminal-format.toml")
        )
        .expect("精确 marker before 备份"),
        original,
    );
    let repeated = repository.migrate().expect("重复调用只读 current");
    assert_eq!(repeated.outcome, DataMigrationOutcome::AlreadyCurrent);
    assert!(repeated.backup_relative_paths.is_empty());
}

/// 已提交旧契约后的正常用户配置修改不应被历史 after 锁住，升级不能回放覆盖用户新值。
#[test]
fn completed_previous_journal_does_not_overwrite_later_user_edits() {
    let root = tempfile::tempdir().expect("创建隔离根");
    let previous = previous_contract_transaction(root.path());
    resume_journal(root.path(), previous).expect("旧迁移已提交");
    let user_value = b"schema_version = 1\n# user edited after contract one\n";
    fs::write(root.path().join("settings.toml"), user_value).expect("模拟正常用户编辑");
    let repository = FileDataMigrationRepository::new(root.path());
    let report = repository
        .migrate()
        .expect("基于新配置升级，不回放已提交旧计划");
    assert!(!report.resumed);
    assert_eq!(report.changed_file_count, 1);
    assert_eq!(report.backup_relative_paths.len(), 2);
    assert_eq!(
        fs::read(root.path().join("settings.toml")).expect("用户原文保留"),
        user_value
    );
    assert_eq!(
        repository.inspect().expect("最终契约完整").readiness,
        DataMigrationReadiness::Current
    );
}

/// 当前 marker 下损坏恢复文档进入隔离备份，迁移成功并保持原件安全。
#[test]
fn current_marker_with_invalid_transfer_recovery_is_quarantined_and_migrates() {
    let root = tempfile::tempdir().expect("创建隔离根");
    fs::write(
        root.path().join(marker::MARKER_FILE_NAME),
        marker::current_marker_bytes(),
    )
    .expect("写入当前 marker");
    fs::create_dir(root.path().join("data")).expect("创建恢复目录");
    let original = b"{\"schemaVersion\":999,\"records\":[]}";
    fs::write(root.path().join("data/transfer-recovery.json"), original).expect("写入未来恢复记录");
    let repository = FileDataMigrationRepository::new(root.path());
    let inspection = repository.inspect().expect("预检返回可自愈状态");
    assert_eq!(inspection.readiness, DataMigrationReadiness::Current);
    assert!(inspection.blockers.is_empty());
    assert!(!inspection.issues.is_empty());
    assert!(!inspection.requires_recovery());
    let report = repository.migrate().expect("自愈隔离不阻断启动");
    let summary = report.recovery_summary.expect("返回隔离摘要");
    assert_eq!(summary.items.len(), 1);
    assert_eq!(
        summary.items[0].original_relative_path,
        "data/transfer-recovery.json"
    );
    let backup = root.path().join(&summary.items[0].backup_relative_path);
    assert_eq!(fs::read(backup).expect("备份保留原文"), original);
    assert!(!root.path().join("data/transfer-recovery.json").exists());
    assert!(!root.path().join(journal::MIGRATION_DIRECTORY).exists());
}

/// 新备份集合字段是 additive：旧回执仍能解码，空集合不改变既有 console JSON 形状。
#[test]
fn migration_report_backup_collection_is_backward_compatible() {
    let old = r#"{"outcome":"alreadyCurrent","changedFileCount":0,"resumed":false,"backupRelativePath":null}"#;
    let decoded: DataMigrationReport = serde_json::from_str(old).expect("旧回执可解码");
    assert!(decoded.backup_relative_paths.is_empty());
    let encoded = serde_json::to_value(decoded).expect("当前回执可编码");
    assert!(encoded.get("backupRelativePaths").is_none());
    let report = report(
        DataMigrationOutcome::Migrated,
        1,
        false,
        Some(".kerminal-migration/example".to_owned()),
    );
    let encoded = serde_json::to_value(report).expect("有备份回执可编码");
    assert_eq!(encoded["backupRelativePath"], ".kerminal-migration/example");
    assert_eq!(
        encoded["backupRelativePaths"][0],
        ".kerminal-migration/example"
    );
}

/// 已提交的旧契约 active 与当前 marker 共存时不阻断启动，历史证据仍保持原样。
#[test]
fn current_marker_with_committed_previous_active_journal_stays_current() {
    let root = tempfile::tempdir().expect("创建隔离根");
    let previous = previous_contract_transaction(root.path());
    resume_journal(root.path(), previous.clone()).expect("旧契约已提交");
    fs::write(
        root.path().join(marker::MARKER_FILE_NAME),
        marker::current_marker_bytes(),
    )
    .expect("注入当前 marker");
    let repository = FileDataMigrationRepository::new(root.path());
    assert_eq!(
        repository.inspect().expect("当前可预检").readiness,
        DataMigrationReadiness::Current
    );
    assert_eq!(
        repository.migrate().expect("已提交旧事务不阻断").outcome,
        DataMigrationOutcome::AlreadyCurrent
    );
    assert_eq!(
        journal::read_active_journal(root.path())
            .expect("旧证据保留")
            .expect("active存在")
            .operation_id,
        previous.operation_id
    );
}

/// 新升级再次中断后只恢复该 active，但回执仍可定位旧收据与新 marker before 两份材料。
#[test]
fn interrupted_second_contract_keeps_the_first_backup_in_the_recovery_report() {
    let root = tempfile::tempdir().expect("创建隔离根");
    let mut previous = previous_contract_transaction(root.path());
    resume_journal(root.path(), previous.clone()).expect("原契约提交完成");
    previous.state = JournalState::Committed;
    journal::archive_committed_journal(root.path(), &previous).expect("保留旧完成收据");
    let next_id = Uuid::new_v4().to_string();
    journal::ensure_directory(
        root.path(),
        &journal::operation_directory(root.path(), &next_id),
    )
    .expect("创建后续操作目录");
    let mut next = prepare_file_journal(
        root.path(),
        &next_id,
        vec![FileEdit {
            relative_path: marker::MARKER_FILE_NAME.into(),
            before: Some(marker::previous_marker_bytes()),
            after: marker::current_marker_bytes(),
        }],
        None,
    )
    .expect("准备新 marker 原计划");
    journal::replace_archived_journal(root.path(), &previous, &next).expect("发布后续 active");
    let result = resume_journal_with_hook(root.path(), &mut next, |point| {
        if point == FaultPoint::AfterMarkerCommit {
            Err(AppError::conflict("注入第二次契约中断"))
        } else {
            Ok(())
        }
    });
    assert!(result.is_err());
    let report = FileDataMigrationRepository::new(root.path())
        .migrate()
        .expect("恢复新 active 并保留完整备份出口");
    assert!(report.resumed);
    assert_eq!(report.changed_file_count, 1);
    assert_eq!(report.backup_relative_paths.len(), 2);
    assert!(
        report
            .backup_relative_paths
            .contains(&backup_relative_path(&previous.operation_id))
    );
    assert_eq!(
        report.backup_relative_path,
        Some(backup_relative_path(&next_id))
    );
}

/// active journal 的 recovery_pending 必须跳过独立 SQLite 扫描，由 resume 处理 WAL/SHM 中断。
#[test]
fn recovery_pending_sqlite_journal_skips_standalone_scan_and_resumes_after_wal_move() {
    let root = tempfile::tempdir().expect("迁移根可创建");
    create_uncheckpointed_wal_database(root.path());
    let operation_id = Uuid::new_v4().to_string();
    let operation_dir = journal::operation_directory(root.path(), &operation_id);
    journal::ensure_directory(root.path(), &operation_dir).expect("操作目录可创建");
    let prepared = sqlite::prepare(root.path(), &operation_dir).expect("准备 SQLite 迁移");
    let sqlite_entry = prepared.journal.expect("旧库生成 SQLite journal");
    let journal_value = prepare_file_journal(
        root.path(),
        &operation_id,
        vec![FileEdit {
            relative_path: marker::MARKER_FILE_NAME.into(),
            before: None,
            after: marker::current_marker_bytes(),
        }],
        Some(sqlite_entry),
    )
    .expect("构造包含 SQLite 的 active journal");
    journal::write_journal(root.path(), &journal_value, true).expect("发布 active journal");

    // 模拟 WAL 已移入 before 备份、SHM 尚未移动的崩溃点；根内 SHM 仍保留。
    let raw_wal = operation_dir.join("sqlite/before/raw-sidecars/command.sqlite-wal");
    let root_wal = root.path().join("data/command.sqlite-wal");
    commit_staged_file(&root_wal, &raw_wal, CommitMode::MoveNoReplace)
        .expect("模拟 WAL 移动后中断");
    assert!(!root_wal.exists());
    assert!(raw_wal.exists());
    assert!(root.path().join("data/command.sqlite-shm").exists());

    let repository = FileDataMigrationRepository::new(root.path());
    let inspection = repository.inspect().expect("active journal 预检");
    assert!(inspection.recovery_pending);
    assert!(inspection.blockers.is_empty());
    let report = repository.migrate().expect("active journal 应前滚恢复");
    assert!(report.recovery_summary.is_none());
    assert_eq!(
        marker::read_marker(root.path()).unwrap(),
        marker::MarkerRead::Current
    );
    assert!(!root_wal.exists());
    assert!(!root.path().join("data/command.sqlite-shm").exists());

    let connection = Connection::open_with_flags(
        root.path().join("data/command.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("打开恢复后的数据库");
    let version: u32 = connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .expect("读取恢复后的 schema");
    let command: String = connection
        .query_row(
            "SELECT command FROM command_history WHERE id='wal-only-row'",
            [],
            |row| row.get(0),
        )
        .expect("读取 WAL 中的业务记录");
    assert_eq!(version, 3);
    assert_eq!(command, "printf wal-marker");
}

#[test]
fn agent_batch_commit_preserves_legacy_marker_and_records_completed_session() {
    let root = tempfile::tempdir().unwrap();
    fs::write(
        root.path().join(marker::MARKER_FILE_NAME),
        marker::previous_marker_bytes(),
    )
    .unwrap();
    for (id, bytes) in [
        ("a", b"session-a".as_slice()),
        ("b", b"session-b".as_slice()),
    ] {
        let path = root
            .path()
            .join("agents/sessions")
            .join(id)
            .join("session.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
    let edits = vec![
        FileEdit {
            relative_path: "agents/sessions/a/session.toml".into(),
            before: Some(b"session-a".to_vec()),
            after: b"session-a-after".to_vec(),
        },
        FileEdit {
            relative_path: "agents/sessions/b/session.toml".into(),
            before: Some(b"session-b".to_vec()),
            after: b"session-b-after".to_vec(),
        },
    ];
    let plan = PlannerOutcome {
        edits,
        completion: PlannerCompletion::BatchRequired,
        agent_batches: vec![
            AgentBatch {
                session_id: "a".to_owned(),
                edit_range: 0..1,
            },
            AgentBatch {
                session_id: "b".to_owned(),
                edit_range: 1..2,
            },
        ],
        ..PlannerOutcome::default()
    };
    let (report, session_id) = commit_next_agent_batch(root.path(), plan, None)
        .expect("first complete agent batch")
        .expect("batch exists");
    assert_eq!(session_id, "a");
    assert_eq!(report.changed_file_count, 1);
    assert_eq!(
        marker::read_marker(root.path()).unwrap(),
        marker::MarkerRead::PreviousSupported(marker::PREVIOUS_MIGRATION_CONTRACT)
    );
    assert_eq!(
        fs::read(root.path().join("agents/sessions/a/session.toml")).unwrap(),
        b"session-a-after"
    );
    assert_eq!(
        fs::read(root.path().join("agents/sessions/b/session.toml")).unwrap(),
        b"session-b"
    );
    let completed = journal::completed_agent_session_ids(root.path()).unwrap();
    assert!(completed.contains("a"));
    assert!(!completed.contains("b"));
}

#[test]
fn invalid_associated_edit_set_is_rejected_before_any_journal_or_file_write() {
    let root = tempfile::tempdir().unwrap();
    fs::write(
        root.path().join(marker::MARKER_FILE_NAME),
        marker::previous_marker_bytes(),
    )
    .unwrap();
    fs::write(root.path().join("settings.toml"), b"schema_version = 1\n").unwrap();
    let original_settings = fs::read(root.path().join("settings.toml")).unwrap();
    let inspection_result = inspection::inspect_root(root.path(), None, None).unwrap();
    let plan = PlannerOutcome {
        edits: vec![
            FileEdit {
                relative_path: "settings.toml".into(),
                before: Some(b"external-change".to_vec()),
                after: b"schema_version = 1\n# migrated\n".to_vec(),
            },
            FileEdit {
                relative_path: "profiles/good.toml".into(),
                before: None,
                after: b"schema_version = 1\nid = \"good\"\n".to_vec(),
            },
        ],
        ..PlannerOutcome::default()
    };
    assert!(apply_new_transaction_with_plan(root.path(), inspection_result, plan, None).is_err());
    assert_eq!(
        fs::read(root.path().join("settings.toml")).unwrap(),
        original_settings
    );
    assert!(!root.path().join("profiles/good.toml").exists());
    assert!(!root.path().join(journal::MIGRATION_DIRECTORY).exists());
}

#[test]
fn guide_failure_after_publish_is_not_disguised_and_preserves_active_evidence() {
    let root = tempfile::tempdir().unwrap();
    let marker_bytes = marker::current_marker_bytes();
    fs::write(root.path().join(marker::MARKER_FILE_NAME), &marker_bytes).unwrap();
    fs::write(root.path().join("kerminal-config.md"), PREVIOUS_GUIDE_V6).unwrap();
    let guide_edit = super::super::configuration::plan_current_config_guide_edit(root.path())
        .unwrap()
        .expect("frozen guide plan");
    let result = apply_current_guide_locked_inner_with_fault(root.path(), guide_edit, || {
        Err(AppError::infrastructure("injected post-publish failure"))
    });
    assert!(matches!(result, Err(GuideApplyError::Published(_))));
    let active = journal::read_active_journal(root.path())
        .unwrap()
        .expect("published guide journal must remain");
    assert_ne!(active.state, JournalState::Committed);
    assert!(journal::operation_directory(root.path(), &active.operation_id).is_dir());
    assert_eq!(
        fs::read(root.path().join("kerminal-config.md")).unwrap(),
        PREVIOUS_GUIDE_V6.as_bytes()
    );
    assert_eq!(
        fs::read(root.path().join(marker::MARKER_FILE_NAME)).unwrap(),
        marker_bytes
    );
}

/// 非 Agent planner 故障必须保留旧 marker；同一根解除故障后应能重新规划并完成升级。
#[test]
fn non_agent_planner_failure_defers_marker_and_retry_converges() {
    for stage in [
        "configuration",
        "workspace",
        "window_state",
        "operational_state",
    ] {
        let root = tempfile::tempdir().unwrap();
        let marker_path = root.path().join(marker::MARKER_FILE_NAME);
        fs::write(&marker_path, marker::previous_marker_bytes()).unwrap();
        let session_path = root.path().join("agents/sessions/ags-fixture/session.toml");
        fs::create_dir_all(session_path.parent().unwrap()).unwrap();
        let session_bytes =
            include_bytes!("../../../../tests/fixtures/agents/agent_session_v0_3_45.toml");
        fs::write(&session_path, session_bytes).unwrap();
        let fault = |candidate: &'static str| {
            if candidate == stage {
                Some(AppError::infrastructure(
                    "injected critical planner failure",
                ))
            } else {
                None
            }
        };

        let first = apply_locked_with_planner_fault(root.path(), &None, None, &fault);
        assert!(first.is_err(), "{stage} should defer migration");
        assert_eq!(
            fs::read(&marker_path).unwrap(),
            marker::previous_marker_bytes(),
            "{stage} must not advance the marker"
        );
        assert!(
            journal::read_active_journal(root.path()).unwrap().is_none(),
            "{stage} must not publish a transaction"
        );
        assert_eq!(
            fs::read(&session_path).unwrap(),
            session_bytes,
            "{stage} must not partially commit Agent edits"
        );

        let report = FileDataMigrationRepository::new(root.path())
            .migrate()
            .unwrap_or_else(|error| panic!("{stage} retry failed: {error:?}"));
        assert_eq!(report.outcome, DataMigrationOutcome::Migrated, "{stage}");
        assert_eq!(
            fs::read(&marker_path).unwrap(),
            marker::current_marker_bytes(),
            "{stage} retry should converge"
        );
    }
}
