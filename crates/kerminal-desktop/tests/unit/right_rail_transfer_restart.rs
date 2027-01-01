//! Cold-restart acceptance receipts and isolated input boundary regressions.
//!
//! @author kongweiguang

use super::*;

/// Temporary receipts before cleanup success cannot be mistaken for completion receipts usable by the second process.
///
/// @author kongweiguang
#[test]
fn prepared_receipt_is_published_only_by_finish() {
    let directory = tempfile::tempdir().expect("temporary directory");
    assert!(finish_prepare(directory.path()).is_err());
    fs::write(directory.path().join(PENDING_RECEIPT), b"test").expect("pending receipt");
    finish_prepare(directory.path()).expect("publish receipt");
    assert!(!directory.path().join(PENDING_RECEIPT).exists());
    assert_eq!(
        fs::read(directory.path().join(PREPARED_RECEIPT)).expect("prepared receipt"),
        b"test"
    );
}

/// Output and source must be explicit; relative paths or missing manifests are rejected before any file creation.
///
/// @author kongweiguang
#[test]
fn restart_output_rejects_unbound_or_relative_paths() {
    assert!(validate_output_request(&None, None).is_err());
    assert!(
        validate_output_request(
            &Some(PathBuf::from("restart-relative")),
            Some(Path::new("manifest.json"))
        )
        .is_err()
    );
    assert!(
        resolve_previous_run(Path::new("restart-relative"), Path::new("manifest.json")).is_err()
    );
}

/// Config reuse accepts only regular files and directories, avoiding special files mistaken for isolated config.
///
/// @author kongweiguang
#[test]
fn plain_tree_rejects_wrong_entry_kind() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let file = directory.path().join("file");
    fs::write(&file, b"test").expect("regular file");
    require_plain_tree(directory.path()).expect("plain tree");
    assert!(require_plain_entry(&file, true).is_err());
    assert!(require_plain_entry(directory.path(), false).is_err());
}
