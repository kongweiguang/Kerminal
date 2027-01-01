//! Regression testing for configuring prerequisites for synchronous backup, strictly verifying recovery logs, and isolating excluded directories.
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
};

use kerminal_application::{PublicErrorCode, configuration_sync::SyncScopeSettings};
use serde_json::json;
use uuid::Uuid;

use super::*;
use crate::{configuration::ConfigurationStore, vault::VaultStore};

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("kerminal-{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).expect("创建隔离测试根目录");
        Self(path)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct TestWorkspace {
    root: PathBuf,
    configuration: ConfigurationStore,
    vault: VaultStore,
    _temp: TempRoot,
}

impl TestWorkspace {
    fn new(prefix: &str) -> Self {
        let temp = TempRoot::new(prefix);
        let root = temp.0.clone();
        let configuration = ConfigurationStore::initialize(&root).expect("初始化隔离配置仓储");
        let vault = VaultStore::open(configuration.storage_coordinator());
        Self {
            root,
            configuration,
            vault,
            _temp: temp,
        }
    }
}

fn write_bytes(root: &Path, relative: &str, bytes: &[u8]) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("创建测试父目录");
    }
    fs::write(path, bytes).expect("写入测试文件");
}

fn read_bytes(root: &Path, relative: &str) -> Option<Vec<u8>> {
    fs::read(root.join(relative)).ok()
}

fn write_journal_value(root: &Path, value: &serde_json::Value) {
    let path = root.join(SYNC_APPLY_JOURNAL_REL);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("创建恢复日志目录");
    }
    fs::write(
        &path,
        serde_json::to_vec_pretty(value).expect("序列化测试日志"),
    )
    .expect("写入测试恢复日志");
}

fn staged_relative(dest_relative: &str, token: &str) -> String {
    format!("{dest_relative}.{token}.tmp")
}

#[test]
fn backup_failure_aborts_apply_without_mutating_live_files() {
    let workspace = TestWorkspace::new("sync-backup-failure");
    let root = workspace.root.as_path();
    let settings_original = b"themeMode = \"dark\"\n";
    let host_original = b"id = \"backup-host\"\nname = \"Original\"\nprotocol = \"ssh\"\n";
    write_bytes(root, "settings.toml", settings_original);
    write_bytes(root, "hosts/backup-host.toml", host_original);

    // Using ordinary files to occupy the sync/backups directory will inevitably cause the backup process to fail.
    write_bytes(root, "sync/backups", b"blocker");

    let mut plan = LocalApplyPlan::default();
    plan.file_writes.insert(
        "settings.toml".to_owned(),
        b"themeMode = \"light\"\n".to_vec(),
    );
    plan.file_deletes
        .insert("hosts/backup-host.toml".to_owned());

    let result = apply_local_plan(&workspace.configuration, &workspace.vault, &plan, None);
    assert!(result.is_err(), "备份目录创建失败必须中止应用");
    assert_eq!(
        read_bytes(root, "settings.toml").as_deref(),
        Some(settings_original.as_slice())
    );
    assert_eq!(
        read_bytes(root, "hosts/backup-host.toml").as_deref(),
        Some(host_original.as_slice())
    );
    assert!(!root.join(SYNC_APPLY_JOURNAL_REL).exists());
}

