//! Verify the status of the v3 plugin, smooth upgrade from v2 to v3, idempotent startup in 5 steps, and discovery of drop-ins along with protocol freezing.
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

    /// Tests only accept manifests that completely match the directory structure. This prevents confusion between the directory itself and its versions.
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

/// Each scenario uses its own configuration root, thereby not affecting the actual state of users’ plugins.
fn store(root: &Path) -> PluginStore {
    PluginStore::new(StorageCoordinator::new(root)).unwrap()
}

/// Write the minimum test package content to the specified directory.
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

/// Place `.pending/<id>` in there, and register the default enable flag at `state.toml`. The simulated installation package has been submitted and is waiting to be launched.
fn queue_install(store: &PluginStore, root: &Path, id: &PluginId, version: &PluginVersion) {
    let pending_dir = layout::pending_package_directory(root, id);
    write_package_at(&pending_dir, id, version);
    let current = store.load().unwrap();
    let mut next = current.state.clone();
    next.enabled.entry(id.clone()).or_insert(true);
    store.compare_and_swap(&current, next).unwrap();
}

/// Write the `.pending/<id>.remove` marker to simulate unmount and wait for the next startup to complete.
fn queue_uninstall(root: &Path, id: &PluginId) {
    let marker = layout::pending_remove_marker(root, id);
    fs::create_dir_all(marker.parent().unwrap()).unwrap();
    fs::write(marker, b"").unwrap();
}

/// Unmount the specified version package and immediately perform a startup convergence. This will serve as a preliminary installation for subsequent convergence and unmount tests.
///
/// @author kongweiguang
fn install_and_boot(store: &PluginStore, root: &Path, id: &PluginId, version: &str) {
    let version = PluginVersion::parse(version).unwrap();
    queue_install(store, root, id, &version);
    store.begin_startup(&FixtureValidator, false).unwrap();
}

#[test]
/// Both the concurrent draft and the corrupted `state.toml` cannot be overwritten by subsequent writers; the caller must explicitly read them back from memory.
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
/// Both Schema 1 and the unknown future schema (>= 4) must be rejected, and their implementations should not overwrite the original file.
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
/// The old versions of `schema = 2` (in TOML or JSON format) no longer support in-place upgrades. Any loaded files must return `InvalidState`, and the original file bytes remain unchanged.
fn schema_two_toml_and_json_are_rejected_without_modification() {
    for is_json in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("plugins");
        fs::create_dir_all(&dir).unwrap();
        let dev_path = root.path().join("dev-plugin");
        fs::create_dir_all(&dev_path).unwrap();

        let (filename, bytes) = if is_json {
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
            ("state.json", serde_json::to_vec(&body).unwrap())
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
            ("state.toml", body.into_bytes())
        };
        let path = dir.join(filename);
        fs::write(&path, &bytes).unwrap();

        assert!(
            matches!(
                store(root.path()).load(),
                Err(PluginStoreError::InvalidState)
            ),
            "{filename}"
        );
        assert_eq!(fs::read(&path).unwrap(), bytes, "{filename}");
        assert_eq!(dir.join("state.toml").exists(), !is_json, "{filename}");
    }
}

#[test]
/// The 5-step startup process is processed in a fixed order: `.staging/`, `.trash/`,
/// `.pending/<id>`, `.pending/<id>.remove`. If any step is interrupted, the process will be
/// restarted completely, ensuring idempotence.
fn five_step_startup_convergence_is_idempotent_across_crash_points() {
    let root = tempfile::tempdir().unwrap();
    let store = store(root.path());
    let first = PluginId::parse("acme.notes").unwrap();
    let second = PluginId::parse("acme.tasks").unwrap();
    let old = PluginVersion::parse("1.0.0").unwrap();
    let new = PluginVersion::parse("1.1.0").unwrap();
    install_and_boot(&store, root.path(), &first, "1.0.0");
    install_and_boot(&store, root.path(), &second, "1.0.0");

    // Simulated remnants before a crash:.staging remnants,.trash remnants, pending updates, and pending deletions.
    let stale_stage = layout::staging_root(root.path()).join("op-1");
    fs::create_dir_all(&stale_stage).unwrap();
    fs::write(stale_stage.join("partial"), b"stage").unwrap();

    // Simulate the scenario described in step 3: “Crashes after old versions are moved to.trash/”.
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

    // The results of the re-run are completely consistent.
    let second_boot = store.begin_startup(&FixtureValidator, false).unwrap();
    assert_eq!(second_boot.plugins.len(), 1);
    assert_eq!(second_boot.plugins[0].version, new);
    assert_eq!(second_boot.store.state, boot.store.state);
}

