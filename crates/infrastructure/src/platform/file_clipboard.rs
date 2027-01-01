//! 将已下载的本机路径写入操作系统文件剪贴板。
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

/// 使用 Downloads 目录与原生文件列表剪贴板，复制完成后让用户可继续使用下载文件。
pub struct SystemFileClipboard {
    downloads_directory: PathBuf,
}

impl SystemFileClipboard {
    /// 解析与 main 相同的系统下载目录；不在构造时创建目录或触碰剪贴板。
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
    /// 先在 blocking pool 创建同目录唯一目标，供统一 TransferService 执行原子提交。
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

    /// CF_HDROP 只发布完整路径；失败时不清理已下载文件，保留 main 的 Downloads 行为。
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

    /// 仅删除下载目录直接子项；远端传输仍活动或结果未知时由 application 保留目标。
    async fn remove_download_target(&self, path: PathBuf, kind: TransferKind) -> AppResult<()> {
        let directory = self.downloads_directory.clone();
        tokio::task::spawn_blocking(move || remove_download_target(&directory, &path, kind))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("清理剪贴板下载目标任务失败", source)
            })?
    }

    /// Windows 提供 CF_HDROP；其它平台按 main 的系统文件列表能力返回不支持。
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

/// 预留名称采用 main 的非法字符替换和编号规则，并通过 create_new 抵御并发覆盖。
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

/// 删除只允许发生在下载目录第一层，且根据 symlink metadata 移除链接本身而不跟随。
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

/// 以主平台 Windows 文件名规则替换危险字符，并为点名或空名提供稳定后备名。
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

/// 保留常见扩展名位置，编号后的目标仍由文件管理器按原类型识别。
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

/// 通过 create_new 或 create_dir 原子占名，返回的文件/目录由传输队列覆盖填充。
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

/// 写入前验证文件存在且直接位于本机下载目录，拒绝空列表和可被调用方替换的路径。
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

/// 固定不支持文案与 main 一致，避免非 Windows 构造出不可粘贴的伪成功状态。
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

/// RAII 管理短命剪贴板 owner 窗口，确保打开剪贴板失败或作用域退出时均释放 HWND。
///
/// @author kongweiguang
#[cfg(windows)]
struct OwnedClipboardOwner(windows_sys::Win32::Foundation::HWND);

#[cfg(windows)]
impl Drop for OwnedClipboardOwner {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: self.0 由 CreateWindowExW 成功创建且由本守卫独占持有。
            unsafe {
                let _ = windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(self.0);
            }
        }
    }
}

/// 持有 `OpenClipboard` 成功打开的剪贴板会话与 owner 窗口；析构时先关闭剪贴板再销毁窗口。
///
/// @author kongweiguang
#[cfg(windows)]
pub(super) struct OpenClipboardGuard {
    owner: OwnedClipboardOwner,
}

#[cfg(windows)]
impl OpenClipboardGuard {
    /// 使用隐藏的 STATIC 窗口作为 clipboard owner，避免 NULL owner 使 EmptyClipboard 后写入失败。
    ///
    /// Win32 未提供剪贴板解锁的内核等待事件，因此仅允许在阻塞线程池调用，并以总截止时间与
    /// 指数退避有界重试；失败时先捕获 `OpenClipboard` 的错误码，避免被 `DestroyWindow` 覆盖。
    ///
    /// @author kongweiguang
    pub(super) fn open() -> AppResult<Self> {
        use windows_sys::Win32::{
            Foundation::HWND,
            System::DataExchange::OpenClipboard,
            UI::WindowsAndMessaging::{CreateWindowExW, WS_POPUP},
        };

        // UTF-16 "STATIC\0"
        const STATIC_CLASS: [u16; 7] = [83, 84, 65, 84, 73, 67, 0];
        const EMPTY_TITLE: [u16; 1] = [0];
        // SAFETY: 静态常量均以 NUL 结尾，不传额外窗口创建参数。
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
            // SAFETY: owner.0 在本守卫存活期间为有效隐藏窗口句柄。
            if unsafe { OpenClipboard(owner.0) } != 0 {
                return Ok(Self { owner });
            }
            // 必须在 owner 析构调用 DestroyWindow 前保存错误码，避免被后者覆写。
            let source = io::Error::last_os_error();
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(AppError::infrastructure_with_source(
                    "系统剪贴板正被其他程序占用",
                    source,
                ));
            }
            // 调用方均为 spawn_blocking 阻塞工作线程；Win32 无剪贴板释放等待句柄。
            std::thread::sleep(backoff.min(remaining));
            backoff = (backoff * 2).min(CLIPBOARD_MAX_BACKOFF);
        }
    }
}

#[cfg(windows)]
impl Drop for OpenClipboardGuard {
    /// 先关闭剪贴板，再由 `owner` 析构销毁短命窗口；已交给系统的内存由系统持有。
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        // SAFETY: 仅在 OpenClipboard 成功返回后构造 OpenClipboardGuard，此处成对关闭。
        unsafe {
            let _ = windows_sys::Win32::System::DataExchange::CloseClipboard();
        }
        // `self.owner` 在本函数返回后自动 DestroyWindow。
        let _ = self.owner.0;
    }
}

