//! Pure protocol tests involving reading of RDP files and determining their scope.
//!
//! @author kongweiguang

use std::fs;

use ironrdp_cliprdr::pdu::{
    ClipboardFileAttributes, FileContentsFlags, FileContentsRequest, FormatDataResponse,
    PackedFileList,
};
use kerminal_infrastructure::connections::rdp_embedded::cliprdr_files::{
    MAX_FILE_RANGE, collect_local_files, read_local_file, validate_remote_name,
};
use tokio_util::sync::CancellationToken;

/// The order of the original files is consistent with that of PackedFileList. Range requests are read from the specified offset.
#[test]
fn rdp_cliprdr_file_tree_and_range_requests() {
    let root = tempfile::tempdir().expect("temp");
    let folder = root.path().join("资料");
    fs::create_dir_all(folder.join("嵌套")).expect("mkdir");
    fs::write(folder.join("嵌套").join("test.txt"), b"abcdef").expect("write");
    let cancel = CancellationToken::new();
    let entries = collect_local_files(std::slice::from_ref(&folder), &cancel).expect("collect");
    assert_eq!(entries.len(), 3);
    assert!(
        entries[0]
            .descriptor
            .attributes
            .expect("attributes")
            .contains(ClipboardFileAttributes::DIRECTORY)
    );
    assert_eq!(
        entries[2].descriptor.relative_path.as_deref(),
        Some("资料\\嵌套")
    );
    let descriptors = PackedFileList {
        files: entries
            .iter()
            .map(|entry| entry.descriptor.clone())
            .collect(),
    };
    let packed = FormatDataResponse::new_file_list(&descriptors)
        .expect("encode")
        .to_file_list()
        .expect("decode");
    assert_eq!(packed.files.len(), entries.len());
    assert_eq!(packed.files[2].name, "资料\\嵌套\\test.txt");
    let mut request = FileContentsRequest {
        stream_id: 7,
        index: 2,
        flags: FileContentsFlags::SIZE,
        position: 0,
        requested_size: 8,
        data_id: None,
    };
    assert_eq!(
        read_local_file(&entries, &request, &cancel)
            .expect("size")
            .data_as_size()
            .expect("u64"),
        6
    );
    request.flags = FileContentsFlags::RANGE;
    request.position = 2;
    request.requested_size = 3;
    assert_eq!(
        read_local_file(&entries, &request, &cancel)
            .expect("range")
            .data(),
        b"cde"
    );
    request.requested_size = MAX_FILE_RANGE + 1;
    assert!(read_local_file(&entries, &request, &cancel).is_err());
    cancel.cancel();
    assert!(read_local_file(&entries, &request, &cancel).is_err());
}

/// After scanning, if the parent directory is replaced with a link, range reading cannot be applied to files other than those in the snapshot.
#[test]
fn rdp_cliprdr_local_range_rejects_replaced_parent_junction() {
    let root = tempfile::tempdir().expect("temp");
    let folder = root.path().join("source");
    let child = folder.join("child");
    let outside = root.path().join("outside");
    fs::create_dir_all(&child).expect("child");
    fs::create_dir(&outside).expect("outside");
    fs::write(child.join("data.txt"), b"safe").expect("source file");
    fs::write(outside.join("data.txt"), b"leak").expect("outside file");
    let cancel = CancellationToken::new();
    let entries = collect_local_files(std::slice::from_ref(&folder), &cancel).expect("scan");
    fs::rename(&child, folder.join("saved")).expect("move child");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, &child).expect("symlink");
    #[cfg(windows)]
    if std::os::windows::fs::symlink_dir(&outside, &child).is_err() {
        let output = std::process::Command::new("cmd.exe")
            .args(["/C", "mklink", "/J"])
            .arg(&child)
            .arg(&outside)
            .output()
            .expect("junction");
        assert!(output.status.success());
    }
    let request = FileContentsRequest {
        stream_id: 1,
        index: 2,
        flags: FileContentsFlags::RANGE,
        position: 0,
        requested_size: 4,
        data_id: None,
    };
    let result = read_local_file(&entries, &request, &cancel);
    #[cfg(unix)]
    fs::remove_file(&child).expect("remove symlink");
    #[cfg(windows)]
    fs::remove_dir(&child).expect("remove junction");
    assert!(result.is_err());
    assert_eq!(
        fs::read(outside.join("data.txt")).expect("outside"),
        b"leak"
    );
}

/// Windows device names, absolute paths, and traversal operations must be prohibited on any host platform.
#[test]
fn rdp_cliprdr_rejects_dangerous_remote_names() {
    for name in [
        "../evil.txt",
        "C:\\evil",
        "\\abs",
        "CON.txt",
        "CON .txt",
        "LPT1  .log",
        "a/../b",
        "dir\\LPT1.log",
        "dir\\name.",
        "foo:bar",
        "dir//file",
    ] {
        assert!(validate_remote_name(name).is_err(), "accepted {name:?}");
    }
    assert_eq!(
        validate_remote_name("中文\\nested.txt").expect("safe"),
        std::path::PathBuf::from("中文").join("nested.txt")
    );
}

/// Cyclic links cannot trigger recursive scans. In Windows systems with unsigned link permissions, directory links are used to verify reparse points.
#[test]
fn rdp_cliprdr_rejects_symlink_loops() {
    let root = tempfile::tempdir().expect("temp");
    let folder = root.path().join("folder");
    let link = folder.join("loop");
    fs::create_dir(&folder).expect("mkdir");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&folder, &link).expect("symlink");
    #[cfg(windows)]
    if std::os::windows::fs::symlink_dir(&folder, &link).is_err() {
        // Regular accounts can also be used to create junctions, ensuring that tests are not silently skipped due to lack of necessary privileges.
        let output = std::process::Command::new("cmd.exe")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&folder)
            .output()
            .expect("create junction");
        assert!(output.status.success(), "junction creation failed");
    }
    let result = collect_local_files(&[folder], &CancellationToken::new());
    #[cfg(unix)]
    fs::remove_file(&link).expect("remove symlink");
    #[cfg(windows)]
    fs::remove_dir(&link).expect("remove junction or symlink");
    assert!(result.is_err());
}