#[test]
fn apply_backs_up_originals_and_applies_write_and_delete() {
    let workspace = TestWorkspace::new("sync-apply-backup");
    let root = workspace.root.as_path();
    let settings_original = b"themeMode = \"dark\"\n";
    let host_original = b"id = \"host-a\"\nname = \"Host A\"\nprotocol = \"ssh\"\n";
    write_bytes(root, "settings.toml", settings_original);
    write_bytes(root, "hosts/host-a.toml", host_original);

    let mut plan = LocalApplyPlan::default();
    plan.file_writes.insert(
        "settings.toml".to_owned(),
        b"themeMode = \"light\"\n".to_vec(),
    );
    plan.file_deletes.insert("hosts/host-a.toml".to_owned());

    let outcome = apply_local_plan(&workspace.configuration, &workspace.vault, &plan, None)
        .expect("应用应成功");
    assert!(matches!(outcome, LocalApplyOutcome::Applied));
    assert_eq!(
        read_bytes(root, "settings.toml").as_deref(),
        Some(b"themeMode = \"light\"\n".as_slice())
    );
    assert!(read_bytes(root, "hosts/host-a.toml").is_none());
    assert!(!root.join(SYNC_APPLY_JOURNAL_REL).exists());

    let backups_dir = root.join("sync/backups");
    let backup_entries: Vec<PathBuf> = fs::read_dir(&backups_dir)
        .expect("读取备份目录")
        .map(|entry| entry.expect("备份条目").path())
        .collect();
    assert_eq!(backup_entries.len(), 1, "应保留本次操作备份目录");
    let backup_dir = &backup_entries[0];
    assert_eq!(
        fs::read(backup_dir.join("settings.toml")).expect("读取设置备份"),
        settings_original
    );
    assert_eq!(
        fs::read(backup_dir.join("hosts/host-a.toml")).expect("读取主机备份"),
        host_original
    );
}

#[test]
fn recovery_rejects_unsafe_operation_id_and_unmanaged_paths() {
    let temp = TempRoot::new("sync-recovery-invalid");
    let root = temp.0.as_path();
    let original = b"themeMode = \"dark\"\n";
    let replacement = b"themeMode = \"light\"\n";
    write_bytes(root, "settings.toml", original);
    write_bytes(root, ".kerminal-recovery/quarantine.toml", b"keep-recovery");
    write_bytes(root, ".kerminal-migration/legacy.toml", b"keep-migration");
    write_bytes(root, "secrets/vault.toml", b"keep-vault-secret");
    write_bytes(root, "sync/escape/sentinel.txt", b"keep-sentinel");
    write_bytes(root, "outside.toml", b"keep-outside");

    let staged = staged_relative("settings.toml", "11111111-1111-1111-1111-111111111111");
    write_bytes(root, &staged, replacement);
    let replacement_hash = sha256_hex(replacement);
    let original_hash = sha256_hex(original);

    // The illegal operation_id must be rejected before any directories are derived or cleaned up.
    write_journal_value(
        root,
        &json!({
            "schemaVersion": 1,
            "operationId": "../escape",
            "writes": [{
                "relativePath": "settings.toml",
                "stagedRelativePath": staged,
                "expectedSha256": replacement_hash,
            }],
            "deletes": [],
        }),
    );
    assert!(recover_pending_sync_apply_locked(root).is_err());
    assert_eq!(
        read_bytes(root, "settings.toml").as_deref(),
        Some(original.as_slice())
    );
    assert_eq!(
        read_bytes(root, "sync/escape/sentinel.txt").as_deref(),
        Some(b"keep-sentinel".as_slice())
    );

    // All unauthorized or unprotected paths must be blocked, while the original files should remain unaffected.
    let forbidden_targets = [
        ".kerminal-recovery/quarantine.toml",
        ".kerminal-migration/legacy.toml",
        "secrets/vault.toml",
        ".kerminal-format.toml",
        "../outside.toml",
        "hosts/groups.toml.extra",
    ];
    for target in forbidden_targets {
        let before = read_bytes(root, target);
        let forbidden_staged = staged_relative(target, "22222222-2222-2222-2222-222222222222");
        write_bytes(root, &forbidden_staged, replacement);
        write_journal_value(
            root,
            &json!({
                "schemaVersion": 1,
                "operationId": "33333333-3333-3333-3333-333333333333",
                "writes": [{
                    "relativePath": target,
                    "stagedRelativePath": forbidden_staged,
                    "expectedSha256": replacement_hash,
                }],
                "deletes": [],
            }),
        );
        assert!(
            recover_pending_sync_apply_locked(root).is_err(),
            "路径 {target} 必须被拒绝"
        );
        assert_eq!(read_bytes(root, target), before, "路径 {target} 不得被修改");
    }

    // Deleting an entry also cannot point to any isolated recovery directories or traversal paths.
    let outside_before = read_bytes(root, "outside.toml");
    write_journal_value(
        root,
        &json!({
            "schemaVersion": 1,
            "operationId": "44444444-4444-4444-4444-444444444444",
            "writes": [],
            "deletes": [{
                "relativePath": ".kerminal-recovery/quarantine.toml",
                "beforeSha256": original_hash,
            }],
        }),
    );
    assert!(recover_pending_sync_apply_locked(root).is_err());
    assert_eq!(
        read_bytes(root, ".kerminal-recovery/quarantine.toml").as_deref(),
        Some(b"keep-recovery".as_slice())
    );

    write_journal_value(
        root,
        &json!({
            "schemaVersion": 1,
            "operationId": "55555555-5555-5555-5555-555555555555",
            "writes": [],
            "deletes": ["../outside.toml"],
        }),
    );
    assert!(recover_pending_sync_apply_locked(root).is_err());
    assert_eq!(read_bytes(root, "outside.toml"), outside_before);
    assert_eq!(
        read_bytes(root, "secrets/vault.toml").as_deref(),
        Some(b"keep-vault-secret".as_slice())
    );
}

