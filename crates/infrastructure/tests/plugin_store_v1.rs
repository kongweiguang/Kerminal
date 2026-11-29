//! 验证 v3 插件状态 CAS、v2→v3 平滑升级、5 步幂等启动收敛、drop-in 发现与协议冻结。
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
};

use kerminal_domain::plugins::{
    PLUGIN_STORE_SCHEMA, PluginBootPhase, PluginId, PluginSource, PluginVersion,
};
use kerminal_infrastructure::{
    plugins::{
        boot::{BootPackageError, BootPackageValidator},
        layout,
        store::{PluginStore, PluginStoreError},
    },
    storage::StorageCoordinator,
};

struct FixtureValidator;

impl BootPackageValidator for FixtureValidator {
    type Manifest = String;

    /// 测试只接受与目录身份完全一致的清单，避免把目录存在误认为版本完整。
    fn validate(
        &self,
        directory: &Path,
        id: &PluginId,
        version: &PluginVersion,
        _source: PluginSource,
    ) -> Result<String, BootPackageError> {
        let manifest = fs::read_to_string(directory.join("manifest"))
            .map_err(|_| BootPackageError::Corrupt)?;
        if manifest != format!("{id}@{version}") {
            return Err(BootPackageError::Corrupt);
        }
        Ok(manifest)
    }
}

/// 每个场景使用自己的配置根，不触碰用户真实插件状态。
fn store(root: &Path) -> PluginStore {
    PluginStore::new(StorageCoordinator::new(root)).unwrap()
}

/// 在指定目录写入最小测试包内容。
fn write_package_at(directory: &Path, id: &PluginId, version: &PluginVersion) {
    fs::create_dir_all(directory).unwrap();
    fs::write(directory.join("manifest"), format!("{id}@{version}")).unwrap();
    fs::write(
        directory.join("kerminal-plugin.json"),
        serde_json::json!({
            "schema": 1,
            "id": id.as_str(),
            "version": version.to_string(),
            "runtime": {"kind": "none"}
        })
        .to_string(),
    )
    .unwrap();
}

/// 放入 `.pending/<id>` 并在 `state.toml` 登记默认启用标志，模拟安装包已提交等待启动。
fn queue_install(store: &PluginStore, root: &Path, id: &PluginId, version: &PluginVersion) {
    let pending_dir = layout::pending_package_directory(root, id);
    write_package_at(&pending_dir, id, version);
    let current = store.load().unwrap();
    let mut next = current.state.clone();
    next.enabled.entry(id.clone()).or_insert(true);
    store.compare_and_swap(&current, next).unwrap();
}

/// 写入 `.pending/<id>.remove` 标记，模拟卸载提交等待下次启动收敛。
fn queue_uninstall(root: &Path, id: &PluginId) {
    let marker = layout::pending_remove_marker(root, id);
    fs::create_dir_all(marker.parent().unwrap()).unwrap();
    fs::write(marker, b"").unwrap();
}

/// 将指定版本包放入 `.pending/<id>` 并立刻执行一次启动收敛，用作后续收敛与卸载测试的前置安装。
///
/// @author kongweiguang
fn install_and_boot(store: &PluginStore, root: &Path, id: &PluginId, version: &str) {
    let version = PluginVersion::parse(version).unwrap();
    queue_install(store, root, id, &version);
    store.begin_startup(&FixtureValidator, false).unwrap();
}

#[test]
/// 并发草稿和损坏的 `state.toml` 都不能被后写者覆盖；调用方必须显式读回。
fn cas_rejects_stale_and_corrupt_state_without_overwrite() {
    let root = tempfile::tempdir().unwrap();
    let store = store(root.path());
    let first = store.load().unwrap();
    let stale = first.clone();
    let mut next = first.state.clone();
    let id = PluginId::parse("acme.notes").unwrap();
    next.enabled.insert(id.clone(), true);
    let committed = store.compare_and_swap(&first, next).unwrap();
    assert_eq!(committed.state.schema, PLUGIN_STORE_SCHEMA);
    assert_eq!(committed.state.enabled.get(&id), Some(&true));
    assert!(matches!(
        store.compare_and_swap(&stale, stale.state.clone()),
        Err(PluginStoreError::Conflict)
    ));
    let path = root.path().join("plugins/state.toml");
    fs::write(&path, b"not valid toml [").unwrap();
    assert!(matches!(store.load(), Err(PluginStoreError::InvalidState)));
    assert_eq!(fs::read(&path).unwrap(), b"not valid toml [");
}

