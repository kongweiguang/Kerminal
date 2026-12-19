//! 迁移 journal 原子发布与失败结果的隔离测试。
//!
//! @author kongweiguang

use std::{fs, io, path::Path};

use kerminal_application::AppError;
use uuid::Uuid;

use super::*;

/// 构造最小但通过实际校验的 journal，用于注入原子发布阶段结果。
fn valid_journal() -> MigrationJournal {
    let settings = FileEdit {
        relative_path: "settings.toml".into(),
        before: None,
        after: b"theme = \"dark\"\n".to_vec(),
    };
    let marker_edit = FileEdit {
        relative_path: marker::MARKER_FILE_NAME.into(),
        before: None,
        after: marker::current_marker_bytes(),
    };
    MigrationJournal {
        schema_version: JOURNAL_SCHEMA,
        operation_id: Uuid::new_v4().to_string(),
        state: JournalState::Prepared,
        files: vec![file_entry(&settings), file_entry(&marker_edit)],
        sqlite: None,
    }
}

/// 收集 journal 根目录内的临时文件名，确认清理只触及本次随机 staging。
fn temporary_names(directory: &Path) -> Vec<String> {
    fs::read_dir(directory)
        .expect("迁移目录存在")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".active-") && name.ends_with(".tmp"))
        .collect()
}

/// 明确未提交时清理当前 staging，且不得移除目录内其他操作留下的文件。
#[test]
fn not_committed_removes_only_owned_active_stage() {
    let root = tempfile::tempdir().expect("隔离迁移根可创建");
    let journal = valid_journal();
    let migration_root = root.path().join(MIGRATION_DIRECTORY);
    ensure_directory(root.path(), &migration_root).expect("迁移目录可创建");
    let unrelated_stage = migration_root.join(".active-preserve.tmp");
    fs::write(&unrelated_stage, b"another writer evidence").expect("预置其他 staging");

    let result = write_journal_with_commit(root.path(), &journal, true, |_, _, _| {
        Err(AtomicCommitError::NotCommitted(io::Error::other(
            "injected",
        )))
    });

    assert!(matches!(result, Err(AppError::Infrastructure { .. })));
    assert_eq!(
        temporary_names(&migration_root),
        vec![String::from(".active-preserve.tmp")]
    );
    assert_eq!(
        fs::read(unrelated_stage).expect("其他 staging 保留"),
        b"another writer evidence"
    );
}

/// 未知且无法回读确认时保留唯一 staging，避免把可能已发布的 journal 变成不可恢复状态。
#[test]
fn unknown_without_matching_readback_preserves_active_stage() {
    let root = tempfile::tempdir().expect("隔离迁移根可创建");
    let journal = valid_journal();

    let result = write_journal_with_commit(root.path(), &journal, true, |_, _, _| {
        Err(AtomicCommitError::CommitUnknown(io::Error::other(
            "injected",
        )))
    });

    assert!(matches!(result, Err(AppError::OutcomeUnknown { .. })));
    let names = temporary_names(&root.path().join(MIGRATION_DIRECTORY));
    assert_eq!(names.len(), 1);
    assert!(
        fs::read(root.path().join(MIGRATION_DIRECTORY).join(&names[0]))
            .expect("未知结果 staging 内容保留")
            .starts_with(b"{\"schema_version\":1")
    );
}

/// 原子替换已落盘但目录同步结果未知时，完整回读相等即可确认发布成功。
#[test]
fn unknown_with_matching_readback_is_confirmed_committed() {
    let root = tempfile::tempdir().expect("隔离迁移根可创建");
    let journal = valid_journal();

    let result = write_journal_with_commit(root.path(), &journal, true, |stage, target, _| {
        fs::rename(stage, target).map_err(AtomicCommitError::NotCommitted)?;
        Err(AtomicCommitError::CommitUnknown(io::Error::other(
            "injected",
        )))
    });

    assert!(result.is_ok());
    assert!(temporary_names(&root.path().join(MIGRATION_DIRECTORY)).is_empty());
    let actual = read_active_journal(root.path())
        .expect("active journal 可读取")
        .expect("active journal 已发布");
    assert!(same_journal(&actual, &journal));
}

