//! Session-isolated RDP clipboard cache directories and controlled cleanup.
//!
//! @author kongweiguang

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use kerminal_application::{AppError, AppResult};
use uuid::Uuid;

/// The cache is separated from the user's original files. This allows sessions to continue being pasted even after the session ends, until the factory shuts down.
///
/// First, standardize the temporary system directories (remove system-level symbolic links like
/// `/var -> private/var` in macOS). This prevents layer-by-layer directory linking checks from
/// mistakenly marking the root directory as insecure on macOS.
///
/// @author kongweiguang
pub fn clipboard_cache_root() -> PathBuf {
    let base = std::env::temp_dir();
    let canonical = fs::canonicalize(&base).unwrap_or(base);
    canonical.join("Kerminal").join("rdp-clipboard")
}

/// It specifies the longest existing ancestor directory of the absolute cache root, which is
/// provided explicitly by the caller. This helps to avoid misjudgments caused by system-level
/// symbolic links such as macOS`/var`/`/tmp`. Additionally, it prevents rejection when the cache
/// root already exists and is a link itself.
///
/// @author kongweiguang
pub fn normalize_cache_root(root: PathBuf) -> AppResult<PathBuf> {
    if !root.is_absolute() {
        return Err(AppError::invalid("RDP 剪贴板缓存根必须为绝对路径"));
    }
    match fs::symlink_metadata(&root) {
        Ok(metadata) => {
            if is_link_path(&root, &metadata) || !metadata.is_dir() {
                return Err(invalid());
            }
            return fs::canonicalize(&root).map_err(|error| {
                AppError::infrastructure_with_source("规范化 RDP 剪贴板缓存目录失败", error)
            });
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(AppError::infrastructure_with_source(
                "读取 RDP 剪贴板缓存目录失败",
                error,
            ));
        }
    }
    let mut existing = root.as_path();
    let mut missing = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            return Ok(root);
        };
        missing.push(name.to_os_string());
        let Some(parent) = existing.parent() else {
            return Ok(root);
        };
        existing = parent;
    }
    let mut normalized = fs::canonicalize(existing).map_err(|error| {
        AppError::infrastructure_with_source("规范化 RDP 剪贴板缓存父目录失败", error)
    })?;
    for part in missing.into_iter().rev() {
        normalized.push(part);
    }
    Ok(normalized)
}

/// The batch only holds the directories created during this process. If there are any failures, the incomplete files can be safely deleted.
pub struct ClipboardBatchDirectory {
    session: PathBuf,
    batch: PathBuf,
    committed: bool,
}

impl ClipboardBatchDirectory {
    /// Each layer must have its own denial-of-link and Windows redirection points. Batch directories must be created exclusively for each layer.
    pub fn create(root: &Path, session_id: Uuid, batch_id: Uuid) -> AppResult<Self> {
        ensure_directory_chain(root)?;
        let session = root.join(session_id.to_string());
        ensure_directory(&session)?;
        let batch = session.join(format!("batch-{batch_id}"));
        fs::create_dir(&batch).map_err(|error| {
            AppError::infrastructure_with_source("创建 RDP 剪贴板缓存失败", error)
        })?;
        Ok(Self {
            session,
            batch,
            committed: false,
        })
    }

    /// Return to the exclusive batch root directory. The path is generated based on the local UUID, and does not include any remote names.
    pub fn path(&self) -> &Path {
        &self.batch
    }

    /// Only after all files are completed will the old batches of the same session be cleaned up, to avoid destroying data that can still be pasted in advance.
    pub fn commit(&mut self) -> AppResult<()> {
        for entry in fs::read_dir(&self.session).map_err(|error| {
            AppError::infrastructure_with_source("读取 RDP 剪贴板缓存失败", error)
        })? {
            let entry = entry.map_err(|error| {
                AppError::infrastructure_with_source("读取 RDP 剪贴板缓存失败", error)
            })?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let Some(id) = name.strip_prefix("batch-") else {
                continue;
            };
            if Uuid::parse_str(id).is_err() || entry.path() == self.batch {
                continue;
            }
            remove_directory(&entry.path())?;
        }
        self.committed = true;
        Ok(())
    }

    /// When the completed data has not been released and the cancelation is performed, this batch will be revoked without affecting other session directories.
    pub fn discard(&mut self) -> AppResult<()> {
        remove_directory(&self.batch)?;
        self.committed = true;
        Ok(())
    }

