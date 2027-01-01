//! RDP: Tests related to chunking for remote file downloading, cache replacement, and failure handling.
//!
//! @author kongweiguang

use std::fs;

use ironrdp_cliprdr::pdu::{
    ClipboardFileAttributes, FileContentsFlags, FileContentsResponse, FileDescriptor,
};
use kerminal_infrastructure::connections::rdp_embedded::{
    cliprdr_cache::{ClipboardBatchDirectory, cleanup_empty_session, cleanup_session},
    cliprdr_download::{DOWNLOAD_CHUNK_BYTES, DownloadProgress, RemoteClipboardDownload},
    cliprdr_files::MAX_FILE_BATCH,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// A directory, a file of unknown size, and an empty file are created to simulate the structure of a real remote directory tree.
fn descriptors() -> Vec<FileDescriptor> {
    vec![
        FileDescriptor::new("资料").with_attributes(ClipboardFileAttributes::DIRECTORY),
        FileDescriptor::new("data.bin").with_relative_path("资料"),
        FileDescriptor::new("empty.txt")
            .with_relative_path("资料")
            .with_file_size(0),
    ]
}

/// Standardized the root of the temporary test directory. Eliminated any system-level symbolic links present in the macOS `/var -> /private/var` operating system. Meanwhile, retained the mechanism for preventing link escapes within batches of files.
///
/// @author kongweiguang
fn canonical_temp_root() -> (tempfile::TempDir, std::path::PathBuf) {
    let temp = tempfile::tempdir().expect("temporary root");
    let canonical = fs::canonicalize(temp.path()).unwrap_or_else(|_| temp.path().to_path_buf());
    (temp, canonical)
}

/// After writing the data in a stream of 64 KiB, replace the old batch of data and return to the top-level path. This process is completed entirely before any further actions are taken.
#[test]
fn rdp_cliprdr_download_streams_and_replaces_previous_batch() {
    let (_temp, base) = canonical_temp_root();
    let root = base.join("cache");
    let session = Uuid::new_v4();
    let previous_id = Uuid::new_v4();
    let mut previous =
        ClipboardBatchDirectory::create(&root, session, previous_id).expect("old batch");
    fs::write(previous.path().join("old.txt"), b"old").expect("old file");
    previous.commit().expect("commit old");
    let old_path = previous.path().to_path_buf();
    let mut download = RemoteClipboardDownload::create(
        &root,
        session,
        Uuid::new_v4(),
        &descriptors(),
        None,
        CancellationToken::new(),
    )
    .expect("download");
    let content = (0..(DOWNLOAD_CHUNK_BYTES as usize * 2 + 13))
        .map(|n| (n % 251) as u8)
        .collect::<Vec<_>>();
    let mut stream = 1u32;
    let mut ranges = 0;
    let paths = loop {
        match download.next_step(stream).expect("next") {
            DownloadProgress::Request(request) => {
                assert_eq!(request.index, 1);
                if request.flags == FileContentsFlags::SIZE {
                    download
                        .receive(&FileContentsResponse::new_size_response(
                            stream,
                            content.len() as u64,
                        ))
                        .expect("size");
                } else {
                    ranges += 1;
                    assert!(request.requested_size <= DOWNLOAD_CHUNK_BYTES);
                    let start = request.position as usize;
                    let end = start + request.requested_size as usize;
                    download
                        .receive(&FileContentsResponse::new_data_response(
                            stream,
                            content[start..end].to_vec(),
                        ))
                        .expect("chunk");
                }
                stream += 1;
            }
            DownloadProgress::Complete { count, paths } => {
                assert_eq!(count, 3);
                break paths;
            }
        }
    };
    assert_eq!(ranges, 3);
    assert_eq!(paths.len(), 1);
    assert_eq!(
        fs::read(paths[0].join("data.bin")).expect("downloaded"),
        content
    );
    assert_eq!(fs::read(paths[0].join("empty.txt")).expect("empty"), b"");
    assert!(!old_path.exists());
    cleanup_session(&root, session).expect("shutdown cleanup");
    assert!(!paths[0].exists());
}

/// Oversized `SIZE` or cancellation removes only the new batch; previously succeeded batches remain pasteable.
#[test]
fn rdp_cliprdr_download_rejects_oversize_and_cleans_incomplete_batch() {
    let (_temp, base) = canonical_temp_root();
    let root = base.join("cache");
    let session = Uuid::new_v4();
    let mut old = ClipboardBatchDirectory::create(&root, session, Uuid::new_v4()).expect("old");
    old.commit().expect("commit");
    let old_path = old.path().to_path_buf();
    let batch = Uuid::new_v4();
    let cancel = CancellationToken::new();
    let mut download = RemoteClipboardDownload::create(
        &root,
        session,
        batch,
        &descriptors(),
        None,
        cancel.clone(),
    )
    .expect("download");
    assert!(
        matches!(download.next_step(1).expect("request"), DownloadProgress::Request(request) if request.flags == FileContentsFlags::SIZE)
    );
    assert!(
        download
            .receive(&FileContentsResponse::new_size_response(
                1,
                MAX_FILE_BATCH + 1
            ))
            .is_err()
    );
    download.abort().expect("abort");
    assert!(
        !root
            .join(session.to_string())
            .join(format!("batch-{batch}"))
            .exists()
    );
    assert!(old_path.exists());
    let cancelled_batch = Uuid::new_v4();
    let mut cancelled = RemoteClipboardDownload::create(
        &root,
        session,
        cancelled_batch,
        &descriptors(),
        None,
        cancel.clone(),
    )
    .expect("another");
    assert!(matches!(
        cancelled.next_step(2).expect("size request"),
        DownloadProgress::Request(_)
    ));
    cancelled
        .receive(&FileContentsResponse::new_size_response(2, 4))
        .expect("size");
    assert!(matches!(
        cancelled.next_step(3).expect("range request"),
        DownloadProgress::Request(_)
    ));
    cancelled
        .receive(&FileContentsResponse::new_data_response(3, b"ab".to_vec()))
        .expect("partial chunk");
    cancel.cancel();
    assert!(cancelled.next_step(4).is_err());
    cancelled.abort().expect("cancel cleanup");
    assert!(
        !root
            .join(session.to_string())
            .join(format!("batch-{cancelled_batch}"))
            .exists()
    );
    assert!(old_path.exists());
}

/// If there is no complete batch, the deletable empty sessions can be closed. Completed batches must be retained until the factory shuts down.
#[test]
fn rdp_cliprdr_cache_removes_empty_session_but_keeps_published_batch() {
    let (_temp, base) = canonical_temp_root();
    let root = base.join("cache");
    let empty_session = Uuid::new_v4();
    let mut incomplete =
        ClipboardBatchDirectory::create(&root, empty_session, Uuid::new_v4()).expect("batch");
    incomplete.abort().expect("abort");
    cleanup_empty_session(&root, empty_session).expect("empty cleanup");
    assert!(!root.join(empty_session.to_string()).exists());
    let published_session = Uuid::new_v4();
    let mut published =
        ClipboardBatchDirectory::create(&root, published_session, Uuid::new_v4()).expect("batch");
    published.commit().expect("commit");
    cleanup_empty_session(&root, published_session).expect("retain published");
    assert!(published.path().exists());
}

/// Existing reanalysing points cannot be used to create files outside of the specified batch.
#[test]
fn rdp_cliprdr_download_rejects_linked_parent_directory() {
    let (_temp, base) = canonical_temp_root();
    let root = base.join("cache");
    let outside = base.join("outside");
    fs::create_dir(&outside).expect("outside");
    let session = Uuid::new_v4();
    let batch = Uuid::new_v4();
    let files = vec![
        FileDescriptor::new("escape.txt")
            .with_relative_path("dir")
            .with_file_size(1),
    ];
    let mut download = RemoteClipboardDownload::create(
        &root,
        session,
        batch,
        &files,
        None,
        CancellationToken::new(),
    )
    .expect("download");
    let link = root
        .join(session.to_string())
        .join(format!("batch-{batch}"))
        .join("dir");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, &link).expect("symlink");
    #[cfg(windows)]
    if std::os::windows::fs::symlink_dir(&outside, &link).is_err() {
        let output = std::process::Command::new("cmd.exe")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .output()
            .expect("junction");
        assert!(output.status.success());
    }
    assert!(download.next_step(1).is_err());
    #[cfg(unix)]
    fs::remove_file(&link).expect("remove symlink");
    #[cfg(windows)]
    fs::remove_dir(&link).expect("remove junction");
    download.abort().expect("abort");
    assert!(!outside.join("escape.txt").exists());
}
