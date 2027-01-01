//! The layout of single directories for external plugins, directory tree fingerprints, and the 5-step convergent path primitive.
//!
//! This module does not maintain complex multi-stage migration logs. During initialization,
//! idempotent convergence is achieved through the fixed sequence of operations and cleanup
//! performed by `.staging/`, `.trash/`, `.pending/<id>`, and `.pending/<id>.remove`. Path safety
//! remains strictly enforced: all operations reject symbolic links, renames, and hard links.
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
};

use kerminal_domain::plugins::{PluginFingerprint, PluginId};
use sha2::{Digest, Sha256};

use kerminal_storage::storage::{AtomicCommitError, CommitMode, commit_staged_file};

pub const PLUGINS_DIRECTORY: &str = "plugins";
pub const DATA_DIRECTORY: &str = "data";
pub const LOGS_DIRECTORY: &str = "logs";
/// The directory client stores the download cache under the plugin root directory. It isn’t
/// considered part of the plugin materials, but the pre-check must use the same directory name as
/// that used by the client side. Otherwise, the product-generated cache might be misidentified as
/// an unknown external resource.
pub const CATALOG_CACHE_DIRECTORY: &str = "catalog-cache";
pub const STAGING_DIRECTORY: &str = ".staging";
pub const TRASH_DIRECTORY: &str = ".trash";
pub const PENDING_DIRECTORY: &str = ".pending";
pub const REMOVE_SUFFIX: &str = ".remove";
pub const STATE_FILE: &str = "state.toml";
pub const LEGACY_STATE_JSON_FILE: &str = "state.json";
pub const BOOT_MARKER_FILE: &str = ".boot.toml";
/// Once the summary algorithm is released, its semantics cannot be changed. The upgrade rules require a change in the prefix, ensuring that old records no longer match the new ones.
pub const FINGERPRINT_ALGORITHM: &str = "v1";

const MAX_FINGERPRINT_BYTES: u64 = 64 * 1024 * 1024;

