//! The smooth upgrade from schema 2 to schema 3 is supported. Format interception is not allowed, and the convergence verification for the 5-step idempotent startup process is also supported.
//!
//! @author kongweiguang

use std::path::Path;

use kerminal_application::data_migration::PluginLayoutReadiness;
use kerminal_domain::plugins::{PLUGIN_STORE_SCHEMA, PluginId, PluginStoreState};
use kerminal_infrastructure::{
    plugins::{boot::ProtocolBootValidator, layout, store::PluginStore},
    storage::StorageCoordinator,
};
use kerminal_plugin_protocol::Platform;

/// The test plugins that meet the minimum validation requirements have been written into the directory for storage.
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

/// The old versions of `schema = 2` (`state.json` or __CODE2), cannot be upgraded in place. These
/// versions are marked as `plugin_legacy_state` during the pre-check process. The isolated areas
/// within the locked regions are maintained at `.kerminal-recovery/`, and original byte copies are
/// retained. After the convergence process is completed, a new `schema = 3` will be created.
#[test]
fn schema2_state_is_quarantined_without_silent_upgrade() {
    for legacy_is_json in [false, true] {
        let temp = tempfile::tempdir().expect("隔离数据根");
        let root = temp.path().join("root");
        let plugins = root.join("plugins");
        std::fs::create_dir_all(&plugins).expect("插件目录");

        let dev_dir = temp.path().join("dev-plugin");
        write_valid_package(&dev_dir, "acme.dev", "1.0.0");
        write_valid_package(&plugins.join("acme.notes"), "acme.notes", "1.0.0");

        let (filename, raw_bytes) = if legacy_is_json {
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
            (
                "state.json",
                serde_json::to_vec_pretty(&legacy_json).unwrap(),
            )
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
            ("state.toml", legacy_toml.into_bytes())
        };
        let legacy_path = plugins.join(filename);
        std::fs::write(&legacy_path, &raw_bytes).expect("写入 legacy v2 状态");

        let inspection =
            kerminal_infrastructure::data_migration::plugins::inspect(&root).expect("只读预检");
        assert_eq!(inspection.readiness(), PluginLayoutReadiness::Current);
        assert!(inspection.blockers.is_empty());
        assert!(
            inspection
                .issues()
                .iter()
                .any(|issue| issue.code == "plugin_legacy_state" && issue.auto_recoverable)
        );
        kerminal_infrastructure::data_migration::plugins::migrate_locked(&root).expect("自动隔离");
        assert!(!legacy_path.exists(), "{filename} 应已隔离");
        let preserved = std::fs::read_dir(root.join(".kerminal-recovery"))
            .expect("恢复目录")
            .filter_map(Result::ok)
            .map(|entry| entry.path().join("originals/plugins").join(filename))
            .find(|path| path.exists())
            .expect("恢复副本");
        assert_eq!(std::fs::read(preserved).expect("副本可读"), raw_bytes);

        let store = PluginStore::new(StorageCoordinator::new(&root)).expect("存储");
        let validator = ProtocolBootValidator {
            host_api: "1.0.0".into(),
            platform: Platform::current().expect("测试平台"),
        };
        let boot = store
            .begin_startup(&validator, false)
            .expect("隔离后启动收敛应创建全新 schema = 3");
        assert_eq!(boot.store.state.schema, PLUGIN_STORE_SCHEMA);
        assert!(!plugins.join("state.json").exists());
        let raw_toml =
            std::fs::read_to_string(plugins.join("state.toml")).expect("读取 v3 state.toml");
        let parsed: PluginStoreState = toml::from_str(&raw_toml).expect("严格匹配 v3 schema");
        assert_eq!(parsed.schema, 3);
        assert!(!raw_toml.contains("builtins"));
        assert!(!raw_toml.contains("pending"));
        assert!(!raw_toml.contains("failures"));
    }
}

/// For the old schema, any damaged components will be automatically isolated from other materials, and copies of those components will be retained. In the future, this schema will continue to require zero writes, and its internal mode will be downgraded accordingly.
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

/// The 5-step startup process must be idempotent when `.staging/`, `.trash/`, `.pending/<id>`, and `.pending/<id>.remove` coexist.
#[test]
fn five_step_startup_convergence_handles_staging_trash_pending_and_remove() {
    let temp = tempfile::tempdir().expect("隔离数据根");
    let root = temp.path();
    let plugins = root.join("plugins");
    std::fs::create_dir_all(plugins.join(".staging/stale")).expect("staging 残留");
    std::fs::write(plugins.join(".staging/stale/tmp"), b"x").unwrap();
    std::fs::create_dir_all(plugins.join(".trash/stale")).expect("trash 残留");
    std::fs::write(plugins.join(".trash/stale/tmp"), b"y").unwrap();

    // The plugin acme.notes 1.0.0 has been activated. It is currently waiting to be updated to version 1.1.0.
    write_valid_package(&plugins.join("acme.notes"), "acme.notes", "1.0.0");
    write_valid_package(&plugins.join(".pending/acme.notes"), "acme.notes", "1.1.0");

    // The plugin acme.old has been activated. It is currently being removed from the queue.
    write_valid_package(&plugins.join("acme.old"), "acme.old", "1.0.0");
    std::fs::write(plugins.join(".pending/acme.old.remove"), b"").unwrap();

    // In the initial state registration, both plugins are enabled. Additionally, there is one invalid dev_link record, along with a record indicating that one of the plugins is missing.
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

    // The first startup should complete all 5 steps, while the second restart is completely idempotent.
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
