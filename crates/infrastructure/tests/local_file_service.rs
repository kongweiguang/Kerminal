//! Upload source type check regression tests for the local file service.
//!
//! @author kongweiguang

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use kerminal_application::{
    AppResult,
    files::{FileAccessProvider, FileService},
};
use kerminal_domain::files::{FileEndpoint, FileEntryKind};
use kerminal_infrastructure::files::{JsonFileBookmarkRepository, LocalFileProvider};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct TestDirectory(PathBuf);

impl TestDirectory {
    /// Each test uses its own random directory and only cleans up its own temporary data on Drop.
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("kerminal-file-service-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).expect("create isolated test directory");
        Self(path)
    }
}

impl Drop for TestDirectory {
    /// Ensures that even when a test fails early, only the temporary directory created by this test is reclaimed.
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Composes the real local metadata provider, borrowing the minimal path interface and confining bookmarks to the test root directory.
///
/// @author kongweiguang
fn file_service(root: &Path) -> AppResult<FileService> {
    FileService::new(
        vec![Arc::new(LocalFileProvider)],
        Arc::new(JsonFileBookmarkRepository::new(root.join("config"))),
    )
}

/// Directory enumeration reports dotfile hidden status through real metadata, instead of letting the Files UI guess from names.
///
/// @author kongweiguang
#[tokio::test]
async fn local_directory_listing_marks_dotfiles_hidden() -> AppResult<()> {
    let root = TestDirectory::new();
    fs::write(root.0.join(".hidden"), b"hidden").expect("write hidden fixture");
    fs::write(root.0.join("visible.txt"), b"visible").expect("write visible fixture");

    let listing = LocalFileProvider
        .list_directory(
            CancellationToken::new(),
            FileEndpoint::Local {
                path: root.0.clone(),
            },
        )
        .await?;

    let hidden = listing
        .entries
        .iter()
        .find(|entry| entry.name == ".hidden")
        .expect("hidden fixture is listed");
    let visible = listing
        .entries
        .iter()
        .find(|entry| entry.name == "visible.txt")
        .expect("visible fixture is listed");
    assert!(hidden.is_hidden);
    assert!(!visible.is_hidden);
    Ok(())
}

/// The Windows hidden attribute must be preserved independently of dotfile naming; the test only modifies temporary files it created.
///
/// @author kongweiguang
#[cfg(windows)]
#[tokio::test]
async fn local_directory_listing_reads_windows_hidden_attribute() -> AppResult<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_HIDDEN, SetFileAttributesW};

    let root = TestDirectory::new();
    let path = root.0.join("windows-hidden.txt");
    fs::write(&path, b"hidden by attribute").expect("write hidden fixture");
    let path_wide = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    // SAFETY: path_wide is NUL-terminated and remains alive for the synchronous Win32 call.
    let updated = unsafe { SetFileAttributesW(path_wide.as_ptr(), FILE_ATTRIBUTE_HIDDEN) };
    assert_ne!(
        updated, 0,
        "set the hidden attribute on the isolated fixture"
    );

    let listing = LocalFileProvider
        .list_directory(
            CancellationToken::new(),
            FileEndpoint::Local {
                path: root.0.clone(),
            },
        )
        .await?;
    let entry = listing
        .entries
        .iter()
        .find(|entry| entry.name == "windows-hidden.txt")
        .expect("hidden fixture is listed");

    assert!(entry.is_hidden);
    Ok(())
}

/// Returns real entry types through the application port, ensuring file/directory upload decisions are not made by the UI reading the disk.
#[tokio::test]
async fn inspect_local_transfer_source_returns_file_and_directory_kinds() -> AppResult<()> {
    let root = TestDirectory::new();
    let file = root.0.join("payload.txt");
    let directory = root.0.join("folder");
    fs::write(&file, b"payload").expect("write isolated fixture");
    fs::create_dir(&directory).expect("create isolated fixture directory");
    let service = file_service(&root.0)?;

    let file_entry = service
        .inspect_local_transfer_source(CancellationToken::new(), file)
        .await?;
    let directory_entry = service
        .inspect_local_transfer_source(CancellationToken::new(), directory)
        .await?;

    assert_eq!(file_entry.kind, FileEntryKind::File);
    assert_eq!(directory_entry.kind, FileEntryKind::Directory);
    Ok(())
}

/// A nonexistent source returns through the application error channel and must not be silently skipped by the upload UI.
#[tokio::test]
async fn inspect_local_transfer_source_reports_missing_path() -> AppResult<()> {
    let root = TestDirectory::new();
    let service = file_service(&root.0)?;
    let missing = root.0.join("missing.txt");

    let error = service
        .inspect_local_transfer_source(CancellationToken::new(), missing)
        .await
        .expect_err("missing upload source must be visible");

    assert_eq!(
        error.public_code(),
        kerminal_application::PublicErrorCode::NotFound
    );
    Ok(())
}

/// Symlinks keep their own entry type, letting callers refuse to follow links for upload.
#[cfg(unix)]
#[tokio::test]
async fn inspect_local_transfer_source_preserves_symlink_identity() -> AppResult<()> {
    use std::os::unix::fs::symlink;

    let root = TestDirectory::new();
    let target = root.0.join("target.txt");
    let link = root.0.join("link.txt");
    fs::write(&target, b"payload").expect("write isolated fixture");
    symlink(&target, &link).expect("create isolated symlink fixture");
    let service = file_service(&root.0)?;

    let entry = service
        .inspect_local_transfer_source(CancellationToken::new(), link)
        .await?;

    assert_eq!(entry.kind, FileEntryKind::Symlink);
    Ok(())
}
