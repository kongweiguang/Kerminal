//! 受管阻塞线程处理剪贴板文件扫描、范围读取和流式写入。
//!
//! @author kongweiguang

use std::{
    path::PathBuf,
    sync::{
        Arc,
        mpsc::{self, Receiver, SyncSender, TryRecvError},
    },
};

use ironrdp_cliprdr::pdu::{
    FileContentsRequest, FileContentsResponse, FileDescriptor, OwnedFileContentsResponse,
};
use kerminal_application::{AppError, AppResult};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    cliprdr_cache::cleanup_empty_session,
    cliprdr_download::{DownloadProgress, RemoteClipboardDownload},
    cliprdr_files::{LocalFileEntry, collect_local_files, read_local_file},
};

const CAPACITY: usize = 16;
const MAX_COMPLETIONS_PER_POLL: usize = 4;

struct DownloadStart {
    generation: u64,
    files: Vec<FileDescriptor>,
    data_id: Option<u32>,
    stream_id: u32,
    cancel: CancellationToken,
}

enum Command {
    Scan {
        generation: u64,
        paths: Vec<PathBuf>,
        cancel: CancellationToken,
    },
    Read {
        generation: u64,
        entries: Arc<[LocalFileEntry]>,
        request: FileContentsRequest,
        cancel: CancellationToken,
    },
    StartDownload(DownloadStart),
    FeedDownload {
        generation: u64,
        response: OwnedFileContentsResponse,
        stream_id: u32,
    },
    AbortDownload {
        generation: u64,
    },
}

/// 完成通知携带原始代次，actor 必须在回复或发布之前再次核对。
pub(super) enum Completion {
    Scanned {
        generation: u64,
        result: AppResult<Arc<[LocalFileEntry]>>,
    },
    Read {
        generation: u64,
        stream_id: u32,
        result: AppResult<FileContentsResponse<'static>>,
    },
    Download {
        generation: u64,
        result: AppResult<DownloadProgress>,
    },
    CleanupFailed(AppError),
}

/// actor 只使用非阻塞 try_send/try_recv；关闭时先断开队列再等待真实线程退出。
pub(super) struct FileWorker {
    requests: Option<SyncSender<Command>>,
    completions: Option<Receiver<Completion>>,
    task: Option<JoinHandle<AppResult<()>>>,
}

impl FileWorker {
    /// 同一会话独占线程和缓存身份，所有磁盘读写均不在 Tokio actor 上执行。
    pub(super) fn start(session_id: Uuid, root: PathBuf, close: CancellationToken) -> Self {
        let (requests, request_rx) = mpsc::sync_channel(CAPACITY);
        let (completion_tx, completions) = mpsc::sync_channel(CAPACITY);
        let task = tokio::task::spawn_blocking(move || {
            run(session_id, &root, close, request_rx, completion_tx)
        });
        Self {
            requests: Some(requests),
            completions: Some(completions),
            task: Some(task),
        }
    }

    /// 扫描任务绑定取消 token，新的剪贴板代次可使递归扫描提前结束。
    pub(super) fn scan(
        &self,
        generation: u64,
        paths: Vec<PathBuf>,
        cancel: CancellationToken,
    ) -> AppResult<()> {
        self.enqueue(Command::Scan {
            generation,
            paths,
            cancel,
        })
    }

    /// 范围读取只使用扫描时获得的本机快照，不拼接远端提供的路径。
    pub(super) fn read(
        &self,
        generation: u64,
        entries: Arc<[LocalFileEntry]>,
        request: FileContentsRequest,
        cancel: CancellationToken,
    ) -> AppResult<()> {
        self.enqueue(Command::Read {
            generation,
            entries,
            request,
            cancel,
        })
    }

    /// 批次准备和首次磁盘创建都进入阻塞队列，网络 actor 不等待文件系统。
    pub(super) fn start_download(
        &self,
        generation: u64,
        files: Vec<FileDescriptor>,
        data_id: Option<u32>,
        stream_id: u32,
        cancel: CancellationToken,
    ) -> AppResult<()> {
        self.enqueue(Command::StartDownload(DownloadStart {
            generation,
            files,
            data_id,
            stream_id,
            cancel,
        }))
    }

    /// 每次最多提交一个已限制大小的远端块，写入结束后才请求下一块。
    pub(super) fn feed_download(
        &self,
        generation: u64,
        response: OwnedFileContentsResponse,
        stream_id: u32,
    ) -> AppResult<()> {
        self.enqueue(Command::FeedDownload {
            generation,
            response,
            stream_id,
        })
    }

    /// 取消通过同一 FIFO 清理未完成批次，防止与前一块写入并发删除。
    pub(super) fn abort_download(&self, generation: u64) -> AppResult<()> {
        self.enqueue(Command::AbortDownload { generation })
    }

    /// 队列满或线程退出必须显式失败，不能在 actor 中等待磁盘线程腾出位置。
    fn enqueue(&self, command: Command) -> AppResult<()> {
        self.requests
            .as_ref()
            .ok_or_else(|| AppError::cancelled("RDP 文件剪贴板已关闭"))?
            .try_send(command)
            .map_err(|error| match error {
                mpsc::TrySendError::Full(_) => AppError::conflict("RDP 文件剪贴板队列已满"),
                mpsc::TrySendError::Disconnected(_) => {
                    AppError::infrastructure("RDP 文件剪贴板工作线程已停止")
                }
            })
    }

