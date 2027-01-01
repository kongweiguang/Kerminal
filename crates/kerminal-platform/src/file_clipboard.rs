//! Writes downloaded local paths to the operating-system file clipboard.
//!
//! @author kongweiguang

use std::{
    fs::{self, OpenOptions},
    io,
    path::{Path, PathBuf},
};

#[cfg(windows)]
use std::time::{Duration, Instant};

use async_trait::async_trait;
use kerminal_application::{AppError, AppResult, files::clipboard_download::FileClipboardPort};
use kerminal_domain::files::TransferKind;

/// Uses the Downloads directory and the native file-list clipboard so the user can keep working with the downloaded files after copying.
pub struct SystemFileClipboard {
    downloads_directory: PathBuf,
}

impl SystemFileClipboard {
    /// Resolves the same system Downloads directory as main; neither creates the directory nor touches the clipboard at construction time.
    pub fn new() -> AppResult<Self> {
        let downloads_directory = dirs::download_dir()
            .or_else(|| dirs::home_dir().map(|home| home.join("Downloads")))
            .ok_or_else(|| AppError::infrastructure("无法定位系统下载目录"))?;
        if !downloads_directory.is_absolute() {
            return Err(AppError::invalid("系统下载目录必须是绝对路径"));
        }
        Ok(Self {
            downloads_directory,
        })
    }
}

#[async_trait]
impl FileClipboardPort for SystemFileClipboard {
    /// First reserves a unique target in the same directory on the blocking pool for the shared TransferService to commit atomically.
    async fn reserve_download_target(
        &self,
        name: String,
        kind: TransferKind,
    ) -> AppResult<PathBuf> {
        self.ensure_supported()?;
        let directory = self.downloads_directory.clone();
        tokio::task::spawn_blocking(move || reserve_unique_download_path(&directory, &name, kind))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("创建剪贴板下载目标任务失败", source)
            })?
    }

    /// CF_HDROP publishes only full paths; on failure the downloaded files are left in place, matching main's Downloads behavior.
    async fn publish_files(&self, paths: Vec<PathBuf>) -> AppResult<()> {
        self.ensure_supported()?;
        let expected_directory = self.downloads_directory.clone();
        tokio::task::spawn_blocking(move || {
            validate_clipboard_paths(&expected_directory, &paths)?;
            #[cfg(windows)]
            {
                write_windows_file_clipboard(&paths)
            }
            #[cfg(not(windows))]
            {
                Err(unsupported_clipboard("写入"))
            }
        })
        .await
        .map_err(|source| {
            AppError::infrastructure_with_source("写入系统文件剪贴板任务失败", source)
        })?
    }

    /// Deletes only direct children of the Downloads directory; application keeps the target while a remote transfer is still active or its outcome is unknown.
    async fn remove_download_target(&self, path: PathBuf, kind: TransferKind) -> AppResult<()> {
        let directory = self.downloads_directory.clone();
        tokio::task::spawn_blocking(move || remove_download_target(&directory, &path, kind))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("清理剪贴板下载目标任务失败", source)
            })?
    }

    /// Windows provides CF_HDROP; other platforms report unsupported according to main's native file-list capability.
    fn ensure_supported(&self) -> AppResult<()> {
        #[cfg(windows)]
        {
            Ok(())
        }
        #[cfg(not(windows))]
        {
            Err(unsupported_clipboard("写入"))
        }
    }
}

/// Reserved names follow main's illegal-character replacement and numbering rules, using create_new to guard against concurrent overwrites.
fn reserve_unique_download_path(
    downloads_directory: &Path,
    remote_name: &str,
    kind: TransferKind,
) -> AppResult<PathBuf> {
    let fallback = match kind {
        TransferKind::File => "remote-file",
        TransferKind::Directory => "remote-directory",
    };
    let name = safe_local_entry_name(remote_name, fallback);
    fs::create_dir_all(downloads_directory)
        .map_err(|source| AppError::infrastructure_with_source("创建系统下载目录失败", source))?;

    let initial = downloads_directory.join(&name);
    if reserve_local_path(&initial, kind)? {
        return Ok(initial);
    }

    let (stem, extension) = split_local_file_name(&name);
    for index in 2..1000 {
        let candidate = downloads_directory.join(format!("{stem} ({index}){extension}"));
        if reserve_local_path(&candidate, kind)? {
            return Ok(candidate);
        }
    }

    loop {
        let candidate =
            downloads_directory.join(format!("{stem}-{}{extension}", uuid::Uuid::new_v4()));
        if reserve_local_path(&candidate, kind)? {
            return Ok(candidate);
        }
    }
}