#[test]
fn recovery_rejects_staged_digest_mismatch_and_missing_expected_hash() {
    let temp = TempRoot::new("sync-recovery-digest");
    let root = temp.0.as_path();
    let original = b"id = \"host-x\"\nname = \"Original\"\nprotocol = \"ssh\"\n";
    let intended = b"id = \"host-x\"\nname = \"Intended\"\nprotocol = \"ssh\"\n";
    let tampered = b"id = \"host-x\"\nname = \"Tampered\"\nprotocol = \"ssh\"\n";
    write_bytes(root, "hosts/host-x.toml", original);

    let staged = staged_relative("hosts/host-x.toml", "66666666-6666-6666-6666-666666666666");
    write_bytes(root, &staged, tampered);
    write_journal_value(
        root,
        &json!({
            "schemaVersion": 1,
            "operationId": "77777777-7777-7777-7777-777777777777",
            "writes": [{
                "relativePath": "hosts/host-x.toml",
                "stagedRelativePath": staged,
                "expectedSha256": sha256_hex(intended),
                "beforeSha256": sha256_hex(original),
            }],
            "deletes": [],
        }),
    );
    assert!(recover_pending_sync_apply_locked(root).is_err());
    assert_eq!(
        read_bytes(root, "hosts/host-x.toml").as_deref(),
        Some(original.as_slice())
    );

    // If the old log lacks the expected summary, it must be rejected instead of being blindly overwritten with a temporary file.
    write_bytes(root, &staged, intended);
    write_journal_value(
        root,
        &json!({
            "schemaVersion": 1,
            "operationId": "88888888-8888-8888-8888-888888888888",
            "writes": [{
                "relativePath": "hosts/host-x.toml",
                "stagedRelativePath": staged,
            }],
            "deletes": [],
        }),
    );
    assert!(recover_pending_sync_apply_locked(root).is_err());
    assert_eq!(
        read_bytes(root, "hosts/host-x.toml").as_deref(),
        Some(original.as_slice())
    );

    // Temporary storage paths that lead to other directories are also rejected.
    let other_staged = "settings.toml.99999999-9999-9999-9999-999999999999.tmp";
    write_bytes(root, other_staged, intended);
    write_journal_value(
        root,
        &json!({
            "schemaVersion": 1,
            "operationId": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            "writes": [{
                "relativePath": "hosts/host-x.toml",
                "stagedRelativePath": other_staged,
                "expectedSha256": sha256_hex(intended),
            }],
            "deletes": [],
        }),
    );
    assert!(recover_pending_sync_apply_locked(root).is_err());
    assert_eq!(
        read_bytes(root, "hosts/host-x.toml").as_deref(),
        Some(original.as_slice())
    );
}

