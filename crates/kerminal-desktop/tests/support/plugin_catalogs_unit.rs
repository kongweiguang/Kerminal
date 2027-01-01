//! Migration and read-only catalog tests: zero-write fallback, structured plugin issues, and truly built-in startup mode.
//!
//! @author kongweiguang

use std::path::Path;

/// The read-only migration catalog never writes disk or creates locks on fresh, current, corrupted, or future config roots;
/// external plugin material that cannot be proven falls back to the built-in catalog without blocking upper precheck output.
///
/// @author kongweiguang
#[test]
fn migration_catalogs_never_write_to_the_root() {
    for case in [
        "fresh",
        "v3-empty",
        "v2-legacy",
        "v1-unsupported",
        "corrupt",
        "schema-99",
    ] {
        let temp = tempfile::tempdir().expect("隔离配置根");
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join("plugins")).expect("创建插件目录");
        match case {
            "fresh" => {}
            "v3-empty" => {
                std::fs::write(
                    root.join("plugins/state.toml"),
                    "schema = 3\nmarketplace_sources = []\n\n[enabled]\n\n[dev_links]\n",
                )
                .expect("写入 v3 状态");
            }
            "v2-legacy" => {
                std::fs::write(
                    root.join("plugins/state.toml"),
                    "schema = 2\nmarketplace_sources = []\n\n[enabled]\n\n[dev_links]\n",
                )
                .expect("写入 v2 状态");
            }
            "v1-unsupported" => {
                std::fs::write(root.join("plugins/state.json"), r#"{"schema":1}"#)
                    .expect("写入不支持的 v1 状态");
            }
            "corrupt" => {
                std::fs::write(root.join("plugins/state.toml"), "not valid toml [")
                    .expect("写入损坏状态");
            }
            "schema-99" => {
                std::fs::write(root.join("plugins/state.toml"), "schema = 99")
                    .expect("写入未来 schema 状态");
            }
            _ => unreachable!(),
        }
        let before = snapshot(&root);
        let catalogs = crate::plugin_catalogs::migration_catalogs(&root)
            .unwrap_or_else(|err| panic!("{case} 迁移目录加载不应失败: {err:?}"));
        assert_eq!(snapshot(&root), before, "{case} 被写入");
        assert!(!root.join(".storage.lock").exists(), "{case} 创建了锁");

        match case {
            "fresh" | "v3-empty" | "v2-legacy" => {}
            "v1-unsupported" | "corrupt" | "schema-99" => {
                assert!(
                    catalogs
                        .0
                        .providers()
                        .iter()
                        .all(|provider| provider.source.is_builtin()),
                    "{case} 退回内置目录时不应包含外部插件"
                );
                let inspection = kerminal_infrastructure::data_migration::plugins::inspect(&root)
                    .expect("只读预检");
                assert!(inspection.blockers.is_empty(), "{case}");
                assert!(!inspection.issues().is_empty(), "{case}");
                assert_eq!(
                    inspection.requires_builtin_only(),
                    case == "schema-99",
                    "{case}"
                );
            }
            _ => unreachable!(),
        }
    }
}

/// Recursively snapshot relative paths and byte contents of the test directory to verify the read-only entry does not rewrite disk.
///
/// @author kongweiguang
fn snapshot(root: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(root: &Path, current: &Path, entries: &mut Vec<(String, Vec<u8>)>) {
        for entry in std::fs::read_dir(current).expect("读取快照目录") {
            let entry = entry.expect("快照项");
            let path = entry.path();
            let metadata = entry.metadata().expect("快照元数据");
            if metadata.is_dir() {
                walk(root, &path, entries);
            } else {
                let relative = path
                    .strip_prefix(root)
                    .expect("相对路径")
                    .to_string_lossy()
                    .replace('\\', "/");
                entries.push((relative, std::fs::read(&path).expect("快照内容")));
            }
        }
    }
    let mut entries = Vec::new();
    walk(root, root, &mut entries);
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    entries
}

