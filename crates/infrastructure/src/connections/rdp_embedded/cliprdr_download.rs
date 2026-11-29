//! 逐块下载远端剪贴板文件；实例只能由受管阻塞工作线程操作。
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    fs::{File, OpenOptions},
    io::Write,
    path::{Component, Path, PathBuf},
};

use ironrdp_cliprdr::pdu::{
    ClipboardFileAttributes, FileContentsFlags, FileContentsRequest, FileContentsResponse,
    FileDescriptor,
};
use kerminal_application::{AppError, AppResult};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    cliprdr_cache::{
        ClipboardBatchDirectory, ensure_directory, ensure_existing_chain, is_link_path,
    },
    cliprdr_files::{MAX_FILE_BATCH, MAX_FILE_ENTRIES, validate_remote_name},
};

/// 网络和内存同时按块受限，不能把整个远端文件装入事件队列。
pub const DOWNLOAD_CHUNK_BYTES: u32 = 64 * 1024;

struct Entry {
    relative: PathBuf,
    directory: bool,
    size: Option<u64>,
}

struct OpenFile {
    file: File,
    size: Option<u64>,
    position: u64,
}

/// 一次批次只保留一个文件句柄及一个在途请求，避免并发重排和高句柄占用。
pub struct RemoteClipboardDownload {
    batch: ClipboardBatchDirectory,
    entries: Vec<Entry>,
    top_level: Vec<PathBuf>,
    current: usize,
    open: Option<OpenFile>,
    pending: Option<FileContentsRequest>,
    total: u64,
    data_id: Option<u32>,
    cancel: CancellationToken,
    finished: bool,
}

/// 协议 actor 只接收下一条有界请求或完成路径，不接触同步文件句柄。
pub enum DownloadProgress {
    Request(FileContentsRequest),
    Complete { count: usize, paths: Vec<PathBuf> },
}

impl RemoteClipboardDownload {
    /// 建立独占批次前再次校验路径、冲突和已声明的总大小。
    pub fn create(
        root: &Path,
        session_id: Uuid,
        batch_id: Uuid,
        descriptors: &[FileDescriptor],
        data_id: Option<u32>,
        cancel: CancellationToken,
    ) -> AppResult<Self> {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        let (entries, roots, total) = validate_entries(descriptors)?;
        let batch = ClipboardBatchDirectory::create(root, session_id, batch_id)?;
        let top_level = roots
            .into_iter()
            .map(|name| batch.path().join(name))
            .collect();
        Ok(Self {
            batch,
            entries,
            top_level,
            current: 0,
            open: None,
            pending: None,
            total,
            data_id,
            cancel,
            finished: false,
        })
    }

    /// 按描述符顺序创建目录或文件，并在每个文件只允许一个 SIZE/RANGE 请求在途。
    pub fn next_step(&mut self, stream_id: u32) -> AppResult<DownloadProgress> {
        if self.cancel.is_cancelled() {
            return Err(cancelled());
        }
        if self.finished || self.pending.is_some() {
            return Err(AppError::conflict("RDP 剪贴板下载状态无效"));
        }
        loop {
            if self.cancel.is_cancelled() {
                return Err(cancelled());
            }
            if self.current == self.entries.len() {
                self.batch.commit()?;
                if self.cancel.is_cancelled() {
                    self.batch.discard()?;
                    return Err(cancelled());
                }
                self.finished = true;
                return Ok(DownloadProgress::Complete {
                    count: self.entries.len(),
                    paths: self.top_level.clone(),
                });
            }
            let entry = &self.entries[self.current];
            if entry.directory {
                ensure_relative_directories(self.batch.path(), &entry.relative)?;
                self.current += 1;
                continue;
            }
            if self.open.is_none() {
                let file = create_file(self.batch.path(), &entry.relative)?;
                self.open = Some(OpenFile {
                    file,
                    size: entry.size,
                    position: 0,
                });
            }
            let current = self.open.as_mut().ok_or_else(invalid)?;
            let Some(size) = current.size else {
                let request = FileContentsRequest {
                    stream_id,
                    index: self.current as i32,
                    flags: FileContentsFlags::SIZE,
                    position: 0,
                    requested_size: 8,
                    data_id: self.data_id,
                };
                self.pending = Some(request.clone());
                return Ok(DownloadProgress::Request(request));
            };
            if current.position == size {
                current.file.sync_all().map_err(|error| {
                    AppError::infrastructure_with_source("完成 RDP 剪贴板文件失败", error)
                })?;
                self.open = None;
                self.current += 1;
                continue;
            }
            let requested_size =
                (size - current.position).min(u64::from(DOWNLOAD_CHUNK_BYTES)) as u32;
            let request = FileContentsRequest {
                stream_id,
                index: self.current as i32,
                flags: FileContentsFlags::RANGE,
                position: current.position,
                requested_size,
                data_id: self.data_id,
            };
            self.pending = Some(request.clone());
            return Ok(DownloadProgress::Request(request));
        }
    }