/// active 文件损坏或其 UUID 目录丢失时必须根保护，绝不能归档证据后放行普通服务。
#[test]
fn malformed_active_and_missing_operation_are_root_protected() {
    let root = tempfile::tempdir().expect("隔离迁移根可创建");
    let migration_root = root.path().join(MIGRATION_DIRECTORY);
    ensure_directory(root.path(), &migration_root).expect("迁移目录可创建");
    fs::create_dir(migration_root.join(ACTIVE_JOURNAL)).expect("用目录模拟非法 active");
    let scan = inspect_journals(root.path()).expect("扫描返回状态");
    assert!(scan.has_root_protected());
    assert!(scan.quarantine_plans.is_empty());
    assert!(migration_root.join(ACTIVE_JOURNAL).is_dir());

    fs::remove_dir(migration_root.join(ACTIVE_JOURNAL)).expect("移除非法 active");
    let journal = valid_journal();
    let bytes = serde_json::to_vec(&journal).expect("journal 可序列化");
    fs::write(migration_root.join(ACTIVE_JOURNAL), &bytes).expect("创建有效 active 内容");
    let scan = inspect_journals(root.path()).expect("扫描返回状态");
    assert!(scan.has_root_protected());
    assert!(scan.quarantine_plans.is_empty());
    assert_eq!(
        fs::read(migration_root.join(ACTIVE_JOURNAL)).unwrap(),
        bytes
    );
}

#[test]
fn current_root_with_unfinished_previous_contract_active_is_root_protected() {
    let root = tempfile::tempdir().expect("隔离迁移根可创建");
    fs::write(
        root.path().join(marker::MARKER_FILE_NAME),
        marker::current_marker_bytes(),
    )
    .unwrap();
    let mut journal = valid_journal();
    journal.files.last_mut().expect("marker entry").after_sha256 =
        sha256(&marker::previous_marker_bytes());
    assert!(validate_journal(&journal));
    ensure_directory(
        root.path(),
        &operation_directory(root.path(), &journal.operation_id),
    )
    .unwrap();
    let bytes = serde_json::to_vec(&journal).unwrap();
    fs::write(
        root.path().join(MIGRATION_DIRECTORY).join(ACTIVE_JOURNAL),
        &bytes,
    )
    .unwrap();
    let scan = inspect_active_journals(root.path()).expect("current journal scan");
    assert!(scan.has_root_protected());
    assert!(scan.quarantine_plans.is_empty());
    assert_eq!(
        fs::read(root.path().join(MIGRATION_DIRECTORY).join(ACTIVE_JOURNAL)).unwrap(),
        bytes
    );
}

#[test]
fn current_root_with_unverifiable_same_value_active_target_is_root_protected() {
    let root = tempfile::tempdir().expect("隔离迁移根可创建");
    fs::write(
        root.path().join(marker::MARKER_FILE_NAME),
        marker::current_marker_bytes(),
    )
    .unwrap();
    let mut journal = valid_journal();
    let unknown = sha256(b"unverifiable same-value marker");
    let marker_entry = journal.files.last_mut().expect("marker entry");
    marker_entry.before_sha256 = Some(unknown.clone());
    marker_entry.after_sha256 = unknown;
    assert!(validate_journal(&journal));
    ensure_directory(
        root.path(),
        &operation_directory(root.path(), &journal.operation_id),
    )
    .unwrap();
    let bytes = serde_json::to_vec(&journal).unwrap();
    fs::write(
        root.path().join(MIGRATION_DIRECTORY).join(ACTIVE_JOURNAL),
        &bytes,
    )
    .unwrap();
    let scan = inspect_active_journals(root.path()).expect("current journal scan");
    assert!(scan.has_root_protected());
    assert!(scan.quarantine_plans.is_empty());
    assert_eq!(
        fs::read(root.path().join(MIGRATION_DIRECTORY).join(ACTIVE_JOURNAL)).unwrap(),
        bytes
    );
}

/// 已发布旧契约 journal 的 after 摘要固定不变，不能为了新版本恢复而重写原计划。
#[test]
fn previous_marker_digest_is_accepted_only_as_the_original_contract() {
    let mut journal = valid_journal();
    let marker = journal.files.last_mut().expect("存在 marker 项");
    marker.after_sha256 = sha256(&marker::earliest_marker_bytes());
    assert!(validate_journal(&journal));
    journal
        .files
        .last_mut()
        .expect("存在 marker 项")
        .before_sha256 = Some(sha256(b"old"));
    assert!(!validate_journal(&journal));
    journal
        .files
        .last_mut()
        .expect("存在 marker 项")
        .before_sha256 = None;
    journal
        .files
        .last_mut()
        .expect("存在 marker 项")
        .after_sha256 = sha256(b"data_format = 4\nmigration_contract = 999\n");
    assert!(!validate_journal(&journal));
}

