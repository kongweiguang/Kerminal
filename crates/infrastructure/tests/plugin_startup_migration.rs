//! 首次插件启动与格式迁移按生产顺序共存，插件异常材料不再阻断整个数据根。
//! @author kongweiguang

use kerminal_application::data_migration::{DataMigrationReadiness, DataMigrationRepository};
use kerminal_infrastructure::{
    data_migration::FileDataMigrationRepository,
    plugins::{boot::ProtocolBootValidator, layout, store::PluginStore},
    storage::StorageCoordinator,
};
use kerminal_plugin_protocol::Platform;

/// 先初始化当前格式根，再执行插件启动快照；重复启动与幂等 precheck 均保留状态原文。
#[test]
fn first_plugin_boot_does_not_block_fresh_root_migration() {
    let root = tempfile::tempdir().expect("隔离数据根");
    let migration = FileDataMigrationRepository::new(root.path());
    migration.migrate().expect("先初始化当前格式标记");
    let store = PluginStore::new(StorageCoordinator::new(root.path())).expect("插件存储");
    let validator = ProtocolBootValidator {
        host_api: "1.0.0".into(),
        platform: Platform::current().expect("受支持的测试平台"),
    };
    let boot = store
        .begin_startup(&validator, false)
        .expect("首次启动快照");
    store
        .mark_boot_phase(
            &boot.boot_id,
            kerminal_domain::plugins::PluginBootPhase::RegistryFrozen,
        )
        .expect("冻结目录");
    let state_path = root.path().join("plugins/state.toml");
    let before = std::fs::read(&state_path).expect("插件状态原文");
    assert_eq!(
        migration.inspect().expect("只读预检").readiness,
        DataMigrationReadiness::Current
    );
    migration.migrate().expect("当前根幂等维护");
    assert_eq!(
        migration.inspect().expect("维护后预检").readiness,
        DataMigrationReadiness::Current
    );
    assert_eq!(
        std::fs::read(&state_path).expect("插件状态未被改写"),
        before
    );
    assert!(store.begin_startup(&validator, false).is_ok());
}

/// 旧 schema 1 或损坏状态自动保留副本后清理，未来 schema >= 4 保留原样并降级内置模式；
/// 两种路径都不允许覆盖原始状态文件，也不应让数据根进入不可恢复的永久阻断。
#[test]
fn unrecognized_plugin_state_heals_or_degrades_without_overwriting() {
    for (relative, bytes, expects_builtin_only) in [
        ("plugins/state.json", b"{}".as_slice(), false),
        (
            "plugins/state.json",
            br#"{"schema":1,"revision":0,"plugins":{},"pending":[],"failures":{}}"#.as_slice(),
            false,
        ),
        (
            "plugins/state.json",
            br#"{"schema":4,"marketplace_sources":[],"enabled":{},"dev_links":{}}"#.as_slice(),
            true,
        ),
        ("plugins/state.toml", b"schema = 1\n".as_slice(), false),
        ("plugins/state.toml", b"schema = 4\n".as_slice(), true),
    ] {
        let root = tempfile::tempdir().expect("隔离数据根");
        std::fs::create_dir(root.path().join("plugins")).expect("插件目录");
        let path = root.path().join(relative);
        std::fs::write(&path, bytes).expect("待分类状态");
        let inspection = kerminal_infrastructure::data_migration::plugins::inspect(root.path())
            .expect("只读预检");
        assert_eq!(inspection.requires_builtin_only(), expects_builtin_only);
        assert!(inspection.blockers.is_empty());
        assert!(
            inspection.readiness()
                != kerminal_application::data_migration::PluginLayoutReadiness::Blocked
        );
        let before = std::fs::read(&path).expect("原文");
        kerminal_infrastructure::data_migration::plugins::migrate_locked(root.path())
            .expect("不阻断");
        if expects_builtin_only {
            assert_eq!(std::fs::read(&path).expect("原文保留"), before);
            assert!(!root.path().join(".kerminal-recovery").exists());
        } else {
            assert!(!path.exists());
            let recovery = root.path().join(".kerminal-recovery");
            assert!(recovery.exists());
        }
    }
}

/// 用户根目录的普通笔记不会被插件自愈顺手改写；插件目录里的散落文件会被保留到恢复区。
#[test]
fn plugin_recovery_never_overwrites_unrelated_user_notes() {
    let root = tempfile::tempdir().expect("隔离数据根");
    let note = root.path().join("notes.txt");
    std::fs::write(&note, "保留用户原文").expect("用户资料");
    let plugin_note = root.path().join("plugins/notes.txt");
    std::fs::create_dir_all(plugin_note.parent().expect("父目录")).expect("插件目录");
    std::fs::write(&plugin_note, "插件目录散落文件").expect("插件散落文件");
    let store = PluginStore::new(StorageCoordinator::new(root.path())).expect("插件存储");
    store
        .begin_startup(
            &ProtocolBootValidator {
                host_api: "1.0.0".into(),
                platform: Platform::current().expect("测试平台"),
            },
            false,
        )
        .expect("插件引导写出有效状态");
    let state_before = std::fs::read(layout::state_path(root.path())).expect("状态原文");

    kerminal_infrastructure::data_migration::plugins::migrate_locked(root.path())
        .expect("插件自愈");
    assert_eq!(
        std::fs::read_to_string(&note).expect("用户资料仍在"),
        "保留用户原文"
    );
    assert_eq!(
        std::fs::read(layout::state_path(root.path())).expect("有效状态未被改写"),
        state_before
    );
    assert!(!plugin_note.exists());
    let mut preserved = Vec::new();
    for batch in std::fs::read_dir(root.path().join(".kerminal-recovery")).expect("恢复目录") {
        let candidate = batch
            .expect("批次项")
            .path()
            .join("originals/plugins/notes.txt");
        if candidate.exists() {
            preserved.push(candidate);
        }
    }
    assert_eq!(preserved.len(), 1, "插件散落文件应保留一份副本");
    assert_eq!(
        std::fs::read_to_string(&preserved[0]).expect("副本内容"),
        "插件目录散落文件"
    );
}