/// Deletion is confined to the first level of the Downloads directory and uses symlink metadata to remove the link itself without following it.
fn remove_download_target(
    downloads_directory: &Path,
    path: &Path,
    _kind: TransferKind,
) -> AppResult<()> {
    if path.parent() != Some(downloads_directory) || path.file_name().is_none() {
        return Err(AppError::invalid("剪贴板下载目标不属于系统下载目录"));
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(AppError::infrastructure_with_source(
                "读取剪贴板下载目标失败",
                source,
            ));
        }
    };
    let result = if metadata.file_type().is_symlink() || metadata.is_file() {
        fs::remove_file(path)
    } else if metadata.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    result.map_err(|source| AppError::infrastructure_with_source("删除剪贴板下载目标失败", source))
}

/// Replaces dangerous characters using the primary Windows filename rules and provides stable fallback names for dot-only or empty names.
fn safe_local_entry_name(name: &str, fallback: &str) -> String {
    let candidate = name
        .trim()
        .trim_matches(|ch| matches!(ch, '/' | '\\'))
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            {
                '_'
            } else {
                ch
            }
        })
        .collect::<String>();
    let candidate = candidate.trim().trim_matches('.').to_owned();
    if candidate.is_empty() || candidate == ".." {
        fallback.to_owned()
    } else {
        candidate
    }
}

/// Preserves common extension positions so numbered targets are still recognized by the file manager with their original type.
fn split_local_file_name(file_name: &str) -> (String, String) {
    let path = Path::new(file_name);
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .unwrap_or(file_name)
        .to_owned();
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| format!(".{value}"))
        .unwrap_or_default();
    (stem, extension)
}

/// Atomically reserves a name with create_new or create_dir; the returned file/directory is populated by the transfer queue.
fn reserve_local_path(path: &Path, kind: TransferKind) -> AppResult<bool> {
    let result = match kind {
        TransferKind::File => OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map(|_| ()),
        TransferKind::Directory => fs::create_dir(path),
    };
    match result {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(source) => Err(AppError::infrastructure_with_source(
            "预留剪贴板下载目标失败",
            source,
        )),
    }
}

/// Before writing, verifies the file exists and lies directly in the local Downloads directory, rejecting empty lists and caller-swappable paths.
fn validate_clipboard_paths(downloads_directory: &Path, paths: &[PathBuf]) -> AppResult<()> {
    if paths.is_empty() {
        return Err(AppError::invalid("系统文件剪贴板路径不能为空"));
    }
    for path in paths {
        if !path.is_absolute() || path.parent() != Some(downloads_directory) {
            return Err(AppError::invalid("剪贴板路径不属于系统下载目录"));
        }
        let metadata = fs::symlink_metadata(path).map_err(|source| {
            AppError::infrastructure_with_source("读取剪贴板下载结果失败", source)
        })?;
        if metadata.file_type().is_symlink() || (!metadata.is_file() && !metadata.is_dir()) {
            return Err(AppError::unsupported("系统文件剪贴板只支持本机文件或目录"));
        }
    }
    Ok(())
}

/// Keeps the fixed unsupported message identical to main so non-Windows builds cannot fabricate a pasteable pseudo-success state.
#[cfg(not(windows))]
fn unsupported_clipboard(action: &str) -> AppError {
    AppError::unsupported(if action == "写入" {
        "当前平台暂不支持写入系统文件剪贴板"
    } else {
        "当前平台暂不支持系统文件剪贴板"
    })
}

#[cfg(windows)]
const CF_HDROP: u32 = 15;
#[cfg(windows)]
const CLIPBOARD_OPEN_TIMEOUT: Duration = Duration::from_secs(1);
#[cfg(windows)]
const CLIPBOARD_INITIAL_BACKOFF: Duration = Duration::from_millis(5);
#[cfg(windows)]
const CLIPBOARD_MAX_BACKOFF: Duration = Duration::from_millis(25);

/// RAII guard for the short-lived clipboard owner window, ensuring the HWND is released both when opening the clipboard fails and on scope exit.
///
/// @author kongweiguang
#[cfg(windows)]
struct OwnedClipboardOwner(windows_sys::Win32::Foundation::HWND);

