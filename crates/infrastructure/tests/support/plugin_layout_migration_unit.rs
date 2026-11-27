//! 数据迁移中的插件布局只读分类与锁内校验单元测试（v3 布局契约）。
//!
//! @author kongweiguang

use crate::{
    data_migration::FileDataMigrationRepository,
    plugins::{layout::PLUGINS_DIRECTORY, store::PluginStore},
    storage::StorageCoordinator,
};
use kerminal_application::data_migration::{
    DataMigrationBlocker, DataMigrationReadiness, DataMigrationRepository, PluginLayoutOutcome,
    PluginLayoutReadiness,
};
use kerminal_domain::plugins::{PLUGIN_STORE_SCHEMA, PluginId, PluginStoreState};

use super::*;

fn id(value: &str) -> PluginId {
    PluginId::parse(value).expect("测试插件身份")
}

/// 空根归类为 `Fresh`，合法 v3 `state.toml`、合法 v2 `state.toml`/`state.json` 以及运行目录
/// （`.staging/`、`.trash/`、`.pending/`、`.boot.toml`、`data/`、`logs/`、`catalog/`、`plugins/<id>/`）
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
        let inspection = inspect(root).expect("预检成功");
        assert!(
            inspection.blockers.is_empty(),
            "{case}: {:?}",
            inspection.blockers
        );
        assert_eq!(inspection.readiness(), expected_readiness, "{case}");
        assert!(!root.join(".storage.lock").exists(), "{case} 不应建锁");
    }
}

/// 锁内 `migrate_locked` 是纯布局门禁：对合法的 v2 `state.json` 只检查并返回 `AlreadyCurrent`、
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

/// `schema = 1`、未来 `schema >= 4`、损坏的状态文件、恢复记录以及 `plugins/` 下未知文件均必须阻断迁移并保留原文。
#[test]
fn unsupported_corrupt_recovery_and_unknown_entries_block_migration() {
    for (name, relative, bytes) in [
        (
            "schema-1-json",
            "plugins/state.json",
            br#"{"schema":1}"#.as_slice(),
        ),
        (
            "schema-1-toml",
            "plugins/state.toml",
            b"schema = 1\n".as_slice(),
        ),
        (
            "schema-4-toml",
            "plugins/state.toml",
            b"schema = 4\n".as_slice(),
        ),
        (
            "corrupt-toml",
            "plugins/state.toml",
            b"not toml [".as_slice(),
        ),
        ("corrupt-json", "plugins/state.json", b"{broken".as_slice()),
        (
            "recovery-file",
            "plugins/state-recovery-pending.json",
            b"{}".as_slice(),
        ),
        ("unknown-file", "plugins/notes.txt", b"user data".as_slice()),
    ] {
        let temp = tempfile::tempdir().expect("隔离数据根");
        let root = temp.path();
        let target = root.join(relative);
        fs::create_dir_all(target.parent().unwrap()).expect("父目录");
        fs::write(&target, bytes).expect("写入夹具");

        let inspection = inspect(root).expect("只读预检");
        assert_eq!(
            inspection.readiness(),
            PluginLayoutReadiness::Blocked,
            "{name}"
        );
        assert!(!inspection.blockers.is_empty(), "{name}");

        let repo = FileDataMigrationRepository::new(root);
        assert_eq!(
            repo.inspect().expect("仓库预检").readiness,
            DataMigrationReadiness::Blocked,
            "{name}"
        );
        assert!(repo.migrate().is_err(), "{name} 不应允许迁移");
        assert!(migrate_locked(root).is_err(), "{name} 锁内也应阻断");
        assert_eq!(fs::read(&target).expect("原文保留"), bytes, "{name}");
    }
}

/// 非法恢复文件名同样触发 `PluginLayoutResidualMaterial`。
#[test]
fn recovery_blocker_classification_is_reported() {
    let temp = tempfile::tempdir().expect("隔离数据根");
    let root = temp.path();
    let plugins = root.join(PLUGINS_DIRECTORY);
    fs::create_dir_all(&plugins).expect("插件目录");
    fs::write(plugins.join("state-recovery-1.json"), b"{}").expect("写入恢复记录");
    let inspection = inspect(root).expect("预检");
    assert!(
        inspection
            .blockers
            .iter()
            .any(|blocker| matches!(blocker, DataMigrationBlocker::PluginLayoutResidualMaterial))
    );
}

/// 桌面开发重载信号与回执文件位于白名单内，不应触发未知材料阻断；若被替换为目录或链接则仍须阻断。
///
/// @author kongweiguang
#[test]
fn dev_reload_control_files_are_whitelisted_for_migration_inspection() {
    let temp = tempfile::tempdir().expect("隔离数据根");
    let root = temp.path();
    let plugins = root.join(PLUGINS_DIRECTORY);
    fs::create_dir_all(&plugins).expect("插件目录");
    fs::write(
        plugins.join("state.toml"),
        "schema = 3\nmarketplace_sources = []\n\n[enabled]\n\n[dev_links]\n",
    )
    .expect("写入 state.toml");
    fs::write(plugins.join("dev-reload.json"), br#"{"generation":1}"#).expect("写入重载信号");
    fs::write(
        plugins.join("dev-reload-result.json"),
        br#"{"generation":1,"status":"reloaded"}"#,
    )
    .expect("写入重载回执");

    let inspection = inspect(root).expect("预检成功");
    assert!(inspection.blockers.is_empty());
    assert_eq!(inspection.readiness(), PluginLayoutReadiness::Current);
    assert!(migrate_locked(root).is_ok());
}
