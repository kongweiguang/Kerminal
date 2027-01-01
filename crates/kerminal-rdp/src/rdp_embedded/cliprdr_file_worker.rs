//! The managed blocking thread is responsible for processing clipboard operations, range reading, and streaming writes.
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

/// The completion notification should include the original generation information. The actor must recheck this information before responding or publishing anything.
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

/// The actor only uses non-blocking try_send/try_recv operations. When shutting down, it first disconnects from the queue, then waits for the actual thread to exit.
pub(super) struct FileWorker {
    requests: Option<SyncSender<Command>>,
    completions: Option<Receiver<Completion>>,
    task: Option<JoinHandle<AppResult<()>>>,
}

impl FileWorker {
    /// The same session exclusively occupies a thread and caches the identity. All disk read and write operations are not performed on the Tokio actor.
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

    /// The scan task is canceled using a token. A new clipboard generation can be used to end the recursive scanning earlier.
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

    /// Range reading only uses the local snapshot obtained during scanning, without combining the paths provided from remote locations.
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

    /// Both batch preparation and initial disk creation processes are delayed in the blocking queue. The network actor does not wait for the file system to complete before proceeding.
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

    /// Only one block with a limited size can be submitted at a time. The next block can only be requested after the current one is written to the destination.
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

    /// Cancel the processing of unfinished batches through the same FIFO, to prevent concurrent deletion with previous writes.
    pub(super) fn abort_download(&self, generation: u64) -> AppResult<()> {
        self.enqueue(Command::AbortDownload { generation })
    }

    /// If the queue is full or the thread exits, a explicit failure must be reported. It’s not possible to wait in the actor until there is enough space on the disk for the thread to continue working.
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

    /// In each session, only the currently available notifications are extracted to avoid blocking the input and rendering processes.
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

    /// Wait for the threads after disconnecting from the queue, to prevent any issues during shutdown due to stuck worker threads in the bounded message queue.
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

/// Sequentially execute the blocking I/O operations of a managed session, and abort any unfinished downloads before exiting.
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

/// When preparation fails, a synchronization report should be generated to indicate the failure. It cannot be simply recorded in the Drop and pretended to be reclaimed.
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