    /// When termination occurs, only those batches that have not been submitted yet are cleared. Any errors should be reported by the party that initiated the termination process.
    pub fn abort(&mut self) -> AppResult<()> {
        if !self.committed {
            remove_directory(&self.batch)?;
            self.committed = true;
        }
        Ok(())
    }
}

impl Drop for ClipboardBatchDirectory {
    /// Abnormal discards still attempt to reclaim unsubmitted batches. Failed cleanup records are only logged as warnings, without outputting the path.
    fn drop(&mut self) {
        if !self.committed
            && let Err(error) = remove_directory(&self.batch)
        {
            tracing::warn!(error = %error.public_message(), "RDP 剪贴板临时批次清理失败");
        }
    }
}

/// Session(s) that have not been published in any complete batches can be removed from the empty directories when the system is shut down. Sessions that have already been published will remain in the factory until the system is shut down.
pub fn cleanup_empty_session(root: &Path, session_id: Uuid) -> AppResult<()> {
    let path = root.join(session_id.to_string());
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(AppError::infrastructure_with_source(
                "读取 RDP 剪贴板缓存失败",
                error,
            ));
        }
        Ok(metadata) if is_link_path(&path, &metadata) || !metadata.is_dir() => {
            return Err(invalid());
        }
        Ok(_) => {}
    }
    ensure_existing_chain(root)?;
    match fs::remove_dir(&path) {
        Ok(()) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(AppError::infrastructure_with_source(
            "清理 RDP 剪贴板空会话失败",
            error,
        )),
    }
}

/// When exiting, delete the directory using the precise session UUID. If the final component becomes a link, it will be rejected.
pub fn cleanup_session(root: &Path, session_id: Uuid) -> AppResult<()> {
    let path = root.join(session_id.to_string());
    match fs::symlink_metadata(root) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(AppError::infrastructure_with_source(
                "读取 RDP 剪贴板缓存失败",
                error,
            ));
        }
        Ok(_) => {}
    }
    ensure_existing_chain(root)?;
    remove_directory(&path)
}

/// Check the existing directories layer by layer to ensure that links or redirection points in the cache root do not lead to incorrect locations.
fn ensure_directory_chain(path: &Path) -> AppResult<()> {
    if !path.is_absolute() {
        return Err(invalid());
    }
    let components = path.ancestors().collect::<Vec<_>>();
    for directory in components.into_iter().rev() {
        ensure_directory(directory)?;
    }
    Ok(())
}

/// When cleaning paths, only checks are performed instead of creating sub directories. This prevents failed cleanup operations from creating new files.
pub(super) fn ensure_existing_chain(path: &Path) -> AppResult<()> {
    if !path.is_absolute() {
        return Err(invalid());
    }
    for directory in path.ancestors() {
        let metadata = fs::symlink_metadata(directory).map_err(|error| {
            AppError::infrastructure_with_source("读取 RDP 剪贴板缓存失败", error)
        })?;
        if is_link_path(directory, &metadata) || !metadata.is_dir() {
            return Err(invalid());
        }
    }
    Ok(())
}

/// Only the relative paths under the trusted root directory are checked for the presence of
/// symbolic links or name resolution points. This helps prevent legitimate users from being denied
/// access to files due to `/var`/`/tmp` in macOS, or OneDrive ancestor directories in Windows.
///
/// @author kongweiguang
pub(super) fn ensure_existing_chain_under(base: &Path, path: &Path) -> AppResult<()> {
    if !base.is_absolute() || !path.is_absolute() {
        return Err(invalid());
    }
    let relative = path.strip_prefix(base).map_err(|_| invalid())?;
    let mut current = base.to_path_buf();
    for component in relative.components() {
        current.push(component);
        let metadata = fs::symlink_metadata(&current).map_err(|error| {
            AppError::infrastructure_with_source("读取 RDP 剪贴板目录失败", error)
        })?;
        if is_link_path(&current, &metadata) || !metadata.is_dir() {
            return Err(invalid());
        }
    }
    Ok(())
}

/// Both the existing paths and those newly created paths need to be checked for their types. Directory links cannot be used as safe directories.
pub(super) fn ensure_directory(path: &Path) -> AppResult<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if is_link_path(path, &metadata) || !metadata.is_dir() {
                return Err(invalid());
            }
            return Ok(());
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(AppError::infrastructure_with_source(
                "读取 RDP 剪贴板目录失败",
                error,
            ));
        }
    }
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(AppError::infrastructure_with_source(
                "创建 RDP 剪贴板目录失败",
                error,
            ));
        }
    }
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| AppError::infrastructure_with_source("读取 RDP 剪贴板目录失败", error))?;
    if is_link_path(path, &metadata) || !metadata.is_dir() {
        return Err(invalid());
    }
    Ok(())
}

