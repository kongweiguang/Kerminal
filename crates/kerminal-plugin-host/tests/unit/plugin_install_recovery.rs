//! Five-step convergent install recovery, temporary capacity checks, and known recovery-material gates.
//! @author kongweiguang

use super::*;
use kerminal_core::PublicErrorCode;
use kerminal_storage::plugin_store::layout;

/// Uses real local archives and isolated config roots, keeping recovery tests independent of the network and the user's existing plugins.
fn fixture() -> (
    tempfile::TempDir,
    PluginStore,
    PackageInstaller,
    ProtocolBootValidator,
) {
    let root = tempfile::tempdir().unwrap();
    let config = super::test_support::TestConfigurationStore::initialize(root.path()).unwrap();
    let store = PluginStore::new(config.storage_coordinator()).unwrap();
    let settings = Arc::new(PluginSettingsService::new(
        Arc::new(config.clone()),
        Arc::new(config.clone()),
        Arc::new(super::test_support::TestVaultStore::open(
            config.storage_coordinator(),
        )),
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

/// In the single-version layout the active directory is fixed at `plugins/<id>`; tests inspect state only at contract paths.
fn active_directory(root: &Path) -> PathBuf {
    layout::package_directory(root, &PluginId::parse("acme.notes").unwrap())
}

/// The temporary root must hit real disk space; neither overflow nor genuinely insufficient free space may bypass the install space check.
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

/// On Windows, ordinary mount points and extended canonical paths must be equivalent, while similar directory names must not be misjudged as the same mount point.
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

/// Reuses the production preflight and confirm entry points so install tests are not artifacts of hand-built files.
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

/// Leftovers from a crash during `.staging/` must be cleaned in startup step 1 without affecting subsequent reinstalls.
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

/// Crash after step 3 moves the old `plugins/<id>` into `.trash/`: the next startup must clear `.trash/` in step 2, then
/// complete `.pending/<id>` -> `plugins/<id>` in step 3 and activate the new version successfully.
#[tokio::test]
async fn crash_after_moving_old_to_trash_recovers_idempotently_on_relaunch() {
    let (root, store, installer, validator) = fixture();
    install_local(&installer, root.path(), "1.0.0").await;
    store.begin_startup(&validator, false).unwrap();

    // Keeps the user data directory to verify upgrade re-entry does not destroy data.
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

/// Unknown-commit recovery material must block all extended state writes (install/uninstall/confirm).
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

/// If the manifest in `.pending/<id>` is corrupted, step 5 classifies it as damaged after step 3's atomic activation and never loads it into the running state.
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

    // Removing the marker via uninstall allows deleting the damaged directory.
    installer
        .change(ExtensionChange::Uninstall(id))
        .await
        .unwrap();
    let boot = store.begin_startup(&validator, false).unwrap();
    assert!(boot.plugins.is_empty());
    assert!(!active_directory(root.path()).exists());
    assert_eq!(fs::read(data).unwrap(), b"keep");
}