#[test]
/// The safe mode is only triggered if the program exits before the first frame, after two consecutive freezes. The old startup identity cannot be used to determine whether the first frame was properly displayed.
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
/// The progress of the expired startup phase must be completely halted, without interfering with the current `.boot.toml` state.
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
/// When sharing the same coordinator is officially initiated, long-running transactions will only cause stage-based writes to be delayed in processing, and will not exceed the maximum number of lock retries.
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
/// Unmounts the plugin directory, but retains the `plugins/data/<id>/` user data. The user data will only be cleaned up by `delete_data`.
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
/// The extension associated with `plugins/<id>/` is initially left unregistered (not written to
/// `state.enabled`), and its functionality is also disabled. It will not be activated silently, nor
/// can it bypass the fingerprint verification process for the extension. Only after confirmation
/// that it has been written to `state.enabled = true` will it be enabled during the next startup.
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
/// Effective `dev_links` will take precedence over `plugins/<id>` and are enabled by default. Ineffective or missing `dev_links` will be automatically cleared in step 5.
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
/// The snapshot, translation, schema, and resources within the package are all derived from the memory snapshot. Any changes to the files will not affect the current session.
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
/// The plugin identifier is used directly as the directory name. Names containing `state.toml` or `state.json` cannot be used, and names that match those from Windows devices also need to be avoided.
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
/// When the status is missing, no configuration root is created. Offline snapshots remain in read-only mode by default.
fn missing_root_is_not_created_by_load() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("missing");
    let store = PluginStore::new(StorageCoordinator::new(&path)).unwrap();
    let (plugins, rejected) = store.read_static_plugins(&FixtureValidator).unwrap();
    assert!(plugins.is_empty() && rejected.is_empty());
    assert!(!path.exists());
}

#[test]
/// In step 4, after deleting `plugins/<id>`, if `.pending/<id>.remove` is not deleted yet, the
/// system will crash and restart. In such cases, it is necessary to perform idempotent cleanup of
/// `enabled`, `dev_links`, and any remaining markers, while retaining `plugins/data/<id>/`.
///
/// @author kongweiguang
fn step4_removal_crash_before_marker_delete_converges_idempotently() {
    let root = tempfile::tempdir().unwrap();
    let store = store(root.path());
    let id = PluginId::parse("acme.notes").unwrap();
    let dev_dir = root.path().join("dev-plugin");
    write_package_at(&dev_dir, &id, &PluginVersion::parse("1.0.0").unwrap());
    install_and_boot(&store, root.path(), &id, "1.0.0");

    // Register dev_link and retain user data.
    let current = store.load().unwrap();
    let mut next = current.state.clone();
    next.dev_links.insert(id.clone(), dev_dir.clone());
    store.compare_and_swap(&current, next).unwrap();

    let data_file = root.path().join("plugins/data/acme.notes/keep.txt");
    fs::create_dir_all(data_file.parent().unwrap()).unwrap();
    fs::write(&data_file, b"user-data").unwrap();

    // Simulated state before a crash: The plugin with ID <id> has been deleted, but the entries.pending/<id>.remove and state haven’t been cleared yet.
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
/// When symbolic links or renamesters appear within `.staging/` or `.trash/`, the cleanup process
/// must safely skip over `cleanup_failed = true`. It is strictly forbidden to delete the external
/// directories and files that these links point to by exceeding the boundaries of the system.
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

    // Clean up the directory connections created during testing to prevent abnormal reclaim of temporary directories.
    let _ = fs::remove_dir(&staging_link);
    let _ = fs::remove_dir(&trash_link);
}

/// Warning: Not all warnings have been suppressed. The test fixture still retains references to the directory constructor.
#[allow(dead_code)]
fn package_path(root: &Path, id: &PluginId) -> PathBuf {
    layout::package_directory(root, id)
}
