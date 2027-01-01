//! Tested the bounded read-write and unknown commit read-back capabilities of the segment transfer file adapter.
//!
//! @author kongweiguang

use std::fs;

use kerminal_application::commands::{SnippetTransferFileConfirmation, SnippetTransferFilePort};
use kerminal_infrastructure::commands::SystemSnippetTransferFileAdapter;
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

/// The reading interface only accepts ordinary UTF-8 files and returns text for previewing existing JSON data.
#[tokio::test]
async fn reads_bounded_utf8_import_file() {
    let directory = tempdir().expect("temporary directory");
    let path = directory.path().join("snippets.json");
    fs::write(&path, br#"{"schemaVersion":1,"snippets":[]}"#).expect("write import file");

    let source = SystemSnippetTransferFileAdapter
        .read_import_file(path, 128, CancellationToken::new())
        .await
        .expect("read import file");

    assert!(source.contains("schemaVersion"));
}

/// Source files that exceed the limit set by the caller will not be fully processed or returned.
#[tokio::test]
async fn rejects_import_file_over_limit() {
    let directory = tempdir().expect("temporary directory");
    let path = directory.path().join("large.json");
    fs::write(&path, b"12345").expect("write import file");

    let result = SystemSnippetTransferFileAdapter
        .read_import_file(path, 4, CancellationToken::new())
        .await;

    assert!(result.is_err());
}

/// After exporting the new file, you can confirm the accuracy of the content by reading it back using the same target.
#[tokio::test]
async fn atomically_creates_export_file() {
    let directory = tempdir().expect("temporary directory");
    let path = directory.path().join("snippets.json");
    let source = r#"{"schemaVersion":1,"snippets":[]}"#.to_owned();

    let receipt = SystemSnippetTransferFileAdapter
        .write_export_file(path.clone(), source.clone(), 128, CancellationToken::new())
        .await
        .expect("write export file");

    assert_eq!(receipt.bytes_written, source.len());
    assert_eq!(
        receipt.confirmation,
        SnippetTransferFileConfirmation::AtomicCommit
    );
    assert_eq!(fs::read_to_string(path).expect("read export file"), source);
}

/// When explicitly choosing an existing ordinary file as the target, use atomic replacement to ensure that no partial copies of the original file remain.
#[tokio::test]
async fn atomically_replaces_existing_export_file() {
    let directory = tempdir().expect("temporary directory");
    let path = directory.path().join("snippets.json");
    fs::write(&path, b"old").expect("write old file");
    let source = r#"{"schemaVersion":1,"snippets":[{"title":"new"}]}"#.to_owned();

    SystemSnippetTransferFileAdapter
        .write_export_file(path.clone(), source.clone(), 128, CancellationToken::new())
        .await
        .expect("replace export file");

    assert_eq!(fs::read_to_string(path).expect("read export file"), source);
}

/// Symbolic links are imported into the target directory without any restrictions. This helps prevent the path selector from being redirected in unintended ways.
#[cfg(unix)]
#[tokio::test]
async fn rejects_import_symlink() {
    use std::os::unix::fs::symlink;

    let directory = tempdir().expect("temporary directory");
    let source = directory.path().join("source.json");
    let link = directory.path().join("link.json");
    fs::write(&source, b"{}").expect("write source");
    symlink(&source, &link).expect("create symlink");

    let result = SystemSnippetTransferFileAdapter
        .read_import_file(link, 128, CancellationToken::new())
        .await;

    assert!(result.is_err());
}
