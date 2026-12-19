//! 数据迁移中的插件布局只读分类、自动隔离与真正内置降级单元测试。
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
};

use crate::{
    data_migration::FileDataMigrationRepository,
    plugins::{
        layout::PLUGINS_DIRECTORY,
        store::{PluginRecoveryDisposition, PluginStore},
    },
    storage::StorageCoordinator,
};
use kerminal_application::data_migration::{
    DataMigrationReadiness, DataMigrationRepository, DataMigrationSubsystem, PluginLayoutOutcome,
    PluginLayoutReadiness, RecoveryImpact,
};
use kerminal_domain::plugins::{PLUGIN_STORE_SCHEMA, PluginId, PluginStoreState};
use sha2::{Digest, Sha256};

use super::*;

fn id(value: &str) -> PluginId {
    PluginId::parse(value).expect("测试插件身份")
}

/// 递归读取目录树仅用于大小写无关的内容快照比较，验证预检和受保护布局零写入。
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

/// 统计隔离批次目录，验证第二次迁移保持幂等且不重复创建空批次。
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

/// 创建稀疏超限文件，避免测试分配完整的 16 MiB 缓冲区。
fn write_sparse_file(path: &Path, len: u64) {
    fs::File::create(path)
        .expect("创建稀疏文件")
        .set_len(len)
        .expect("设置稀疏文件长度");
}

/// 写入最小通用状态文件夹具。
fn write_valid_state(path: &Path, enabled: bool) {
    let content = format!(
        "schema = 3\nmarketplace_sources = []\n\n[enabled]\n\"acme.notes\" = {enabled}\n\n[dev_links]\n"
    );
    fs::write(path, content).expect("写入状态文件");
}

/// 构造带完整恢复元数据的候选状态文档，供 Applied/NotApplied/Diverged 分支共用。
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