#[cfg(windows)]
impl Drop for OwnedClipboardOwner {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: self.0 was successfully created by CreateWindowExW and is exclusively owned by this guard.
            unsafe {
                let _ = windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(self.0);
            }
        }
    }
}

/// Holds a clipboard session successfully opened by `OpenClipboard` plus the owner window; Drop closes the clipboard before destroying the window.
///
/// @author kongweiguang
#[cfg(windows)]
pub struct OpenClipboardGuard {
    owner: OwnedClipboardOwner,
}

#[cfg(windows)]
impl OpenClipboardGuard {
    /// Uses a hidden STATIC window as the clipboard owner so a NULL owner cannot make writes after EmptyClipboard fail.
    ///
    /// Win32 provides no kernel wait event for clipboard unlock, so calls are allowed only on the blocking thread pool with bounded retries using a total deadline and
    /// exponential backoff; on failure the `OpenClipboard` error code is captured first so `DestroyWindow` cannot overwrite it.
    ///
    /// @author kongweiguang
    pub fn open() -> AppResult<Self> {
        use windows_sys::Win32::{
            Foundation::HWND,
            System::DataExchange::OpenClipboard,
            UI::WindowsAndMessaging::{CreateWindowExW, WS_POPUP},
        };

        // UTF-16 "STATIC\0"
        const STATIC_CLASS: [u16; 7] = [83, 84, 65, 84, 73, 67, 0];
        const EMPTY_TITLE: [u16; 1] = [0];
        // SAFETY: all static constants are NUL-terminated and no extra window-creation parameters are passed.
        let owner: HWND = unsafe {
            CreateWindowExW(
                0,
                STATIC_CLASS.as_ptr(),
                EMPTY_TITLE.as_ptr(),
                WS_POPUP,
                0,
                0,
                0,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        if owner.is_null() {
            return Err(AppError::infrastructure_with_source(
                "创建系统剪贴板 owner 窗口失败",
                io::Error::last_os_error(),
            ));
        }
        let owner = OwnedClipboardOwner(owner);

        let deadline = Instant::now() + CLIPBOARD_OPEN_TIMEOUT;
        let mut backoff = CLIPBOARD_INITIAL_BACKOFF;
        loop {
            // SAFETY: owner.0 is a valid hidden window handle for the lifetime of this guard.
            if unsafe { OpenClipboard(owner.0) } != 0 {
                return Ok(Self { owner });
            }
            // The error code must be saved before owner's Drop calls DestroyWindow, which would overwrite it.
            let source = io::Error::last_os_error();
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(AppError::infrastructure_with_source(
                    "系统剪贴板正被其他程序占用",
                    source,
                ));
            }
            // All callers are spawn_blocking workers; Win32 offers no clipboard-release wait handle.
            std::thread::sleep(backoff.min(remaining));
            backoff = (backoff * 2).min(CLIPBOARD_MAX_BACKOFF);
        }
    }
}

#[cfg(windows)]
impl Drop for OpenClipboardGuard {
    /// Closes the clipboard first, then lets `owner` drop to destroy the short-lived window; memory already handed to the system is owned by the system.
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        // SAFETY: OpenClipboardGuard is constructed only after OpenClipboard succeeds, and closes the pair here.
        unsafe {
            let _ = windows_sys::Win32::System::DataExchange::CloseClipboard();
        }
        // `self.owner` is automatically DestroyWindow'd after this function returns.
        let _ = self.owner.0;
    }
}

/// RAII holder for a locked `HGLOBAL` buffer, ensuring `GlobalUnlock` is paired even if copying fails midway.
///
/// @author kongweiguang
#[cfg(windows)]
pub struct GlobalLockGuard {
    memory: windows_sys::Win32::Foundation::HGLOBAL,
    ptr: *mut core::ffi::c_void,
}

#[cfg(windows)]
impl GlobalLockGuard {
    /// Locks a valid global memory handle; on a null return preserves the system error code for caller diagnostics.
    ///
    /// # Safety
    /// The caller must ensure `memory` is a valid, non-freed `GMEM_MOVEABLE` or Win32 clipboard `HGLOBAL` handle.
    ///
    /// @author kongweiguang
    pub unsafe fn lock(memory: windows_sys::Win32::Foundation::HGLOBAL) -> io::Result<Self> {
        // SAFETY: caller guarantees memory is a valid GMEM_MOVEABLE/clipboard global memory handle.
        let ptr = unsafe { windows_sys::Win32::System::Memory::GlobalLock(memory) };
        if ptr.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { memory, ptr })
    }

    /// Returns a pointer to the start of the currently locked buffer, with lifetime bound to this guard.
    pub fn as_ptr(&self) -> *mut core::ffi::c_void {
        self.ptr
    }
}