#[test]
fn recovery_delete_cas_rejects_diverged_target_and_removes_matching_original() {
    let temp = TempRoot::new("sync-recovery-delete-cas");
    let root = temp.0.as_path();
    let original = b"id = \"h-del\"\nname = \"Original\"\nprotocol = \"ssh\"\n";
    let edited = b"id = \"h-del\"\nname = \"User Edited\"\nprotocol = \"ssh\"\n";
    write_bytes(root, "hosts/h-del.toml", edited);

    // Original file summary does not match the updated one: An error should be reported, and the user’s edited version of the file should be retained.
    write_journal_value(
        root,
        &json!({
            "schemaVersion": 1,
            "operationId": "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
            "writes": [],
            "deletes": [{
                "relativePath": "hosts/h-del.toml",
                "beforeSha256": sha256_hex(original),
            }],
        }),
    );
    assert!(recover_pending_sync_apply_locked(root).is_err());
    assert_eq!(
        read_bytes(root, "hosts/h-del.toml").as_deref(),
        Some(edited.as_slice())
    );

    // For old versions of pure strings, those with a missing “before” summary and whose targets are still active should not be deleted.
    write_journal_value(
        root,
        &json!({
            "schemaVersion": 1,
            "operationId": "cccccccc-cccc-cccc-cccc-cccccccccccc",
            "writes": [],
            "deletes": ["hosts/h-del.toml"],
        }),
    );
    assert!(recover_pending_sync_apply_locked(root).is_err());
    assert_eq!(
        read_bytes(root, "hosts/h-del.toml").as_deref(),
        Some(edited.as_slice())
    );

    // During the summary matching process, any successfully deleted items will be removed, and the related logs will also be cleared.
    let edited_hash = sha256_hex(edited);
    write_journal_value(
        root,
        &json!({
            "schemaVersion": 1,
            "operationId": "dddddddd-dddd-dddd-dddd-dddddddddddd",
            "writes": [],
            "deletes": [{
                "relativePath": "hosts/h-del.toml",
                "beforeSha256": edited_hash,
            }],
        }),
    );
    let touched = recover_pending_sync_apply_locked(root).expect("匹配 CAS 的删除应成功");
    assert_eq!(touched, vec!["hosts/h-del.toml".to_owned()]);
    assert!(read_bytes(root, "hosts/h-del.toml").is_none());
    assert!(!root.join(SYNC_APPLY_JOURNAL_REL).exists());
}

#[test]
fn delete_replay_revalidates_after_writes_and_preserves_mid_replay_edit() {
    let temp = TempRoot::new("sync-delete-replay-recheck");
    let root = temp.0.as_path();
    let settings_original = b"themeMode = \"dark\"\n";
    let settings_replacement = b"themeMode = \"light\"\n";
    let delete_original = b"id = \"delete-me\"\nname = \"Original\"\nprotocol = \"ssh\"\n";
    let mid_replay_edit =
        b"id = \"delete-me\"\nname = \"Edited During Writes\"\nprotocol = \"ssh\"\n";
    write_bytes(root, "settings.toml", settings_original);
    write_bytes(root, "hosts/delete-me.toml", delete_original);

    let staged = staged_relative("settings.toml", "32323232-3232-3232-3232-323232323232");
    write_bytes(root, &staged, settings_replacement);
    write_journal_value(
        root,
        &json!({
            "schemaVersion": 1,
            "operationId": "31313131-3131-3131-3131-313131313131",
            "writes": [{
                "relativePath": "settings.toml",
                "stagedRelativePath": staged,
                "expectedSha256": sha256_hex(settings_replacement),
                "beforeSha256": sha256_hex(settings_original),
            }],
            "deletes": [{
                "relativePath": "hosts/delete-me.toml",
                "beforeSha256": sha256_hex(delete_original),
            }],
        }),
    );
    let journal_path = root.join(SYNC_APPLY_JOURNAL_REL);
    let published_journal = fs::read(&journal_path).expect("读取已发布日志");

    // Insert external editing operations during the writing process, and before the deletion cycle begins. This simulates the actual window between pre-checking and actual deletion.
    let edit_root = root.to_path_buf();
    let error = recover_pending_sync_apply_locked_with_delete_barrier(root, move || {
        write_bytes(&edit_root, "hosts/delete-me.toml", mid_replay_edit);
    })
    .expect_err("删除前复核发现中途编辑必须冲突");
    assert_eq!(error.public_code(), PublicErrorCode::Conflict);
    assert_eq!(
        read_bytes(root, "settings.toml").as_deref(),
        Some(settings_replacement.as_slice()),
        "屏障应确认写入阶段已经完成"
    );
    assert_eq!(
        read_bytes(root, "hosts/delete-me.toml").as_deref(),
        Some(mid_replay_edit.as_slice()),
        "中途编辑的文件必须逐字节保留"
    );
    assert_eq!(
        fs::read(&journal_path).expect("冲突后读取日志"),
        published_journal,
        "删除复核冲突必须原样保留日志"
    );

    // After restoring the log to its original state, the same log can be retried idempotently and deleted accordingly.
    write_bytes(root, "hosts/delete-me.toml", delete_original);
    assert_eq!(
        recover_pending_sync_apply_locked(root).expect("恢复 CAS 前置后应可重试"),
        vec![
            "settings.toml".to_owned(),
            "hosts/delete-me.toml".to_owned()
        ]
    );
    assert!(read_bytes(root, "hosts/delete-me.toml").is_none());
    assert!(!journal_path.exists());
}