/// The layout error distinguishes between "confirmed incomplete" and "result unknown"; path security failures are uniformly resolved to `Unsafe`.
///
/// @author kongweiguang
#[derive(Debug)]
pub enum LayoutError {
    Io(io::Error),
    Unsafe(&'static str),
    Missing(&'static str),
    Conflict(&'static str),
    Fingerprint(io::Error),
    OutcomeUnknown {
        operation_id: String,
        source: io::Error,
    },
}

impl std::fmt::Display for LayoutError {
    /// Do not expose the absolute path to the interface; only fixed categories should be retained.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(_) => formatter.write_str("插件布局读写失败"),
            Self::Unsafe(reason) | Self::Conflict(reason) => formatter.write_str(reason),
            Self::Missing(reason) => formatter.write_str(reason),
            Self::Fingerprint(_) => formatter.write_str("插件目录内容无法安全摘要"),
            Self::OutcomeUnknown { .. } => formatter.write_str("插件目录变更结果未知"),
        }
    }
}

impl std::error::Error for LayoutError {
    /// Keep the underlying errors for internal diagnosis purposes, without displaying them through the display interface.
    ///
    /// @author kongweiguang
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) | Self::Fingerprint(error) => Some(error),
            Self::OutcomeUnknown { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<io::Error> for LayoutError {
    /// In general, failed IO operations are considered to be incomplete by default. The caller should recheck the results after renaming/deleting the boundaries involved.
    ///
    /// @author kongweiguang
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// The plugin root directory, package directories, and private data are all kept at the same level. The plugin’s identity only occupies one segment of the path structure.
pub fn plugin_root(root: &Path) -> PathBuf {
    root.join(PLUGINS_DIRECTORY)
}

/// `plugins/<id>` is the only active version directory. When updated, the entire directory will be replaced.
pub fn package_directory(root: &Path, id: &PluginId) -> PathBuf {
    plugin_root(root).join(id.storage_segment())
}

/// The data directory is independent of the package directory. Updates and unmounts do not replace the user data by default.
pub fn data_directory(root: &Path, id: &PluginId) -> PathBuf {
    plugin_root(root)
        .join(DATA_DIRECTORY)
        .join(id.storage_segment())
}

/// The log directory is shared by all plugins, and is not concatenated based on the identities of individual plugins.
pub fn log_directory(root: &Path) -> PathBuf {
    plugin_root(root).join(LOGS_DIRECTORY)
}

/// Authoritative status file path `plugins/state.toml`.
///
/// @author kongweiguang
pub fn state_path(root: &Path) -> PathBuf {
    plugin_root(root).join(STATE_FILE)
}

/// For the old version of v2, the JSON status path is `plugins/state.json`. This path is used only during smooth local upgrades.
///
/// @author kongweiguang
pub fn legacy_state_json_path(root: &Path) -> PathBuf {
    plugin_root(root).join(LEGACY_STATE_JSON_FILE)
}

/// The file path for the crash detection markers during the startup phase is `plugins/.boot.toml`. These markers are stored separately from `state.toml`.
///
/// @author kongweiguang
pub fn boot_marker_path(root: &Path) -> PathBuf {
    plugin_root(root).join(BOOT_MARKER_FILE)
}

/// Root directory is temporarily stored as `plugins/.staging`.
///
/// @author kongweiguang
pub fn staging_root(root: &Path) -> PathBuf {
    plugin_root(root).join(STAGING_DIRECTORY)
}

/// Each time a file is downloaded or unpacked, a separate temporary directory with a unique UUID is created. This ensures that any remaining unprocessed files can be easily cleaned up at the end of the process.
///
/// @author kongweiguang
pub fn staging_directory(root: &Path, operation_id: &str) -> Result<PathBuf, LayoutError> {
    let operation_id = validate_uuid_segment(operation_id)?;
    Ok(staging_root(root).join(operation_id))
}

/// The root directory of the reclaim area `plugins/.trash` is used as a temporary storage for replacing the old activated directory.
///
/// @author kongweiguang
pub fn trash_root(root: &Path) -> PathBuf {
    plugin_root(root).join(TRASH_DIRECTORY)
}

/// Derive reclaim slots based on the plugin identity and operation UUID, to avoid conflicts with multiple instances of the same ID.
///
/// @author kongweiguang
pub fn trash_directory(
    root: &Path,
    id: &PluginId,
    operation_id: &str,
) -> Result<PathBuf, LayoutError> {
    let operation_id = validate_uuid_segment(operation_id)?;
    Ok(trash_root(root).join(format!("{}-{operation_id}", id.storage_segment())))
}

/// The changes that will take effect are listed in the `plugins/.pending` directory.
///
/// @author kongweiguang
pub fn pending_root(root: &Path) -> PathBuf {
    plugin_root(root).join(PENDING_DIRECTORY)
}

/// Directory containing packages that need to be installed/or updated `plugins/.pending/<id>`.
///
/// @author kongweiguang
pub fn pending_package_directory(root: &Path, id: &PluginId) -> PathBuf {
    pending_root(root).join(id.storage_segment())
}

/// The file `plugins/.pending/<id>.remove` needs to be unmounted.
///
/// @author kongweiguang
pub fn pending_remove_marker(root: &Path, id: &PluginId) -> PathBuf {
    pending_root(root).join(format!("{}{REMOVE_SUFFIX}", id.storage_segment()))
}

/// Step 1: Clean up the remaining directories related to `.staging/`; keep the links/resolvers active, and report that the cleanup is not complete.
///
/// @author kongweiguang
pub fn cleanup_staging(root: &Path) -> Result<bool, LayoutError> {
    cleanup_directory_contents(&staging_root(root))
}

/// Execute steps 2 and 3 to clean up: remove the `.trash/` residual directories; security rules remain the same as for `.staging/`.
///
/// @author kongweiguang
pub fn cleanup_trash(root: &Path) -> Result<bool, LayoutError> {
    cleanup_directory_contents(&trash_root(root))
}

/// The idempotent operation reclaims the controlled temporary storage/directory and all its internal ordinary items; links and objects of unknown types are rejected.
///
/// @author kongweiguang
pub fn cleanup_directory_contents(directory: &Path) -> Result<bool, LayoutError> {
    let metadata = match fs::symlink_metadata(directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(LayoutError::Io(error)),
    };
    if !metadata.is_dir() || !safe_metadata(&metadata) {
        return Ok(false);
    }
    let mut complete = true;
    for entry in fs::read_dir(directory)? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        if metadata.is_dir() && safe_metadata(&metadata) {
            if remove_tree_verified(&path).is_err() {
                complete = false;
            }
        } else if metadata.is_file() && safe_metadata(&metadata) {
            if fs::remove_file(&path).is_err() {
                complete = false;
            }
        } else {
            complete = false;
        }
    }
    if complete {
        match fs::remove_dir(directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => complete = false,
        }
    }
    Ok(complete)
}

/// UUID is also used as the directory name. It will be verified by the parser first, and then the path will be constructed. Special characters and dots are not allowed in the path.
fn validate_uuid_segment(value: &str) -> Result<&str, LayoutError> {
    if uuid::Uuid::parse_str(value).is_err() {
        return Err(LayoutError::Conflict("插件操作标识无效"));
    }
    Ok(value)
}

/// Windows Junction points also contain DNS resolution information; therefore, we cannot rely solely on `is_symlink` to determine their behavior.
pub fn safe_metadata(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        !metadata.file_type().is_symlink() && metadata.file_attributes() & 0x400 == 0
    }
    #[cfg(not(windows))]
    {
        !metadata.file_type().is_symlink()
    }
}

/// Create directories level by level, and verify the identities at each level. External inputs are only allowed to appear in those segments that have passed identity verification.
pub fn ensure_directory(root: &Path, segments: &[&str]) -> Result<PathBuf, LayoutError> {
    let mut path = root.to_path_buf();
    for segment in segments {
        path.push(segment);
        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(LayoutError::Io(error)),
        }
        verify_directory(&path)?;
    }
    Ok(path)
}

