//! 自动恢复必须禁用开发包和热重载，测试不读取真实配置或启动窗口。
//! @author kongweiguang

use super::*;

/// 启动侧 `HOST_API` 必须只是 application 权威常量的重导出，不再保留本地字面量：
/// 启动校验与目录装配（后者由 kerminal-migrate 共享）共用同一宿主契约版本，
/// 防止两处字面量漂移后对同一插件给出不同兼容判定。
///
/// @author kongweiguang
#[test]
fn startup_host_api_reexports_application_authority() {
    assert_eq!(
        crate::plugins::startup::HOST_API,
        kerminal_application::plugins::HOST_API_VERSION
    );
}

/// 模拟两次冻结后崩溃；第三次即使开发路径失效，也应先进入安全模式而不校验或加载它。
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

/// 自动安全模式只是本次恢复状态：受管重启不能把它固化成显式 `--safe-mode`，
/// 否则首帧恢复后仍会以安全模式重启；恢复期间的开发插件也必须继续抑制。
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

/// 用户显式请求的安全模式与开发插件在普通启动中必须原样交给受管重启，
/// 只有自动恢复状态需要区分。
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

/// 递归快照插件根内的文件内容，确认内置模式与目录装配都不产生磁盘写入。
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

/// 真正内置模式必须完全绕过 `PluginStore::begin_startup()`：不写 `.boot.toml`、
/// 不清理 staging、pending，不改状态文件，只装配内置目录。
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

    // 正常入口遇到未来 schema 也自动进入同一条零写入内置路径。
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

/// 正常健康启动仍保留 `.boot.toml` 冻结标记行为，供首帧阶段推进。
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