/// RAII 持有已锁定的 `HGLOBAL` 内存，确保即使拷贝期间发生异常也能配对调用 `GlobalUnlock`。
///
/// @author kongweiguang
#[cfg(windows)]
pub(super) struct GlobalLockGuard {
    memory: windows_sys::Win32::Foundation::HGLOBAL,
    ptr: *mut core::ffi::c_void,
}

#[cfg(windows)]
impl GlobalLockGuard {
    /// 锁定有效全局内存句柄；返回空指针时保留系统错误码供调用方诊断。
    ///
    /// @author kongweiguang
    pub(super) fn lock(memory: windows_sys::Win32::Foundation::HGLOBAL) -> io::Result<Self> {
        // SAFETY: 调用方保证 memory 为有效的 GMEM_MOVEABLE/剪贴板全局内存句柄。
        let ptr = unsafe { windows_sys::Win32::System::Memory::GlobalLock(memory) };
        if ptr.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { memory, ptr })
    }

    /// 返回当前已锁定缓冲区的起始地址，生命周期绑定到本守卫。
    pub(super) fn as_ptr(&self) -> *mut core::ffi::c_void {
        self.ptr
    }
}

#[cfg(windows)]
impl Drop for GlobalLockGuard {
    fn drop(&mut self) {
        // SAFETY: GlobalLockGuard 仅在 GlobalLock 成功返回非空指针后构造。
        unsafe {
            let _ = windows_sys::Win32::System::Memory::GlobalUnlock(self.memory);
        }
    }
}

/// 统一管理未移交系统的可移动全局剪贴板内存，避免在多条失败分支手写 `GlobalFree`。
///
/// @author kongweiguang
#[cfg(windows)]
pub(super) struct OwnedGlobal(windows_sys::Win32::Foundation::HGLOBAL);

#[cfg(windows)]
impl OwnedGlobal {
    /// 分配可移动全局内存并复制非空载荷；空字节拒绝分配，避免 Win32 零字节句柄锁失败。
    ///
    /// @author kongweiguang
    pub(super) fn from_bytes(bytes: &[u8]) -> AppResult<Self> {
        use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc};

        if bytes.is_empty() {
            return Err(AppError::invalid("系统剪贴板数据不能为空"));
        }
        // SAFETY: GMEM_MOVEABLE 与非零长度满足 SetClipboardData 的全局内存契约。
        let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) };
        if memory.is_null() {
            return Err(AppError::infrastructure_with_source(
                "分配系统剪贴板内存失败",
                io::Error::last_os_error(),
            ));
        }
        let owned = Self(memory);
        let guard = GlobalLockGuard::lock(owned.0).map_err(|source| {
            AppError::infrastructure_with_source("锁定系统剪贴板内存失败", source)
        })?;
        // SAFETY: guard.as_ptr() 可写且容量恰好为 bytes.len()，与 bytes 源切片无重叠。
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), guard.as_ptr().cast::<u8>(), bytes.len());
        }
        Ok(owned)
    }

    /// 借出底层 `HGLOBAL` 供 `SetClipboardData` 使用。
    pub(super) fn as_raw(&self) -> windows_sys::Win32::Foundation::HGLOBAL {
        self.0
    }

    /// 在 `SetClipboardData` 成功后放弃本地所有权，由 Windows 接管内存释放。
    pub(super) fn release_ownership(&mut self) {
        self.0 = std::ptr::null_mut();
    }
}

#[cfg(windows)]
impl Drop for OwnedGlobal {
    /// 只有未移交系统的全局内存由本地释放。
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: self.0 由 GlobalAlloc 成功返回且尚未移交系统。
            unsafe {
                let _ = windows_sys::Win32::Foundation::GlobalFree(self.0);
            }
        }
    }
}

/// 复用对齐无关的安全 `encode_dropfiles` 编码器生成 Unicode `CF_HDROP` 载荷。
///
/// @author kongweiguang
#[cfg(windows)]
pub(super) fn write_windows_file_clipboard(paths: &[PathBuf]) -> AppResult<()> {
    use windows_sys::Win32::System::DataExchange::{EmptyClipboard, SetClipboardData};

    let payload = super::rdp_clipboard::dropfiles::encode_dropfiles(paths)?;
    let mut memory = OwnedGlobal::from_bytes(&payload)?;

    let _clipboard = OpenClipboardGuard::open()?;
    // SAFETY: _clipboard 已持有当前线程打开的剪贴板。
    if unsafe { EmptyClipboard() } == 0 {
        return Err(AppError::infrastructure_with_source(
            "清空旧系统剪贴板失败",
            io::Error::last_os_error(),
        ));
    }
    // SAFETY: memory 为有效的 GMEM_MOVEABLE 句柄；仅在 SetClipboardData 返回非空时转移所有权。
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
#[path = "../../tests/unit/platform_file_clipboard.rs"]
mod tests;
