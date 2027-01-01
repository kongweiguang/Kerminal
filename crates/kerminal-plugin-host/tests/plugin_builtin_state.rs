//! Verify the startup boundaries recorded in the identity storage and external plugins (V3 model).
//! @author kongweiguang

use std::{
    fs,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};

use kerminal_core::model::plugins::{PluginId, PluginSource, PluginVersion};
use kerminal_storage::{
    plugin_store::{
        boot::{BootPackageError, BootPackageValidator},
        layout,
        store::PluginStore,
    },
    storage::StorageCoordinator,
};

struct FixtureValidator;

impl BootPackageValidator for FixtureValidator {
    type Manifest = String;

    /// Only accepts the minimal list that matches the directory’s identity. This prevents the directory from being mistakenly considered as a package that can be loaded.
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

struct CountingValidator(AtomicUsize);

impl BootPackageValidator for CountingValidator {
    type Manifest = ();

    /// The counting mechanism is used to ensure that the request for retaining the identity is rejected before any packets are read, rather than being categorized after the reading attempt fails.
    fn validate(
        &self,
        directory: &Path,
        _id: &PluginId,
        _version: &PluginVersion,
        _source: PluginSource,
    ) -> Result<(), BootPackageError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        fs::read(directory.join("manifest"))
            .map(|_| ())
            .map_err(|_| BootPackageError::Corrupt)
    }
}

/// Each scenario uses a separate configuration root, without accessing the actual plugin states of users.
fn store(root: &Path) -> PluginStore {
    PluginStore::new(StorageCoordinator::new(root)).unwrap()
}

fn version(value: &str) -> PluginVersion {
    PluginVersion::parse(value).unwrap()
}

/// Single directory fixture: writes the smallest possible package into the target directory.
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

/// Single directory fixture: `plugins/<id>/` is the direct version for use in dynamic scenarios.
fn package(root: &Path, id: &PluginId, version: &PluginVersion) {
    write_package_at(&layout::package_directory(root, id), id, version);
}

/// The `.pending/<id>` identity is occupied, and attempts to clean up during step 3 of the startup
/// process will be rejected. It must not fall into the `plugins/<id>` state, or else it could
/// interfere with the normal operation of plugins.
#[test]
fn reserved_pending_package_is_rejected_without_activating() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let reserved = PluginId::parse("kerminal.ssh").unwrap();
    let normal = PluginId::parse("acme.notes").unwrap();
    package(temp.path(), &normal, &version("1.0.0"));

    let pending_reserved = layout::pending_package_directory(temp.path(), &reserved);
    write_package_at(&pending_reserved, &reserved, &version("2.0.0"));

    let current = store.load().unwrap();
    let mut next = current.state.clone();
    next.enabled.insert(normal.clone(), true);
    store.compare_and_swap(&current, next).unwrap();

    let boot = store.begin_startup(&FixtureValidator, false).unwrap();
    assert_eq!(boot.rejected[&reserved], BootPackageError::Unsupported);
    assert!(!boot.store.state.enabled.contains_key(&reserved));
    assert!(!layout::package_directory(temp.path(), &reserved).exists());
    assert!(!pending_reserved.exists());
    assert_eq!(boot.plugins.len(), 1);
    assert_eq!(boot.plugins[0].id, normal);
}

/// The `.pending/<id>.remove` account is also denied from deleting the reserved directory in step 4. However, any markers or records associated with that directory will be cleared.
#[test]
fn reserved_pending_remove_is_rejected_and_marker_cleaned() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let reserved = PluginId::parse("kerminal.core").unwrap();
    let directory = layout::package_directory(temp.path(), &reserved);
    write_package_at(&directory, &reserved, &version("1.0.0"));

    let marker = layout::pending_remove_marker(temp.path(), &reserved);
    fs::create_dir_all(marker.parent().unwrap()).unwrap();
    fs::write(&marker, b"").unwrap();

    let boot = store.begin_startup(&FixtureValidator, false).unwrap();
    assert_eq!(boot.rejected[&reserved], BootPackageError::Unsupported);
    assert!(!boot.store.state.enabled.contains_key(&reserved));
    assert!(directory.exists());
    assert!(!marker.exists());
}