    /// 每轮只提取当前可用通知，避免阻塞会话输入和绘制。
    pub(super) fn take_completions(&self) -> AppResult<Vec<Completion>> {
        let receiver = self
            .completions
            .as_ref()
            .ok_or_else(|| AppError::cancelled("RDP 文件剪贴板已关闭"))?;
        let mut result = Vec::new();
        while result.len() < MAX_COMPLETIONS_PER_POLL {
            match receiver.try_recv() {
                Ok(completion) => result.push(completion),
                Err(TryRecvError::Empty) => return Ok(result),
                Err(TryRecvError::Disconnected) => {
                    return Err(AppError::infrastructure("RDP 文件剪贴板工作线程已停止"));
                }
            }
        }
        Ok(result)
    }

    /// 断开完成队列后等待线程，避免关闭期间工作线程卡在有界回执队列。
    pub(super) async fn shutdown(mut self) -> AppResult<()> {
        self.requests.take();
        self.completions.take();
        if let Some(task) = self.task.take() {
            task.await.map_err(|error| {
                AppError::infrastructure_with_source("RDP 文件剪贴板线程异常终止", error)
            })??;
        }
        Ok(())
    }
}

/// 顺序执行单个受管会话的阻塞 I/O，并在退出前中止尚未完成的下载。
fn run(
    session_id: Uuid,
    root: &std::path::Path,
    close: CancellationToken,
    requests: Receiver<Command>,
    completions: SyncSender<Completion>,
) -> AppResult<()> {
    let mut download: Option<(u64, RemoteClipboardDownload)> = None;
    while !close.is_cancelled() {
        let command = match requests.recv() {
            Ok(command) => command,
            Err(_) => break,
        };
        if close.is_cancelled() {
            break;
        }
        let completion = match command {
            Command::Scan {
                generation,
                paths,
                cancel,
            } => Completion::Scanned {
                generation,
                result: collect_local_files(&paths, &cancel).map(Arc::from),
            },
            Command::Read {
                generation,
                entries,
                request,
                cancel,
            } => Completion::Read {
                generation,
                stream_id: request.stream_id,
                result: read_local_file(&entries, &request, &cancel),
            },
            Command::StartDownload(start) => {
                let generation = start.generation;
                let result = prepare_download(&mut download, root, session_id, start);
                Completion::Download { generation, result }
            }
            Command::FeedDownload {
                generation,
                response,
                stream_id,
            } => {
                let result = match download.take() {
                    Some((active, mut current)) if active == generation => {
                        let result = current
                            .receive(&response)
                            .and_then(|()| current.next_step(stream_id));
                        match result {
                            Ok(DownloadProgress::Request(request)) => {
                                download = Some((generation, current));
                                Ok(DownloadProgress::Request(request))
                            }
                            Ok(complete) => Ok(complete),
                            Err(error) => {
                                if let Err(cleanup) = current.abort() {
                                    Err(error.with_source(cleanup))
                                } else {
                                    Err(error)
                                }
                            }
                        }
                    }
                    Some(previous) => {
                        download = Some(previous);
                        Err(AppError::cancelled("RDP 剪贴板下载已过期"))
                    }
                    None => Err(AppError::cancelled("RDP 剪贴板下载已取消")),
                };
                Completion::Download { generation, result }
            }
            Command::AbortDownload { generation } => match download.take() {
                Some((active, mut previous)) if active == generation => {
                    if let Err(error) = previous.abort() {
                        Completion::CleanupFailed(error)
                    } else {
                        continue;
                    }
                }
                Some(other) => {
                    download = Some(other);
                    continue;
                }
                None => continue,
            },
        };
        if completions.send(completion).is_err() {
            break;
        }
    }
    if let Some((_, mut current)) = download {
        current.abort()?;
    }
    cleanup_empty_session(root, session_id)
}

/// 准备失败时同步报告清理失败，不能只在 Drop 中记录并伪装为已回收。
fn prepare_download(
    slot: &mut Option<(u64, RemoteClipboardDownload)>,
    root: &std::path::Path,
    session_id: Uuid,
    start: DownloadStart,
) -> AppResult<DownloadProgress> {
    let DownloadStart {
        generation,
        files,
        data_id,
        stream_id,
        cancel,
    } = start;
    if let Some((_, mut previous)) = slot.take() {
        previous.abort()?;
    }
    let mut next =
        RemoteClipboardDownload::create(root, session_id, Uuid::new_v4(), &files, data_id, cancel)?;
    match next.next_step(stream_id) {
        Ok(progress) => {
            if matches!(progress, DownloadProgress::Request(_)) {
                *slot = Some((generation, next));
            }
            Ok(progress)
        }
        Err(error) => {
            if let Err(cleanup) = next.abort() {
                Err(error.with_source(cleanup))
            } else {
                Err(error)
            }
        }
    }
}