#[test]
/// schema 1 与未知未来 schema >= 4 都必须被拒绝且不覆盖原文件。
fn schema_one_and_future_states_are_rejected_without_overwrite() {
    for (filename, bytes) in [
        ("state.json", br#"{"schema":1}"#.as_slice()),
        ("state.toml", b"schema = 1\n".as_slice()),
        ("state.toml", b"schema = 4\n".as_slice()),
        ("state.json", br#"{"schema":3}"#.as_slice()),
    ] {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("plugins");
        fs::create_dir(&directory).unwrap();
        let path = directory.join(filename);
        fs::write(&path, bytes).unwrap();
        assert!(
            matches!(
                store(root.path()).load(),
                Err(PluginStoreError::InvalidState)
            ),
            "{filename}"
        );
        assert_eq!(fs::read(&path).unwrap(), bytes, "{filename}");
    }
}

#[test]
/// 既有 `schema = 2`（TOML 或 JSON）加载时原地平滑升级到 `schema = 3`，保留核心字段。
fn schema_two_toml_and_json_upgrade_in_place_preserving_fields() {
    for is_json in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("plugins");
        fs::create_dir_all(&dir).unwrap();
        let dev_path = root.path().join("dev-plugin");
        fs::create_dir_all(&dev_path).unwrap();
        let id = PluginId::parse("acme.notes").unwrap();
        let dev_id = PluginId::parse("acme.dev").unwrap();

        if is_json {
            let body = serde_json::json!({
                "schema": 2,
                "revision": 4,
                "marketplace_sources": ["https://mirror.test/catalog.json"],
                "builtins": { "kerminal.ssh": false },
                "enabled": { "acme.notes": false },
                "dev_links": { "acme.dev": dev_path },
                "plugins": {
                    "acme.notes": { "active": "1.0.0", "enabled": false, "source": "local", "installed_at": "2026-01-01" }
                },
                "pending": [],
                "failures": { "acme.notes": "err" },
                "pending_failures": ["acme.notes"],
                "boot": null
            });
            fs::write(dir.join("state.json"), serde_json::to_vec(&body).unwrap()).unwrap();
        } else {
            let escaped = dev_path.to_string_lossy().replace('\\', "\\\\");
            let body = format!(
                r#"
schema = 2
revision = 4
marketplace_sources = ["https://mirror.test/catalog.json"]
pending = []
pending_failures = []

[builtins]
"kerminal.ssh" = false

[enabled]
"acme.notes" = false

[dev_links]
"acme.dev" = "{escaped}"

[failures]
"acme.notes" = "err"
"#
            );
            fs::write(dir.join("state.toml"), body).unwrap();
        }

        let loaded = store(root.path()).load().unwrap();
        assert_eq!(loaded.state.schema, 3);
        assert_eq!(
            loaded.state.marketplace_sources,
            vec!["https://mirror.test/catalog.json".to_owned()]
        );
        assert_eq!(loaded.state.enabled.get(&id), Some(&false));
        assert_eq!(loaded.state.dev_links.get(&dev_id), Some(&dev_path));
        assert!(!dir.join("state.json").exists());
        let saved = fs::read_to_string(dir.join("state.toml")).unwrap();
        assert!(!saved.contains("builtins"));
        assert!(!saved.contains("pending"));
        assert!(!saved.contains("failures"));
    }
}

#[test]
/// 5 步启动收敛按固定顺序处理 `.staging/`、`.trash/`、`.pending/<id>`、`.pending/<id>.remove` 与状态对齐，
/// 在任意一步中断后重启重跑完全幂等。
fn five_step_startup_convergence_is_idempotent_across_crash_points() {
    let root = tempfile::tempdir().unwrap();
    let store = store(root.path());
    let first = PluginId::parse("acme.notes").unwrap();
    let second = PluginId::parse("acme.tasks").unwrap();
    let old = PluginVersion::parse("1.0.0").unwrap();
    let new = PluginVersion::parse("1.1.0").unwrap();
    install_and_boot(&store, root.path(), &first, "1.0.0");
    install_and_boot(&store, root.path(), &second, "1.0.0");

    // 模拟崩溃前残留：.staging 残留 + .trash 残留 + pending 更新 + pending 移除。
    let stale_stage = layout::staging_root(root.path()).join("op-1");
    fs::create_dir_all(&stale_stage).unwrap();
    fs::write(stale_stage.join("partial"), b"stage").unwrap();

    // 模拟第 3 步“旧版已移入 .trash/ 后崩溃”场景。
    let trash_slot =
        layout::trash_directory(root.path(), &first, "00000000-0000-4000-8000-000000000001")
            .unwrap();
    fs::create_dir_all(trash_slot.parent().unwrap()).unwrap();
    fs::rename(layout::package_directory(root.path(), &first), &trash_slot).unwrap();
    write_package_at(
        &layout::pending_package_directory(root.path(), &first),
        &first,
        &new,
    );
    queue_uninstall(root.path(), &second);

    let boot = store.begin_startup(&FixtureValidator, false).unwrap();
    assert!(!layout::staging_root(root.path()).exists());
    assert!(!layout::trash_root(root.path()).exists());
    assert!(!layout::pending_package_directory(root.path(), &first).exists());
    assert!(!layout::pending_remove_marker(root.path(), &second).exists());
    assert!(!layout::package_directory(root.path(), &second).exists());
    assert_eq!(boot.plugins.len(), 1);
    assert_eq!(boot.plugins[0].id, first);
    assert_eq!(boot.plugins[0].version, new);
    assert_ne!(boot.plugins[0].version, old);
    assert!(!boot.store.state.enabled.contains_key(&second));

    // 重跑收敛结果完全一致。
    let second_boot = store.begin_startup(&FixtureValidator, false).unwrap();
    assert_eq!(second_boot.plugins.len(), 1);
    assert_eq!(second_boot.plugins[0].version, new);
    assert_eq!(second_boot.store.state, boot.store.state);
}

#[test]
/// 只有连续两次冻结后首帧前退出才触发安全模式，旧启动身份不能确认首帧。
fn safe_mode_counts_only_post_freeze_crashes() {
    let root = tempfile::tempdir().unwrap();
    let store = store(root.path());
    let first = store.begin_startup(&FixtureValidator, false).unwrap();
    store
        .mark_boot_phase(&first.boot_id, PluginBootPhase::RegistryFrozen)
        .unwrap();
    let second = store.begin_startup(&FixtureValidator, false).unwrap();
    assert!(!second.safe_mode);
    assert!(matches!(
        store.mark_boot_phase(&first.boot_id, PluginBootPhase::FirstFrame),
        Err(PluginStoreError::Conflict)
    ));
    store
        .mark_boot_phase(&second.boot_id, PluginBootPhase::RegistryFrozen)
        .unwrap();
    let third = store.begin_startup(&FixtureValidator, false).unwrap();
    assert!(third.safe_mode);
    store
        .mark_boot_phase(&third.boot_id, PluginBootPhase::RegistryFrozen)
        .unwrap();
    store
        .mark_boot_phase(&third.boot_id, PluginBootPhase::FirstFrame)
        .unwrap();
    assert!(
        !store
            .begin_startup(&FixtureValidator, false)
            .unwrap()
            .safe_mode
    );
}

#[test]
/// 过期启动身份的阶段推进必须整笔失败，不干扰当前 `.boot.toml` 状态。
fn stale_boot_identity_update_leaves_state_untouched() {
    let root = tempfile::tempdir().unwrap();
    let store = store(root.path());
    let first = store.begin_startup(&FixtureValidator, false).unwrap();
    store
        .mark_boot_phase(&first.boot_id, PluginBootPhase::RegistryFrozen)
        .unwrap();
    let _second = store.begin_startup(&FixtureValidator, false).unwrap();
    let boot_toml_before = fs::read(root.path().join("plugins/.boot.toml")).unwrap();
    assert!(matches!(
        store.mark_boot_phase(&first.boot_id, PluginBootPhase::FirstFrame),
        Err(PluginStoreError::Conflict)
    ));
    let boot_toml_after = fs::read(root.path().join("plugins/.boot.toml")).unwrap();
    assert_eq!(boot_toml_before, boot_toml_after);
}

#[test]
/// 正式启动共享同一协调器时，长事务只会让阶段写入排队，不会耗尽锁重试上限。
fn shared_coordinator_queues_boot_phase_instead_of_lock_timeout() {
    use std::{sync::mpsc, time::Duration};

    let root = tempfile::tempdir().unwrap();
    let storage = StorageCoordinator::new(root.path());
    let store = PluginStore::new(storage.clone()).unwrap();
    let boot = store.begin_startup(&FixtureValidator, false).unwrap();
    let (locked, locked_rx) = mpsc::channel();
    let holder = std::thread::spawn(move || {
        let guard = storage.lock().unwrap();
        locked.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(1200));
        drop(guard);
    });
    locked_rx.recv().unwrap();
    store
        .mark_boot_phase(&boot.boot_id, PluginBootPhase::RegistryFrozen)
        .unwrap();
    holder.join().unwrap();
}

