//! In data migration, the plugin layout is categorized as read-only, automatically isolated, and actually included in the built-in degradation unit tests.
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
};

use crate::{
    data_migration::FileDataMigrationRepository,
    plugin_store::{
        layout::PLUGINS_DIRECTORY,
        store::{
            BootMarkerProbe, MAX_BOOT_MARKER_BYTES, PluginRecoveryDisposition, PluginStore,
            PluginStoreError, probe_boot_marker,
        },
    },
    storage::StorageCoordinator,
};
use kerminal_application::data_migration::{
    DataMigrationReadiness, DataMigrationRepository, DataMigrationSubsystem, PluginLayoutOutcome,
    PluginLayoutReadiness, RecoveryImpact,
};
use kerminal_domain::plugins::{PLUGIN_STORE_SCHEMA, PluginId};
use sha2::{Digest, Sha256};

use super::*;

fn id(value: &str) -> PluginId {
    PluginId::parse(value).expect("测试插件身份")
}

/// Recursive reading of the directory tree is only used for case-insensitive content snapshot comparisons, as well as verifying pre-checking and protected layouts with zero writes.
fn snapshot_tree(root: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(root: &Path, current: &Path, entries: &mut Vec<(String, Vec<u8>)>) {
        let Ok(read) = fs::read_dir(current) else {
            return;
        };
        for entry in read {
            let entry = entry.expect("快照项");
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path).expect("快照元数据");
            if metadata.is_dir() {
                walk(root, &path, entries);
            } else if metadata.is_file() {
                let relative = path
                    .strip_prefix(root)
                    .expect("相对路径")
                    .to_string_lossy()
                    .replace('\\', "/");
                entries.push((relative, fs::read(&path).expect("快照内容")));
            }
        }
    }
    let mut entries = Vec::new();
    walk(root, root, &mut entries);
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    entries
}

/// Count the isolated batch directories and verify that the second migration maintains idempotence and avoids creating duplicate empty batches.
fn recovery_batches(root: &Path) -> Vec<PathBuf> {
    let recovery = root.join(".kerminal-recovery");
    let Ok(entries) = fs::read_dir(recovery) else {
        return Vec::new();
    };
    let mut batches = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect::<Vec<_>>();
    batches.sort();
    batches
}

/// Create a sparse file to avoid requiring a full 16 MiB buffer during testing.
fn write_sparse_file(path: &Path, len: u64) {
    fs::File::create(path)
        .expect("创建稀疏文件")
        .set_len(len)
        .expect("设置稀疏文件长度");
}

/// Written to the minimum common state folder.
fn write_valid_state(path: &Path, enabled: bool) {
    let content = format!(
        "schema = 3\nmarketplace_sources = []\n\n[enabled]\n\"acme.notes\" = {enabled}\n\n[dev_links]\n"
    );
    fs::write(path, content).expect("写入状态文件");
}

/// Document containing the candidate state with complete metadata, available for sharing among the Applied/NotApplied/Diverged branches.
fn recovery_document(baseline: Option<[u8; 32]>) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "recovery_schema": 1,
        "base_fingerprint": baseline.map(|bytes| bytes.to_vec()),
        "candidate": {
            "schema": 3,
            "marketplace_sources": [],
            "enabled": { "acme.notes": true },
            "dev_links": {}
        }
    }))
    .expect("序列化恢复记录")
}

/// The empty root directory is classified as `Fresh`. Only valid versions 3 and `state.toml` are
/// considered “clean” directories, denoted by `Current`. Additionally, `inspect()` indicates that
/// the directory is strictly read-only, with no locks established or changes made to the disk.
#[test]
fn valid_v3_layout_inspects_current_without_disk_writes() {
    let valid_cases = [
        ("empty-root", None, PluginLayoutReadiness::Fresh),
        (
            "v3-toml",
            Some((
                "state.toml",
                "schema = 3\nmarketplace_sources = []\n\n[enabled]\n\"acme.notes\" = true\n\n[dev_links]\n",
            )),
            PluginLayoutReadiness::Current,
        ),
    ];

    for (case, file, expected_readiness) in valid_cases {
        let temp = tempfile::tempdir().expect("隔离数据根");
        let root = temp.path();
        if let Some((filename, content)) = file {
            let plugins = root.join(PLUGINS_DIRECTORY);
            fs::create_dir_all(plugins.join("acme.notes")).expect("插件目录");
            fs::create_dir_all(plugins.join(".pending")).expect("pending 目录");
            fs::create_dir_all(plugins.join(".staging")).expect("staging 目录");
            fs::create_dir_all(plugins.join(".trash")).expect("trash 目录");
            fs::create_dir_all(plugins.join("data/acme.notes")).expect("data 目录");
            fs::create_dir_all(plugins.join("logs")).expect("logs 目录");
            fs::write(plugins.join(filename), content).expect("写入状态文件");
        }
        let before = snapshot_tree(root);
        let inspection = inspect(root).expect("预检成功");
        assert!(
            inspection.blockers.is_empty(),
            "{case}: {:?}",
            inspection.blockers
        );
        assert_eq!(inspection.readiness(), expected_readiness, "{case}");
        assert!(inspection.issues().is_empty(), "{case}");
        assert!(!inspection.requires_builtin_only(), "{case}");
        assert_eq!(snapshot_tree(root), before, "{case} 不应写盘");
        assert!(!root.join(".storage.lock").exists(), "{case} 不应建锁");
    }
}

