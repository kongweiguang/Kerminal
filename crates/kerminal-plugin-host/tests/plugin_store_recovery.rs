//! Perform fault injection tests on the independently compiled storage modules, to avoid triggering any desktop applications or causing issues with the entire infrastructure system.
//! @author kongweiguang

use kerminal_storage::{
    plugin_store::{boot as boot_under_test, store},
    storage,
};

struct NoPackages;

impl boot_under_test::BootPackageValidator for NoPackages {
    type Manifest = ();

    /// There is no plugin directory in this scenario. If the verification process is initiated unexpectedly, it should fail immediately, to prevent any potential masking of changes in the startup path.
    fn validate(
        &self,
        _directory: &std::path::Path,
        _id: &kerminal_core::model::plugins::PluginId,
        _version: &kerminal_core::model::plugins::PluginVersion,
        _source: kerminal_core::model::plugins::PluginSource,
    ) -> Result<(), boot_under_test::BootPackageError> {
        panic!("no packages should be validated")
    }
}

#[test]
/// The same record that needs to be restored prevents the transaction from starting, and the existing started identity is advanced, avoiding the bypass state of the gate.
fn recovery_blocks_boot_start_and_phase_updates() {
    use kerminal_core::model::plugins::PluginBootPhase;
    use store::{PluginStore, PluginStoreError};

    let root = tempfile::tempdir().unwrap();
    let store = PluginStore::new(storage::StorageCoordinator::new(root.path())).unwrap();
    let boot = store.begin_startup(&NoPackages, false).unwrap();
    let mut candidate = boot.store.state.clone();
    candidate.enabled.insert(
        kerminal_core::model::plugins::PluginId::parse("acme.demo").unwrap(),
        true,
    );
    let path = root.path().join("plugins/state-recovery-legacy.json");
    std::fs::write(path, serde_json::to_vec_pretty(&candidate).unwrap()).unwrap();
    assert!(matches!(
        store.begin_startup(&NoPackages, false),
        Err(PluginStoreError::RecoveryRequired { .. })
    ));
    assert!(matches!(
        store.mark_boot_phase(&boot.boot_id, PluginBootPhase::RegistryFrozen),
        Err(PluginStoreError::RecoveryRequired { .. })
    ));
}