/// `state.toml` with corrupted or future `schema` falls back to a pure built-in catalog with zero writes in `migration_catalogs`;
/// plugin layout classification reports explicit issues, and future schemas trigger built-in mode rather than permanently blocking the whole app.
///
/// @author kongweiguang
#[test]
fn broken_state_is_reported_instead_of_bricking_startup() {
    for (case, content, expects_builtin_only) in [
        ("corrupt", "not valid toml [", false),
        ("schema-99", "schema = 99", true),
    ] {
        let temp = tempfile::tempdir().expect("隔离配置根");
        let root = temp.path();
        std::fs::create_dir_all(root.join("plugins")).expect("创建插件目录");
        std::fs::write(root.join("plugins/state.toml"), content).expect("写入异常状态");
        let before = snapshot(root);
        let catalogs = crate::plugin_catalogs::migration_catalogs(root).expect("退回内置目录");
        assert!(
            catalogs
                .0
                .providers()
                .iter()
                .all(|provider| provider.source.is_builtin()),
            "{case} 退回内置目录时绝不能加载外部插件"
        );
        assert_eq!(snapshot(root), before, "{case} 不得写盘");
        assert!(!root.join(".storage.lock").exists(), "{case}");
        let inspection =
            kerminal_infrastructure::data_migration::plugins::inspect(root).expect("只读预检");
        assert!(inspection.blockers.is_empty(), "{case}");
        assert!(!inspection.issues().is_empty(), "{case}");
        assert_eq!(
            inspection.requires_builtin_only(),
            expects_builtin_only,
            "{case}"
        );
    }
}

/// Even a corrupted external plugin in valid state must not fail migration catalog assembly; fall back to built-in with zero writes.
///
/// @author kongweiguang
#[test]
fn broken_external_plugin_falls_back_to_builtins_without_writes() {
    let temp = tempfile::tempdir().expect("隔离配置根");
    let root = temp.path();
    let plugins = root.join("plugins");
    std::fs::create_dir_all(plugins.join("acme.broken")).expect("创建插件目录");
    std::fs::write(
        plugins.join("state.toml"),
        "schema = 3\nmarketplace_sources = []\n\n[enabled]\n\"acme.broken\" = true\n\n[dev_links]\n",
    )
    .expect("写入合法状态");
    std::fs::write(
        plugins.join("acme.broken/kerminal-plugin.json"),
        r#"{"schema":1,"id":"acme.broken"}"#,
    )
    .expect("写入损坏清单");
    let before = snapshot(root);
    let catalogs = crate::plugin_catalogs::migration_catalogs(root).expect("退回内置目录");
    assert!(
        catalogs
            .0
            .providers()
            .iter()
            .all(|provider| provider.source.is_builtin())
    );
    assert_eq!(snapshot(root), before);
    assert!(!root.join(".storage.lock").exists());
}

/// New-capability plugins (api `>=1.1.0 <2.0.0`) must be accepted by catalog assembly per the authoritative host contract.
/// This file is shared by the desktop main and headless MCP compile entries via `#[path]`,
/// so tests compile under both entries: any entry falling back to the 1.0 literal fails here,
/// verifying both compile entries reference the same authoritative version rather than only replacing test data.
///
/// @author kongweiguang
#[test]
fn external_catalogs_use_authoritative_host_api_version() {
    use std::{collections::BTreeMap, sync::Arc};

    use kerminal_application::external_contributions::PreparedPlugin;
    use kerminal_domain::plugins::{PluginId as ExternalPluginId, PluginVersion};
    use kerminal_plugin_protocol::{ManifestPolicy, ValidatedPackage, parse_manifest};
    use serde_json::json;

    let document = json!({
        "schema":1,"id":"acme.qrcode","name":{"en":"QR Code"},
        "description":{"en":"QR tools"},"version":"1.0.0",
        "api":">=1.1.0 <2.0.0",
        "publisher":"acme","runtime":{"kind":"none"},
        "views":{},"contributes":{}
    });
    let manifest = parse_manifest(
        &serde_json::to_vec(&document).expect("序列化清单"),
        ManifestPolicy::ThirdParty,
    )
    .expect("新能力清单有效");
    let prepared = PreparedPlugin {
        id: ExternalPluginId::parse("acme.qrcode").expect("插件身份"),
        version: PluginVersion::parse("1.0.0").expect("插件版本"),
        directory: std::path::PathBuf::from("unused"),
        package: Arc::new(ValidatedPackage {
            manifest,
            files: BTreeMap::new(),
            views: BTreeMap::new(),
            configuration_schemas: BTreeMap::new(),
        }),
        native_views: BTreeMap::new(),
        localizations: BTreeMap::new(),
        resources: BTreeMap::new(),
    };
    let (registry, _) =
        crate::plugin_catalogs::catalogs_for_plugins_inner(&[Arc::new(prepared)], &[], "en", false)
            .expect("1.1 范围插件在权威宿主契约下必须可装配");
    assert!(
        registry.plugin("acme.qrcode").is_some(),
        "新能力插件必须进入目录"
    );
}
