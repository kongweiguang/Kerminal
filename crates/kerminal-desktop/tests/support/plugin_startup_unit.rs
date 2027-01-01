//! Automatic recovery must disable dev packages and hot reload; tests read no real config or start windows.
//! @author kongweiguang

use super::*;

/// Startup `HOST_API` must only re-export the application authoritative constant, keeping no local literal:
/// startup validation and catalog assembly (the latter shared by headless MCP) use the same host contract version,
/// preventing drifted literals from judging the same plugin differently.
///
/// @author kongweiguang
#[test]
fn startup_host_api_reexports_application_authority() {
    assert_eq!(
        crate::plugins::startup::HOST_API,
        kerminal_application::plugins::HOST_API_VERSION
    );
}

/// Simulate crashes after two freezes; on the third, even with a broken dev path, enter safe mode first without validating or loading it.
#[test]
fn automatic_safe_mode_disables_development_package_and_reloader_target() {
    let root = tempfile::tempdir().expect("isolated plugin startup root");
    for _ in 0..2 {
        let startup = StartupPlugins::load(root.path(), PluginStartupOptions::default())
            .expect("begin startup");
        startup
            .store
            .mark_boot_phase(&startup.snapshot.boot_id, PluginBootPhase::RegistryFrozen)
            .expect("persist pre-frame crash marker");
    }
    let startup = StartupPlugins::load(
        root.path(),
        PluginStartupOptions {
            safe_mode: false,
            dev_plugin: Some(root.path().join("missing-development-package")),
        },
    )
    .expect("automatic safe mode must not open the development directory");
    assert!(startup.snapshot.safe_mode);
    assert!(startup.options.safe_mode);
    assert!(startup.options.dev_plugin.is_none());
    assert!(startup.enabled.is_empty());
}

/// Automatic safe mode is only this run's recovery state: managed restart cannot bake it into explicit `--safe-mode`,
/// or it would keep restarting in safe mode after first-frame recovery; dev plugins must also stay suppressed during recovery.
#[test]
fn automatic_safe_mode_is_not_persisted_as_explicit_restart_option() {
    let root = tempfile::tempdir().expect("isolated plugin startup root");
    for _ in 0..2 {
        let startup = StartupPlugins::load(root.path(), PluginStartupOptions::default())
            .expect("begin startup");
        startup
            .store
            .mark_boot_phase(&startup.snapshot.boot_id, PluginBootPhase::RegistryFrozen)
            .expect("persist pre-frame crash marker");
    }
    let dev_plugin = root.path().join("missing-development-package");
    let startup = StartupPlugins::load(
        root.path(),
        PluginStartupOptions {
            safe_mode: false,
            dev_plugin: Some(dev_plugin),
        },
    )
    .expect("automatic safe mode begins startup");
    assert!(startup.snapshot.safe_mode && startup.options.safe_mode);
    assert!(startup.options.dev_plugin.is_none());
    let restart = startup.restart_options();
    assert!(!restart.safe_mode);
    assert!(restart.dev_plugin.is_none());
}

/// User-explicit safe mode and dev plugins must pass to managed restart as-is on normal startup,
/// only automatic recovery state needs distinguishing.
#[test]
fn explicit_startup_request_is_preserved_for_restart() {
    let root = tempfile::tempdir().expect("isolated plugin startup root");
    let startup = StartupPlugins::load(
        root.path(),
        PluginStartupOptions {
            safe_mode: true,
            dev_plugin: None,
        },
    )
    .expect("begin explicit safe mode startup");
    let restart = startup.restart_options();
    assert!(restart.safe_mode);
    assert!(restart.dev_plugin.is_none());
}

/// Recursively snapshot file contents in the plugin root, confirming built-in mode and catalog assembly produce no disk writes.
///
/// @author kongweiguang
fn snapshot(root: &std::path::Path) -> Vec<(String, Vec<u8>)> {
    fn walk(
        root: &std::path::Path,
        current: &std::path::Path,
        entries: &mut Vec<(String, Vec<u8>)>,
    ) {
        let Ok(read) = std::fs::read_dir(current) else {
            return;
        };
        for entry in read {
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

/// Truly built-in mode must fully bypass `PluginStore::begin_startup()`: write no `.boot.toml`,
/// clean no staging/pending, modify no state file, and assemble only the built-in catalog.
///
/// @author kongweiguang
#[test]
fn builtin_only_startup_performs_zero_plugin_writes() {
    let temp = tempfile::tempdir().expect("隔离配置根");
    let root = temp.path();
    let plugins = root.join("plugins");
    std::fs::create_dir_all(plugins.join("data/acme.notes")).expect("用户数据目录");
    std::fs::write(plugins.join("data/acme.notes/keep.txt"), b"keep").expect("用户数据");
    std::fs::create_dir_all(plugins.join(".staging/stale")).expect("暂存残留");
    std::fs::write(plugins.join(".staging/stale/tmp"), b"stale").expect("暂存文件");
    std::fs::create_dir_all(plugins.join(".pending")).expect("待生效目录");
    std::fs::write(plugins.join(".pending/acme.notes.remove"), b"").expect("待移除标记");
    std::fs::write(plugins.join("state.toml"), "schema = 4\n").expect("未来 schema");

    let before = snapshot(root);
    let startup = StartupPlugins::start_builtin_only_with_storage(
        StorageCoordinator::new(root),
        PluginStartupOptions::default(),
    )
    .expect("内置模式启动");
    assert!(startup.builtin_only);
    assert!(startup.snapshot.builtin_only);
    assert!(startup.enabled.is_empty());
    assert!(startup.snapshot.plugins.is_empty());
    let (registry, _) = startup.catalogs("en").expect("内置目录装配");
    assert!(
        registry
            .providers()
            .iter()
            .all(|provider| provider.source.is_builtin())
    );
    assert_eq!(snapshot(root), before, "内置模式不得写入任何插件文件");
    assert!(!plugins.join(".boot.toml").exists());
    assert!(!root.join(".storage.lock").exists());
    assert!(plugins.join(".staging/stale/tmp").exists());
    assert!(plugins.join(".pending/acme.notes.remove").exists());

    // The normal entry also automatically enters the same zero-write built-in path on future schemas.
    let before = snapshot(root);
    let detected = StartupPlugins::load_with_storage(
        kerminal_infrastructure::storage::StorageCoordinator::new(root),
        PluginStartupOptions::default(),
    )
    .expect("受保护布局自动内置模式");
    assert!(detected.builtin_only);
    let (registry, _) = detected.catalogs("en").expect("自动内置目录");
    assert!(
        registry
            .providers()
            .iter()
            .all(|provider| provider.source.is_builtin())
    );
    assert_eq!(snapshot(root), before);
    assert!(!plugins.join(".boot.toml").exists());
}

/// Normal healthy startup still keeps `.boot.toml` freeze marker behavior for first-frame advancement.
///
/// @author kongweiguang
#[test]
fn normal_startup_preserves_boot_marker_contract() {
    let temp = tempfile::tempdir().expect("隔离配置根");
    let root = temp.path();
    let startup = StartupPlugins::load(root, PluginStartupOptions::default()).expect("普通启动");
    assert!(!startup.builtin_only);
    let _ = startup.catalogs("en").expect("冻结目录");
    let marker =
        std::fs::read_to_string(root.join("plugins/.boot.toml")).expect("普通启动写注册表冻结标记");
    assert!(marker.contains("registry_frozen"), "{marker}");
}
