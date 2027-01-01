//! The private recovery and CAS regression are key components of host group transactions.
//!
//! @author kongweiguang

use std::{fs, path::Path};

use crate::storage::CommitMode;
use kerminal_application::PublicErrorCode;
use kerminal_application::connections::management::HostDocumentRevision;
use kerminal_domain::{
    identity::HostId,
    preferences::{ConfigRevision, ConfigurationMode},
};

use super::*;

/// Only the valid schema-v1 sample groups that do not contain credentials should be written to the temporary root directory.
fn groups_source() -> String {
    concat!(
        "schema_version = 1\n",
        "\n[[groups]]\n",
        "id = \"old\"\nname = \"Old\"\nsort_order = 0\n",
        "created_at = \"1\"\nupdated_at = \"1\"\n",
        "\n[[groups]]\n",
        "id = \"dest\"\nname = \"Destination\"\nsort_order = 1\n",
        "created_at = \"1\"\nupdated_at = \"1\"\n",
    )
    .to_owned()
}

/// Generate a synthetic host file that meets the requirements of the host schema v3. This ensures that the test environment contains no sensitive information.
fn host_source(id: &str, group_id: Option<&str>) -> String {
    let group = group_id
        .map(|group_id| format!("group_id = \"{group_id}\"\n"))
        .unwrap_or_default();
    format!(
        "schema_version = 3\nprotocol = \"ssh\"\nid = \"{id}\"\n{group}name = \"Synthetic\"\nhost = \"example.invalid\"\nport = 22\nusername = \"tester\"\nauth_type = \"agent\"\nsort_order = 0\ncreated_at = \"1\"\nupdated_at = \"1\"\n# retained extension\ncustom_field = \"preserve-me\"\n"
    )
}

/// Create the isolation configuration tree and initialize the Store, afin that transaction tests can reuse the same validation paths as during production operations.
fn initialized_store() -> (tempfile::TempDir, ConfigurationStore) {
    let temp = tempfile::tempdir().expect("创建隔离配置根");
    fs::create_dir_all(temp.path().join("hosts")).expect("创建 hosts 目录");
    fs::write(temp.path().join("hosts/groups.toml"), groups_source())
        .expect("写入合成 groups 文档");
    fs::write(
        temp.path().join("hosts/server-a.toml"),
        host_source("server-a", Some("old")),
    )
    .expect("写入合成主机");
    let store = ConfigurationStore::initialize(temp.path()).expect("初始化隔离配置仓储");
    (temp, store)
}

/// The complete host revision snapshot at the application layer is constructed from actually supported files.
fn expected_host_revisions(root: &Path) -> Vec<HostDocumentRevision> {
    let source = fs::read_to_string(root.join("hosts/server-a.toml")).expect("读取合成主机");
    vec![HostDocumentRevision {
        host_id: HostId::parse("server-a").expect("合法合成 host ID"),
        revision: revision_for(&source),
    }]
}

/// Before deleting a group, it is necessary to match the complete host snapshot and retain any unknown fields before returning the submitted document.
#[test]
fn group_delete_reassigns_hosts_and_preserves_extensions() {
    let (temp, store) = initialized_store();
    let groups = read_groups_document(temp.path())
        .expect("读取 groups")
        .expect("groups 存在");
    let hosts = expected_host_revisions(temp.path());

    let receipt = store
        .delete_host_group_and_reassign(
            "old".to_owned(),
            Some("dest".to_owned()),
            groups.revision,
            hosts,
        )
        .expect("完成 host/group 原子事务");

    let updated_host =
        fs::read_to_string(temp.path().join("hosts/server-a.toml")).expect("读取迁移后的主机");
    assert!(updated_host.contains("group_id = \"dest\""));
    assert!(updated_host.contains("custom_field = \"preserve-me\""));
    let remaining_groups = parse_group_ids(&receipt.groups.source).expect("解析回执 groups");
    assert!(!remaining_groups.contains("old"));
    assert!(remaining_groups.contains("dest"));
    assert_eq!(receipt.reassigned_hosts, 1);
    assert!(!temp.path().join(HOST_GROUP_JOURNAL).exists());
}