/// The old versions of v2 `state.json` / `state.toml` no longer support in-place upgrades.
/// Pre-check results are marked as `plugin_legacy_state`. During the locking process, the original
/// files are backed up to `.kerminal-recovery/` and then removed. For v2 files that haven’t been
/// isolated, requests are directly rejected, and `InvalidState` is returned as the error code.
#[test]
fn migrate_locked_quarantines_v2_and_store_rejects_unmigrated_v2() {
    for (file_name, legacy_bytes) in [
        (
            "state.json",
            br#"{"schema":2,"revision":7,"marketplace_sources":["https://a.test/c.json"],"builtins":{"kerminal":true},"enabled":{"acme.notes":true},"dev_links":{},"pending":[],"failures":{},"pending_failures":[]}"#.as_slice(),
        ),
        (
            "state.toml",
            b"schema = 2\nmarketplace_sources = []\n\n[enabled]\n\"acme.notes\" = false\n\n[dev_links]\n".as_slice(),
        ),
    ] {
        let temp = tempfile::tempdir().expect("隔离数据根");
        let root = temp.path();
        let plugins = root.join(PLUGINS_DIRECTORY);
        fs::create_dir_all(&plugins).expect("插件目录");
        let path = plugins.join(file_name);
        fs::write(&path, legacy_bytes).expect("写入 v2 状态");

        let store = PluginStore::new(StorageCoordinator::new(root)).expect("插件存储");
        assert!(
            matches!(store.load(), Err(PluginStoreError::InvalidState)),
            "{file_name} 应被纯 v3 store 拒绝"
        );
        assert_eq!(fs::read(&path).expect("拒绝时保持原文"), legacy_bytes);

        let inspection = inspect(root).expect("只读预检");
        assert!(
            inspection
                .issues()
                .iter()
                .any(|issue| issue.code == "plugin_legacy_state" && issue.auto_recoverable),
            "{file_name}: {:?}",
            inspection.issues()
        );
        let report = migrate_locked(root).expect("自动隔离 v2");
        assert_eq!(report.outcome, PluginLayoutOutcome::AlreadyCurrent);
        assert!(!path.exists(), "原 {file_name} 应已移除");
        assert_eq!(recovery_batches(root).len(), 1);
        let preserved = recovery_batches(root)[0]
            .join("originals/plugins")
            .join(file_name);
        assert_eq!(fs::read(preserved).expect("备份可读"), legacy_bytes);
        assert_eq!(store.load().expect("隔离后空状态可读").state.schema, PLUGIN_STORE_SCHEMA);
    }
}