#[test]
fn recovery_write_and_delete_replay_idempotently_after_interruption() {
    let temp = TempRoot::new("sync-recovery-idempotent");
    let root = temp.0.as_path();
    let old = b"themeMode = \"dark\"\n";
    let new = b"themeMode = \"light\"\n";
    write_bytes(root, "settings.toml", old);

    // 1. Normal forward roll: Temporarily stores the summary information. During matching, the target value is replaced, and both the temporary storage and log files are cleared.
    let staged = staged_relative("settings.toml", "eeeeeeee-eeee-eeee-eeee-eeeeeeeeeeee");
    write_bytes(root, &staged, new);
    let new_hash = sha256_hex(new);
    write_journal_value(
        root,
        &json!({
            "schemaVersion": 1,
            "operationId": "ffffffff-ffff-ffff-ffff-ffffffffffff",
            "writes": [{
                "relativePath": "settings.toml",
                "stagedRelativePath": staged,
                "expectedSha256": new_hash,
                "beforeSha256": sha256_hex(old),
            }],
            "deletes": [],
        }),
    );
    assert_eq!(
        recover_pending_sync_apply_locked(root).expect("首次前滚应成功"),
        vec!["settings.toml".to_owned()]
    );
    assert_eq!(
        read_bytes(root, "settings.toml").as_deref(),
        Some(new.as_slice())
    );
    assert!(!root.join(&staged).exists());
    assert!(!root.join(SYNC_APPLY_JOURNAL_REL).exists());

    // 2. Written and effective, but the temporary storage has disappeared: The operation should have been idempotent successfully. There is no need for temporary storage to exist again.
    write_journal_value(
        root,
        &json!({
            "schemaVersion": 1,
            "operationId": "12121212-1212-1212-1212-121212121212",
            "writes": [{
                "relativePath": "settings.toml",
                "stagedRelativePath": staged,
                "expectedSha256": new_hash,
                "beforeSha256": sha256_hex(old),
            }],
            "deletes": [],
        }),
    );
    assert_eq!(
        recover_pending_sync_apply_locked(root).expect("已完成写入应幂等跳过"),
        vec!["settings.toml".to_owned()]
    );
    assert!(!root.join(SYNC_APPLY_JOURNAL_REL).exists());

    // 3. Writing has been completed, and the target no longer exists: The entire log should be idempotent.
    write_bytes(root, ".kerminal-recovery/quarantine.toml", b"quarantine");
    write_journal_value(
        root,
        &json!({
            "schemaVersion": 1,
            "operationId": "13131313-1313-1313-1313-131313131313",
            "writes": [{
                "relativePath": "settings.toml",
                "stagedRelativePath": staged,
                "expectedSha256": new_hash,
                "beforeSha256": sha256_hex(old),
            }],
            "deletes": [{
                "relativePath": "hosts/already-gone.toml",
                "beforeSha256": sha256_hex(b"old host"),
            }],
        }),
    );
    let touched = recover_pending_sync_apply_locked(root).expect("中断后已删除目标应幂等成功");
    assert_eq!(
        touched,
        vec![
            "settings.toml".to_owned(),
            "hosts/already-gone.toml".to_owned()
        ]
    );
    assert!(!root.join(SYNC_APPLY_JOURNAL_REL).exists());
    assert_eq!(
        read_bytes(root, ".kerminal-recovery/quarantine.toml").as_deref(),
        Some(b"quarantine".as_slice())
    );
}