    /// 只接受当前 stream 的有界响应；短块可继续请求，空块和越界必须失败。
    pub fn receive(&mut self, response: &FileContentsResponse<'_>) -> AppResult<()> {
        if self.cancel.is_cancelled() {
            return Err(cancelled());
        }
        let request = self.pending.take().ok_or_else(invalid)?;
        if response.stream_id() != request.stream_id || response.is_error() {
            return Err(invalid());
        }
        let current = self.open.as_mut().ok_or_else(invalid)?;
        if request.flags == FileContentsFlags::SIZE {
            let size = response.data_as_size().map_err(|error| {
                AppError::infrastructure_with_source("读取 RDP 剪贴板文件大小失败", error)
            })?;
            self.total = self.total.checked_add(size).ok_or_else(invalid)?;
            if self.total > MAX_FILE_BATCH {
                return Err(invalid());
            }
            current.size = Some(size);
        } else {
            let data = response.data();
            if data.is_empty()
                || data.len() > request.requested_size as usize
                || current
                    .position
                    .checked_add(data.len() as u64)
                    .is_none_or(|end| current.size.is_none_or(|size| end > size))
            {
                return Err(invalid());
            }
            current.file.write_all(data).map_err(|error| {
                AppError::infrastructure_with_source("写入 RDP 剪贴板文件失败", error)
            })?;
            current.position += data.len() as u64;
        }
        if self.cancel.is_cancelled() {
            return Err(cancelled());
        }
        Ok(())
    }

    /// 先释放文件句柄再删除未完成批次，避免 Windows 目录清理受打开句柄阻碍。
    pub fn abort(&mut self) -> AppResult<()> {
        self.open = None;
        self.pending = None;
        self.batch.abort()
    }
}

impl Drop for RemoteClipboardDownload {
    /// 先关文件再由批次 guard 清理，确保 Windows 不因句柄未释放遗留半成品。
    fn drop(&mut self) {
        self.open = None;
    }
}

/// 远端名称始终再次验证，排除重复、文件父路径与超过批次上限的元数据。
fn validate_entries(descriptors: &[FileDescriptor]) -> AppResult<(Vec<Entry>, Vec<PathBuf>, u64)> {
    if descriptors.is_empty() || descriptors.len() > MAX_FILE_ENTRIES {
        return Err(invalid());
    }
    let mut entries = Vec::with_capacity(descriptors.len());
    let mut names = HashMap::new();
    let mut roots = Vec::new();
    let mut seen_roots = HashSet::new();
    let mut total = 0u64;
    for descriptor in descriptors {
        let wire = match &descriptor.relative_path {
            Some(parent) if !parent.is_empty() => format!("{parent}\\{}", descriptor.name),
            _ => descriptor.name.clone(),
        };
        let relative = validate_remote_name(&wire)?;
        let normalized = wire.replace('/', "\\").to_lowercase();
        let directory = descriptor
            .attributes
            .is_some_and(|attrs| attrs.contains(ClipboardFileAttributes::DIRECTORY));
        if names.insert(normalized, directory).is_some() {
            return Err(invalid());
        }
        if !directory && let Some(size) = descriptor.file_size {
            total = total.checked_add(size).ok_or_else(invalid)?;
            if total > MAX_FILE_BATCH {
                return Err(invalid());
            }
        }
        let top = relative
            .components()
            .next()
            .ok_or_else(invalid)?
            .as_os_str()
            .to_owned();
        let top_key = top.to_string_lossy().to_lowercase();
        if seen_roots.insert(top_key) {
            roots.push(PathBuf::from(top));
        }
        entries.push(Entry {
            relative,
            directory,
            size: descriptor.file_size,
        });
    }
    for name in names.keys() {
        let mut parent = name.as_str();
        while let Some((prefix, _)) = parent.rsplit_once('\\') {
            if names.get(prefix) == Some(&false) {
                return Err(invalid());
            }
            parent = prefix;
        }
    }
    Ok((entries, roots, total))
}

/// 逐层检查和创建目录，拒绝批次内被替换的链接或重解析点。
fn ensure_relative_directories(base: &Path, relative: &Path) -> AppResult<()> {
    ensure_existing_chain(base)?;
    let mut path = base.to_path_buf();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(invalid());
        };
        path.push(name);
        ensure_directory(&path)?;
    }
    Ok(())
}

/// 原子创建文件且不跟随末级链接，保持句柄直至该文件全部块写入完成。
fn create_file(base: &Path, relative: &Path) -> AppResult<File> {
    let parent = relative.parent().ok_or_else(invalid)?;
    ensure_relative_directories(base, parent)?;
    let path = base.join(relative);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options
        .open(&path)
        .map_err(|error| AppError::infrastructure_with_source("创建 RDP 剪贴板文件失败", error))?;
    let metadata = file.metadata().map_err(|error| {
        AppError::infrastructure_with_source("读取 RDP 剪贴板文件状态失败", error)
    })?;
    if is_link_path(&path, &metadata) || !metadata.is_file() {
        return Err(invalid());
    }
    Ok(file)
}

/// 下载取消与数据损坏分开报告，调用方据此中止并清理批次。
fn cancelled() -> AppError {
    AppError::cancelled("RDP 剪贴板文件下载已取消")
}

/// 不将远端名称、数据或本机缓存路径放入公开错误。
fn invalid() -> AppError {
    AppError::invalid("RDP 剪贴板文件下载数据无效或过大")
}
