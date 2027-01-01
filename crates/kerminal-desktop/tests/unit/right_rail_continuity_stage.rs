//! Regressions for atomic publishing and failure cleanup of the Agent continuity trigger signal.
//!
//! These tests touch only the per-round temp directory from `tempfile`, verifying the empty file is both a complete signal
//! and does not overwrite/delete existing files in the directory on collision or publish failure.
//!
//! @author kongweiguang

use std::{fs, io};

use super::{cleanup_continuity_stage_files, publish_continuity_stage_file};

/// On publish success only the final `trigger.stage` appears in the directory, with `pending` gone and an empty body.
///
/// The script only checks existence, so the signal file must be visible only after rename completes and carry no body.
///
/// @author kongweiguang
#[test]
fn publishes_empty_signal_only_at_final_path() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("trigger.stage");

    publish_continuity_stage_file(&path).expect("publish empty signal");

    assert_eq!(fs::read(&path).expect("read signal"), Vec::<u8>::new());
    assert!(!directory.path().join("trigger.pending").exists());
}

/// Fail directly when `pending` is occupied by other content, deleting and rewriting nothing and producing no final signal.
///
/// This ensures cleanup and publishing both rely on this round's `create_new` success, not treating pre-existing paths as own files.
///
/// @author kongweiguang
#[test]
fn pending_collision_preserves_preexisting_file() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("trigger.stage");
    let pending = directory.path().join("trigger.pending");
    fs::write(&pending, b"preexisting").expect("seed pending file");

    let error = publish_continuity_stage_file(&path).expect_err("collision must fail");

    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(
        fs::read(&pending).expect("pending survives"),
        b"preexisting"
    );
    assert!(!path.exists());
}

/// Reject when the final path already exists before creating pending, neither rewriting the target nor leaving this round's files.
///
/// Unix rename overwrites targets by default, so existence must be explicitly checked before republish.
///
/// @author kongweiguang
#[test]
fn target_collision_preserves_preexisting_target() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("trigger.stage");
    fs::write(&path, b"preexisting").expect("seed target file");

    let error = publish_continuity_stage_file(&path).expect_err("collision must fail");

    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&path).expect("target survives"), b"preexisting");
    assert!(!directory.path().join("trigger.pending").exists());
}

/// Cleanup deletes only agreed stage/pending files in this round's directory, then removes the now-empty run directory.
///
/// @author kongweiguang
#[test]
fn cleanup_removes_own_files_and_empty_directory() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let root = directory.path().join("run");
    fs::create_dir(&root).expect("run directory");
    fs::write(root.join("trigger.stage"), b"stage").expect("seed stage");
    fs::write(root.join("trigger.pending"), b"pending").expect("seed pending");

    cleanup_continuity_stage_files(&root).expect("cleanup own run directory");

    assert!(!root.exists());
}

/// If the script fails before consuming the signal after publish succeeds, the outer layer still cleans stage and removes the empty directory via the same exclusive run dir.
///
/// This ensures the "trigger file created then close/commit failed" path leaves no files from this round.
///
/// @author kongweiguang
#[test]
fn published_signal_is_removed_by_run_directory_cleanup() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let root = directory.path().join("run");
    fs::create_dir(&root).expect("run directory");
    let path = root.join("trigger.stage");
    publish_continuity_stage_file(&path).expect("publish empty signal");
    assert!(path.exists());

    cleanup_continuity_stage_files(&root).expect("cleanup after publish");

    assert!(!root.exists());
}

/// When files not from this round appear in the directory, cleanup must error, keep that file, and not escalate to recursive deletion.
///
/// Run directory collisions should fail, but cleanup is the last line: if extra things appear inside the boundary, leave them to manual handling.
///
/// @author kongweiguang
#[test]
fn cleanup_refuses_non_empty_directory_and_preserves_unrelated_file() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let root = directory.path().join("run");
    fs::create_dir(&root).expect("run directory");
    fs::write(root.join("trigger.stage"), b"stage").expect("seed stage");
    fs::write(root.join("unrelated.txt"), b"keep").expect("seed unrelated file");

    let _error = cleanup_continuity_stage_files(&root).expect_err("non-empty directory must fail");

    assert!(root.exists());
    assert_eq!(
        fs::read(root.join("unrelated.txt")).expect("unrelated survives"),
        b"keep"
    );
    assert!(!root.join("trigger.stage").exists());
}

/// When both agreed files are already gone after a successful flow, cleanup should still succeed and remove the empty directory.
///
/// Acceptance paths may encounter missing files on failure cleanup, script self-deletion, or repeated cleanup; missing is not an error.
///
/// @author kongweiguang
#[test]
fn cleanup_accepts_missing_trigger_files() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let root = directory.path().join("run");
    fs::create_dir(&root).expect("run directory");

    cleanup_continuity_stage_files(&root).expect("cleanup empty run directory");

    assert!(!root.exists());
}
