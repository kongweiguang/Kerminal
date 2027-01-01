//! After the update, the identity matching of single-instance listeners is tested again.
//!
//! @author kongweiguang

use kerminal_application::updates::DownloadedUpdateId;

use super::super::updates::UpdateInstallRequest;
use super::pending_install_matches;

#[test]
/// Only those pending installation requests for the same update ID and version can receive notifications after the listener recovery fails.
fn recovery_failure_matches_exact_pending_update() {
    let update_id = DownloadedUpdateId::new();
    let other_id = DownloadedUpdateId::new();
    let request = UpdateInstallRequest {
        update_id,
        version: "0.4.2".to_owned(),
    };

    assert!(pending_install_matches(Some(&request), update_id, "0.4.2"));
    assert!(!pending_install_matches(Some(&request), update_id, "0.4.3"));
    assert!(!pending_install_matches(Some(&request), other_id, "0.4.2"));
    assert!(!pending_install_matches(None, update_id, "0.4.2"));
}