#[test]
fn write_journal_before_state_distinguishes_missing_null_and_digest() {
    let entry = |before_sha256| JournalWriteEntry {
        relative_path: "settings.toml".to_owned(),
        staged_relative_path: "settings.toml.token.tmp".to_owned(),
        expected_sha256: Some(sha256_hex(b"replacement")),
        before_sha256,
    };
    let digest = sha256_hex(b"original");

    let with_digest = serde_json::to_value(entry(JournalWriteBefore::Digest(digest.clone())))
        .expect("序列化摘要 before 状态");
    assert_eq!(with_digest["beforeSha256"].as_str(), Some(digest.as_str()));

    let expected_absent = serde_json::to_value(entry(JournalWriteBefore::ExpectedAbsent))
        .expect("序列化原不存在 before 状态");
    assert!(expected_absent["beforeSha256"].is_null());

    let legacy: JournalWriteEntry = serde_json::from_value(json!({
        "relativePath": "settings.toml",
        "stagedRelativePath": "settings.toml.token.tmp",
        "expectedSha256": sha256_hex(b"replacement"),
    }))
    .expect("解析旧日志");
    assert_eq!(legacy.before_sha256, JournalWriteBefore::Unrecorded);
    assert!(
        serde_json::to_value(entry(JournalWriteBefore::Unrecorded)).is_err(),
        "未记录状态绝不能被序列化成新日志"
    );
}

#[test]
fn write_replay_cas_preserves_user_edit_and_journal_after_crash() {
    let temp = TempRoot::new("sync-write-replay-user-edit");
    let root = temp.0.as_path();
    let original = b"themeMode = \"dark\"\n";
    let replacement = b"themeMode = \"light\"\n";
    let user_edit = b"themeMode = \"solarized\"\n# user edit after crash\n";
    write_bytes(root, "settings.toml", original);

    let staged = staged_relative("settings.toml", "21212121-2121-2121-2121-212121212121");
    write_bytes(root, &staged, replacement);
    write_journal_value(
        root,
        &json!({
            "schemaVersion": 1,
            "operationId": "22222222-2222-2222-2222-222222222222",
            "writes": [{
                "relativePath": "settings.toml",
                "stagedRelativePath": staged,
                "expectedSha256": sha256_hex(replacement),
                "beforeSha256": sha256_hex(original),
            }],
            "deletes": [],
        }),
    );
    let journal_path = root.join(SYNC_APPLY_JOURNAL_REL);
    let published_journal = fs::read(&journal_path).expect("读取已发布日志");

    // After the crash, the user changed “A” to “C”. Replay operations must be rejected, and “B” should not be used to overwrite “C”.
    write_bytes(root, "settings.toml", user_edit);
    let error = recover_pending_sync_apply_locked(root).expect_err("分歧写入必须冲突");
    assert_eq!(error.public_code(), PublicErrorCode::Conflict);
    assert_eq!(
        read_bytes(root, "settings.toml").as_deref(),
        Some(user_edit.as_slice()),
        "用户编辑必须逐字节保留"
    );
    assert_eq!(
        fs::read(&journal_path).expect("冲突后读取日志"),
        published_journal,
        "冲突必须原样保留恢复日志"
    );
    assert_eq!(
        read_bytes(root, &staged).as_deref(),
        Some(replacement.as_slice()),
        "冲突不得清理仍需人工处理的暂存文件"
    );
}

