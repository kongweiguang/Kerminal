//! Internal path-policy and read-back confirmation tests for the snippet file adapter.
//!
//! @author kongweiguang

use std::{fs, path::Path};

use kerminal_application::{PublicErrorCode, commands::SnippetTransferFileConfirmation};
use tempfile::tempdir;

use super::{
    CommitMode, export_destination, export_worker_join_error, file_matches,
    reconcile_unknown_export_commit,
};

/// New targets commit with create-new so concurrent files appearing after the path check are never overwritten.
#[test]
fn new_export_target_uses_create_new_mode() {
    let directory = tempdir().expect("temporary directory");
    let target = directory.path().join("snippets.json");

    let (resolved, mode) = export_destination(&target).expect("export destination");

    assert_eq!(resolved, canonical_child(directory.path(), "snippets.json"));
    assert!(matches!(mode, CommitMode::CreateNew));
}

/// Existing regular files use same-directory atomic replacement, but changed types or symlinks are never valid targets.
#[test]
fn existing_export_target_uses_replace_mode_and_rejects_non_files() {
    let directory = tempdir().expect("temporary directory");
    let target = directory.path().join("snippets.json");
    fs::write(&target, b"existing").expect("write existing target");

    let (_, mode) = export_destination(&target).expect("existing export destination");
    assert!(matches!(mode, CommitMode::ReplaceExisting));

    let folder_target = directory.path().join("folder");
    fs::create_dir(&folder_target).expect("create folder target");
    assert!(export_destination(&folder_target).is_err());
}

/// An unknown commit only counts as verifiable success when the target is still a regular file with exactly matching bytes.
#[test]
fn readback_requires_exact_regular_file_contents() {
    let directory = tempdir().expect("temporary directory");
    let target = directory.path().join("snippets.json");
    fs::write(&target, b"expected").expect("write target");

    assert!(file_matches(&target, b"expected", 32));
    assert!(!file_matches(&target, b"different", 32));
    assert!(!file_matches(&target, b"expected", 4));
    assert!(!file_matches(Path::new("missing.json"), b"expected", 32));
}

/// When the target cannot prove the commit, the sole complete staging copy is retained and the original target is left untouched.
///
/// @author kongweiguang
#[test]
fn unknown_unconfirmed_export_retains_recovery_copy() {
    let directory = tempdir().expect("temporary directory");
    let target = directory.path().join("snippets.json");
    let staging = directory.path().join(".kerminal-snippets-test.tmp");
    let source = br#"{"schemaVersion":1,"snippets":[{"title":"new"}]}"#;
    fs::write(&target, b"old export").expect("write old target");
    fs::write(&staging, source).expect("write staged export");

    let error = reconcile_unknown_export_commit(&staging, &target, source, 128)
        .expect_err("mismatched destination remains unknown");

    assert_eq!(error.public_code(), PublicErrorCode::OutcomeUnknown);
    assert_eq!(
        fs::read(&target).expect("read original target"),
        b"old export"
    );
    assert_eq!(fs::read(&staging).expect("preserved recovery copy"), source);
}

/// A byte-exact target match returns read-back confirmation and cleans up any leftover staging copy.
///
/// @author kongweiguang
#[test]
fn unknown_export_with_exact_readback_confirms_and_cleans_stage() {
    let directory = tempdir().expect("temporary directory");
    let target = directory.path().join("snippets.json");
    let staging = directory.path().join(".kerminal-snippets-test.tmp");
    let source = br#"{"schemaVersion":1,"snippets":[{"title":"new"}]}"#;
    fs::write(&target, source).expect("write committed target");
    fs::write(&staging, source).expect("write leftover stage");

    let receipt = reconcile_unknown_export_commit(&staging, &target, source, 128)
        .expect("exact target readback confirms export");

    assert_eq!(receipt.bytes_written, source.len());
    assert_eq!(
        receipt.confirmation,
        SnippetTransferFileConfirmation::ReadBackConfirmed
    );
    assert!(!staging.exists());
}

/// A panicking blocking-write thread is classified as unknown commit so the caller reads back instead of blindly retrying.
///
/// @author kongweiguang
#[tokio::test]
async fn export_worker_join_error_is_outcome_unknown() {
    let join_error = tokio::task::spawn_blocking(|| panic!("test worker panic"))
        .await
        .expect_err("worker panic yields JoinError");

    let error = export_worker_join_error(join_error);

    assert_eq!(error.public_code(), PublicErrorCode::OutcomeUnknown);
}

/// Keeps target comparison using the canonicalized existing parent so relative paths are immune to the temporary working directory.
fn canonical_child(parent: &Path, name: &str) -> std::path::PathBuf {
    parent.canonicalize().expect("canonical parent").join(name)
}