/// Determine whether the given path and its `symlink_metadata` are symbolic links or directory redirections (name redirection points).
///
/// On Windows, based on the official WinNT `IsReparseTagNameSurrogate(tag)` (bit 29 =
/// `0x2000_0000`), symbolic links/Junction/Mount Points can be accurately distinguished from
/// OneDrive Cloud placeholders and other non-redirective filters. When the tag cannot be read,
/// `true` is returned conservatively (fail-closed).
///
/// @author kongweiguang
pub(super) fn is_link_path(path: &Path, metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
            return false;
        }
        match windows_reparse_tag(path) {
            Some(tag) => is_windows_name_surrogate_tag(tag),
            None => true,
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// Based on the WinNT `IsReparseTagNameSurrogate` rules, it is determined whether the redirection
/// of URLs occurs. Only path checks are performed under Windows to prevent dead_code situations
/// from occurring during non-Windows testing scenarios.
///
/// @author kongweiguang
#[cfg(windows)]
pub(super) fn is_windows_name_surrogate_tag(tag: u32) -> bool {
    (tag & 0x2000_0000) != 0
}

#[cfg(windows)]
fn windows_reparse_tag(path: &Path) -> Option<u32> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        Foundation::{HANDLE, INVALID_HANDLE_VALUE},
        Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW},
    };

    /// The RAII wrapper `FindFirstFileW` returns a search handle, ensuring that `FindClose` will also be called when it is returned in advance.
    struct FindHandle(HANDLE);

    impl Drop for FindHandle {
        /// Release the valid search handle paired with `FindFirstFileW`, to prevent handle leaks caused by premature path checks.
        fn drop(&mut self) {
            if self.0 != INVALID_HANDLE_VALUE && !self.0.is_null() {
                // SAFETY: `FindHandle` is only constructed by successful `FindFirstFileW` operations. The handle is valid and released only once.
                unsafe {
                    FindClose(self.0);
                }
            }
        }
    }

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.is_empty() || wide.contains(&0) {
        return None;
    }
    const BACKSLASH: u16 = b'\\' as u16;
    const SLASH: u16 = b'/' as u16;
    const COLON: u16 = b':' as u16;
    while wide.len() > 1 && matches!(wide.last(), Some(&BACKSLASH | &SLASH)) {
        if wide.len() == 3 && wide[1] == COLON {
            return Some(0);
        }
        wide.pop();
    }
    if wide.len() == 2 && wide[1] == COLON {
        return Some(0);
    }
    wide.push(0);
    // SECURITY: `WIN32_FIND_DATAW` is a pure C POD structure. The all-zero mode is valid, and the data is then fully written by `FindFirstFileW`.
    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    // SECURITY: `wide` refers to a UTF-16 buffer that ends with NUL characters and remains alive during the call. `data` points to a valid, writable structure.
    let handle = unsafe { FindFirstFileW(wide.as_ptr(), &mut data) };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return None;
    }
    let _guard = FindHandle(handle);
    // If the object becomes non-reparable between two consecutive metadata reads, it should be considered unreliable and should not be used for reading the value `dwReserved0`. This helps prevent the reading of meaningless data.
    if data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        return None;
    }
    Some(data.dwReserved0)
}

/// Only the current directory is removed; the final path will still remain as a link.
fn remove_directory(path: &Path) -> AppResult<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(AppError::infrastructure_with_source(
                "读取 RDP 剪贴板缓存失败",
                error,
            ));
        }
        Ok(metadata) if is_link_path(path, &metadata) || !metadata.is_dir() => {
            return Err(invalid());
        }
        Ok(_) => {}
    }
    let parent = path.parent().ok_or_else(invalid)?;
    ensure_existing_chain(parent)?;
    fs::remove_dir_all(path)
        .map_err(|error| AppError::infrastructure_with_source("清理 RDP 剪贴板缓存失败", error))
}

/// Both “cleanup failure” and “invalid path” scenarios utilize a fixed context that does not contain any input data.
fn invalid() -> AppError {
    AppError::invalid("RDP 剪贴板缓存目录不安全")
}