#[test]
fn write_replay_expected_absent_rejects_user_created_file() {
    let temp = TempRoot::new("sync-write-replay-expected-absent");
    let root = temp.0.as_path();
    let replacement = b"themeMode = \"light\"\n";
    let user_created = b"themeMode = \"dark\"\n# created while offline\n";
    let staged = staged_relative("settings.toml", "23232323-2323-2323-2323-232323232323");
    write_bytes(root, &staged, replacement);
    write_journal_value(
        root,
        &json!({
            "schemaVersion": 1,
            "operationId": "24242424-2424-2424-2424-242424242424",
            "writes": [{
                "relativePath": "settings.toml",
                "stagedRelativePath": staged,
                "expectedSha256": sha256_hex(replacement),
                "beforeSha256": null,
            }],
            "deletes": [],
        }),
    );
    let journal_path = root.join(SYNC_APPLY_JOURNAL_REL);
    let published_journal = fs::read(&journal_path).expect("读取已发布日志");

    write_bytes(root, "settings.toml", user_created);
    let error = recover_pending_sync_apply_locked(root).expect_err("意外新文件必须冲突");
    assert_eq!(error.public_code(), PublicErrorCode::Conflict);
    assert_eq!(
        read_bytes(root, "settings.toml").as_deref(),
        Some(user_created.as_slice())
    );
    assert_eq!(
        fs::read(&journal_path).expect("冲突后读取日志"),
        published_journal
    );

    // After the user files are removed, the log that clearly states “did not exist originally” can be retried without any issues.
    fs::remove_file(root.join("settings.toml")).expect("移走用户文件以构造重试前置");
    assert_eq!(
        recover_pending_sync_apply_locked(root).expect("原不存在状态重试应成功"),
        vec!["settings.toml".to_owned()]
    );
    assert_eq!(
        read_bytes(root, "settings.toml").as_deref(),
        Some(replacement.as_slice())
    );
    assert!(!journal_path.exists());
}

#[test]
fn write_replay_rejects_unrecorded_before_and_expected_present_but_absent() {
    let temp = TempRoot::new("sync-write-replay-before-state");
    let root = temp.0.as_path();
    let original = b"themeMode = \"dark\"\n";
    let replacement = b"themeMode = \"light\"\n";
    let staged = staged_relative("settings.toml", "25252525-2525-2525-2525-252525252525");
    write_bytes(root, &staged, replacement);
    let journal_path = root.join(SYNC_APPLY_JOURNAL_REL);

    // The old log lacks the “before” field, and the target does not exist at all. In such cases, it should not be misclassified as “ExpectedAbsent”, and a new entry created for B instead.
    write_journal_value(
        root,
        &json!({
            "schemaVersion": 1,
            "operationId": "26262626-2626-2626-2626-262626262626",
            "writes": [{
                "relativePath": "settings.toml",
                "stagedRelativePath": staged,
                "expectedSha256": sha256_hex(replacement),
            }],
            "deletes": [],
        }),
    );
    let legacy_journal = fs::read(&journal_path).expect("读取旧日志");
    let error = recover_pending_sync_apply_locked(root).expect_err("未记录 before 必须冲突");
    assert_eq!(error.public_code(), PublicErrorCode::Conflict);
    assert!(read_bytes(root, "settings.toml").is_none());
    assert_eq!(
        fs::read(&journal_path).expect("冲突后读取旧日志"),
        legacy_journal
    );

    // Before: Clearly record A, but if it has disappeared during the live process, it falls under the third state. In such cases, logs must be retained, and any conflicts should be addressed accordingly.
    write_journal_value(
        root,
        &json!({
            "schemaVersion": 1,
            "operationId": "27272727-2727-2727-2727-272727272727",
            "writes": [{
                "relativePath": "settings.toml",
                "stagedRelativePath": staged,
                "expectedSha256": sha256_hex(replacement),
                "beforeSha256": sha256_hex(original),
            }],
            "deletes": [],
        }),
    );
    let expected_present_journal = fs::read(&journal_path).expect("读取 ExpectedPresent 日志");
    let error = recover_pending_sync_apply_locked(root).expect_err("A 已消失也必须冲突");
    assert_eq!(error.public_code(), PublicErrorCode::Conflict);
    assert!(read_bytes(root, "settings.toml").is_none());
    assert_eq!(
        fs::read(&journal_path).expect("冲突后读取 ExpectedPresent 日志"),
        expected_present_journal
    );
}