/// When one host revision is transmitted incorrectly, there will be a conflict before the transaction attempts to write to the journal. As a result, the original file remains unchanged, bit by bit.
#[test]
fn group_delete_rejects_incomplete_host_snapshot() {
    let (temp, store) = initialized_store();
    let groups = read_groups_document(temp.path())
        .expect("读取 groups")
        .expect("groups 存在");
    let host_before = fs::read(temp.path().join("hosts/server-a.toml")).expect("保存原主机");

    let error = store
        .delete_host_group_and_reassign("old".to_owned(), None, groups.revision, Vec::new())
        .expect_err("不完整 snapshot 必须冲突");

    assert_eq!(error.public_code(), PublicErrorCode::Conflict);
    assert_eq!(
        fs::read(temp.path().join("hosts/server-a.toml")).unwrap(),
        host_before
    );
    assert_eq!(
        fs::read_to_string(temp.path().join("hosts/groups.toml")).unwrap(),
        groups_source()
    );
    assert!(!temp.path().join(HOST_GROUP_JOURNAL).exists());
}

/// The lock-in check must include the local host revision; for a complete snapshot, both the local and remote hosts are migrated at once.
///
/// @author kongweiguang
#[test]
fn group_delete_checks_and_reassigns_local_host_revisions() {
    let (temp, store) = initialized_store();
    let groups = read_groups_document(temp.path())
        .expect("读取 groups")
        .expect("groups 存在");
    let hosts = expected_host_revisions(temp.path());
    let local = concat!(
        "schema_version = 3\nprotocol = \"local\"\nid = \"local-a\"\n",
        "group_id = \"old\"\nname = \"Local A\"\nsort_order = 0\n",
        "created_at = \"1\"\nupdated_at = \"1\"\n",
        "[local]\nshell = \"fixture-shell\"\nargs = []\n",
    );
    fs::write(temp.path().join("hosts/local-a.toml"), local).expect("在快照后添加本地主机");
    let before = [
        "hosts/groups.toml",
        "hosts/server-a.toml",
        "hosts/local-a.toml",
    ]
    .map(|path| {
        (
            path,
            fs::read(temp.path().join(path)).expect("保存原始字节"),
        )
    });

    for destination in [None, Some("dest".to_owned())] {
        let error = store
            .delete_host_group_and_reassign(
                "old".to_owned(),
                destination,
                groups.revision.clone(),
                hosts.clone(),
            )
            .expect_err("漏掉本地主机 revision 必须冲突");
        assert_eq!(error.public_code(), PublicErrorCode::Conflict);
        for (path, bytes) in &before {
            assert_eq!(&fs::read(temp.path().join(path)).unwrap(), bytes);
        }
        assert!(!temp.path().join(HOST_GROUP_JOURNAL).exists());
    }

    let mut hosts = hosts;
    hosts.push(HostDocumentRevision {
        host_id: HostId::parse("local-a").expect("本地主机 ID"),
        revision: revision_for(local),
    });
    let receipt = store
        .delete_host_group_and_reassign(
            "old".to_owned(),
            Some("dest".to_owned()),
            groups.revision,
            hosts,
        )
        .expect("完整快照应迁移所有主机");
    assert_eq!(receipt.reassigned_hosts, 2);
    assert!(
        !parse_group_ids(&receipt.groups.source)
            .expect("解析最终分组")
            .contains("old")
    );
    let local = fs::read_to_string(temp.path().join("hosts/local-a.toml")).expect("读回本地主机");
    assert!(local.contains("group_id = \"dest\""));
    assert!(!temp.path().join(HOST_GROUP_JOURNAL).exists());
}