#[test]
/// 卸载移除插件目录，但保留 `plugins/data/<id>/` 用户数据；用户数据只由 `delete_data` 清理。
fn uninstall_keeps_plugin_data() {
    let root = tempfile::tempdir().unwrap();
    let store = store(root.path());
    let id = PluginId::parse("acme.notes").unwrap();
    install_and_boot(&store, root.path(), &id, "1.0.0");
    let data = root.path().join("plugins/data/acme.notes/db.sqlite");
    fs::create_dir_all(data.parent().unwrap()).unwrap();
    fs::write(&data, b"user data").unwrap();

    queue_uninstall(root.path(), &id);
    let boot = store.begin_startup(&FixtureValidator, false).unwrap();
    assert!(!boot.store.state.enabled.contains_key(&id));
    assert!(!layout::package_directory(root.path(), &id).exists());
    assert_eq!(fs::read(data).unwrap(), b"user data");
}

#[test]
/// 手动放入 `plugins/<id>/` 的扩展首次默认保持未登记（不写入 `state.enabled`）且停用，
/// 不会静默激活或绕过扩展页指纹确认；经确认写入 `state.enabled = true` 后才在下次启动中启用。
fn drop_in_is_discovered_disabled_until_enabled() {
    let root = tempfile::tempdir().unwrap();
    let store = store(root.path());
    let id = PluginId::parse("acme.notes").unwrap();
    let version = PluginVersion::parse("1.0.0").unwrap();
    write_package_at(&layout::package_directory(root.path(), &id), &id, &version);

    let first = store.begin_startup(&FixtureValidator, false).unwrap();
    assert_eq!(first.store.state.enabled.get(&id), None);
    assert_eq!(first.plugins.len(), 1);
    assert!(!first.plugins[0].enabled);

    let mut next = first.store.state.clone();
    next.enabled.insert(id.clone(), true);
    store.compare_and_swap(&first.store, next).unwrap();
    let second = store.begin_startup(&FixtureValidator, false).unwrap();
    assert!(second.plugins[0].enabled);
}

