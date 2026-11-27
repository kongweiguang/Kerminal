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
pub fn clipboard_cache_root() -> PathBuf {
    std::env::temp_dir().join("Kerminal").join("rdp-clipboard")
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
        Ok(metadata) if is_link(&metadata) || !metadata.is_dir() => return Err(invalid()),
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
        if is_link(&metadata) || !metadata.is_dir() {
            return Err(invalid());
        }
    }
    Ok(())
}

/// 已存在与新创建路径都要复查类型，不能把目录链接当作安全目录。
pub(super) fn ensure_directory(path: &Path) -> AppResult<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if is_link(&metadata) || !metadata.is_dir() {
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
    if is_link(&metadata) || !metadata.is_dir() {
        return Err(invalid());
    }
    Ok(())
}

/// Windows junction 同样会重定向目录，必须和符号链接一起拒绝。
pub(super) fn is_link(metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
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
        Ok(metadata) if is_link(&metadata) || !metadata.is_dir() => return Err(invalid()),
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