/// Existing inline-table group documents that can be read by serde should also be updated in their original style, rather than being mistakenly deemed damaged or invalid.
#[test]
fn group_delete_preserves_inline_table_array_encoding() {
    let source = concat!(
        "schema_version = 1\n",
        "groups = [\n",
        "  { id = \"old\", name = \"Old\", sort_order = 0, created_at = \"1\", updated_at = \"1\" },\n",
        "  { id = \"dest\", name = \"Destination\", sort_order = 1, created_at = \"1\", updated_at = \"1\" },\n",
        "]\n",
    );

    let updated = remove_group_from_source(source, "old").expect("移除 inline-table 分组");
    let ids = parse_group_ids(&updated).expect("解析保留的 inline-table groups");

    assert!(!ids.contains("old"));
    assert!(ids.contains("dest"));
    assert!(updated.contains("groups = ["));
}

/// Files cannot be deleted for hosts with expired revisions. Unlinking is only possible with explicit requests targeting specific revisions.
#[test]
fn host_delete_uses_compare_and_swap_revision() {
    let (temp, store) = initialized_store();
    let host_id = HostId::parse("server-a").expect("合法合成 host ID");
    let original = fs::read_to_string(temp.path().join("hosts/server-a.toml")).expect("读取原主机");
    let stale = ConfigRevision::from_sha256("0".repeat(64));

    let error = store
        .delete_host_document(&host_id, &stale)
        .expect_err("过期 revision 应冲突");
    assert_eq!(error.public_code(), PublicErrorCode::Conflict);
    assert_eq!(
        fs::read_to_string(temp.path().join("hosts/server-a.toml")).unwrap(),
        original
    );

    assert!(
        store
            .delete_host_document(&host_id, &revision_for(&original))
            .expect("匹配 revision 的 host 删除成功")
    );
    assert!(!temp.path().join("hosts/server-a.toml").exists());
}

/// The startup recovery process can be idempotent. It completes the replenishment of migrated hosts, then deletes the groups entries and clears the journal.
#[test]
fn startup_replays_partially_applied_group_journal() {
    let (temp, store) = initialized_store();
    let original_groups = read_groups_document(temp.path())
        .expect("读取 groups")
        .expect("groups 存在");
    let original_host =
        fs::read_to_string(temp.path().join("hosts/server-a.toml")).expect("读取主机");
    let after_host = rewrite_host_group(&original_host, Some("dest")).expect("改写主机");
    let after_groups = remove_group_from_source(&original_groups.source, "old").expect("删除分组");
    let journal = HostGroupJournal {
        schema_version: 1,
        operation: HostGroupOperation {
            deleted_group_id: "old".to_owned(),
            destination_group_id: Some("dest".to_owned()),
            delete_hosts: false,
        },
        entries: vec![
            HostGroupJournalEntry {
                relative_path: "hosts/server-a.toml".to_owned(),
                before_revision: revision_for(&original_host).as_str().to_owned(),
                after_source: Some(after_host.clone()),
            },
            HostGroupJournalEntry {
                relative_path: "hosts/groups.toml".to_owned(),
                before_revision: original_groups.revision.as_str().to_owned(),
                after_source: Some(after_groups.clone()),
            },
        ],
    };
    write_host_group_journal(temp.path(), &journal).expect("原子写入合成恢复 journal");
    crate::configuration::atomic_replace(
        temp.path(),
        Path::new("hosts/server-a.toml"),
        after_host.as_bytes(),
        || Ok(CommitMode::ReplaceExisting),
    )
    .expect("模拟崩溃前已提交第一个 host");

    recover_host_group_transaction(temp.path(), &store.inner.storage, &store.inner.host_types)
        .expect("启动恢复补完 groups 并清理 journal");

    assert_eq!(
        fs::read_to_string(temp.path().join("hosts/server-a.toml")).unwrap(),
        after_host
    );
    assert_eq!(
        fs::read_to_string(temp.path().join("hosts/groups.toml")).unwrap(),
        after_groups
    );
    assert!(!temp.path().join(HOST_GROUP_JOURNAL).exists());
    assert_eq!(store.recovery_state().mode, ConfigurationMode::ReadWrite);
}

