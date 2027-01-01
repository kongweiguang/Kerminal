//! Relative Include paths resolve against the OpenSSH user directory, not the custom config file directory.
//! @author kongweiguang

#[cfg(unix)]
use super::{Loader, expand_include};
use super::{open_ssh_config_file, preview_blocking};
use std::fs;
use tempfile::tempdir;

/// Isolates the two directory sets to prove a custom config path never changes the resolution root of relative Include.
#[test]
fn relative_include_uses_user_ssh_directory() {
    let root = tempdir().expect("temporary root");
    let ssh = root.path().join("ssh");
    let other = root.path().join("other");
    fs::create_dir(&ssh).expect("ssh dir");
    fs::create_dir(&other).expect("custom dir");
    fs::write(
        ssh.join("nested"),
        "Host alpha\n User alice\n HostName from-ssh.example\n",
    )
    .expect("included file");
    fs::write(
        other.join("nested"),
        "Host alpha\n User alice\n HostName wrong.example\n",
    )
    .expect("unrelated file");
    fs::write(other.join("config"), "Include nested\n").expect("config");
    let preview = preview_blocking(&other.join("config"), &ssh, &[]).expect("preview");
    assert_eq!(preview.candidates.len(), 1);
    assert_eq!(
        preview.candidates[0].entry.endpoint.host,
        "from-ssh.example"
    );
}

/// The opened handle must point inside the root, so even if an upstream caller passes an outside-root path the body is never read.
#[test]
fn include_file_handle_is_checked_before_read() {
    let temp = tempdir().expect("temporary root");
    let root = temp.path().join("ssh");
    fs::create_dir(&root).expect("ssh dir");
    let inside = root.join("inside");
    let outside = temp.path().join("outside");
    fs::write(&inside, "Host safe\n").expect("inside");
    fs::write(&outside, "Host unsafe\n").expect("outside");
    let root = fs::canonicalize(root).expect("canonical root");
    assert!(open_ssh_config_file(&inside, Some(&root)).is_ok());
    assert!(open_ssh_config_file(&outside, Some(&root)).is_err());
}

/// A single preview pins the first Include root; swapping the root symlink afterwards cannot redirect reads to another directory.
#[cfg(unix)]
#[test]
fn include_root_is_pinned_across_symlink_replacement() {
    use std::os::unix::fs::symlink;
    let temp = tempdir().expect("temporary root");
    let first = temp.path().join("first");
    let second = temp.path().join("second");
    let link = temp.path().join("ssh");
    fs::create_dir(&first).expect("first dir");
    fs::create_dir(&second).expect("second dir");
    fs::write(first.join("nested"), "Host safe\n").expect("first include");
    fs::write(second.join("nested"), "Host unsafe\n").expect("second include");
    symlink(&first, &link).expect("root link");
    let mut loader = Loader::default();
    let root = loader.include_root(&link).expect("pin root");
    fs::remove_file(&link).expect("replace root link");
    symlink(&second, &link).expect("replacement root link");
    assert_eq!(loader.include_root(&link).expect("retained root"), root);
    let paths = expand_include("nested", &link, &root).expect("expand under pinned root");
    assert_eq!(
        paths,
        vec![fs::canonicalize(first.join("nested")).expect("first path")]
    );
}

/// When the canonicalized file is replaced by a symlink outside the root, the handle re-check must detect the target before reading.
#[cfg(unix)]
#[test]
fn replaced_include_path_cannot_bypass_open_handle_check() {
    use std::os::unix::fs::symlink;
    let temp = tempdir().expect("temporary root");
    let root = temp.path().join("ssh");
    fs::create_dir(&root).expect("ssh dir");
    let inside = root.join("inside");
    let outside = temp.path().join("outside");
    fs::write(&inside, "Host safe\n").expect("inside");
    fs::write(&outside, "Host unsafe\n").expect("outside");
    let root = fs::canonicalize(root).expect("canonical root");
    let canonical = fs::canonicalize(&inside).expect("canonical include");
    fs::remove_file(&inside).expect("replace inside file");
    symlink(&outside, &inside).expect("external symlink");
    assert!(open_ssh_config_file(&canonical, Some(&root)).is_err());
}
