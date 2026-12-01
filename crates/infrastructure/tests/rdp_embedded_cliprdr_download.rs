//! RDP 远端文件下载的分块、缓存替换和失败清理测试。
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

/// 构造一个目录、未知大小文件和空文件，模拟真实远端目录树。
fn descriptors() -> Vec<FileDescriptor> {
    vec![
        FileDescriptor::new("资料").with_attributes(ClipboardFileAttributes::DIRECTORY),
        FileDescriptor::new("data.bin").with_relative_path("资料"),
        FileDescriptor::new("empty.txt")
            .with_relative_path("资料")
            .with_file_size(0),
    ]
}

/// 规范化测试临时目录根，消除 macOS `/var -> /private/var` 系统级符号链接干扰，同时保留批次内防链接逃逸校验。
///
/// @author kongweiguang
fn canonical_temp_root() -> (tempfile::TempDir, std::path::PathBuf) {
    let temp = tempfile::tempdir().expect("temporary root");
    let canonical = fs::canonicalize(temp.path()).unwrap_or_else(|_| temp.path().to_path_buf());
    (temp, canonical)
}

/// SIZE 后按 64 KiB 流式写入，全部完成后才替换旧批次和返回顶层路径。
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

/// 超大 SIZE 或取消只移除新批次，之前成功的批次保持可粘贴。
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

/// 没有完整批次时关闭可删除空会话；已完成批次必须保留至工厂关闭。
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

/// 已存在的重解析点不能将远端文件创建到批次之外。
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