/// When the journal becomes unavailable due to future changes or damage, it will enter a read-only mode. The original data bytes will never be overwritten.
#[test]
fn future_group_journal_is_preserved_and_read_only() {
    let temp = tempfile::tempdir().expect("创建隔离配置根");
    let marker = temp.path().join(HOST_GROUP_JOURNAL);
    fs::create_dir_all(marker.parent().unwrap()).expect("创建事务目录");
    let original = b"{\"schema_version\":99,\"future\":\"keep\"}";
    fs::write(&marker, original).expect("写入未来 journal fixture");

    let store = ConfigurationStore::initialize(temp.path()).expect("损坏事务不阻断本地启动");

    assert_eq!(
        store.recovery_state().mode,
        ConfigurationMode::ReadOnlyRecovery
    );
    assert!(
        store
            .recovery_state()
            .issues
            .iter()
            .any(|issue| issue.relative_path == HOST_GROUP_JOURNAL)
    );
    assert_eq!(fs::read(&marker).unwrap(), original);
    let error = store
        .ensure_configuration_transactions_absent()
        .expect_err("未恢复的 journal 必须阻断普通配置读写");
    assert_eq!(error.public_code(), PublicErrorCode::ConfigurationCorrupt);
}

/// To perform cascaded deletion of a group, it is necessary to remove both the remote members and the local host that belongs to the group. Other groups and those hosts that are not part of any group should be retained. Additionally, the journal should be cleared.
///
/// @author kongweiguang
#[test]
fn group_delete_cascade_removes_remote_and_local_hosts_atomically() {
    let (temp, store) = initialized_store();
    let local = concat!(
        "schema_version = 3\nprotocol = \"local\"\nid = \"local-old\"\n",
        "group_id = \"old\"\nname = \"Local Old\"\nsort_order = 0\n",
        "created_at = \"1\"\nupdated_at = \"1\"\n",
        "[local]\nshell = \"fixture-shell\"\nargs = []\n",
    );
    let survivor = host_source("server-dest", Some("dest"));
    let ungrouped = host_source("server-root", None);
    fs::write(temp.path().join("hosts/local-old.toml"), local).expect("写入组内本地主机");
    fs::write(temp.path().join("hosts/server-dest.toml"), &survivor).expect("写入另一分组主机");
    fs::write(temp.path().join("hosts/server-root.toml"), &ungrouped).expect("写入未分组主机");

    let groups = read_groups_document(temp.path())
        .expect("读取 groups")
        .expect("groups 存在");
    let mut expected_hosts = expected_host_revisions(temp.path());
    for (id, source) in [
        ("local-old", local),
        ("server-dest", survivor.as_str()),
        ("server-root", ungrouped.as_str()),
    ] {
        expected_hosts.push(HostDocumentRevision {
            host_id: HostId::parse(id).expect("合法主机 ID"),
            revision: revision_for(source),
        });
    }

    let receipt = store
        .delete_host_group_and_hosts("old".to_owned(), groups.revision, expected_hosts)
        .expect("完成级联删除事务");

    assert_eq!(receipt.deleted_hosts.len(), 2);
    assert!(!temp.path().join("hosts/server-a.toml").exists());
    assert!(!temp.path().join("hosts/local-old.toml").exists());
    assert_eq!(
        fs::read_to_string(temp.path().join("hosts/server-dest.toml")).unwrap(),
        survivor
    );
    assert_eq!(
        fs::read_to_string(temp.path().join("hosts/server-root.toml")).unwrap(),
        ungrouped
    );
    let remaining_groups = parse_group_ids(&receipt.groups.source).expect("解析回执 groups");
    assert!(!remaining_groups.contains("old"));
    assert!(remaining_groups.contains("dest"));
    assert!(!temp.path().join(HOST_GROUP_JOURNAL).exists());
}

/// Cascading deletion will cause conflicts when the host revision snapshot is incomplete. All hosts and groups will be retained as they were.
///
/// @author kongweiguang
#[test]
fn group_delete_cascade_rejects_incomplete_host_snapshot() {
    let (temp, store) = initialized_store();
    let groups = read_groups_document(temp.path())
        .expect("读取 groups")
        .expect("groups 存在");
    let host_before = fs::read(temp.path().join("hosts/server-a.toml")).expect("保存原主机");

    let error = store
        .delete_host_group_and_hosts("old".to_owned(), groups.revision, Vec::new())
        .expect_err("不完整快照必须冲突");

    assert_eq!(error.public_code(), PublicErrorCode::Conflict);
    assert_eq!(
        fs::read(temp.path().join("hosts/server-a.toml")).unwrap(),
        host_before
    );
    assert_eq!(
        fs::read_to_string(temp.path().join("hosts/groups.toml")).unwrap(),
        groups_source()
    );
    assert!(!temp.path().join(HOST_GROUP_JOURNAL).exists());
}

