//! 迁移与只读目录测试：验证 v3 状态与破坏/不支持材质拦截的纯只读行为。
//!
//! @author kongweiguang

use std::path::Path;

/// 只读迁移目录在任何有效、损坏或不支持的配置根下都绝不写入磁盘、不建锁；
/// 当存在不支持/损坏的插件材料时退回内置目录，并同步保证数据迁移预检报告 `Blocked`。
///
/// @author kongweiguang
#[test]
fn migration_catalogs_never_write_to_the_root() {
    use kerminal_application::data_migration::{DataMigrationReadiness, DataMigrationRepository};
    use kerminal_infrastructure::data_migration::FileDataMigrationRepository;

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
                let inspection = FileDataMigrationRepository::new(&root)
                    .inspect()
                    .expect("只读预检");
                assert_eq!(
                    inspection.readiness,
                    DataMigrationReadiness::Blocked,
                    "{case} 预检必须报告 Blocked"
                );
            }
            _ => unreachable!(),
        }
    }
}

/// 递归采集测试目录相对路径与字节内容快照，验证只读入口不改写磁盘。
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

/// 损坏或未来 `schema` 的 `state.toml` 在 `migration_catalogs` 中退回纯内置目录（便于上层输出报告），
/// 同时 `FileDataMigrationRepository::inspect` 必须判定为 `Blocked` 且不改写磁盘。
///
/// @author kongweiguang
#[test]
fn broken_state_is_reported_instead_of_falling_back() {
    use kerminal_application::data_migration::{DataMigrationReadiness, DataMigrationRepository};
    use kerminal_infrastructure::data_migration::FileDataMigrationRepository;

    let temp = tempfile::tempdir().expect("隔离配置根");
    let root = temp.path();
    std::fs::create_dir_all(root.join("plugins")).expect("创建插件目录");
    std::fs::write(root.join("plugins/state.toml"), "schema = 99").expect("写入未来 schema");
    let catalogs = crate::plugin_catalogs::migration_catalogs(root).expect("退回内置目录");
    assert!(
        catalogs
            .0
            .providers()
            .iter()
            .all(|provider| provider.source.is_builtin()),
        "未来 schema 退回内置目录时绝不能加载外部插件"
    );
    let inspection = FileDataMigrationRepository::new(root)
        .inspect()
        .expect("预检只读");
    assert_eq!(inspection.readiness, DataMigrationReadiness::Blocked);
}

/// 新能力插件（api `>=1.1.0 <2.0.0`）必须按权威宿主契约被目录装配接受。
/// 本文件同时被主程序与 `kerminal-migrate` 两个编译入口以 `#[path]` 共享引入，
/// 测试在两个入口下都编译：任何入口退回 1.0 字面量都会在此失败，
/// 以此核对两个编译入口引用的是同一权威版本而不是仅替换测试数据。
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