/// 第二次升级仅替换 active，历史 UUID 目录必须有完全相等的完成收据才能继续保留。
#[test]
fn archived_committed_operations_are_not_mistaken_for_orphans() {
    let root = tempfile::tempdir().expect("创建隔离根");
    let mut previous = valid_journal();
    previous.state = JournalState::Committed;
    ensure_directory(
        root.path(),
        &operation_directory(root.path(), &previous.operation_id),
    )
    .expect("创建旧操作目录");
    write_journal(root.path(), &previous, true).expect("保存旧 active");
    archive_committed_journal(root.path(), &previous).expect("旧收据原子保存");
    let next = valid_journal();
    ensure_directory(
        root.path(),
        &operation_directory(root.path(), &next.operation_id),
    )
    .expect("创建新操作目录");
    replace_archived_journal(root.path(), &previous, &next).expect("已归档 active 可替换");

    let scan = inspect_journals(root.path()).expect("连续事务可扫描");
    assert!(scan.blockers.is_empty());
    assert!(scan.recovery_pending);
    let receipt = operation_directory(root.path(), &previous.operation_id).join(COMMITTED_RECEIPT);
    fs::write(&receipt, b"{}").expect("注入被篡改收据");
    let scan = inspect_journals(root.path()).expect("坏收据可扫描");
    assert!(scan.blockers.is_empty());
    assert!(scan.quarantine_plans.is_empty());
    assert_eq!(fs::read(receipt).expect("保留坏收据供恢复"), b"{}");
}

/// 当前契约同值 marker 哨兵允许 CRLF 等用户原文，validate_journal 不能误拒。
#[test]
fn crlf_current_marker_same_value_sentinel_is_valid_journal() {
    let mut journal = valid_journal();
    let crlf_marker = b"data_format = 4\r\nmigration_contract = 5\r\n";
    let marker = journal.files.last_mut().expect("存在 marker 项");
    marker.before_sha256 = Some(sha256(crlf_marker));
    marker.after_sha256 = sha256(crlf_marker);
    assert!(validate_journal(&journal));
    let mut upgrade = journal.clone();
    upgrade
        .files
        .last_mut()
        .expect("存在 marker 项")
        .before_sha256 = None;
    assert!(!validate_journal(&upgrade));
}

/// 旧摘要只作为原字节备份和 CAS 哨兵，journal 不能借此改写历史运行记录。
#[test]
fn legacy_forward_source_must_be_a_noop_cas_entry() {
    let mut journal = valid_journal();
    journal.files.insert(
        0,
        FileJournalEntry {
            relative_path: "data/port-forwards/sessions.json".to_owned(),
            before_sha256: Some(sha256(b"old summary")),
            after_sha256: sha256(b"old summary"),
        },
    );
    assert!(validate_journal(&journal));
    journal.files[0].after_sha256 = sha256(b"rewritten summary");
    assert!(!validate_journal(&journal));
}

/// macOS 的临时目录位于 `/var`（指向 `/private/var`）之下，根之上的系统链接不能阻断迁移；
/// 根内的链接仍必须拒绝，否则 staging 会被重定向到数据根之外，同时越根路径也要拒绝。
#[cfg(unix)]
#[test]
fn trusted_root_allows_links_above_it_but_rejects_links_inside_and_paths_outside() {
    use std::os::unix::fs::symlink;

    let container = tempfile::tempdir().expect("创建隔离容器");
    let real = container.path().join("real");
    fs::create_dir_all(real.join("root")).expect("创建真实数据根");
    let linked = container.path().join("linked");
    symlink(&real, &linked).expect("模拟 /var 这类根之上的系统链接");
    let root = linked.join("root");

    let file = root.join("staged").join("value.bin");
    write_new_file(&root, &file, b"migrated").expect("根之上的链接不应阻断写入");
    assert_eq!(
        fs::read(real.join("root/staged/value.bin")).expect("写入落在真实数据根"),
        b"migrated"
    );

    let outside = container.path().join("outside");
    fs::create_dir(&outside).expect("创建根外目录");
    let escape = real.join("root").join("escape");
    symlink(&outside, &escape).expect("在数据根内创建链接");
    assert!(write_new_file(&root, &escape.join("value.bin"), b"escaped").is_err());
    assert!(!outside.join("value.bin").exists());

    assert!(write_new_file(&root, &outside.join("value.bin"), b"outside").is_err());
    assert!(!outside.join("value.bin").exists());
}
