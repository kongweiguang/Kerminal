//! Change the path for subscription configuration in the connection panel, and perform regression testing.
//!
//! @author kongweiguang

use super::host_configuration_changed;

/// The connection directory must be updated whenever there are changes to the host documentation or when a full re-scans are performed.
#[test]
fn host_documents_and_full_rescan_refresh_the_catalog() {
    assert!(host_configuration_changed(
        &["hosts/groups.toml".to_owned()],
        false
    ));
    assert!(host_configuration_changed(
        &["hosts/workstation.toml".to_owned()],
        false
    ));
    assert!(host_configuration_changed(&[], true));
}

/// Irrelated configurations do not trigger the reading of the host file. Additionally, Windows separators are still recognized as part of the host document structure.
#[test]
fn unrelated_documents_are_ignored_and_windows_paths_are_normalized() {
    assert!(!host_configuration_changed(
        &[
            "settings.toml".to_owned(),
            "profiles/default.toml".to_owned(),
        ],
        false
    ));
    assert!(host_configuration_changed(
        &[r"hosts\workstation.toml".to_owned()],
        false
    ));
}