/// When the disk encounters a situation where a reserved identity directory name is encountered,
/// step 5 will directly prevent the activation process from proceeding, and the directory will be
/// removed from `enabled` / `dev_links`. This ensures that the directory remains unchanged, thereby
/// avoiding any potential impacts on the loading of other plugins.
#[test]
fn reserved_external_directory_is_rejected_and_not_activated() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let reserved = PluginId::parse("kerminal.core").unwrap();
    let normal = PluginId::parse("acme.notes").unwrap();
    package(temp.path(), &normal, &version("1.0.0"));
    package(temp.path(), &reserved, &version("1.0.0"));
    let reserved_directory = layout::package_directory(temp.path(), &reserved);

    let current = store.load().unwrap();
    let mut next = current.state.clone();
    next.enabled.insert(normal.clone(), true);
    next.enabled.insert(reserved.clone(), true);
    store.compare_and_swap(&current, next).unwrap();

    let boot = store.begin_startup(&FixtureValidator, false).unwrap();
    assert_eq!(boot.rejected[&reserved], BootPackageError::Unsupported);
    assert!(boot.plugins.iter().all(|plugin| plugin.id != reserved));
    assert!(boot.plugins.iter().any(|plugin| plugin.id == normal));
    assert!(!boot.store.state.enabled.contains_key(&reserved));
    assert!(reserved_directory.exists());
}

/// The offline snapshot also refuses to retain the identity before reading the packet; a zero counter is direct evidence of an "undetected directory".
#[test]
fn static_snapshot_rejects_reserved_identity_without_reading_package() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let reserved = PluginId::parse("kerminal.logs").unwrap();
    let normal = PluginId::parse("acme.notes").unwrap();
    package(temp.path(), &reserved, &version("1.0.0"));
    package(temp.path(), &normal, &version("1.0.0"));
    let current = store.load().unwrap();
    let mut next = current.state.clone();
    next.enabled.insert(reserved.clone(), true);
    next.enabled.insert(normal.clone(), true);
    store.compare_and_swap(&current, next).unwrap();

    let validator = CountingValidator(AtomicUsize::new(0));
    let (plugins, rejected) = store.read_static_plugins(&validator).unwrap();
    assert_eq!(rejected[&reserved], BootPackageError::Unsupported);
    assert!(plugins.iter().all(|plugin| plugin.id != reserved));
    assert!(plugins.iter().any(|plugin| plugin.id == normal));
    assert_eq!(validator.0.load(Ordering::SeqCst), 1);
}

/// Retained identity directory names cannot be automatically activated. All retained directories are recorded in `rejected`, and the original directories remain unchanged.
#[test]
fn discover_skips_reserved_drop_in_directories() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    for name in ["kerminal.core", "kerminal.logs", "kerminal.ssh"] {
        let id = PluginId::parse(name).unwrap();
        write_package_at(
            &temp.path().join("plugins").join(name),
            &id,
            &version("1.0.0"),
        );
    }

    let boot = store.begin_startup(&FixtureValidator, false).unwrap();
    assert!(boot.store.state.enabled.is_empty());
    assert!(boot.plugins.is_empty());
    for name in ["kerminal.core", "kerminal.logs", "kerminal.ssh"] {
        let id = PluginId::parse(name).unwrap();
        assert_eq!(boot.rejected[&id], BootPackageError::Unsupported);
        assert!(temp.path().join("plugins").join(name).exists());
    }
}

/// The corrupted drop-in directory was refused to be loaded in step 5. After the directory was deleted, its records were automatically cleared in `state.toml`.
#[test]
fn broken_drop_in_record_is_cleaned_after_directory_removal() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let broken = PluginId::parse("acme.broken").unwrap();
    let directory = temp.path().join("plugins/acme.broken");
    fs::create_dir_all(&directory).unwrap();

    let first = store.begin_startup(&FixtureValidator, false).unwrap();
    assert_eq!(first.store.state.enabled.get(&broken), None);
    assert_eq!(first.rejected[&broken], BootPackageError::Corrupt);

    fs::remove_dir_all(&directory).unwrap();
    let second = store.begin_startup(&FixtureValidator, false).unwrap();
    assert!(!second.store.state.enabled.contains_key(&broken));
    assert!(!second.rejected.contains_key(&broken));
}

/// The headless read-only snapshot never writes desktop startup markers or modifies the `state.toml` status file.
///
/// @author kongweiguang
#[test]
fn read_static_catalog_remains_strictly_read_only() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path());
    let normal = PluginId::parse("acme.notes").unwrap();
    package(temp.path(), &normal, &version("1.0.0"));

    let loaded = store.load().unwrap();
    let mut next = loaded.state.clone();
    next.enabled.insert(normal.clone(), true);
    store.compare_and_swap(&loaded, next).unwrap();

    let state_path = temp.path().join("plugins/state.toml");
    let raw_before = fs::read(&state_path).unwrap();

    let snapshot = store.read_static_catalog(&FixtureValidator).unwrap();
    assert_eq!(snapshot.plugins.len(), 1);
    assert_eq!(snapshot.plugins[0].id, normal);
    assert_eq!(
        fs::read(&state_path).unwrap(),
        raw_before,
        "read_static_catalog must remain strictly read-only"
    );
    assert!(!temp.path().join("plugins/.boot.toml").exists());
}