/// Only valid directories are accepted. Missing or insecure paths must be explicitly identified and handled by the caller.
pub fn verify_directory(path: &Path) -> Result<(), LayoutError> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || !safe_metadata(&metadata) {
        return Err(LayoutError::Unsafe("插件目录路径不安全"));
    }
    Ok(())
}

/// Directory tree summary: The paths are sorted in UTF-8 format. The size of files is indicated,
/// and a SHA-256 hash is used to generate a unique identifier for each file. Links, re-parse
/// points, hard links, and unknown types will all fail to be recognized. This prevents the summary
/// from mistakenly marking dangerous content as ordinary files.
pub fn fingerprint_tree(root: &Path) -> Result<PluginFingerprint, LayoutError> {
    verify_directory(root)?;
    let mut files = BTreeMap::new();
    let mut pending = vec![(root.to_path_buf(), String::new())];
    while let Some((directory, prefix)) = pending.pop() {
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let metadata = fs::symlink_metadata(entry.path())?;
            if !safe_metadata(&metadata) {
                return Err(LayoutError::Unsafe("插件包含链接或重解析点"));
            }
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| LayoutError::Fingerprint(io::Error::other("插件路径不是 UTF-8")))?;
            let relative = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if metadata.is_dir() {
                pending.push((entry.path(), relative));
            } else if metadata.is_file() {
                let digest = fingerprint_file(&entry.path(), &metadata)?;
                if files.insert(relative, (metadata.len(), digest)).is_some() {
                    return Err(LayoutError::Unsafe("插件包路径重复"));
                }
                if files.len() > kerminal_plugin_protocol::MAX_PACKAGE_ENTRIES {
                    return Err(LayoutError::Unsafe("插件包文件数量超过限额"));
                }
            } else {
                return Err(LayoutError::Unsafe("插件包含未知文件类型"));
            }
        }
    }
    let mut hasher = Sha256::new();
    hasher.update(FINGERPRINT_ALGORITHM.as_bytes());
    hasher.update((files.len() as u64).to_le_bytes());
    for (relative, (size, digest)) in files {
        hasher.update((relative.len() as u64).to_le_bytes());
        hasher.update(relative.as_bytes());
        hasher.update(size.to_le_bytes());
        hasher.update(digest);
    }
    let mut value = format!("{FINGERPRINT_ALGORITHM}:");
    for byte in hasher.finalize() {
        use std::fmt::Write as _;
        let _ = write!(&mut value, "{byte:02x}");
    }
    PluginFingerprint::parse(value)
        .map_err(|_| LayoutError::Fingerprint(io::Error::other("插件摘要格式无效")))
}