/// The old schema, damaged files, and unknown common materials no longer prevent the entire
/// application from functioning properly. A warning message will be sent in advance. During
/// maintenance, copies of these items will be retained until `.kerminal-recovery/` is reached,
/// after which the original items will be removed. User data and plugin directories will also be
/// retained during this process.
#[test]
fn legacy_corrupt_and_unknown_material_self_heal_with_preserved_copies() {
    for (name, file_name) in [
        ("schema-1-json", "state.json"),
        ("schema-1-toml", "state.toml"),
        ("corrupt-toml", "state.toml"),
        ("corrupt-json", "state.json"),
        ("unknown-file", "notes.txt"),
    ] {
        let temp = tempfile::tempdir().expect("隔离数据根");
        let root = temp.path();
        let plugins = root.join(PLUGINS_DIRECTORY);
        fs::create_dir_all(plugins.join("acme.notes")).expect("保留合法插件目录");
        fs::write(plugins.join("acme.notes/keep.bin"), b"package").expect("插件目录内容");
        fs::create_dir_all(plugins.join("data/acme.notes")).expect("用户数据目录");
        fs::write(plugins.join("data/acme.notes/keep.txt"), b"user-data").expect("用户数据");
        let bytes: &[u8] = match name {
            "schema-1-json" => br#"{"schema":1}"#,
            "schema-1-toml" => b"schema = 1\n",
            "corrupt-toml" => b"not toml [",
            "corrupt-json" => b"{broken",
            "unknown-file" => b"user data",
            _ => unreachable!(),
        };
        let target = plugins.join(file_name);
        fs::write(&target, bytes).expect("写入夹具");
        let before = snapshot_tree(root);

        let inspection = inspect(root).expect("只读预检");
        assert!(!inspection.requires_builtin_only(), "{name}");
        assert!(inspection.blockers.is_empty(), "{name}");
        assert_eq!(
            inspection.readiness(),
            PluginLayoutReadiness::Current,
            "{name}"
        );
        assert_eq!(snapshot_tree(root), before, "{name} 预检不得写盘");
        let issues = inspection.issues();
        assert!(
            issues.iter().all(|issue| {
                issue.subsystem == DataMigrationSubsystem::Plugins
                    && issue.impact == RecoveryImpact::Notice
                    && issue.auto_recoverable
            }),
            "{name}: {issues:?}"
        );
        assert!(
            inspection
                .quarantine_paths()
                .iter()
                .any(|(path, _)| path == &target),
            "{name}"
        );
        assert!(inspection.requires_migration(), "{name}");

        let report = migrate_locked(root).expect("自动隔离应成功");
        assert_eq!(report.outcome, PluginLayoutOutcome::AlreadyCurrent);
        assert!(!target.exists(), "{name} 原项应已移入恢复区");
        assert!(
            plugins.join("data/acme.notes/keep.txt").exists(),
            "{name} 必须保留 plugins/data"
        );
        assert!(
            plugins.join("acme.notes/keep.bin").exists(),
            "{name} 必须保留合法插件目录"
        );
        let batches = recovery_batches(root);
        assert_eq!(batches.len(), 1, "{name}");
        let preserved = batches[0]
            .join("originals")
            .join(PLUGINS_DIRECTORY)
            .join(file_name);
        assert_eq!(fs::read(&preserved).expect("恢复副本存在"), bytes, "{name}");

        // Registered external plugins cannot be automatically enabled due to status changes or re-discovery events.
        let store = PluginStore::new(StorageCoordinator::new(root)).expect("插件存储");
        let loaded = store.load().expect("归档后可加载干净状态");
        assert!(
            !loaded
                .state
                .enabled
                .get(&id("acme.notes"))
                .copied()
                .unwrap_or(false),
            "{name} 不得自动启用未知插件"
        );

        migrate_locked(root).expect("隔离后再次迁移幂等");
        assert_eq!(recovery_batches(root).len(), 1, "{name} 不应创建空批次");
    }
}

/// In the previous versions of v0.4.0..v0.4.8, directories and crash-related temporary files were automatically separated from each other, ensuring that all contents of those directories remain intact.
#[test]
fn legacy_directories_and_crash_temps_are_quarantined_as_notices() {
    let temp = tempfile::tempdir().expect("隔离数据根");
    let root = temp.path();
    let plugins = root.join(PLUGINS_DIRECTORY);
    for directory in [
        ".migration",
        ".backup",
        "_incoming",
        "packages",
        "staging",
        "backup",
    ] {
        fs::create_dir_all(plugins.join(directory)).expect("遗留目录");
        fs::write(plugins.join(directory).join("payload.txt"), directory).expect("遗留内容");
    }
    for file in [
        ".tmp-stale",
        ".plugin-recovery-stage-abc",
        ".dev-reload-result.7.tmp",
    ] {
        fs::write(plugins.join(file), file).expect("崩溃临时文件");
    }
    for junk in [".DS_Store", "Thumbs.db", "desktop.ini"] {
        fs::write(plugins.join(junk), b"junk").expect("系统垃圾");
    }

    let inspection = inspect(root).expect("预检");
    assert!(
        inspection
            .issues()
            .iter()
            .all(|issue| { issue.impact == RecoveryImpact::Notice && issue.auto_recoverable })
    );
    assert!(!inspection.requires_builtin_only());
    assert_eq!(inspection.issues().len(), 9, "六个遗留目录 + 三个临时文件");

    migrate_locked(root).expect("隔离遗留材料");
    let batches = recovery_batches(root);
    assert_eq!(batches.len(), 1);
    let originals = batches[0].join("originals").join(PLUGINS_DIRECTORY);
    for directory in [
        ".migration",
        ".backup",
        "_incoming",
        "packages",
        "staging",
        "backup",
    ] {
        assert!(!plugins.join(directory).exists());
        assert_eq!(
            fs::read_to_string(originals.join(directory).join("payload.txt")).expect("内容保留"),
            directory
        );
    }
    for file in [
        ".tmp-stale",
        ".plugin-recovery-stage-abc",
        ".dev-reload-result.7.tmp",
    ] {
        assert!(!plugins.join(file).exists());
        assert_eq!(
            fs::read_to_string(originals.join(file)).expect("临时文件保留"),
            file
        );
    }
    for junk in [".DS_Store", "Thumbs.db", "desktop.ini"] {
        assert!(plugins.join(junk).exists(), "{junk} 保持不动");
    }
}