#[test]
fn kerminal_recovery_and_migration_dirs_never_enter_snapshots_uploads_or_restores() {
    let workspace = TestWorkspace::new("sync-recovery-exclusion");
    let root = workspace.root.as_path();
    let real_settings = b"themeMode = \"dark\"\n";
    let real_host = b"id = \"host-real\"\nname = \"Real Host\"\nprotocol = \"ssh\"\n";
    let recovery_file = b"themeMode = \"light\"\n# quarantine must stay\n";
    write_bytes(root, "settings.toml", real_settings);
    write_bytes(root, "hosts/host-real.toml", real_host);
    write_bytes(root, ".kerminal-recovery/settings.toml", recovery_file);
    write_bytes(
        root,
        ".kerminal-recovery/hosts/host-recovery.toml",
        b"id = \"host-recovery\"\nname = \"Recovery\"\nprotocol = \"ssh\"\n",
    );
    write_bytes(
        root,
        ".kerminal-migration/hosts/host-migration.toml",
        b"id = \"host-migration\"\nname = \"Migration\"\nprotocol = \"ssh\"\n",
    );

    let scope = SyncScopeSettings::default();
    let snapshot = scan_local_workspace(&workspace.configuration, &workspace.vault, &scope)
        .expect("扫描本地快照");
    assert!(snapshot.entities.contains_key("settings"));
    assert!(snapshot.entities.contains_key("host:host-real"));
    assert!(
        snapshot
            .entities
            .keys()
            .all(|id| !id.contains("recovery") && !id.contains("migration")),
        "隔离目录文件不得成为同步实体"
    );
    assert!(
        snapshot
            .disk_file_hashes
            .keys()
            .all(|path| !path.contains(".kerminal-recovery")
                && !path.contains(".kerminal-migration")),
        "隔离目录文件不得进入同步漂移快照"
    );

    let manifest = super::super::manifest::SyncManifest::empty("test-device");
    let diff = super::super::merge::plan_sync_diff(
        &BTreeMap::new(),
        &snapshot.entities,
        &manifest,
        &scope,
    );
    assert!(
        diff.upload_local
            .iter()
            .all(|id| { id == "settings" || id == "host:host-real" })
    );
    assert!(
        !diff
            .delete_local
            .iter()
            .any(|(id, _)| id.contains("recovery") || id.contains("migration"))
    );

    assert!(validate_managed_sync_relative_path(".kerminal-recovery/settings.toml").is_err());
    assert!(
        validate_managed_sync_relative_path(".kerminal-recovery/hosts/host-recovery.toml").is_err()
    );
    assert!(validate_managed_sync_relative_path(".kerminal-migration/legacy.toml").is_err());
    assert!(safe_join_root(root, ".kerminal-recovery/settings.toml").is_err());

    let mut plan = LocalApplyPlan::default();
    plan.file_writes.insert(
        "settings.toml".to_owned(),
        b"themeMode = \"light\"\n".to_vec(),
    );
    plan.file_deletes.insert("hosts/host-real.toml".to_owned());
    apply_local_plan(
        &workspace.configuration,
        &workspace.vault,
        &plan,
        Some(&snapshot),
    )
    .expect("本地应用应成功");
    assert_eq!(
        read_bytes(root, "settings.toml").as_deref(),
        Some(b"themeMode = \"light\"\n".as_slice())
    );
    assert_eq!(
        read_bytes(root, ".kerminal-recovery/settings.toml").as_deref(),
        Some(recovery_file.as_slice()),
        "备份/恢复同步不得触碰隔离目录"
    );
    assert!(read_bytes(root, ".kerminal-recovery/hosts/host-recovery.toml").is_some());
    assert!(read_bytes(root, ".kerminal-migration/hosts/host-migration.toml").is_some());
}