#[test]
/// 有效 `dev_links` 优先覆盖 `plugins/<id>` 且默认启用；无效或缺失的 `dev_links` 在第 5 步被自动清理。
fn dev_links_override_disk_and_invalid_entries_are_cleaned() {
    let root = tempfile::tempdir().unwrap();
    let store = store(root.path());
    let id = PluginId::parse("acme.dev").unwrap();
    let missing_id = PluginId::parse("acme.missing-dev").unwrap();
    let disk_ver = PluginVersion::parse("1.0.0").unwrap();
    let dev_ver = PluginVersion::parse("2.0.0").unwrap();

    write_package_at(&layout::package_directory(root.path(), &id), &id, &disk_ver);
    let dev_dir = root.path().join("workspace-dev");
    write_package_at(&dev_dir, &id, &dev_ver);

    let current = store.load().unwrap();
    let mut next = current.state.clone();
    next.dev_links.insert(id.clone(), dev_dir);
    next.dev_links
        .insert(missing_id.clone(), root.path().join("nonexistent-dev"));
    store.compare_and_swap(&current, next).unwrap();

    let boot = store.begin_startup(&FixtureValidator, false).unwrap();
    assert_eq!(boot.plugins.len(), 1);
    assert_eq!(boot.plugins[0].id, id);
    assert_eq!(boot.plugins[0].version, dev_ver);
    assert!(boot.plugins[0].enabled);
    assert!(!boot.store.state.dev_links.contains_key(&missing_id));
}

