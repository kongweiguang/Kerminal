//! schema 2 → schema 3 平滑升级、不支持格式拦截与 5 步幂等启动收敛验证。
//!
//! @author kongweiguang

use std::path::Path;

use kerminal_application::data_migration::{
    DataMigrationOutcome, DataMigrationReadiness, DataMigrationRepository, PluginLayoutReadiness,
};
use kerminal_domain::plugins::{PLUGIN_STORE_SCHEMA, PluginId, PluginStoreState};
use kerminal_infrastructure::{
    data_migration::FileDataMigrationRepository,
    plugins::{boot::ProtocolBootValidator, layout, store::PluginStore},
    storage::StorageCoordinator,
};
use kerminal_plugin_protocol::Platform;

/// 写入最小可通过协议校验的测试插件目录。
fn write_valid_package(directory: &Path, id: &str, version: &str) {
    std::fs::create_dir_all(directory).expect("创建包目录");
    let publisher = id.split_once('.').map(|(left, _)| left).unwrap_or(id);
    std::fs::write(
        directory.join("kerminal-plugin.json"),
        serde_json::json!({
            "schema": 1,
            "id": id,
            "name": { "en": id },
            "description": { "en": "fixture" },
            "version": version,
            "api": "^1.0",
            "publisher": publisher,
            "runtime": { "kind": "none" },
            "views": {},
            "contributes": {}
        })
        .to_string(),
    )
    .expect("写入清单");
}

/// 既有的 `schema = 2`（包括旧 `state.json` 或 `state.toml`）在加载与启动收敛时平滑原地升级为 `schema = 3`，
/// 保留 `enabled`、`dev_links` 与 `marketplace_sources`，并剥离 `builtins`/`pending`/`failures`/`pending_failures`。
#[test]
fn schema2_state_upgrades_smoothly_to_schema3_and_strips_legacy_fields() {
    for legacy_is_json in [false, true] {
        let temp = tempfile::tempdir().expect("隔离数据根");
        let root = temp.path().join("root");
        let plugins = root.join("plugins");
        std::fs::create_dir_all(&plugins).expect("插件目录");

        let dev_dir = temp.path().join("dev-plugin");
        write_valid_package(&dev_dir, "acme.dev", "1.0.0");
        write_valid_package(&plugins.join("acme.notes"), "acme.notes", "1.0.0");

        if legacy_is_json {
            let legacy_json = serde_json::json!({
                "schema": 2,
                "revision": 9,
                "marketplace_sources": ["https://example.com/catalog.json"],
                "builtins": { "kerminal.ssh": true },
                "enabled": { "acme.notes": false },
                "dev_links": { "acme.dev": dev_dir },
                "plugins": {
                    "acme.notes": { "active": "1.0.0", "enabled": false, "source": "official", "installed_at": "2026-01-01" }
                },
                "pending": [],
                "failures": { "acme.notes": "old" },
                "pending_failures": ["acme.notes"],
                "boot": null
            });
            std::fs::write(
                plugins.join("state.json"),
                serde_json::to_vec_pretty(&legacy_json).unwrap(),
            )
            .expect("写入 legacy v2 json");
        } else {
            let dev_escaped = dev_dir.to_string_lossy().replace('\\', "\\\\");
            let legacy_toml = format!(
                r#"
schema = 2
revision = 5
marketplace_sources = ["https://example.com/catalog.json"]
pending = []
pending_failures = []

[builtins]
"kerminal.ssh" = true

[enabled]
"acme.notes" = false

[dev_links]
"acme.dev" = "{dev_escaped}"

[failures]
"acme.notes" = "old"
"#
            );
            std::fs::write(plugins.join("state.toml"), legacy_toml).expect("写入 legacy v2 toml");
        }

        let repo = FileDataMigrationRepository::new(&root);
        let inspection = repo.inspect().expect("只读预检");
        assert_eq!(inspection.plugin_layout, PluginLayoutReadiness::Current);
        assert_ne!(inspection.readiness, DataMigrationReadiness::Blocked);
        let report = repo.migrate().expect("标记当前根");
        assert_eq!(report.outcome, DataMigrationOutcome::Migrated);

        let store = PluginStore::new(StorageCoordinator::new(&root)).expect("存储");
        let validator = ProtocolBootValidator {
            host_api: "1.0.0".into(),
            platform: Platform::current().expect("测试平台"),
        };
        let boot = store
            .begin_startup(&validator, false)
            .expect("启动收敛应升级并激活");

        assert_eq!(boot.store.state.schema, PLUGIN_STORE_SCHEMA);
        assert_eq!(
            boot.store.state.marketplace_sources,
            vec!["https://example.com/catalog.json".to_owned()]
        );
        assert_eq!(
            boot.store
                .state
                .enabled
                .get(&PluginId::parse("acme.notes").unwrap()),
            Some(&false)
        );
        assert_eq!(
            boot.store
                .state
                .enabled
                .get(&PluginId::parse("acme.dev").unwrap()),
            Some(&true)
        );
        assert!(
            boot.store
                .state
                .dev_links
                .contains_key(&PluginId::parse("acme.dev").unwrap())
        );

        let raw_toml =
            std::fs::read_to_string(plugins.join("state.toml")).expect("读取 v3 state.toml");
        let parsed: PluginStoreState = toml::from_str(&raw_toml).expect("严格匹配 v3 schema");
        assert_eq!(parsed.schema, 3);
        assert!(!raw_toml.contains("builtins"));
        assert!(!raw_toml.contains("pending"));
        assert!(!raw_toml.contains("failures"));
        assert!(!plugins.join("state.json").exists());
    }
}