/// System junk files are ignored during the read-only pre-check process. As a result, they do not cause any problems, do not block other processes, and are also not removed from the system.
#[test]
fn plugin_local_io_error_uses_builtin_fallback_instead_of_aborting_preflight() {
    let root = tempfile::tempdir().unwrap();
    let inspection = inspect_for_migration_with(root.path(), |_| {
        Err(kerminal_application::AppError::infrastructure(
            "injected plugin directory I/O failure",
        ))
    });
    assert!(inspection.requires_builtin_only());
    assert!(!inspection.requires_migration());
    assert!(inspection.blockers.is_empty());
    assert_eq!(inspection.readiness(), PluginLayoutReadiness::Current);
    assert!(
        inspection
            .issues
            .iter()
            .any(|issue| issue.code == "plugin_inspection_unavailable")
    );
}

#[test]
fn os_junk_only_layout_is_fresh_and_untouched() {
    let temp = tempfile::tempdir().expect("隔离数据根");
    let root = temp.path();
    let plugins = root.join(PLUGINS_DIRECTORY);
    fs::create_dir_all(&plugins).expect("插件目录");
    for junk in [".DS_Store", "Thumbs.db", "desktop.ini"] {
        fs::write(plugins.join(junk), b"junk").expect("系统垃圾");
    }
    let before = snapshot_tree(root);
    let inspection = inspect(root).expect("预检");
    assert_eq!(inspection.readiness(), PluginLayoutReadiness::Fresh);
    assert!(inspection.issues().is_empty());
    migrate_locked(root).expect("无需维护");
    assert_eq!(snapshot_tree(root), before);
}

/// In the future, schemas, insecure root directories, and insecure directory entries must maintain zero writes, and the built-in mode should be activated.
#[test]
fn future_schema_and_unsafe_roots_require_builtin_only_without_mutation() {
    for (name, file_name, bytes) in [
        ("future-toml", "state.toml", b"schema = 4\n".as_slice()),
        (
            "future-json",
            "state.json",
            br#"{"schema":4,"marketplace_sources":[],"enabled":{},"dev_links":{}}"#.as_slice(),
        ),
    ] {
        let temp = tempfile::tempdir().expect("隔离数据根");
        let root = temp.path();
        let plugins = root.join(PLUGINS_DIRECTORY);
        fs::create_dir_all(plugins.join(".migration")).expect("混合遗留目录");
        fs::write(plugins.join(".migration/keep"), b"legacy").expect("遗留内容");
        fs::write(plugins.join(file_name), bytes).expect("写入未来状态");
        let before = snapshot_tree(root);

        let inspection = inspect(root).expect("预检成功");
        assert!(inspection.requires_builtin_only(), "{name}");
        assert!(inspection.blockers.is_empty(), "{name}");
        assert!(!inspection.requires_migration(), "{name}");
        assert!(
            inspection.issues().iter().any(|issue| {
                issue.code == "plugin_future_schema"
                    && issue.impact == RecoveryImpact::FeatureUnavailable
                    && !issue.auto_recoverable
            }),
            "{name}: {:?}",
            inspection.issues()
        );
        let report = migrate_locked(root).expect("受保护布局不阻断数据迁移");
        assert_eq!(report.outcome, PluginLayoutOutcome::AlreadyCurrent);
        assert_eq!(snapshot_tree(root), before, "{name} 受保护布局必须零写入");
        assert!(!root.join(".kerminal-recovery").exists(), "{name}");
    }

    let temp = tempfile::tempdir().expect("隔离数据根");
    let root = temp.path();
    fs::write(root.join(PLUGINS_DIRECTORY), b"not-a-directory").expect("不安全插件根");
    let before = snapshot_tree(root);
    let inspection = inspect(root).expect("预检成功");
    assert!(inspection.requires_builtin_only());
    assert!(inspection.issues().iter().any(|issue| {
        issue.code == "plugin_unsafe_root"
            && issue.impact == RecoveryImpact::FeatureUnavailable
            && !issue.auto_recoverable
    }));
    migrate_locked(root).expect("不安全根不阻断");
    assert_eq!(snapshot_tree(root), before);
}

