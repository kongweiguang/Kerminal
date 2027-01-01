//! 会话隔离的 RDP 剪贴板缓存目录及受控清理。
//!
//! @author kongweiguang

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use kerminal_application::{AppError, AppResult};
use uuid::Uuid;

/// 缓存与用户原始文件分离，允许会话关闭后继续粘贴直到工厂关闭。
///
/// 先规范化系统临时目录（消除 macOS `/var -> private/var` 等系统级符号链接），
/// 避免逐层目录防链接检查在 macOS 上误判系统根路径为不安全。
///
/// @author kongweiguang
pub fn clipboard_cache_root() -> PathBuf {
    let base = std::env::temp_dir();
    let canonical = fs::canonicalize(&base).unwrap_or(base);
    canonical.join("Kerminal").join("rdp-clipboard")
}

/// 规范化调用方显式提供的绝对缓存根的最长已存在祖先目录，消除 macOS `/var`/`/tmp`
/// 等系统级软链导致的误判，同时在缓存根末端自身已存在且为链接时直接拒绝。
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

/// 批次只持有本次独占创建的目录，失败时可安全删除未完成内容。
pub struct ClipboardBatchDirectory {
    session: PathBuf,
    batch: PathBuf,
    committed: bool,
}

impl ClipboardBatchDirectory {
    /// 每层拒绝链接和 Windows 重解析点，批次目录必须独占创建。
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

    /// 返回独占批次根；路径由本机 UUID 生成，不包含远端名称。
    pub fn path(&self) -> &Path {
        &self.batch
    }

    /// 所有文件完成后才清理同会话旧批次，避免提前破坏仍可粘贴的数据。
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

    /// 完成数据尚未发布且取消时，撤销本批次而不触碰其它会话目录。
    pub fn discard(&mut self) -> AppResult<()> {
        remove_directory(&self.batch)?;
        self.committed = true;
        Ok(())
    }

    /// 中止时只清理本次尚未提交的批次，错误由调用方报告。
    pub fn abort(&mut self) -> AppResult<()> {
        if !self.committed {
            remove_directory(&self.batch)?;
            self.committed = true;
        }
        Ok(())
    }
}

impl Drop for ClipboardBatchDirectory {
    /// 异常丢弃仍尝试回收未提交批次，清理失败记录固定警告而不输出路径。
    fn drop(&mut self) {
        if !self.committed
            && let Err(error) = remove_directory(&self.batch)
        {
            tracing::warn!(error = %error.public_message(), "RDP 剪贴板临时批次清理失败");
        }
    }
}

/// 未发布任何完整批次的会话可在关闭时移除空目录；已完成批次保留至工厂关闭。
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

/// 退出时按精确会话 UUID 删除目录；最终组件若变为链接则拒绝跟随。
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

/// 逐层检查已有目录，避免缓存根中的链接或重解析点将写入引向别处。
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

/// 清理路径时只检查而不创建上级目录，避免失败清理产生新文件。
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

/// 仅校验受信任规范根之下的相对段是否出现符号链接或名称代理重解析点，
/// 避免 macOS `/var`/`/tmp` 或 Windows OneDrive 祖先目录导致合法用户文件被拒。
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

/// 已存在与新创建路径都要复查类型，不能把目录链接当作安全目录。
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

/// 判断给定路径及其 `symlink_metadata` 是否为符号链接或目录重定向（名称代理重解析点）。
///
/// Windows 上依据 WinNT 官方 `IsReparseTagNameSurrogate(tag)`（bit 29 = `0x2000_0000`）
/// 精准区分符号链接/Junction/Mount Point 与 OneDrive Cloud 占位符等非重定向过滤驱动；
/// 标签无法读取时保守返回 `true`（fail-closed）。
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

/// 按 WinNT `IsReparseTagNameSurrogate` 规则判断重解析标签是否会重定向路径。
/// 仅 Windows 重解析点检查路径调用，避免非 Windows 测试目标触发 dead_code。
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

    /// RAII 封装 `FindFirstFileW` 返回的搜索句柄，确保提前返回时也会调用 `FindClose`。
    struct FindHandle(HANDLE);

    impl Drop for FindHandle {
        /// 与 `FindFirstFileW` 配对释放有效搜索句柄，避免路径检查早退造成句柄泄漏。
        fn drop(&mut self) {
            if self.0 != INVALID_HANDLE_VALUE && !self.0.is_null() {
                // SAFETY: `FindHandle` 仅由成功的 `FindFirstFileW` 构造，句柄有效且只释放一次。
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
    // SAFETY: `WIN32_FIND_DATAW` 为纯 C POD 结构体，全零位模式合法，随后由 `FindFirstFileW` 完整写入。
    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    // SAFETY: `wide` 为以 NUL 结尾的 UTF-16 缓冲并在调用期间存活，`data` 指向有效的可写结构体。
    let handle = unsafe { FindFirstFileW(wide.as_ptr(), &mut data) };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return None;
    }
    let _guard = FindHandle(handle);
    // 若两次元数据读取之间对象已不再是重解析点，按 fail-closed 视为不可信，避免读取无意义的 `dwReserved0`。
    if data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        return None;
    }
    Some(data.dwReserved0)
}

/// 只移除当前拥有的目录，拒绝最终路径被替换为链接。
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

/// 清理失败和路径无效均使用不含输入的固定上下文。
fn invalid() -> AppError {
    AppError::invalid("RDP 剪贴板缓存目录不安全")
}
