//! 5 步收敛安装恢复、临时容量检查与已知恢复材料门禁。
//! @author kongweiguang

use super::*;
use crate::plugins::layout;
use kerminal_application::PublicErrorCode;

/// 使用真实本地归档和独立配置根，避免恢复测试依赖网络或用户现有插件。
fn fixture() -> (
    tempfile::TempDir,
    PluginStore,
    PackageInstaller,
    ProtocolBootValidator,
) {
    let root = tempfile::tempdir().unwrap();
    let config = crate::configuration::ConfigurationStore::initialize(root.path()).unwrap();
    let store = PluginStore::new(config.storage_coordinator()).unwrap();
    let settings = Arc::new(PluginSettingsService::new(
        Arc::new(config.clone()),
        Arc::new(config.clone()),
        Arc::new(crate::vault::VaultStore::open(config.storage_coordinator())),
    ));
    let catalog = Arc::new(CatalogClient::testing(
        config.storage_coordinator(),
        "http://127.0.0.1/catalog.json".into(),
        String::new(),
    ));
    let platform = Platform::current().unwrap();
    let installer =
        PackageInstaller::new(store.clone(), catalog, settings, "1.0.0".into(), platform);
    let validator = ProtocolBootValidator {
        host_api: "1.0.0".into(),
        platform,
    };
    (root, store, installer, validator)
}

/// 单版本布局的活动目录固定为 `plugins/<id>`；测试只按契约路径取现场。
fn active_directory(root: &Path) -> PathBuf {
    layout::package_directory(root, &PluginId::parse("acme.notes").unwrap())
}

/// 临时根必须命中真实磁盘空间，溢出与真实可用量不足都不能绕过安装空间检查。
#[test]
fn temporary_root_staging_checks_actual_disk_capacity() {
    let (root, _, installer, _) = fixture();
    let stage = installer
        .stage(1)
        .expect("resolve the temporary directory disk");
    assert!(stage.directory.is_dir());
    let canonical = fs::canonicalize(root.path().join("plugins/.staging")).unwrap();
    let disks = sysinfo::Disks::new_with_refreshed_list().expect("list disks");
    let disk = disks
        .iter()
        .filter(|disk| path_on_mount(&canonical, disk.mount_point()))
        .max_by_key(|disk| disk.mount_point().components().count())
        .expect("temporary root has an identified disk");
    let exceeds_free_space = disk.available_space().checked_add(1).unwrap();
    let error = installer.stage(exceeds_free_space).err().unwrap();
    assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    assert!(error.public_message().contains("空间不足"));
    let error = installer.stage(u64::MAX).err().unwrap();
    assert_eq!(error.public_code(), PublicErrorCode::Invalid);
    assert!(error.public_message().contains("大小无效"));
}