/// 空根归类为 `Fresh`，合法 v3 `state.toml`、合法 v2 `state.toml`/`state.json` 以及运行目录
/// 均应判定为 `Current`，且 `inspect()` 严格只读不建锁、不改盘。
#[test]
fn valid_v3_and_v2_layouts_inspect_current_without_disk_writes() {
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
        (
            "v2-toml",
            Some((
                "state.toml",
                "schema = 2\nmarketplace_sources = []\n\n[enabled]\n\"acme.notes\" = false\n\n[dev_links]\n",
            )),
            PluginLayoutReadiness::Current,
        ),
        (
            "v2-json",
            Some((
                "state.json",
                r#"{"schema":2,"marketplace_sources":[],"enabled":{"acme.notes":true},"dev_links":{}}"#,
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

/// 锁内 `migrate_locked` 对合法的 v2 `state.json` 只检查并返回 `AlreadyCurrent`、
/// 不改写盘面；随后由 `PluginStore::load` 执行 v2 -> v3 原地升级并移除旧 `state.json`。
#[test]
fn migrate_locked_accepts_v2_without_writing_and_store_upgrades_to_v3() {
    let temp = tempfile::tempdir().expect("隔离数据根");
    let root = temp.path();
    let plugins = root.join(PLUGINS_DIRECTORY);
    fs::create_dir_all(&plugins).expect("插件目录");
    let legacy_bytes = br#"{"schema":2,"revision":7,"marketplace_sources":["https://a.test/c.json"],"builtins":{"kerminal":true},"enabled":{"acme.notes":true},"dev_links":{},"pending":[],"failures":{},"pending_failures":[]}"#;
    fs::write(plugins.join("state.json"), legacy_bytes).expect("写入 v2 json");

    let first = migrate_locked(root).expect("v2 门禁放行");
    assert_eq!(first.outcome, PluginLayoutOutcome::AlreadyCurrent);
    let second = migrate_locked(root).expect("门禁幂等");
    assert_eq!(second.outcome, PluginLayoutOutcome::AlreadyCurrent);
    assert!(
        !plugins.join("state.toml").exists(),
        "门禁阶段不写 state.toml"
    );
    assert_eq!(
        fs::read(plugins.join("state.json")).expect("原 v2 文件保持未改"),
        legacy_bytes
    );
    assert!(recovery_batches(root).is_empty());

    let store = PluginStore::new(StorageCoordinator::new(root)).expect("插件存储");
    let loaded = store.load().expect("PluginStore::load 原地升级 v2->v3");
    assert_eq!(loaded.state.schema, PLUGIN_STORE_SCHEMA);
    let raw = fs::read_to_string(plugins.join("state.toml")).expect("读取升级后 state.toml");
    let parsed: PluginStoreState = toml::from_str(&raw).expect("解析 v3");
    assert_eq!(parsed.schema, PLUGIN_STORE_SCHEMA);
    assert_eq!(parsed.enabled.get(&id("acme.notes")), Some(&true));
    assert_eq!(
        parsed.marketplace_sources,
        vec!["https://a.test/c.json".to_owned()]
    );
    assert!(
        !plugins.join("state.json").exists(),
        "旧 state.json 应已移除"
    );
}

/// 旧 schema 1、损坏状态与未知普通材料不再阻断整个应用：预检发 Notice，
/// 维护锁内先保留副本到 `.kerminal-recovery/` 再移除原项，并保留用户数据与插件目录。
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

        // 已登记外部插件不得因状态归档或重新发现而被自动启用。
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

/// 旧版 v0.4.0..v0.4.8 目录与崩溃临时文件均自动隔离，整棵目录内容完整保留。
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

/// 系统垃圾文件在只读预检中被忽略，不产生问题、不阻塞、也不被移走。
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

/// 未来 schema、不安全根目录与不安全目录项必须保持零写入并触发内置模式。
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

/// 只有 Applied / NotApplied 的恢复记录可自动保留副本并解除死锁；
/// Diverged / Indeterminate 必须原样保留且不阻断桌面进入内置模式。
#[test]
fn recovery_records_auto_resolve_only_when_proven() {
    // Applied：权威状态与候选一致。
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

    // NotApplied：权威文件仍等于记录的基线摘要。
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

    // Diverged：权威状态既不等于基线也不等于候选。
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

    // Indeterminate：旧格式缺少基线，且当前状态与候选不同。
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

/// 非法恢复文件同样保留原文并降级内置，不再触发全局阻断。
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

/// 桌面开发重载信号与回执文件位于白名单内，不应触发未知材料隔离；若被替换为目录则按未知材料归档。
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

/// 超限状态文件与 `schema > u32::MAX` 都必须被识别为受保护未来/不可分类状态，
/// 绝不能落入自动隔离分支；`migrate_locked` 保持零写入。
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

    // 400 位整数会让 serde_json 在解析阶段直接失败；原始顶层扫描仍必须识别未来 schema，
    // 包括使用 \uXXXX 转义的键名。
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

/// 截断、非 UTF-8 或 UUID 无效的 `.boot.toml` 必须自动隔离，之后普通启动能够重新创建健康标记。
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

        let store = PluginStore::new(StorageCoordinator::new(root)).expect("插件存储");
        let validator = crate::plugins::boot::ProtocolBootValidator {
            host_api: "1.0.0".into(),
            platform: kerminal_plugin_protocol::Platform::current().expect("测试平台"),
        };
        store
            .begin_startup(&validator, false)
            .expect("隔离后普通启动必须成功");
        assert!(marker.exists(), "{name} 重新生成健康启动标记");
    }
}

/// 超限或未来 schema 的 `.boot.toml` 必须保持原样并进入内置模式，绝不能自动归档。
#[test]
fn oversized_and_future_boot_marker_stay_protected() {
    let temp = tempfile::tempdir().expect("隔离数据根");
    let root = temp.path();
    let plugins = root.join(PLUGINS_DIRECTORY);
    fs::create_dir_all(&plugins).expect("插件目录");
    let marker = plugins.join(".boot.toml");
    write_sparse_file(&marker, crate::plugins::store::MAX_BOOT_MARKER_BYTES + 1);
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

/// Windows/macOS 大小写不敏感文件系统上，`STATE.TOML` 必须按 state.toml 分类，
/// 而不是 unknown material；读取与隔离仍使用实际目录项路径。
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

/// 受保护布局下旧版仓库预检仍只读且不会因插件问题直接报错。
#[test]
fn repository_inspect_reports_protected_layout_without_blocking_root() {
    let temp = tempfile::tempdir().expect("隔离数据根");
    let root = temp.path();
    let repo = FileDataMigrationRepository::new(root);
    let inspection = repo.inspect().expect("空根预检");
    assert_eq!(inspection.readiness, DataMigrationReadiness::Fresh);
    assert_eq!(inspection.plugin_layout, PluginLayoutReadiness::Fresh);
}
