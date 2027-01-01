//! Windows install-path eligibility regression; never reads or writes the real user registry.
//!
//! @author kongweiguang

use super::{cleanup_stale_directory, decode_install_directory, installed_binary_matches};

/// Tolerates the quoted paths NSIS actually writes, while rejecting empty values, lone quotes, and incomplete registry values.
#[test]
fn registry_install_path_accepts_only_complete_quoting() {
    let quoted: Vec<_> = "\"C:\\Users\\User Name\\Kerminal\"\0"
        .encode_utf16()
        .collect();
    assert_eq!(
        decode_install_directory(&quoted),
        Some(std::path::PathBuf::from("C:\\Users\\User Name\\Kerminal"))
    );
    for text in ["\0", "\"\0", "\"C:\\Kerminal\0", "C:\\Kerminal\"\0"] {
        assert!(decode_install_directory(&text.encode_utf16().collect::<Vec<_>>()).is_none());
    }
}

/// Only the Kerminal main binary inside the registered directory may update; temporary test EXEs and other directories are always rejected.
#[test]
fn executable_must_match_registered_install_directory() {
    let root = tempfile::tempdir().expect("isolated installation fixture");
    let installed = root.path().join("installed");
    let developer = root.path().join("developer");
    std::fs::create_dir_all(&installed).expect("create installed fixture");
    std::fs::create_dir_all(&developer).expect("create developer fixture");
    assert!(installed_binary_matches(
        &installed.join("kerminal.exe"),
        &installed
    ));
    assert!(!installed_binary_matches(
        &developer.join("kerminal.exe"),
        &installed
    ));
    assert!(!installed_binary_matches(
        &installed.join("other.exe"),
        &installed
    ));
    assert!(!installed_binary_matches(
        &installed.join("kerminal.exe"),
        &root.path().join("missing")
    ));
}

/// Hot-replacement cleanup only deletes regular `.old` files under `.stale` and removes the `.stale` directory once emptied.
///
/// @author kongweiguang
#[test]
fn stale_cleanup_removes_released_old_files_and_empty_directory() {
    let root = tempfile::tempdir().expect("isolated stale cleanup fixture");
    let stale_dir = root.path().join(".stale");
    std::fs::create_dir_all(&stale_dir).expect("create .stale dir");
    let old_mcp = stale_dir.join("kerminal-mcp.exe.0.old");
    let old_plugin = stale_dir.join("kerminal-plugin.exe.1.OLD");
    std::fs::write(&old_mcp, b"old-mcp").expect("write old mcp");
    std::fs::write(&old_plugin, b"old-plugin").expect("write old plugin");

    cleanup_stale_directory(root.path());

    assert!(!old_mcp.exists());
    assert!(!old_plugin.exists());
    assert!(!stale_dir.exists());
}

/// The main-binary staging file is cleaned up together with other releasable files in the same directory; locked `.old` files are skipped without blocking cleanup.
///
/// @author kongweiguang
#[test]
fn stale_cleanup_removes_unlocked_main_and_skips_locked_sibling() {
    use std::os::windows::fs::OpenOptionsExt;

    let root = tempfile::tempdir().expect("isolated stale cleanup fixture");
    let stale_dir = root.path().join(".stale");
    std::fs::create_dir_all(&stale_dir).expect("create .stale dir");
    let old_main = stale_dir.join("kerminal.exe.0.old");
    let locked_old = stale_dir.join("kerminal-mcp.exe.1.old");
    let unlocked_sibling = stale_dir.join("kerminal-plugin.exe.2.old");
    std::fs::write(&old_main, b"old-main").expect("write old main");
    std::fs::write(&locked_old, b"locked-mcp").expect("write locked mcp");
    std::fs::write(&unlocked_sibling, b"old-plugin").expect("write old plugin");
    let locked_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(&locked_old)
        .expect("hold an exclusive Windows file lock");

    cleanup_stale_directory(root.path());

    assert!(!old_main.exists());
    assert!(!unlocked_sibling.exists());
    assert!(locked_old.exists());
    assert!(stale_dir.exists());
    drop(locked_file);
}

/// Non-`.old` files inside `.stale` must not be deleted, and a non-empty `.stale` directory is preserved without error.
///
/// @author kongweiguang
#[test]
fn stale_cleanup_preserves_unrelated_files_in_stale_directory() {
    let root = tempfile::tempdir().expect("isolated stale cleanup fixture");
    let stale_dir = root.path().join(".stale");
    std::fs::create_dir_all(&stale_dir).expect("create .stale dir");
    let old_file = stale_dir.join("kerminal-mcp.exe.0.old");
    let unrelated = stale_dir.join("keep.txt");
    std::fs::write(&old_file, b"old").expect("write old");
    std::fs::write(&unrelated, b"keep").expect("write keep");

    cleanup_stale_directory(root.path());

    assert!(!old_file.exists());
    assert!(unrelated.exists());
    assert!(stale_dir.exists());
}