/// After reading the summary, verify the handle type and number of links. Files that are replaced between checking and reading should be rejected.
fn fingerprint_file(path: &Path, metadata: &fs::Metadata) -> Result<[u8; 32], LayoutError> {
    ensure_single_link(path, metadata)?;
    let file = open_read_no_follow(path)?;
    let opened = file.metadata()?;
    if !opened.is_file() || !safe_metadata(&opened) || opened.len() != metadata.len() {
        return Err(LayoutError::Unsafe("插件文件在摘要期间发生变化"));
    }
    ensure_single_link(path, &opened)?;
    let mut file = file;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 65536];
    let mut total = 0u64;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        if total > MAX_FINGERPRINT_BYTES {
            return Err(LayoutError::Unsafe("插件包文件超过摘要限额"));
        }
        hasher.update(&buffer[..read]);
    }
    if total != metadata.len() {
        return Err(LayoutError::Unsafe("插件文件在摘要期间发生变化"));
    }
    Ok(hasher.finalize().into())
}

/// When the final path is accessed, following the link is prohibited. This prevents the target from being replaced after metadata checks, thereby ensuring that the link is still accessible.
pub fn open_read_no_follow(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT allows the handle to point to the reparse point itself, and then checks the handle metadata.
        options.custom_flags(0x0020_0000);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

/// In Unix, the number of links is determined based on the actual handles. In the Windows standard library, the nlink function is not exposed, and Win32 file information is reused instead.
#[cfg(unix)]
fn ensure_single_link(_path: &Path, metadata: &fs::Metadata) -> Result<(), LayoutError> {
    use std::os::unix::fs::MetadataExt;
    if metadata.nlink() != 1 {
        return Err(LayoutError::Unsafe("插件包含硬链接"));
    }
    Ok(())
}

/// The Windows standard library does not expose the number of handle-level hard links. Instead, it relies on this single audit point to call the Win32 file information API.
///
/// `layout`, `boot`, and `installer::download` are reused to avoid the need for duplicate `unsafe` blocks in multiple places.
#[cfg(windows)]
pub(super) fn is_single_link_handle(
    file: &impl std::os::windows::io::AsRawHandle,
) -> io::Result<bool> {
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` is a handle that has been borrowed by the caller and has not been closed;
    // `information` is a valid, writable structure on the stack, which is only written during this
    // synchronization call according to Win32 API conventions.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut information) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(information.nNumberOfLinks == 1)
}

/// Reopen the file during the Windows summary period and check the number of handle links.
#[cfg(windows)]
fn ensure_single_link(path: &Path, _metadata: &fs::Metadata) -> Result<(), LayoutError> {
    let file = open_read_no_follow(path)?;
    if !is_single_link_handle(&file).map_err(LayoutError::Io)? {
        return Err(LayoutError::Unsafe("插件包含硬链接"));
    }
    Ok(())
}

/// It’s impossible to verify the authenticity of hard links. Instead of treating unknown risks as valid entries, they are simply rejected.
#[cfg(not(any(unix, windows)))]
fn ensure_single_link(_path: &Path, _metadata: &fs::Metadata) -> Result<(), LayoutError> {
    Err(LayoutError::Unsafe("当前平台无法核查插件硬链接"))
}

/// For directory moves, only “no-replace” method is used for renaming. Known and unknown results are reported separately. The caller ensures that there are no conflicts with the target directory.
pub fn move_directory(
    source: &Path,
    destination: &Path,
    operation_id: &str,
) -> Result<(), LayoutError> {
    verify_directory(source)?;
    ensure_parent_directory(destination)?;
    match fs::symlink_metadata(destination) {
        Ok(_) => return Err(LayoutError::Conflict("插件目录目标已存在")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(LayoutError::Io(error)),
    }
    commit_staged_file(source, destination, CommitMode::MoveNoReplace).map_err(
        |error| match error {
            AtomicCommitError::NotCommitted(source) => LayoutError::Io(source),
            AtomicCommitError::CommitUnknown(source) => LayoutError::OutcomeUnknown {
                operation_id: operation_id.to_owned(),
                source,
            },
        },
    )
}

/// The target parent directory (`.trash` etc.) may not exist yet. Please create it step by step and ensure that the directory structure remains consistent. It is not allowed to create directories that go beyond the root directory of the data.
fn ensure_parent_directory(destination: &Path) -> Result<(), LayoutError> {
    let parent = destination
        .parent()
        .ok_or(LayoutError::Unsafe("插件移动目标路径无效"))?;
    let mut missing = Vec::new();
    let mut current = parent;
    loop {
        match fs::symlink_metadata(current) {
            Ok(metadata) => {
                if !metadata.is_dir() || !safe_metadata(&metadata) {
                    return Err(LayoutError::Unsafe("插件移动目标父目录不安全"));
                }
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let name = current
                    .file_name()
                    .ok_or(LayoutError::Unsafe("插件移动目标父目录无效"))?;
                missing.push(name.to_owned());
                current = current
                    .parent()
                    .ok_or(LayoutError::Unsafe("插件移动目标父目录无效"))?;
            }
            Err(error) => return Err(LayoutError::Io(error)),
        }
    }
    let mut path = current.to_path_buf();
    for name in missing.into_iter().rev() {
        path.push(name);
        fs::create_dir(&path)?;
        verify_directory(&path)?;
    }
    Ok(())
}

/// When the deletion result is unknown, read-back should be performed first. If the directory still exists and cannot be deleted, “Not completed” should be returned, rather than assuming it has been deleted.
pub fn remove_tree_verified(path: &Path) -> Result<(), LayoutError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && safe_metadata(&metadata) => {}
        Ok(_) => return Err(LayoutError::Unsafe("插件清理路径不是安全目录")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(LayoutError::Io(error)),
    }
    validate_removable_tree(path)?;
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) => match fs::symlink_metadata(path) {
            Err(not_found) if not_found.kind() == io::ErrorKind::NotFound => Ok(()),
            Ok(_) => Err(LayoutError::Io(error)),
            Err(probe) => Err(LayoutError::OutcomeUnknown {
                operation_id: path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default()
                    .to_owned(),
                source: probe,
            }),
        },
    }
}

/// Before deletion, a boundary check is performed on the entire directory. Links, redirections, and files of unknown types are excluded from the deletion process.
fn validate_removable_tree(root: &Path) -> Result<(), LayoutError> {
    let mut directories = vec![root.to_path_buf()];
    let mut count = 0usize;
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            count += 1;
            if count > kerminal_plugin_protocol::MAX_PACKAGE_ENTRIES {
                return Err(LayoutError::Unsafe("插件清理目录条目超过限额"));
            }
            let metadata = fs::symlink_metadata(entry.path())?;
            if !safe_metadata(&metadata) {
                return Err(LayoutError::Unsafe("插件清理路径含链接或重解析点"));
            }
            if metadata.is_dir() {
                directories.push(entry.path());
            } else if !metadata.is_file() {
                return Err(LayoutError::Unsafe("插件清理路径含未知文件类型"));
            }
        }
    }
    Ok(())
}

/// The existence of files is determined solely based on the no-follow metadata. No plugin content is actually opened for processing.
pub fn exists(path: &Path) -> Result<bool, LayoutError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(LayoutError::Io(error)),
    }
}

/// Calculate the directory summary and return the typed results; if the path is insecure, fall back to treating it as different.
pub fn fingerprint(path: &Path) -> Result<PluginFingerprint, LayoutError> {
    fingerprint_tree(path)
}

/// If the identity summary of the Active Directory does not match, the plugin will be disabled, and the old session content cannot be loaded further.
pub fn matches_fingerprint(path: &Path, expected: &PluginFingerprint) -> Result<bool, LayoutError> {
    if !exists(path)? {
        return Ok(false);
    }
    Ok(&fingerprint_tree(path)? == expected)
}