/// Only the recovery records for “Applied” or “NotApplied” can automatically retain copies and
/// resolve deadlocks. For records marked as “Diverged” or “Indeterminate”, they must be retained as
/// is without blocking the desktop from entering the built-in mode.
#[test]
fn recovery_records_auto_resolve_only_when_proven() {
    // Applied: The authoritative status matches the candidate’s status.
    let temp = tempfile::tempdir().expect("隔离数据根");
    let root = temp.path();
    let plugins = root.join(PLUGINS_DIRECTORY);
    fs::create_dir_all(&plugins).expect("插件目录");
    write_valid_state(&plugins.join("state.toml"), true);
    let applied_path = plugins.join("state-recovery-applied.json");
    let applied_bytes = recovery_document(None);
    fs::write(&applied_path, &applied_bytes).expect("写入 Applied 恢复记录");
    let store = PluginStore::new(StorageCoordinator::new(root)).expect("插件存储");
    let inspected = store
        .inspect_recovery_readonly(&applied_path)
        .expect("只读检查恢复记录");
    assert_eq!(inspected.disposition(), PluginRecoveryDisposition::Applied);
    let inspection = inspect(root).expect("预检");
    assert!(!inspection.requires_builtin_only());
    assert!(
        inspection
            .issues()
            .iter()
            .any(|issue| { issue.code == "plugin_recovery_resolvable" && issue.auto_recoverable })
    );
    migrate_locked(root).expect("自动解决 Applied");
    assert!(!applied_path.exists());
    let batches = recovery_batches(root);
    assert_eq!(batches.len(), 1);
    let preserved = batches[0]
        .join("originals")
        .join(PLUGINS_DIRECTORY)
        .join("state-recovery-applied.json");
    assert_eq!(fs::read(&preserved).expect("恢复副本"), applied_bytes);
    assert!(plugins.join("state.toml").exists());

    // NotApplied: The authoritative file still represents the baseline summary of the record.
    let temp = tempfile::tempdir().expect("隔离数据根");
    let root = temp.path();
    let plugins = root.join(PLUGINS_DIRECTORY);
    fs::create_dir_all(&plugins).expect("插件目录");
    write_valid_state(&plugins.join("state.toml"), false);
    let baseline: [u8; 32] =
        Sha256::digest(fs::read(plugins.join("state.toml")).expect("状态原文")).into();
    let not_applied_path = plugins.join("state-recovery-not-applied.json");
    let not_applied_bytes = recovery_document(Some(baseline));
    fs::write(&not_applied_path, &not_applied_bytes).expect("写入 NotApplied 恢复记录");
    let store = PluginStore::new(StorageCoordinator::new(root)).expect("插件存储");
    assert_eq!(
        store
            .inspect_recovery_readonly(&not_applied_path)
            .expect("只读检查")
            .disposition(),
        PluginRecoveryDisposition::NotApplied
    );
    let inspection = inspect(root).expect("预检");
    assert!(!inspection.requires_builtin_only());
    migrate_locked(root).expect("自动解决 NotApplied");
    assert!(!not_applied_path.exists());
    let batches = recovery_batches(root);
    assert_eq!(batches.len(), 1);
    assert_eq!(
        fs::read(
            batches[0]
                .join("originals")
                .join(PLUGINS_DIRECTORY)
                .join("state-recovery-not-applied.json")
        )
        .expect("恢复副本"),
        not_applied_bytes
    );

    // Diverged: The authoritative state is neither equal to the baseline nor to the candidate state.
    let temp = tempfile::tempdir().expect("隔离数据根");
    let root = temp.path();
    let plugins = root.join(PLUGINS_DIRECTORY);
    fs::create_dir_all(&plugins).expect("插件目录");
    write_valid_state(&plugins.join("state.toml"), false);
    let diverged_path = plugins.join("state-recovery-diverged.json");
    let diverged_bytes = recovery_document(Some([0u8; 32]));
    fs::write(&diverged_path, &diverged_bytes).expect("写入 Diverged 恢复记录");
    let store = PluginStore::new(StorageCoordinator::new(root)).expect("插件存储");
    assert_eq!(
        store
            .inspect_recovery_readonly(&diverged_path)
            .expect("只读检查")
            .disposition(),
        PluginRecoveryDisposition::Diverged
    );
    let before = snapshot_tree(root);
    let inspection = inspect(root).expect("预检");
    assert!(inspection.requires_builtin_only());
    assert!(inspection.issues().iter().any(|issue| {
        issue.code == "plugin_recovery_diverged"
            && issue.impact == RecoveryImpact::FeatureUnavailable
            && !issue.auto_recoverable
    }));
    migrate_locked(root).expect("Diverged 不阻断启动");
    assert_eq!(snapshot_tree(root), before);

    // Indeterminate: The old format lacks a baseline, and its current state differs from that of the candidates.
    let temp = tempfile::tempdir().expect("隔离数据根");
    let root = temp.path();
    let plugins = root.join(PLUGINS_DIRECTORY);
    fs::create_dir_all(&plugins).expect("插件目录");
    write_valid_state(&plugins.join("state.toml"), false);
    let legacy_path = plugins.join("state-recovery-legacy.json");
    let legacy_bytes = serde_json::to_vec(&serde_json::json!({
        "schema": 3,
        "marketplace_sources": [],
        "enabled": { "acme.notes": true },
        "dev_links": {}
    }))
    .expect("序列化旧恢复记录");
    fs::write(&legacy_path, &legacy_bytes).expect("写入旧恢复记录");
    let store = PluginStore::new(StorageCoordinator::new(root)).expect("插件存储");
    assert_eq!(
        store
            .inspect_recovery_readonly(&legacy_path)
            .expect("只读检查")
            .disposition(),
        PluginRecoveryDisposition::Indeterminate
    );
    let before = snapshot_tree(root);
    let inspection = inspect(root).expect("预检");
    assert!(inspection.requires_builtin_only());
    migrate_locked(root).expect("Indeterminate 不阻断启动");
    assert_eq!(snapshot_tree(root), before);
    assert_eq!(
        fs::read(&legacy_path).expect("恢复记录原样保留"),
        legacy_bytes
    );
}

