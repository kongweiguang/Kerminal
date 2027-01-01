//! Tested the path of the SSH acceptance seeder; only temporary directories and invalid demonstration data were used.
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use super::{paths_overlap, validate_output_path, validate_source_file};

struct TemporaryDirectory(PathBuf);

impl TemporaryDirectory {
    /// Tests are conducted using independent temporary directories, to avoid sharing fixtures or
    /// affecting acceptance data during parallel execution. Nanosecond timestamps have limited
    /// accuracy on Windows systems. By adding serial numbers within each process, it ensures that
    /// parallel tests do not access the same paths.
    /// @author kongweiguang
    fn new() -> Self {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock is after UNIX epoch")
            .as_nanos();
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "kerminal-ssh-fixture-boundary-{}-{nonce}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create isolated fixture test directory");
        Self(path)
    }

    /// The temporary root is used for individual path assertions and does not share the production configuration root.
    /// @author kongweiguang
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TemporaryDirectory {
    /// After the testing is completed, delete the temporary fixtures you created. Do not clean any shared directories.
    /// @author kongweiguang
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// It only accepts regular files that have been normalized within the explicit source directory. This prevents external absolute paths from expanding the scope of the file to be read.
/// @author kongweiguang
#[test]
fn source_file_must_canonicalize_inside_explicit_root() {
    let temporary = TemporaryDirectory::new();
    let source_root = temporary.path().join("task-private-source");
    fs::create_dir(&source_root).expect("create source root");
    let allowed = source_root.join("known-hosts.fixture");
    fs::write(&allowed, b"test-only-known-host-data\n").expect("write test fixture");
    let outside = temporary.path().join("outside.fixture");
    fs::write(&outside, b"test-only-outside-data\n").expect("write outside fixture");
    let canonical_root = source_root
        .canonicalize()
        .expect("canonicalize source root");

    assert!(validate_source_file(&allowed, &canonical_root).is_ok());
    assert!(validate_source_file(&outside, &canonical_root).is_err());
}

/// Directly reject requests with parent-level redirects in absolute paths, to prevent invalid inputs from being masked by standardized results.
/// @author kongweiguang
#[test]
fn source_file_rejects_parent_traversal() {
    let temporary = TemporaryDirectory::new();
    let source_root = temporary.path().join("task-private-source");
    fs::create_dir(&source_root).expect("create source root");
    let outside = temporary.path().join("outside.fixture");
    fs::write(&outside, b"test-only-data\n").expect("write outside fixture");
    let traversing_path = source_root.join("..").join("outside.fixture");
    let canonical_root = source_root
        .canonicalize()
        .expect("canonicalize source root");

    assert!(validate_source_file(&traversing_path, &canonical_root).is_err());
}

/// The output check also imposes restrictions on the range of targets, and ensures that runs/files are not overwritten. This ensures that the seeder can retry safely.
/// @author kongweiguang
#[test]
fn output_must_be_new_and_inside_target() {
    let temporary = TemporaryDirectory::new();
    let target_root = temporary.path().join("target");
    let output_parent = target_root.join("acceptance");
    fs::create_dir_all(&output_parent).expect("create isolated target");
    let canonical_target = target_root
        .canonicalize()
        .expect("canonicalize target root");
    let new_run = output_parent.join("new-run");
    let nested_new_file = output_parent
        .join("nested-run")
        .join("config")
        .join("hosts")
        .join("host.toml");
    let existing_run = output_parent.join("existing-run");
    fs::create_dir(&existing_run).expect("create existing run");
    let outside = temporary.path().join("outside-run");

    assert!(validate_output_path(&new_run, &canonical_target).is_ok());
    assert!(validate_output_path(&nested_new_file, &canonical_target).is_ok());
    assert!(validate_output_path(&existing_run, &canonical_target).is_err());
    assert!(validate_output_path(&outside, &canonical_target).is_err());
}

/// The source and destination must not contain any overlapping areas, to prevent the replication process from overwriting the private fixtures associated with the task.
/// @author kongweiguang
#[test]
fn source_and_output_roots_must_not_overlap() {
    let temporary = TemporaryDirectory::new();
    let source_root = temporary.path().join("source");
    let output_root = temporary.path().join("target/acceptance/output");
    let nested_root = source_root.join("child");

    assert!(!paths_overlap(&source_root, &output_root));
    assert!(paths_overlap(&source_root, &nested_root));
}

/// It is not allowed for the output to point to symbolic links within the target directory, or to other directories.
/// @author kongweiguang
#[cfg(unix)]
#[test]
fn output_rejects_symlink_parent() {
    use std::os::unix::fs::symlink;

    let temporary = TemporaryDirectory::new();
    let target_root = temporary.path().join("target");
    let output_parent = target_root.join("acceptance");
    let outside = temporary.path().join("outside");
    fs::create_dir_all(&output_parent).expect("create isolated target");
    fs::create_dir(&outside).expect("create outside directory");
    let alias = output_parent.join("alias");
    symlink(&outside, &alias).expect("create output symlink");
    let canonical_target = target_root
        .canonicalize()
        .expect("canonicalize target root");

    assert!(validate_output_path(&alias.join("new-run"), &canonical_target).is_err());
}

/// Symbolic links refuse to point to files within the source root, even if they do eventually point to such files. This prevents race conditions and ambiguity caused by path aliases.
/// @author kongweiguang
#[cfg(unix)]
#[test]
fn source_file_rejects_symlink_alias() {
    use std::os::unix::fs::symlink;

    let temporary = TemporaryDirectory::new();
    let source_root = temporary.path().join("task-private-source");
    fs::create_dir(&source_root).expect("create source root");
    let original = source_root.join("original.fixture");
    fs::write(&original, b"test-only-data\n").expect("write fixture");
    let alias = source_root.join("alias.fixture");
    symlink(&original, &alias).expect("create test symlink");
    let canonical_root = source_root
        .canonicalize()
        .expect("canonicalize source root");

    assert!(validate_source_file(&alias, &canonical_root).is_err());
}

/// The system links located above the trusted root directory must be allowed. For example, in macOS, directories like /var should be accessible as /private/var.
///
/// This use case adheres to the boundary of "allowing links above the root, while rejecting links
/// below the root". This prevents future misjudgments of system paths as exceeding the boundary.
/// The rejection of links below the root is covered by the corresponding alias use cases.
/// @author kongweiguang
#[cfg(unix)]
#[test]
fn source_file_allows_symlink_above_trusted_root() {
    use std::os::unix::fs::symlink;

    let temporary = TemporaryDirectory::new();
    let real_root = temporary.path().join("real");
    let source_root = real_root.join("task-private-source");
    fs::create_dir_all(&source_root).expect("create source root");
    let allowed = source_root.join("known-hosts.fixture");
    fs::write(&allowed, b"test-only-known-host-data\n").expect("write test fixture");
    let alias = temporary.path().join("alias");
    symlink(&real_root, &alias).expect("create ancestor symlink");
    let canonical_root = source_root
        .canonicalize()
        .expect("canonicalize source root");
    let aliased_path = alias.join("task-private-source/known-hosts.fixture");

    assert!(validate_source_file(&aliased_path, &canonical_root).is_ok());
}
