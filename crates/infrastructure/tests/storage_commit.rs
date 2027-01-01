//! The regression of staging durability and read-only features submitted by Windows Atoms.
//!
//! @author kongweiguang

#![cfg(windows)]

use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

use kerminal_infrastructure::storage::{AtomicCommitError, CommitMode, commit_staged_file};

/// Test the writing process in the dedicated directory, then close the staging writer. This simulates the submission process after the download is completed.
fn write_closed_stage(directory: &Path, name: &str, contents: &[u8]) -> PathBuf {
    let path = directory.join(name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .expect("create isolated staging file");
    file.write_all(contents)
        .expect("write isolated staging contents");
    drop(file);
    path
}

/// Only apply the read-only property to files located in the isolated directory. Ensure that TempDir is accessible for deletion during cleanup processes.
fn set_readonly(path: &Path, readonly: bool) -> std::io::Result<()> {
    let mut permissions = fs::metadata(path)?.permissions();
    permissions.set_readonly(readonly);
    fs::set_permissions(path, permissions)
}

/// After writing and closing the staging file, CreateNew still needs to be synchronized using a flushable handle and performed atomically.
#[test]
fn closed_stage_is_synced_before_create_new_commit() {
    let root = tempfile::tempdir().expect("create isolated commit root");
    let source = write_closed_stage(root.path(), "new.pending", b"new content");
    let destination = root.path().join("new.txt");

    let result = commit_staged_file(&source, &destination, CommitMode::CreateNew);
    let contents = fs::read(&destination).ok();
    let stage_remains = source.exists();

    assert!(result.is_ok(), "closed stage should commit: {result:?}");
    assert_eq!(contents.as_deref(), Some(&b"new content"[..]));
    assert!(
        !stage_remains,
        "successful rename consumes the staging name"
    );
}

/// The replacement process also requires completing the staging flush first. It’s important to avoid misreporting issues related to closed writers as potential permission failures.
#[test]
fn closed_stage_is_synced_before_replace_existing_commit() {
    let root = tempfile::tempdir().expect("create isolated commit root");
    let source = write_closed_stage(root.path(), "replace.pending", b"replacement");
    let destination = root.path().join("existing.txt");
    fs::write(&destination, b"old content").expect("write existing destination");

    let result = commit_staged_file(&source, &destination, CommitMode::ReplaceExisting);
    let contents = fs::read(&destination).ok();
    let stage_remains = source.exists();

    assert!(
        result.is_ok(),
        "closed stage should replace destination: {result:?}"
    );
    assert_eq!(contents.as_deref(), Some(&b"replacement"[..]));
    assert!(
        !stage_remains,
        "successful replacement consumes the staging name"
    );
}

/// Remote source permissions can make the staging environment read-only. Any changes made during the flush operation are only applicable to the staging environment. After submission, the staging environment remains read-only as per the intended design.
#[test]
fn readonly_stage_can_be_created_and_remains_readonly() {
    let root = tempfile::tempdir().expect("create isolated commit root");
    let source = write_closed_stage(root.path(), "readonly.pending", b"readonly content");
    set_readonly(&source, true).expect("mark only the staged file readonly");
    let destination = root.path().join("readonly.txt");

    let result = commit_staged_file(&source, &destination, CommitMode::CreateNew);
    let committed_contents = fs::read(&destination).ok();
    let committed_readonly = fs::metadata(&destination)
        .map(|metadata| metadata.permissions().readonly())
        .unwrap_or(false);
    let stage_remains = source.exists();
    if destination.exists() {
        set_readonly(&destination, false).expect("allow isolated temp cleanup");
    }
    if stage_remains {
        set_readonly(&source, false).expect("allow isolated temp cleanup");
    }

    assert!(
        result.is_ok(),
        "readonly stage should be flushed and committed: {result:?}"
    );
    assert_eq!(
        committed_contents.as_deref(),
        Some(&b"readonly content"[..])
    );
    assert!(
        committed_readonly,
        "CreateNew preserves staged readonly mode"
    );
    assert!(!stage_remains);
}

/// Existing read-only targets will remain as is; for conflicts involving no-clobber settings, both the staging directory and its original permissions will be retained.
#[test]
fn readonly_stage_conflict_keeps_both_files_and_reports_already_exists() {
    let root = tempfile::tempdir().expect("create isolated commit root");
    let source = write_closed_stage(root.path(), "conflict.pending", b"new content");
    let destination = root.path().join("existing-readonly.txt");
    fs::write(&destination, b"existing content").expect("write existing destination");
    set_readonly(&source, true).expect("mark staging readonly");
    set_readonly(&destination, true).expect("mark destination readonly");

    let error = commit_staged_file(&source, &destination, CommitMode::CreateNew)
        .expect_err("CreateNew must not replace an existing readonly destination");
    let (kind, source_exists, source_readonly, destination_contents, destination_readonly) =
        match error {
            AtomicCommitError::NotCommitted(error) => (
                error.kind(),
                source.exists(),
                fs::metadata(&source)
                    .map(|metadata| metadata.permissions().readonly())
                    .unwrap_or(false),
                fs::read(&destination).ok(),
                fs::metadata(&destination)
                    .map(|metadata| metadata.permissions().readonly())
                    .unwrap_or(false),
            ),
            AtomicCommitError::CommitUnknown(_) => (
                std::io::ErrorKind::Other,
                source.exists(),
                false,
                fs::read(&destination).ok(),
                false,
            ),
        };
    let source_cleanup = if source.exists() {
        set_readonly(&source, false)
    } else {
        Ok(())
    };
    let destination_cleanup = set_readonly(&destination, false);

    assert_eq!(kind, std::io::ErrorKind::AlreadyExists);
    assert!(source_exists, "failed no-clobber move retains its stage");
    assert!(source_readonly, "failed commit restores staged permissions");
    assert_eq!(
        destination_contents.as_deref(),
        Some(&b"existing content"[..])
    );
    assert!(
        destination_readonly,
        "conflict leaves destination permissions unchanged"
    );
    assert!(source_cleanup.is_ok());
    assert!(destination_cleanup.is_ok());
}

/// Read-only user files only modify directory entries; a simple rename operation doesn’t actually open the file, nor does it affect the file’s read-only status.
#[test]
fn readonly_existing_file_move_preserves_attributes() {
    let root = tempfile::tempdir().expect("create isolated commit root");
    let source = root.path().join("user-readonly.txt");
    fs::write(&source, b"user content").expect("write isolated user file");
    set_readonly(&source, true).expect("mark only the isolated user file readonly");
    let destination = root.path().join("moved-readonly.txt");

    let result = commit_staged_file(&source, &destination, CommitMode::MoveNoReplace);
    let contents = fs::read(&destination).ok();
    let destination_readonly = fs::metadata(&destination)
        .map(|metadata| metadata.permissions().readonly())
        .unwrap_or(false);

    assert!(result.is_ok(), "readonly source should move: {result:?}");
    assert!(
        !source.exists(),
        "successful rename consumes the source name"
    );
    assert_eq!(contents.as_deref(), Some(&b"user content"[..]));
    assert!(
        destination_readonly,
        "rename preserves the source readonly bit"
    );
}

/// When the user’s read-only source encounters a “no-clobber” conflict, the original state of the source remains intact. Both the target content and its properties remain unchanged.
#[test]
fn readonly_existing_file_move_conflict_preserves_both_files() {
    let root = tempfile::tempdir().expect("create isolated commit root");
    let source = root.path().join("user-readonly.txt");
    let destination = root.path().join("existing-readonly.txt");
    fs::write(&source, b"user content").expect("write isolated user file");
    fs::write(&destination, b"existing content").expect("write isolated destination");
    set_readonly(&source, true).expect("mark only the isolated user file readonly");
    set_readonly(&destination, true).expect("mark only the isolated destination readonly");

    let error = commit_staged_file(&source, &destination, CommitMode::MoveNoReplace)
        .expect_err("no-clobber rename must not replace an existing file");
    let (kind, source_readonly, destination_contents, destination_readonly) = match error {
        AtomicCommitError::NotCommitted(error) => (
            error.kind(),
            fs::metadata(&source)
                .map(|metadata| metadata.permissions().readonly())
                .unwrap_or(false),
            fs::read(&destination).ok(),
            fs::metadata(&destination)
                .map(|metadata| metadata.permissions().readonly())
                .unwrap_or(false),
        ),
        AtomicCommitError::CommitUnknown(_) => (
            std::io::ErrorKind::Other,
            false,
            fs::read(&destination).ok(),
            false,
        ),
    };
    let source_exists = source.exists();
    let source_cleanup = set_readonly(&source, false);
    let destination_cleanup = set_readonly(&destination, false);

    assert_eq!(kind, std::io::ErrorKind::AlreadyExists);
    assert!(source_exists, "failed rename retains the user source");
    assert!(source_readonly, "failed rename preserves source attributes");
    assert_eq!(
        destination_contents.as_deref(),
        Some(&b"existing content"[..])
    );
    assert!(
        destination_readonly,
        "failed rename preserves destination attributes"
    );
    assert!(source_cleanup.is_ok());
    assert!(destination_cleanup.is_ok());
}

/// The content needs to be flushed before staging it. Cross-volume directory operations that involve no-clobbering must use the staging mode explicitly.
#[test]
fn staged_file_move_no_replace_syncs_across_parent_directories() {
    let root = tempfile::tempdir().expect("create isolated commit root");
    let staging_directory = root.path().join("staging");
    let destination_directory = root.path().join("destination");
    fs::create_dir(&staging_directory).expect("create staging directory");
    fs::create_dir(&destination_directory).expect("create destination directory");
    let source = write_closed_stage(&staging_directory, "content.pending", b"staged content");
    set_readonly(&source, true).expect("mark only the staged file readonly");
    let destination = destination_directory.join("content.txt");

    let result = commit_staged_file(&source, &destination, CommitMode::MoveStagedNoReplace);
    let contents = fs::read(&destination).ok();
    let destination_readonly = fs::metadata(&destination)
        .map(|metadata| metadata.permissions().readonly())
        .unwrap_or(false);
    if destination.exists() {
        set_readonly(&destination, false).expect("allow isolated temp cleanup");
    }
    if source.exists() {
        set_readonly(&source, false).expect("allow isolated temp cleanup");
    }

    assert!(result.is_ok(), "staged file should move: {result:?}");
    assert!(
        !source.exists(),
        "successful rename consumes the staging name"
    );
    assert_eq!(contents.as_deref(), Some(&b"staged content"[..]));
    assert!(
        destination_readonly,
        "staging mode preserves readonly permissions"
    );
}

/// It creates isolation directories that exceed the limits of the traditional MAX_PATH setting, ensuring that tests cover all possible boundary cases related to direct calls to the Win32 submission API.
///
/// @author kongweiguang
fn deep_test_directory(root: &Path) -> PathBuf {
    use std::os::windows::ffi::OsStrExt;

    let mut directory = root.to_path_buf();
    while directory
        .join("stage.pending")
        .as_os_str()
        .encode_wide()
        .count()
        <= 300
    {
        directory.push("deep-path-segment-0123456789abcdef");
    }
    fs::create_dir_all(&directory).expect("create only the nested temporary directories");
    directory
}

/// Both types of file submissions should use Win32 names that clearly indicate the deep path, while still maintaining the atomic no-clobber/replacement semantics.
///
/// @author kongweiguang
#[test]
fn direct_win32_commit_helpers_support_paths_over_legacy_max_path() {
    use std::os::windows::ffi::OsStrExt;

    let root = tempfile::tempdir().expect("create isolated commit root");
    let directory = deep_test_directory(root.path());

    let create_source = write_closed_stage(&directory, "create.pending", b"create payload");
    let create_destination = directory.join("created.txt");
    assert!(
        create_destination.as_os_str().encode_wide().count() > 260,
        "CreateNew destination exceeds legacy MAX_PATH"
    );
    let create_result =
        commit_staged_file(&create_source, &create_destination, CommitMode::CreateNew);
    assert!(
        create_result.is_ok(),
        "CreateNew must commit an extended path without replacing an existing name: {create_result:?}"
    );
    assert_eq!(fs::read(&create_destination).unwrap(), b"create payload");
    assert!(!create_source.exists());

    let conflict_source = write_closed_stage(&directory, "conflict.pending", b"must remain staged");
    let conflict = commit_staged_file(&conflict_source, &create_destination, CommitMode::CreateNew)
        .expect_err("CreateNew must retain no-clobber semantics on an extended path");
    assert!(matches!(
        conflict,
        AtomicCommitError::NotCommitted(ref error)
            if error.kind() == std::io::ErrorKind::AlreadyExists
    ));
    assert!(conflict_source.exists());
    assert_eq!(fs::read(&create_destination).unwrap(), b"create payload");

    let replace_source = write_closed_stage(&directory, "replace.pending", b"replacement payload");
    let replace_result = commit_staged_file(
        &replace_source,
        &create_destination,
        CommitMode::ReplaceExisting,
    );
    assert!(
        replace_result.is_ok(),
        "ReplaceExisting must retain atomic replacement semantics on an extended path: {replace_result:?}"
    );
    assert_eq!(
        fs::read(&create_destination).unwrap(),
        b"replacement payload"
    );
    assert!(!replace_source.exists());
}