/// Windows 的普通挂载点与扩展规范路径应等价，且相似目录名不能误判为同一挂载点。
#[cfg(windows)]
#[test]
fn windows_mount_matching_accepts_verbatim_paths_and_checks_component_boundaries() {
    let root = tempfile::tempdir().unwrap();
    let mount = root.path().join("mount");
    let adjacent = root.path().join("mount-other");
    fs::create_dir(&mount).unwrap();
    fs::create_dir(&adjacent).unwrap();
    let canonical = fs::canonicalize(&mount).unwrap();
    assert!(canonical.to_string_lossy().starts_with(r"\\?\"));
    assert!(path_on_mount(&canonical, &mount));
    assert!(!path_on_mount(
        &fs::canonicalize(&adjacent).unwrap(),
        &mount
    ));
    assert!(!path_on_mount(&canonical, &root.path().join("missing")));
}

/// 复用生产预检与确认入口，保证安装测试不是直接构造文件的假象。
async fn install_local(installer: &PackageInstaller, root: &Path, version: &str) {
    let path = root.join(format!("local-{version}.kplugin"));
    fs::write(&path, package(version)).unwrap();
    let inspected = installer
        .inspect_file(path.clone(), CancellationToken::new())
        .await
        .unwrap();
    let (progress, _) = watch::channel(InstallProgress::Preparing);
    installer
        .install_file(path, inspected, progress, CancellationToken::new())
        .await
        .unwrap();
}

/// 崩溃在 `.staging/` 阶段时的残留目录必须在启动第 1 步被清理，且不影响后续重新安装。
#[tokio::test]
async fn crash_during_staging_cleans_up_on_startup_and_allows_reinstall() {
    let (root, store, installer, validator) = fixture();
    let stale_stage = layout::staging_root(root.path()).join("crashed-op");
    fs::create_dir_all(&stale_stage).unwrap();
    fs::write(stale_stage.join("partial.kplugin"), b"partial").unwrap();

    let boot = store.begin_startup(&validator, false).unwrap();
    assert!(boot.plugins.is_empty());
    assert!(!layout::staging_root(root.path()).exists());

    install_local(&installer, root.path(), "1.0.0").await;
    let boot = store.begin_startup(&validator, false).unwrap();
    assert_eq!(boot.plugins.len(), 1);
    assert_eq!(
        boot.plugins[0].version,
        PluginVersion::parse("1.0.0").unwrap()
    );
}

/// 第 3 步把旧 `plugins/<id>` 移入 `.trash/` 后崩溃：下次启动必须经第 2 步清 `.trash/`、
/// 第 3 步完成 `.pending/<id>` -> `plugins/<id>` 并成功激活新版本。
#[tokio::test]
async fn crash_after_moving_old_to_trash_recovers_idempotently_on_relaunch() {
    let (root, store, installer, validator) = fixture();
    install_local(&installer, root.path(), "1.0.0").await;
    store.begin_startup(&validator, false).unwrap();

    // 保留用户数据目录以验证升级重入不会破坏数据。
    let data = root.path().join("plugins/data/acme.notes/keep");
    fs::create_dir_all(data.parent().unwrap()).unwrap();
    fs::write(&data, b"keep").unwrap();

    install_local(&installer, root.path(), "1.1.0").await;
    let id = PluginId::parse("acme.notes").unwrap();
    let active = active_directory(root.path());
    let trash_slot =
        layout::trash_directory(root.path(), &id, "00000000-0000-4000-8000-000000000001").unwrap();
    fs::create_dir_all(trash_slot.parent().unwrap()).unwrap();
    fs::rename(&active, &trash_slot).unwrap();
    assert!(layout::pending_package_directory(root.path(), &id).is_dir());

    let boot = store.begin_startup(&validator, false).unwrap();
    assert!(!layout::trash_root(root.path()).exists());
    assert!(!layout::pending_package_directory(root.path(), &id).exists());
    assert_eq!(boot.plugins.len(), 1);
    assert_eq!(
        boot.plugins[0].version,
        PluginVersion::parse("1.1.0").unwrap()
    );
    assert_eq!(fs::read(data).unwrap(), b"keep");
}

/// 未知提交恢复材料必须阻断所有扩展状态写入（安装/卸载/确认）。
#[tokio::test]
async fn unknown_recovery_fences_installer_operations() {
    let (root, store, installer, validator) = fixture();
    install_local(&installer, root.path(), "1.0.0").await;
    store.begin_startup(&validator, false).unwrap();
    let before = store.load().unwrap().state;

    let recovery = root.path().join("plugins/state-recovery-test.json");
    fs::write(&recovery, b"unknown commit material").unwrap();

    let id = PluginId::parse("acme.notes").unwrap();
    let error = installer
        .change(ExtensionChange::Disable(id))
        .await
        .unwrap_err();
    assert_eq!(error.public_code(), PublicErrorCode::OutcomeUnknown);
    assert_eq!(store.load().unwrap().state, before);
    assert_eq!(fs::read(recovery).unwrap(), b"unknown commit material");
}

/// `.pending/<id>` 中若清单损坏，第 3 步原子激活后第 5 步将其归类为损坏且不加载进运行态。
#[tokio::test]
async fn corrupt_pending_package_does_not_activate_and_preserves_data() {
    let (root, store, installer, validator) = fixture();
    install_local(&installer, root.path(), "1.0.0").await;
    let id = PluginId::parse("acme.notes").unwrap();
    let pending_dir = layout::pending_package_directory(root.path(), &id);
    fs::write(pending_dir.join("kerminal-plugin.json"), b"corrupt").unwrap();

    let data = root.path().join("plugins/data/acme.notes/keep");
    fs::create_dir_all(data.parent().unwrap()).unwrap();
    fs::write(&data, b"keep").unwrap();

    let boot = store.begin_startup(&validator, false).unwrap();
    assert!(boot.plugins.is_empty());
    assert_eq!(boot.rejected.get(&id), Some(&BootPackageError::Corrupt));
    assert!(!pending_dir.exists());
    assert_eq!(fs::read(&data).unwrap(), b"keep");

    // 卸载清理 marker 后可恢复删除损坏目录。
    installer
        .change(ExtensionChange::Uninstall(id))
        .await
        .unwrap();
    let boot = store.begin_startup(&validator, false).unwrap();
    assert!(boot.plugins.is_empty());
    assert!(!active_directory(root.path()).exists());
    assert_eq!(fs::read(data).unwrap(), b"keep");
}