#[cfg(windows)]
impl Drop for GlobalLockGuard {
    fn drop(&mut self) {
        // SAFETY: GlobalLockGuard is constructed only after GlobalLock returns a non-null pointer.
        unsafe {
            let _ = windows_sys::Win32::System::Memory::GlobalUnlock(self.memory);
        }
    }
}

/// Manages movable global clipboard memory not yet handed to the system, avoiding manual `GlobalFree` across multiple failure branches.
///
/// @author kongweiguang
#[cfg(windows)]
pub struct OwnedGlobal(windows_sys::Win32::Foundation::HGLOBAL);

#[cfg(windows)]
impl OwnedGlobal {
    /// Allocates movable global memory and copies a non-empty payload; empty bytes are rejected to avoid Win32 zero-byte handle-lock failures.
    ///
    /// @author kongweiguang
    pub fn from_bytes(bytes: &[u8]) -> AppResult<Self> {
        use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc};

        if bytes.is_empty() {
            return Err(AppError::invalid("系统剪贴板数据不能为空"));
        }
        // SAFETY: GMEM_MOVEABLE and a non-zero length satisfy SetClipboardData's global memory contract.
        let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) };
        if memory.is_null() {
            return Err(AppError::infrastructure_with_source(
                "分配系统剪贴板内存失败",
                io::Error::last_os_error(),
            ));
        }
        let owned = Self(memory);
        // SAFETY: `owned.0` was just allocated via `GlobalAlloc(GMEM_MOVEABLE, bytes.len())` and checked non-null.
        let guard = unsafe { GlobalLockGuard::lock(owned.0) }.map_err(|source| {
            AppError::infrastructure_with_source("锁定系统剪贴板内存失败", source)
        })?;
        // SAFETY: guard.as_ptr() is writable with capacity exactly bytes.len() and does not overlap the bytes source slice.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), guard.as_ptr().cast::<u8>(), bytes.len());
        }
        Ok(owned)
    }

    /// Borrows the underlying `HGLOBAL` for `SetClipboardData`.
    pub fn as_raw(&self) -> windows_sys::Win32::Foundation::HGLOBAL {
        self.0
    }

    /// Relinquishes local ownership after `SetClipboardData` succeeds so Windows handles releasing the memory.
    pub fn release_ownership(&mut self) {
        self.0 = std::ptr::null_mut();
    }
}

#[cfg(windows)]
impl Drop for OwnedGlobal {
    /// Only global memory not handed to the system is released locally.
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: self.0 was returned successfully by GlobalAlloc and has not been handed to the system.
            unsafe {
                let _ = windows_sys::Win32::Foundation::GlobalFree(self.0);
            }
        }
    }
}

/// Reuses the alignment-agnostic safe `encode_dropfiles` encoder to build the Unicode `CF_HDROP` payload.
///
/// @author kongweiguang
#[cfg(windows)]
pub fn write_windows_file_clipboard(paths: &[PathBuf]) -> AppResult<()> {
    use windows_sys::Win32::System::DataExchange::{EmptyClipboard, SetClipboardData};

    let payload = crate::dropfiles::encode_dropfiles(paths)?;
    let mut memory = OwnedGlobal::from_bytes(&payload)?;

    let _clipboard = OpenClipboardGuard::open()?;
    // SAFETY: _clipboard already holds the clipboard opened on the current thread.
    if unsafe { EmptyClipboard() } == 0 {
        return Err(AppError::infrastructure_with_source(
            "清空旧系统剪贴板失败",
            io::Error::last_os_error(),
        ));
    }
    // SAFETY: memory is a valid GMEM_MOVEABLE handle; ownership transfers only when SetClipboardData returns non-null.
    if unsafe { SetClipboardData(CF_HDROP, memory.as_raw()) }.is_null() {
        return Err(AppError::infrastructure_with_source(
            "写入系统文件剪贴板失败",
            io::Error::last_os_error(),
        ));
    }
    memory.release_ownership();
    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit/platform_file_clipboard.rs"]
mod tests;