#[test]
/// 启动后视图、翻译、schema 和包内资源来自内存快照，文件改变不会改变当前会话。
fn protocol_boot_freezes_views_translations_and_resources() {
    use kerminal_infrastructure::plugins::boot::ProtocolBootValidator;
    use kerminal_plugin_protocol::{MANIFEST_FILE_NAME, Platform};
    use serde_json::json;

    let root = tempfile::tempdir().unwrap();
    let store = store(root.path());
    let id = PluginId::parse("acme.notes").unwrap();
    let pending_dir = layout::pending_package_directory(root.path(), &id);
    fs::create_dir_all(pending_dir.join("views")).unwrap();
    fs::create_dir_all(pending_dir.join("assets")).unwrap();
    fs::create_dir_all(pending_dir.join("l10n")).unwrap();
    let manifest = json!({
        "schema":1, "id":"acme.notes", "name":{"en":"Notes"}, "description":{"en":"Notes"},
        "version":"1.0.0", "api":"^1.0", "publisher":"acme", "runtime":{"kind":"none"},
        "icon":"assets/icon.svg",
        "l10n":"l10n", "views":{
            "native":{"kind":"native","file":"views/main.json"}
        }, "contributes":{
            "tools":[{"id":"panel","title":"%panel%","view":"native","scope":"window"}],
            "tabs":[{"id":"editor","title":"Editor","view":"native","state_version":1}],
            "settings":{"schema":"schema.json"}
        }
    });
    fs::write(
        pending_dir.join(MANIFEST_FILE_NAME),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    fs::write(
        pending_dir.join("views/main.json"),
        br#"{"schema":1,"root":{"type":"text","text":"%hello%"}}"#,
    )
    .unwrap();
    fs::write(pending_dir.join("schema.json"), br#"{"type":"object"}"#).unwrap();
    fs::write(
        pending_dir.join("assets/icon.svg"),
        br#"<svg viewBox="0 0 16 16"/>"#,
    )
    .unwrap();
    fs::write(
        pending_dir.join("l10n/en.json"),
        br#"{"hello":"Hello","panel":"Panel"}"#,
    )
    .unwrap();
    fs::write(
        pending_dir.join("l10n/zh-CN.json"),
        "{\"panel\":\"面板\"}".as_bytes(),
    )
    .unwrap();
    let current = store.load().unwrap();
    let mut next = current.state.clone();
    next.enabled.insert(id.clone(), true);
    store.compare_and_swap(&current, next).unwrap();

    let validator = ProtocolBootValidator {
        host_api: "1.0.0".into(),
        platform: Platform::WindowsX86_64,
    };
    let boot = store.begin_startup(&validator, false).unwrap();
    let prepared = &boot.plugins[0].manifest;
    assert_eq!(prepared.localizations["zh-CN"]["panel"], "面板");
    assert_eq!(prepared.localizations["en"]["hello"], "Hello");
    assert!(
        prepared
            .package
            .configuration_schemas
            .contains_key("schema.json")
    );
    assert!(prepared.native_views.contains_key("native"));
    assert_eq!(
        &*prepared.resources["assets/icon.svg"],
        br#"<svg viewBox="0 0 16 16"/>"#
    );
    let directory = layout::package_directory(root.path(), &id);
    fs::write(directory.join("assets/icon.svg"), b"<svg>changed</svg>").unwrap();
    fs::write(directory.join("l10n/en.json"), b"changed").unwrap();
    assert_eq!(
        &*prepared.resources["assets/icon.svg"],
        br#"<svg viewBox="0 0 16 16"/>"#
    );
    assert_eq!(prepared.localizations["en"]["hello"], "Hello");
}

#[test]
/// 插件身份直接用作目录名，保留名（含 `state.toml` / `state.json`）与 Windows 设备名必须在领域入口拒绝。
fn plugin_identity_rejects_reserved_storage_names() {
    for value in [
        "state.toml",
        "state.json",
        "acme.state.json",
        "state-recovery-1.json",
        "con.plugin",
        "aux.tool",
        "lpt9.plugin",
        "com1.plugin",
        "prn.plugin",
        "nul.plugin",
    ] {
        assert!(
            PluginId::parse(value).is_err(),
            "{value} must not become a storage segment"
        );
    }
    for value in ["acme.notes", "acme.state", "console.plugin", "com0.plugin"] {
        let id = PluginId::parse(value).unwrap();
        assert_eq!(id.storage_segment(), value);
    }
}

#[test]
/// 状态缺失时不创建配置根，离线快照保持只读默认 schema。
fn missing_root_is_not_created_by_load() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("missing");
    let store = PluginStore::new(StorageCoordinator::new(&path)).unwrap();
    let (plugins, rejected) = store.read_static_plugins(&FixtureValidator).unwrap();
    assert!(plugins.is_empty() && rejected.is_empty());
    assert!(!path.exists());
}

#[test]
/// 第 4 步删除 `plugins/<id>` 后、尚未删除 `.pending/<id>.remove` 即崩溃重启时，
/// 再次启动收敛必须幂等清理 `enabled`、`dev_links` 与残留 marker，并保留 `plugins/data/<id>/`。
///
/// @author kongweiguang
fn step4_removal_crash_before_marker_delete_converges_idempotently() {
    let root = tempfile::tempdir().unwrap();
    let store = store(root.path());
    let id = PluginId::parse("acme.notes").unwrap();
    let dev_dir = root.path().join("dev-plugin");
    write_package_at(&dev_dir, &id, &PluginVersion::parse("1.0.0").unwrap());
    install_and_boot(&store, root.path(), &id, "1.0.0");

    // 登记 dev_link 与保留用户数据。
    let current = store.load().unwrap();
    let mut next = current.state.clone();
    next.dev_links.insert(id.clone(), dev_dir.clone());
    store.compare_and_swap(&current, next).unwrap();

    let data_file = root.path().join("plugins/data/acme.notes/keep.txt");
    fs::create_dir_all(data_file.parent().unwrap()).unwrap();
    fs::write(&data_file, b"user-data").unwrap();

    // 模拟崩溃前状态：plugins/<id> 已被删除，但 .pending/<id>.remove 与 state 条目尚未清理。
    fs::remove_dir_all(layout::package_directory(root.path(), &id)).unwrap();
    queue_uninstall(root.path(), &id);

    for _ in 0..2 {
        let boot = store.begin_startup(&FixtureValidator, false).unwrap();
        assert!(!layout::pending_remove_marker(root.path(), &id).exists());
        assert!(!boot.store.state.enabled.contains_key(&id));
        assert!(!boot.store.state.dev_links.contains_key(&id));
        assert!(boot.plugins.is_empty());
        assert_eq!(fs::read(&data_file).unwrap(), b"user-data");
        assert!(dev_dir.join("manifest").exists());
    }
}

#[test]
/// `.staging/` 或 `.trash/` 内出现符号链接/重解析点时，启动清理必须安全跳过并置 `cleanup_failed = true`，
/// 绝不越界删除链接指向的外部目录与文件。
///
/// @author kongweiguang
fn staging_and_trash_reparse_points_are_rejected_without_touching_targets() {
    let root = tempfile::tempdir().unwrap();
    let store = store(root.path());
    let outside = root.path().join("outside-target");
    fs::create_dir_all(&outside).unwrap();
    let keep = outside.join("keep.txt");
    fs::write(&keep, b"untouched").unwrap();

    let staging_link = layout::staging_root(root.path()).join("escape-stage");
    let trash_link = layout::trash_root(root.path()).join("escape-trash");
    fs::create_dir_all(staging_link.parent().unwrap()).unwrap();
    fs::create_dir_all(trash_link.parent().unwrap()).unwrap();

    #[cfg(windows)]
    {
        for link in [&staging_link, &trash_link] {
            let output = std::process::Command::new("cmd.exe")
                .args(["/D", "/C", "mklink", "/J"])
                .arg(link)
                .arg(&outside)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "junction creation failed: {output:?}"
            );
        }
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, &staging_link).unwrap();
        std::os::unix::fs::symlink(&outside, &trash_link).unwrap();
    }

    let boot = store.begin_startup(&FixtureValidator, false).unwrap();
    assert!(boot.cleanup_failed, "包含链接/重解析点时必须报告清理未完成");
    assert_eq!(fs::read(&keep).unwrap(), b"untouched");

    // 清理测试创建的目录连接，避免临时目录回收异常。
    let _ = fs::remove_dir(&staging_link);
    let _ = fs::remove_dir(&trash_link);
}

/// 供未使用警告抑制：测试夹具保留目录构造器引用。
#[allow(dead_code)]
fn package_path(root: &Path, id: &PluginId) -> PathBuf {
    layout::package_directory(root, id)
}
