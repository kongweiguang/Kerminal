//! Path-containment and argument-boundary tests for the configuration directory opener.
//!
//! @author kongweiguang

use std::{fs, path::PathBuf};

use kerminal_application::ConfigurationDirectoryKind;
use tempfile::tempdir;

use super::{
    opener_invocation, resolve_configuration_directory, resolve_session_log_file,
    reveal_file_invocation,
};

/// The recovery entry only resolves existing config roots; it never creates subdirectories or rewrites corrupted configuration.
///
/// @author kongweiguang
#[test]
fn resolves_the_existing_configuration_root_without_writing_children() {
    let root = tempdir().expect("temporary config root");
    let canonical_root = root.path().canonicalize().expect("canonical config root");

    let directory = resolve_configuration_directory(root.path(), ConfigurationDirectoryKind::Root)
        .expect("configuration root");

    assert_eq!(directory, canonical_root);
    assert!(directory.is_dir());
    assert_eq!(
        fs::read_dir(&directory).expect("read root entries").count(),
        0
    );
}

/// When the config root was deleted before the request, opening is refused, keeping the recovery entry read-only and never rebuilding data directories.
///
/// @author kongweiguang
#[test]
fn refuses_to_create_a_missing_configuration_root() {
    let parent = tempdir().expect("temporary parent");
    let missing_root = parent.path().join("removed-config-root");

    assert!(
        resolve_configuration_directory(&missing_root, ConfigurationDirectoryKind::Root).is_err()
    );
    assert!(!missing_root.exists());
}

/// When the config root is replaced by a regular file, the refusal is explicit, avoiding handing a file path to the system file manager.
///
/// @author kongweiguang
#[test]
fn rejects_a_regular_file_as_configuration_root() {
    let parent = tempdir().expect("temporary parent");
    let file_root = parent.path().join("config-root-file");
    fs::write(&file_root, b"preserve").expect("write sentinel file");

    assert!(resolve_configuration_directory(&file_root, ConfigurationDirectoryKind::Root).is_err());
    assert_eq!(
        fs::read(&file_root).expect("read sentinel file"),
        b"preserve"
    );
}

/// First-time opening of the snippets directory only creates the fixed subdirectory under the config root.
#[test]
fn creates_only_the_snippets_child_under_config_root() {
    let root = tempdir().expect("temporary config root");
    let directory =
        resolve_configuration_directory(root.path(), ConfigurationDirectoryKind::Snippets)
            .expect("snippets directory");

    assert_eq!(
        directory,
        root.path().canonicalize().unwrap().join("snippets")
    );
    assert!(directory.is_dir());
}

/// A same-named config path that is a file is refused; user data is never overwritten or converted.
#[test]
fn rejects_a_regular_file_at_the_snippets_directory_path() {
    let root = tempdir().expect("temporary config root");
    fs::write(root.path().join("snippets"), b"preserve").expect("write sentinel file");

    assert!(
        resolve_configuration_directory(root.path(), ConfigurationDirectoryKind::Snippets).is_err()
    );
    assert_eq!(
        fs::read(root.path().join("snippets")).expect("read sentinel file"),
        b"preserve"
    );
}

/// Requests are refused when the config path escapes the data root through a link.
#[cfg(unix)]
#[test]
fn rejects_a_snippets_symlink_that_escapes_config_root() {
    use std::os::unix::fs::symlink;

    let root = tempdir().expect("temporary config root");
    let outside = tempdir().expect("temporary outside root");
    symlink(outside.path(), root.path().join("snippets")).expect("create symlink");

    assert!(
        resolve_configuration_directory(root.path(), ConfigurationDirectoryKind::Snippets).is_err()
    );
}

/// Even when a symlink still points inside the config root, a snippets-directory request must not be redirected to another config type.
#[cfg(unix)]
#[test]
fn rejects_a_snippets_symlink_to_another_in_root_directory() {
    use std::os::unix::fs::symlink;

    let root = tempdir().expect("temporary config root");
    fs::create_dir(root.path().join("hosts")).expect("create hosts directory");
    symlink(root.path().join("hosts"), root.path().join("snippets")).expect("create symlink");

    assert!(
        resolve_configuration_directory(root.path(), ConfigurationDirectoryKind::Snippets).is_err()
    );
}

/// The path is passed as a single OS argument; spaces, quotes, and semicolons never go through shell interpretation.
#[test]
fn opener_receives_the_directory_as_one_unmodified_argument() {
    let path = PathBuf::from(r#"C:\config root\snippets;"#);
    let invocation = opener_invocation(&path).expect("supported OS opener");

    assert_eq!(invocation.arguments.len(), 1);
    assert_eq!(invocation.arguments[0], path.as_os_str());
}

/// Recording-directory resolution automatically creates the fixed `logs/sessions`; file location only accepts single-segment `.log`/`.cast` names and rejects traversal.
///
/// @author kongweiguang
#[test]
fn session_logs_directory_and_reveal_file_enforce_boundaries() {
    let root = tempdir().expect("temporary config root");
    let logs_dir =
        resolve_configuration_directory(root.path(), ConfigurationDirectoryKind::SessionLogs)
            .expect("resolve session logs directory");
    assert!(logs_dir.ends_with(PathBuf::from("logs").join("sessions")));
    assert!(logs_dir.is_dir());

    let log_file = logs_dir.join("session-123-demo.log");
    fs::write(&log_file, "hello").expect("write sample log");
    let resolved = resolve_session_log_file(root.path(), "session-123-demo.log")
        .expect("resolve valid session log file");
    assert_eq!(
        resolved,
        fs::canonicalize(&log_file).expect("canonical log")
    );

    assert!(resolve_session_log_file(root.path(), "../secret.log").is_err());
    assert!(resolve_session_log_file(root.path(), "nested/session.log").is_err());
    assert!(resolve_session_log_file(root.path(), "notes.txt").is_err());

    let reveal = reveal_file_invocation(&resolved).expect("supported OS file revealer");
    assert!(!reveal.arguments.is_empty());
}