/// 旧 schema 1、损坏状态与未知普通材料自动隔离并保留副本；未来 schema 保持零写入并降级内置模式。
#[test]
fn unsupported_schema_and_unknown_material_are_handled_without_bricking() {
    for (relative, bytes) in [
        ("plugins/state.json", br#"{"schema":1}"#.as_slice()),
        ("plugins/state.toml", b"schema = 1\n".as_slice()),
        ("plugins/notes.txt", b"do-not-touch".as_slice()),
    ] {
        let temp = tempfile::tempdir().expect("隔离数据根");
        let root = temp.path();
        let target = root.join(relative);
        std::fs::create_dir_all(target.parent().unwrap()).expect("父目录");
        std::fs::write(&target, bytes).expect("写入旧版材料");

        let inspection =
            kerminal_infrastructure::data_migration::plugins::inspect(root).expect("只读预检");
        assert!(!inspection.requires_builtin_only(), "{relative}");
        assert!(inspection.blockers.is_empty(), "{relative}");
        assert!(
            inspection
                .issues()
                .iter()
                .all(|issue| issue.auto_recoverable)
        );
        kerminal_infrastructure::data_migration::plugins::migrate_locked(root).expect("自动隔离");
        assert!(!target.exists(), "{relative}");
        let preserved = std::fs::read_dir(root.join(".kerminal-recovery"))
            .expect("恢复目录")
            .filter_map(Result::ok)
            .map(|entry| entry.path().join("originals").join(relative))
            .find(|path| path.exists())
            .expect("恢复副本");
        assert_eq!(std::fs::read(preserved).expect("副本可读"), bytes);
    }

    let temp = tempfile::tempdir().expect("隔离数据根");
    let root = temp.path();
    let target = root.join("plugins/state.toml");
    std::fs::create_dir_all(target.parent().unwrap()).expect("父目录");
    std::fs::write(&target, b"schema = 4\n").expect("写入未来 schema");
    let before = std::fs::read(&target).expect("未来状态原文");
    let inspection =
        kerminal_infrastructure::data_migration::plugins::inspect(root).expect("只读预检");
    assert!(inspection.requires_builtin_only());
    assert!(inspection.issues().iter().any(|issue| {
        issue.code == "plugin_future_schema"
            && issue.impact
                == kerminal_application::data_migration::RecoveryImpact::FeatureUnavailable
    }));
    kerminal_infrastructure::data_migration::plugins::migrate_locked(root)
        .expect("受保护布局不阻断");
    assert_eq!(std::fs::read(&target).expect("原文保留"), before);
    assert!(!root.join(".kerminal-recovery").exists());
}

/// 5 步启动收敛必须在 `.staging/`、`.trash/`、`.pending/<id>` 和 `.pending/<id>.remove` 共存时保持幂等。
#[test]
fn five_step_startup_convergence_handles_staging_trash_pending_and_remove() {
    let temp = tempfile::tempdir().expect("隔离数据根");
    let root = temp.path();
    let plugins = root.join("plugins");
    std::fs::create_dir_all(plugins.join(".staging/stale")).expect("staging 残留");
    std::fs::write(plugins.join(".staging/stale/tmp"), b"x").unwrap();
    std::fs::create_dir_all(plugins.join(".trash/stale")).expect("trash 残留");
    std::fs::write(plugins.join(".trash/stale/tmp"), b"y").unwrap();

    // 既有激活插件 acme.notes 1.0.0，排队更新到 1.1.0。
    write_valid_package(&plugins.join("acme.notes"), "acme.notes", "1.0.0");
    write_valid_package(&plugins.join(".pending/acme.notes"), "acme.notes", "1.1.0");

    // 既有激活插件 acme.old，排队移除。
    write_valid_package(&plugins.join("acme.old"), "acme.old", "1.0.0");
    std::fs::write(plugins.join(".pending/acme.old.remove"), b"").unwrap();

    // 初次状态登记两个插件都为启用，同时还带一条无效的 dev_link 与缺失插件记录。
    let initial = format!(
        r#"
schema = 3
marketplace_sources = []

[enabled]
"acme.notes" = true
"acme.old" = true
"acme.gone" = true

[dev_links]
"acme.old" = "{}"
"acme.gone" = "{}"
"#,
        root.join("missing-old")
            .to_string_lossy()
            .replace('\\', "\\\\"),
        root.join("missing-gone")
            .to_string_lossy()
            .replace('\\', "\\\\")
    );
    std::fs::write(plugins.join("state.toml"), initial).expect("写入初始 v3 状态");

    let store = PluginStore::new(StorageCoordinator::new(root)).expect("存储");
    let validator = ProtocolBootValidator {
        host_api: "1.0.0".into(),
        platform: Platform::current().expect("测试平台"),
    };

    // 第一次启动收敛应完整执行 5 步，第二次重跑完全幂等。
    for _ in 0..2 {
        let boot = store
            .begin_startup(&validator, false)
            .expect("5 步启动收敛");
        assert!(!layout::staging_root(root).exists());
        assert!(!layout::trash_root(root).exists());
        assert!(!plugins.join(".pending/acme.notes").exists());
        assert!(!plugins.join(".pending/acme.old.remove").exists());
        assert!(!plugins.join("acme.old").exists());
        assert_eq!(boot.plugins.len(), 1);
        assert_eq!(boot.plugins[0].id.as_str(), "acme.notes");
        assert_eq!(boot.plugins[0].version.to_string(), "1.1.0");
        assert!(boot.plugins[0].enabled);
        assert!(
            !boot
                .store
                .state
                .enabled
                .contains_key(&PluginId::parse("acme.old").unwrap())
        );
        assert!(
            !boot
                .store
                .state
                .enabled
                .contains_key(&PluginId::parse("acme.gone").unwrap())
        );
        assert!(boot.store.state.dev_links.is_empty());
    }
}