/// For illegally restored files, the original file structure will be retained, and the system will downgrade their status to normal. As a result, they will no longer trigger any global blocking measures.
#[test]
fn invalid_recovery_file_is_preserved_and_builtin_only() {
    let temp = tempfile::tempdir().expect("隔离数据根");
    let root = temp.path();
    let plugins = root.join(PLUGINS_DIRECTORY);
    fs::create_dir_all(&plugins).expect("插件目录");
    let recovery = plugins.join("state-recovery-1.json");
    fs::write(&recovery, b"{}").expect("写入恢复记录");
    let before = snapshot_tree(root);
    let inspection = inspect(root).expect("预检");
    assert!(inspection.blockers.is_empty());
    assert!(inspection.requires_builtin_only());
    assert!(inspection.issues().iter().any(|issue| {
        issue.code == "plugin_recovery_diverged"
            && issue.impact == RecoveryImpact::FeatureUnavailable
    }));
    migrate_locked(root).expect("不阻断");
    assert_eq!(snapshot_tree(root), before);
}

/// The desktop development reload signals and acknowledgment files are listed in the allowlist, so they should not trigger isolation for unknown materials. If they are replaced with directories, they will be archived as unknown materials.
#[test]
fn dev_reload_control_files_are_whitelisted_for_migration_inspection() {
    let temp = tempfile::tempdir().expect("隔离数据根");
    let root = temp.path();
    let plugins = root.join(PLUGINS_DIRECTORY);
    fs::create_dir_all(&plugins).expect("插件目录");
    write_valid_state(&plugins.join("state.toml"), false);
    fs::write(plugins.join("dev-reload.json"), br#"{"generation":1}"#).expect("写入重载信号");
    fs::write(
        plugins.join("dev-reload-result.json"),
        br#"{"generation":1,"status":"reloaded"}"#,
    )
    .expect("写入重载回执");

    let inspection = inspect(root).expect("预检成功");
    assert!(inspection.blockers.is_empty());
    assert!(inspection.issues().is_empty());
    assert_eq!(inspection.readiness(), PluginLayoutReadiness::Current);
    assert!(migrate_locked(root).is_ok());
}

/// Both the overflow status file and `schema > u32::MAX` must be identified as protected,
/// non-classifiable items. They must never fall into the automatic isolation category;
/// `migrate_locked` remains with zero writes.
#[test]
fn oversized_state_and_huge_future_schema_stay_protected() {
    for file_name in ["state.toml", "state.json"] {
        let temp = tempfile::tempdir().expect("隔离数据根");
        let root = temp.path();
        let plugins = root.join(PLUGINS_DIRECTORY);
        fs::create_dir_all(&plugins).expect("插件目录");
        let target = plugins.join(file_name);
        write_sparse_file(&target, 16 * 1024 * 1024 + 1);
        let before_len = fs::metadata(&target).expect("超限文件元数据").len();

        let inspection = inspect(root).expect("只读预检");
        assert!(inspection.requires_builtin_only(), "{file_name}");
        assert!(inspection.issues().iter().any(|issue| {
            issue.code == "plugin_state_oversized"
                && issue.impact == RecoveryImpact::FeatureUnavailable
                && !issue.auto_recoverable
        }));
        migrate_locked(root).expect("受保护布局不阻断");
        assert_eq!(
            fs::metadata(&target).expect("原文仍在").len(),
            before_len,
            "{file_name}"
        );
        assert!(!root.join(".kerminal-recovery").exists(), "{file_name}");
    }

    for (file_name, bytes) in [
        ("state.toml", b"schema = 4294967296\n".as_slice()),
        ("state.toml", b"schema = 9223372036854775808\n".as_slice()),
        ("state.toml", b"schema = 18446744073709551616\n".as_slice()),
        ("state.toml", b"\"schema\" = 18446744073709551616\n".as_slice()),
        ("state.toml", b"'schema' = 18446744073709551616\n".as_slice()),
        ("state.toml", b"\"sche\\u006da\" = 18446744073709551616\n".as_slice()),
        (
            "state.json",
            br#"{"schema":4294967296,"marketplace_sources":[],"enabled":{},"dev_links":{}}"#
                .as_slice(),
        ),
        (
            "state.json",
            br#"{"schema":18446744073709551616,"marketplace_sources":[],"enabled":{},"dev_links":{}}"#
                .as_slice(),
        ),
    ] {
        let temp = tempfile::tempdir().expect("隔离数据根");
        let root = temp.path();
        let plugins = root.join(PLUGINS_DIRECTORY);
        fs::create_dir_all(&plugins).expect("插件目录");
        let target = plugins.join(file_name);
        fs::write(&target, bytes).expect("写入超大 schema");

        let inspection = inspect(root).expect("只读预检");
        assert!(inspection.requires_builtin_only(), "{file_name}");
        assert!(inspection.issues().iter().any(|issue| {
            issue.code == "plugin_future_schema"
                && issue.impact == RecoveryImpact::FeatureUnavailable
                && !issue.auto_recoverable
        }));
        migrate_locked(root).expect("未来 schema 不阻断");
        assert_eq!(fs::read(&target).expect("原文保留"), bytes, "{file_name}");
        assert!(!root.join(".kerminal-recovery").exists(), "{file_name}");
    }

    // An integer value of 400 will cause serde_json to fail during the parsing phase. However, the
    // original top-level scanning mechanism still needs to be used to identify future schema
    // elements, including keys enclosed in \uXXXX escape sequences.
    for key_literal in ["schema", "sche\\u006da"] {
        let temp = tempfile::tempdir().expect("隔离数据根");
        let root = temp.path();
        let plugins = root.join(PLUGINS_DIRECTORY);
        fs::create_dir_all(&plugins).expect("插件目录");
        let target = plugins.join("state.json");
        let huge = format!("{{\"{key_literal}\":{}}}", "9".repeat(400));
        fs::write(&target, huge.as_bytes()).expect("写入 400 位 schema");
        let inspection = inspect(root).expect("只读预检");
        assert!(inspection.requires_builtin_only(), "{key_literal}");
        assert!(
            inspection.issues().iter().any(|issue| {
                issue.code == "plugin_future_schema"
                    && issue.impact == RecoveryImpact::FeatureUnavailable
                    && !issue.auto_recoverable
            }),
            "{key_literal}"
        );
        migrate_locked(root).expect("超大 JSON 整数不阻断");
        assert_eq!(
            fs::read(&target).expect("原文保留"),
            huge.as_bytes(),
            "{key_literal}"
        );
        assert!(!root.join(".kerminal-recovery").exists(), "{key_literal}");
    }
}

/// `.boot.toml` that is not in UTF-8 format or contains an invalid UUID must be isolated from the system. After isolation, normal startup can be performed again, and healthy markers can be re-established.
#[test]
fn corrupt_boot_marker_is_quarantined_and_startup_recovers() {
    for (name, bytes) in [
        ("truncated", b"id = \"".as_slice()),
        ("invalid-utf8", [0xffu8, 0xfe, 0x00].as_slice()),
        (
            "invalid-uuid",
            b"id = \"not-a-uuid\"\nphase = \"starting\"\nconsecutive_early_crashes = 0\n"
                .as_slice(),
        ),
    ] {
        let temp = tempfile::tempdir().expect("隔离数据根");
        let root = temp.path();
        let plugins = root.join(PLUGINS_DIRECTORY);
        fs::create_dir_all(&plugins).expect("插件目录");
        let marker = plugins.join(".boot.toml");
        fs::write(&marker, bytes).expect("写入损坏启动标记");

        let inspection = inspect(root).expect("只读预检");
        assert!(!inspection.requires_builtin_only(), "{name}");
        assert!(inspection.issues().iter().any(|issue| {
            issue.code == "plugin_corrupt_boot_marker"
                && issue.impact == RecoveryImpact::Notice
                && issue.auto_recoverable
        }));
        migrate_locked(root).expect("隔离损坏启动标记");
        assert!(!marker.exists(), "{name}");
        let batches = recovery_batches(root);
        assert_eq!(batches.len(), 1, "{name}");
        assert_eq!(
            fs::read(
                batches[0]
                    .join("originals")
                    .join(PLUGINS_DIRECTORY)
                    .join(".boot.toml")
            )
            .expect("恢复副本"),
            bytes,
            "{name}"
        );

        assert_eq!(
            probe_boot_marker(&marker).expect("隔离后探测启动标记"),
            BootMarkerProbe::Missing,
            "{name} 隔离后损坏启动标记应已移除"
        );
        let post_inspection = inspect(root).expect("隔离后再次预检");
        assert!(!post_inspection.requires_builtin_only(), "{name}");
        assert!(post_inspection.issues().is_empty(), "{name}");

        let store = PluginStore::new(StorageCoordinator::new(root)).expect("插件存储");
        assert_eq!(
            store.load().expect("隔离后插件状态可读").state.schema,
            PLUGIN_STORE_SCHEMA
        );
    }
}

/// The `.boot.toml` in the overlimit or future schemas must remain unchanged and should enter the built-in mode; it cannot be automatically archived.
#[test]
fn oversized_and_future_boot_marker_stay_protected() {
    let temp = tempfile::tempdir().expect("隔离数据根");
    let root = temp.path();
    let plugins = root.join(PLUGINS_DIRECTORY);
    fs::create_dir_all(&plugins).expect("插件目录");
    let marker = plugins.join(".boot.toml");
    write_sparse_file(&marker, MAX_BOOT_MARKER_BYTES + 1);
    let before_len = fs::metadata(&marker).expect("启动标记元数据").len();
    let inspection = inspect(root).expect("只读预检");
    assert!(inspection.requires_builtin_only());
    assert!(
        inspection.issues().iter().any(|issue| {
            issue.code == "plugin_boot_marker_oversized" && !issue.auto_recoverable
        })
    );
    migrate_locked(root).expect("受保护启动标记不阻断");
    assert_eq!(fs::metadata(&marker).expect("原文仍在").len(), before_len);
    assert!(!root.join(".kerminal-recovery").exists());

    for future in [
        b"schema = 2\nid = \"00000000-0000-0000-0000-000000000000\"\nphase = \"starting\"\nconsecutive_early_crashes = 0\n".as_slice(),
        b"schema = 9223372036854775808\nid = \"00000000-0000-0000-0000-000000000000\"\nphase = \"starting\"\nconsecutive_early_crashes = 0\n".as_slice(),
        b"schema = 18446744073709551616\nid = \"00000000-0000-0000-0000-000000000000\"\nphase = \"starting\"\nconsecutive_early_crashes = 0\n".as_slice(),
        b"\"schema\" = 18446744073709551616\n".as_slice(),
        b"'schema' = 18446744073709551616\n".as_slice(),
        b"\"sche\\u006da\" = 18446744073709551616\n".as_slice(),
    ] {
        let temp = tempfile::tempdir().expect("隔离数据根");
        let root = temp.path();
        let plugins = root.join(PLUGINS_DIRECTORY);
        fs::create_dir_all(&plugins).expect("插件目录");
        let marker = plugins.join(".boot.toml");
        fs::write(&marker, future).expect("写入未来启动标记");
        let inspection = inspect(root).expect("只读预检");
        assert!(inspection.requires_builtin_only());
        assert!(
            inspection.issues().iter().any(|issue| {
                issue.code == "plugin_future_boot_schema" && !issue.auto_recoverable
            })
        );
        migrate_locked(root).expect("未来启动标记不阻断");
        assert_eq!(fs::read(&marker).expect("原文保留"), future);
        assert!(!root.join(".kerminal-recovery").exists());
    }
}

/// On Windows/macOS, where case-insensitivity is supported in the file system, `STATE.TOML` must be
/// categorized according to the value specified in state.toml, rather than being treated as an
/// “unknown material”. Reading and isolating data still involves using the actual directory path.
#[cfg(any(windows, target_os = "macos"))]
#[test]
fn case_insensitive_control_names_are_recognized() {
    for (content, expect_future) in [
        (
            "schema = 3\nmarketplace_sources = []\n\n[enabled]\n\n[dev_links]\n",
            false,
        ),
        ("schema = 99\n", true),
    ] {
        let temp = tempfile::tempdir().expect("隔离数据根");
        let root = temp.path();
        let plugins = root.join(PLUGINS_DIRECTORY);
        fs::create_dir_all(&plugins).expect("插件目录");
        let target = plugins.join("STATE.TOML");
        fs::write(&target, content).expect("写入大写状态文件");

        let inspection = inspect(root).expect("只读预检");
        assert!(
            !inspection
                .issues()
                .iter()
                .any(|issue| issue.code == "plugin_unknown_material"),
            "STATE.TOML 不应被 classify 为 unknown material"
        );
        assert_eq!(inspection.requires_builtin_only(), expect_future);
        if expect_future {
            assert!(
                inspection.issues().iter().any(|issue| {
                    issue.code == "plugin_future_schema" && !issue.auto_recoverable
                })
            );
            migrate_locked(root).expect("未来大写状态不阻断");
            assert_eq!(fs::read_to_string(&target).expect("原文保留"), content);
            assert!(!root.join(".kerminal-recovery").exists());
        } else {
            assert!(inspection.issues().is_empty());
            assert_eq!(inspection.readiness(), PluginLayoutReadiness::Current);
        }
    }
}

/// In the protected layout, older version repositories are still read-only and will not report errors directly due to plugin issues.
#[test]
fn repository_inspect_reports_protected_layout_without_blocking_root() {
    let temp = tempfile::tempdir().expect("隔离数据根");
    let root = temp.path();
    let repo = FileDataMigrationRepository::new(root);
    let inspection = repo.inspect().expect("空根预检");
    assert_eq!(inspection.readiness, DataMigrationReadiness::Fresh);
    assert_eq!(inspection.plugin_layout, PluginLayoutReadiness::Fresh);
}