/// After the cascading deletion fails, the recovery process must be idempotent. It is necessary to skip the deleted hosts and complete the deletion of the remaining hosts. Also, update the groups and remove the journal.
///
/// @author kongweiguang
#[test]
fn startup_replays_partially_applied_cascade_group_journal() {
    let (temp, store) = initialized_store();
    let second_host = host_source("server-b", Some("old"));
    fs::write(temp.path().join("hosts/server-b.toml"), &second_host).expect("写入第二台组内主机");
    let original_groups = read_groups_document(temp.path())
        .expect("读取 groups")
        .expect("groups 存在");
    let original_first =
        fs::read_to_string(temp.path().join("hosts/server-a.toml")).expect("读取第一台主机");
    let after_groups = remove_group_from_source(&original_groups.source, "old").expect("删除分组");
    let journal = HostGroupJournal {
        schema_version: 1,
        operation: HostGroupOperation {
            deleted_group_id: "old".to_owned(),
            destination_group_id: None,
            delete_hosts: true,
        },
        entries: vec![
            HostGroupJournalEntry {
                relative_path: "hosts/server-a.toml".to_owned(),
                before_revision: revision_for(&original_first).as_str().to_owned(),
                after_source: None,
            },
            HostGroupJournalEntry {
                relative_path: "hosts/server-b.toml".to_owned(),
                before_revision: revision_for(&second_host).as_str().to_owned(),
                after_source: None,
            },
            HostGroupJournalEntry {
                relative_path: "hosts/groups.toml".to_owned(),
                before_revision: original_groups.revision.as_str().to_owned(),
                after_source: Some(after_groups.clone()),
            },
        ],
    };
    write_host_group_journal(temp.path(), &journal).expect("原子写入级联恢复 journal");
    // The first host was deleted before the simulation of the crash occurred. However, the second host and the groups.toml file have not yet been submitted.
    fs::remove_file(temp.path().join("hosts/server-a.toml")).expect("模拟首台主机已删除");

    recover_host_group_transaction(temp.path(), &store.inner.storage, &store.inner.host_types)
        .expect("启动恢复应幂等完成级联删除并清理 journal");

    assert!(!temp.path().join("hosts/server-a.toml").exists());
    assert!(!temp.path().join("hosts/server-b.toml").exists());
    assert_eq!(
        fs::read_to_string(temp.path().join("hosts/groups.toml")).unwrap(),
        after_groups
    );
    assert!(!temp.path().join(HOST_GROUP_JOURNAL).exists());
    assert_eq!(store.recovery_state().mode, ConfigurationMode::ReadWrite);
}

/// When deleting a journal that contains migration target or empty host target documents, the journal must be deemed corrupted. No writes will be performed in such cases.
///
/// @author kongweiguang
#[test]
fn validate_rejects_malformed_cascade_group_journal() {
    let (_temp, store) = initialized_store();
    let valid_rev = "a".repeat(64);
    let after_groups = remove_group_from_source(&groups_source(), "old").expect("删除分组");
    let malformed = HostGroupJournal {
        schema_version: 1,
        operation: HostGroupOperation {
            deleted_group_id: "old".to_owned(),
            destination_group_id: Some("dest".to_owned()),
            delete_hosts: true,
        },
        entries: vec![HostGroupJournalEntry {
            relative_path: "hosts/groups.toml".to_owned(),
            before_revision: valid_rev,
            after_source: Some(after_groups),
        }],
    };
    let error = validate_host_group_journal(&malformed, &store.inner.host_types)
        .expect_err("级联删除携带迁移目标必须被拒绝");
    assert_eq!(error.public_code(), PublicErrorCode::ConfigurationCorrupt);
}
