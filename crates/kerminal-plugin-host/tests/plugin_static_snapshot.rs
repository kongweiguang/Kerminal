//! Snapshot of offline plugins should not trigger any startup states or operations that are pending activation.
//! @author kongweiguang

use kerminal_core::model::plugins::{PluginId, PluginSource, PluginVersion};
use kerminal_storage::{
    plugin_store::{
        boot::{BootPackageError, BootPackageValidator},
        layout,
        store::PluginStore,
    },
    storage::StorageCoordinator,
};
use std::{fs, path::Path};

struct Validator;
impl BootPackageValidator for Validator {
    type Manifest = ();
    /// Only those fixture lists that actually exist will be accepted. Make sure that the directory itself does not indicate that the package is available.
    fn validate(
        &self,
        directory: &Path,
        _: &PluginId,
        _: &PluginVersion,
        _: PluginSource,
    ) -> Result<(), BootPackageError> {
        fs::read(directory.join("manifest"))
            .map(|_| ())
            .map_err(|_| BootPackageError::Corrupt)
    }
}

fn write_minimal_package(root: &Path, id: &PluginId, version: &PluginVersion) {
    let package = layout::package_directory(root, id);
    fs::create_dir_all(&package).unwrap();
    fs::write(package.join("manifest"), b"fixture").unwrap();
    fs::write(
        package.join("kerminal-plugin.json"),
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

/// Offline reading preserves the declarations of disabled plugins, and does not touch `state.toml` or create lock files.
#[test]
fn snapshot_is_read_only_and_includes_disabled_packages() {
    let temp = tempfile::tempdir().unwrap();
    let store = PluginStore::new(StorageCoordinator::new(temp.path())).unwrap();
    let id = PluginId::parse("acme.example").unwrap();
    let version = PluginVersion::parse("1.0.0").unwrap();
    write_minimal_package(temp.path(), &id, &version);

    let before = store.load().unwrap();
    let mut state = before.state.clone();
    state.enabled.insert(id.clone(), false);
    store.compare_and_swap(&before, state).unwrap();

    let path = temp.path().join("plugins/state.toml");
    let bytes = fs::read(&path).unwrap();
    let (plugins, rejected) = store.read_static_plugins(&Validator).unwrap();
    assert!(rejected.is_empty());
    assert_eq!(plugins.len(), 1);
    assert_eq!(plugins[0].id, id);
    assert!(!plugins[0].enabled);
    assert_eq!(fs::read(path).unwrap(), bytes);
    assert!(!temp.path().join(".storage.lock").exists());
}

/// The configuration root remains non-existent. Offline queries cannot initialize the user data directory.
#[test]
fn missing_root_is_not_created() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("missing");
    let store = PluginStore::new(StorageCoordinator::new(&root)).unwrap();
    assert!(store.read_static_plugins(&Validator).unwrap().0.is_empty());
    assert!(!root.exists());
}

struct ConcurrentValidator(PluginStore);
impl BootPackageValidator for ConcurrentValidator {
    type Manifest = ();
    /// Simulate another process submitting its status during the package verification process. Ensure that snapshots cannot mix two different versions together.
    fn validate(
        &self,
        _: &Path,
        _: &PluginId,
        _: &PluginVersion,
        _: PluginSource,
    ) -> Result<(), BootPackageError> {
        let current = self.0.load().map_err(|_| BootPackageError::Unavailable)?;
        let mut next = current.state.clone();
        next.enabled
            .insert(PluginId::parse("acme.other").unwrap(), true);
        self.0
            .compare_and_swap(&current, next)
            .map_err(|_| BootPackageError::Unavailable)?;
        Ok(())
    }
}

/// If the status changes during the reading process, a rejection result will be returned. The caller must recreate a consistent snapshot accordingly.
#[test]
fn changed_state_rejects_inconsistent_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let store = PluginStore::new(StorageCoordinator::new(temp.path())).unwrap();
    let id = PluginId::parse("acme.example").unwrap();
    let version = PluginVersion::parse("1.0.0").unwrap();
    write_minimal_package(temp.path(), &id, &version);

    let before = store.load().unwrap();
    let mut state = before.state.clone();
    state.enabled.insert(id, true);
    store.compare_and_swap(&before, state).unwrap();

    let other = PluginStore::new(StorageCoordinator::new(temp.path())).unwrap();
    assert!(matches!(
        store.read_static_plugins(&ConcurrentValidator(other)),
        Err(kerminal_storage::plugin_store::store::PluginStoreError::Conflict)
    ));
}
