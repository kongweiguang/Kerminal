//! Session-based clipboard scheduling for actors: generation, queue, format notifications, and completion events.
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use ironrdp_cliprdr::pdu::{
    ClipboardFormatId, FileContentsRequest, FileContentsResponse, FileDescriptor,
    OwnedFileContentsResponse,
};
use ironrdp_session::ActiveStage;
use kerminal_application::{
    AppError, AppResult,
    connections::rdp_session::{RdpSessionEvent, RdpSessionPhase},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[path = "worker_clipboard_files/offers.rs"]
mod offers;

use super::{
    cliprdr::TextClipboardBackend,
    cliprdr_download::{DOWNLOAD_CHUNK_BYTES, DownloadProgress},
    cliprdr_file_worker::{Completion, FileWorker},
    cliprdr_files::LocalFileEntry,
    events::EventHub,
    worker_clipboard::clipboard,
    worker_clipboard_io::{backend, report, request_file, submit_file_response},
};

const DROP_TIMEOUT: Duration = Duration::from_secs(5);
const FILE_OFFER_TIMEOUT: Duration = Duration::from_secs(30);
const TIMEOUT_TICK: Duration = Duration::from_secs(1);

struct PendingLocal {
    generation: u64,
    target: Option<(u16, u16)>,
    deadline: Instant,
    entries: Option<Arc<[LocalFileEntry]>>,
}

/// The owner of file I/O has the same lifespan as a session. All receipts must be processed through the current clipboard generation gate.
pub(super) struct ClipboardFileManager {
    worker: Option<FileWorker>,
    session_id: Uuid,
    cache_root: PathBuf,
    close: CancellationToken,
    current_cancel: CancellationToken,
    generation: u64,
    pending_local: Option<PendingLocal>,
    pending_remote: Option<(u64, ClipboardFormatId)>,
    pending_drop: bool,
    local: Option<(u64, Arc<[LocalFileEntry]>)>,
    local_streams: HashSet<u32>,
    rejected_streams: HashSet<u32>,
    download_active: Option<u64>,
    remote_stream: Option<u32>,
    abort_pending: Option<u64>,
    disabled: bool,
    remote_paths: Vec<PathBuf>,
    next_stream: u32,
    last_timeout_tick: Instant,
}

impl ClipboardFileManager {
    /// The cache root and session ID are provided by the factory, preventing the deletion range from being inferred from remote content.
    pub(super) fn new(session_id: Uuid, root: PathBuf, close: CancellationToken) -> Self {
        Self {
            worker: None,
            session_id,
            cache_root: root,
            current_cancel: close.child_token(),
            close,
            generation: 0,
            pending_local: None,
            pending_remote: None,
            pending_drop: false,
            local: None,
            local_streams: HashSet::new(),
            rejected_streams: HashSet::new(),
            download_active: None,
            remote_stream: None,
            abort_pending: None,
            disabled: false,
            remote_paths: Vec::new(),
            next_stream: 1,
            last_timeout_tick: Instant::now(),
        }
    }

    /// When copying a new file, first verify the clipboard capability and disabled status of the local file, then invalidate the old generation and assign the recursive scanning task to the blocking thread.
    ///
    /// @author kongweiguang
    pub(super) fn begin_local(
        &mut self,
        stage: &mut ActiveStage,
        paths: Vec<PathBuf>,
        target: Option<(u16, u16)>,
    ) -> AppResult<()> {
        if self.disabled || !TextClipboardBackend::supports_file_clipboard() {
            return Err(AppError::capability_not_supported("RDP file clipboard"));
        }
        self.synchronize(stage)?;
        if target.is_none() && !self.remote_paths.is_empty() && paths == self.remote_paths {
            return Ok(());
        }
        let generation = backend(stage)?.begin_file_copy();
        self.reset_generation(generation)?;
        let cancel = self.current_cancel.clone();
        self.ensure_worker()?.scan(generation, paths, cancel)?;
        self.pending_drop = target.is_some();
        self.pending_local = Some(PendingLocal {
            generation,
            target,
            deadline: Instant::now()
                + if target.is_some() {
                    DROP_TIMEOUT
                } else {
                    FILE_OFFER_TIMEOUT
                },
            entries: None,
        });
        Ok(())
    }

    /// The remote list may arrive earlier than the channel is ready. It will be stored in a temporary format and the request will be sent after it becomes ready.
    pub(super) fn request_remote_list(
        &mut self,
        stage: &mut ActiveStage,
        generation: u64,
        format: ClipboardFormatId,
    ) -> AppResult<Option<Vec<u8>>> {
        if self.disabled || !TextClipboardBackend::supports_file_clipboard() {
            return Err(AppError::capability_not_supported("RDP file clipboard"));
        }
        self.synchronize(stage)?;
        if generation != self.generation {
            return Ok(None);
        }
        self.pending_remote = Some((generation, format));
        self.request_remote_ready(stage)
    }

    /// The remote file list is only entered into the exclusive batch after being verified by the original PDU. Subsequent blocks remain in the same generation.
    pub(super) fn start_remote(
        &mut self,
        stage: &mut ActiveStage,
        generation: u64,
        files: Vec<FileDescriptor>,
        data_id: Option<u32>,
    ) -> AppResult<()> {
        if self.disabled || !TextClipboardBackend::supports_file_clipboard() {
            return Err(AppError::capability_not_supported("RDP file clipboard"));
        }
        self.synchronize(stage)?;
        if generation != self.generation {
            return Ok(());
        }
        let stream_id = self.allocate_stream()?;
        let cancel = self.current_cancel.clone();
        self.ensure_worker()?
            .start_download(generation, files, data_id, stream_id, cancel)?;
        self.download_active = Some(generation);
        self.remote_stream = None;
        Ok(())
    }

    /// Only the currently in-transit stream is made available, afin to prevent the rejection of large files during upstream recombination process.
    pub(super) fn active_stream(&self) -> Option<u32> {
        self.remote_stream
    }

    /// The maximum size of a file stream block is 64 KiB. Therefore, maliciously crafted responses cannot be placed in the blocking queue.
    pub(super) fn remote_response(
        &mut self,
        generation: u64,
        response: OwnedFileContentsResponse,
    ) -> AppResult<()> {
        if generation != self.generation
            || self.download_active != Some(generation)
            || self.remote_stream != Some(response.stream_id())
        {
            return Ok(());
        }
        self.remote_stream = None;
        if response.data().len() > DOWNLOAD_CHUNK_BYTES as usize {
            self.cancel_download()?;
            return Err(AppError::invalid("远端 RDP 文件块过大"));
        }
        let stream_id = self.allocate_stream()?;
        let result = self
            .worker
            .as_ref()
            .ok_or_else(|| AppError::infrastructure("RDP 文件剪贴板工作线程不可用"))?
            .feed_download(generation, response, stream_id);
        if let Err(error) = result {
            return match self.cancel_download() {
                Ok(()) => Err(error),
                Err(cleanup) => Err(error.with_source(cleanup)),
            };
        }
        Ok(())
    }

    /// The read request only uses the currently available file tables. If the tables become outdated or the request fails to process due to some reason, a protocol error will be returned.
    pub(super) fn local_request(
        &mut self,
        generation: u64,
        request: FileContentsRequest,
    ) -> AppResult<Option<FileContentsResponse<'static>>> {
        let Some((active, entries)) = &self.local else {
            return Ok(Some(FileContentsResponse::new_error(request.stream_id)));
        };
        if generation != self.generation || *active != generation {
            return Ok(Some(FileContentsResponse::new_error(request.stream_id)));
        }
        let stream_id = request.stream_id;
        if self.local_streams.contains(&stream_id) {
            self.rejected_streams.insert(stream_id);
            return Ok(Some(FileContentsResponse::new_error(stream_id)));
        }
        let Some(worker) = self.worker.as_ref() else {
            return Ok(Some(FileContentsResponse::new_error(stream_id)));
        };
        if worker
            .read(
                generation,
                entries.clone(),
                request,
                self.current_cancel.clone(),
            )
            .is_err()
        {
            return Ok(Some(FileContentsResponse::new_error(stream_id)));
        }
        self.local_streams.insert(stream_id);
        Ok(None)
    }

    /// The cancel signal from a delayed previous generation cannot interrupt the ongoing scanning or downloading of new files.
    pub(super) fn cancel_remote_generation(&mut self, generation: u64) -> AppResult<()> {
        if self.download_active == Some(generation) {
            self.cancel_download()
        } else {
            Ok(())
        }
    }

    /// Cancel or close the previously invalid token, then proceed with the serial cleanup of unfinished batches.
    pub(super) fn cancel_download(&mut self) -> AppResult<()> {
        self.current_cancel.cancel();
        self.current_cancel = self.close.child_token();
        self.remote_stream = None;
        if let Some(generation) = self.download_active.take() {
            let result = self
                .worker
                .as_ref()
                .ok_or_else(|| AppError::infrastructure("RDP 文件剪贴板工作线程不可用"))?
                .abort_download(generation);
            if let Err(error) = result {
                self.abort_pending = Some(generation);
                return Err(error);
            }
        }
        Ok(())
    }

    /// The timeout occurred when the thread was processing the scheduled results, handling the deadline for drag-and-drop operations, and handling file requests from IronRDP.
    pub(super) fn poll(
        &mut self,
        stage: &mut ActiveStage,
        events: &EventHub,
        phase: RdpSessionPhase,
    ) -> AppResult<Vec<Vec<u8>>> {
        if self.pending_drop && backend(stage)?.current_generation() != self.generation {
            report(events, phase, "RDP 文件拖放已取消")?;
            self.pending_drop = false;
        }
        self.synchronize(stage)?;
        let mut frames = Vec::new();
        if self.disabled {
            return Ok(frames);
        }
        if let Some(generation) = self.abort_pending
            && self
                .worker
                .as_ref()
                .is_some_and(|worker| worker.abort_download(generation).is_ok())
        {
            self.abort_pending = None;
        }
        if self
            .pending_local
            .as_ref()
            .is_some_and(|pending| Instant::now() >= pending.deadline)
        {
            let message = if self.pending_drop {
                "RDP 文件拖放等待确认超时"
            } else {
                "RDP 文件剪贴板等待通道超时"
            };
            self.current_cancel.cancel();
            self.pending_local = None;
            self.pending_drop = false;
            report(events, phase, message)?;
        }
        if backend(stage)?.expire_drop() {
            self.pending_drop = false;
            report(events, phase, "RDP 文件拖放等待确认超时")?;
        }
        let completions = match self
            .worker
            .as_ref()
            .map(FileWorker::take_completions)
            .transpose()
        {
            Ok(Some(completions)) => completions,
            Ok(None) => Vec::new(),
            Err(error) => {
                self.disabled = true;
                report(events, phase, error.public_message())?;
                return Ok(frames);
            }
        };
        for completion in completions {
            match completion {
                Completion::Scanned { generation, result } if generation == self.generation => {
                    if let Some(pending) = self
                        .pending_local
                        .as_mut()
                        .filter(|pending| pending.generation == generation)
                    {
                        match result {
                            Ok(entries) => pending.entries = Some(entries),
                            Err(error) => {
                                self.pending_local = None;
                                self.pending_drop = false;
                                report(events, phase, error.public_message())?;
                            }
                        }
                    }
                }
                Completion::Scanned { .. } => {}
                Completion::Read {
                    generation,
                    stream_id,
                    result,
                } => {
                    self.local_streams.remove(&stream_id);
                    if self.rejected_streams.remove(&stream_id) {
                        continue;
                    }
                    let response = if generation == self.generation {
                        result.unwrap_or_else(|_| FileContentsResponse::new_error(stream_id))
                    } else {
                        FileContentsResponse::new_error(stream_id)
                    };
                    frames.push(submit_file_response(stage, response)?);
                }
                Completion::Download { generation, result } if generation == self.generation => {
                    match result {
                        Ok(DownloadProgress::Request(request)) => {
                            let stream_id = request.stream_id;
                            match request_file(stage, request) {
                                Ok(frame) => {
                                    self.remote_stream = Some(stream_id);
                                    frames.push(frame);
                                }
                                Err(error) => {
                                    self.cancel_download()?;
                                    report(events, phase, error.public_message())?;
                                }
                            }
                        }
                        Ok(DownloadProgress::Complete { count, paths }) => {
                            self.download_active = None;
                            self.remote_stream = None;
                            self.remote_paths = paths.clone();
                            events.publish(RdpSessionEvent::ClipboardFilesReceived {
                                count,
                                paths,
                            })?;
                        }
                        Err(error) => {
                            self.download_active = None;
                            self.remote_stream = None;
                            report(events, phase, error.public_message())?;
                        }
                    }
                }
                Completion::Download { .. } => {}
                Completion::CleanupFailed(error) => report(events, phase, error.public_message())?,
            }
        }
        if let Some(frame) = self.announce_ready(stage, events, phase)? {
            frames.push(frame);
        }
        match self.request_remote_ready(stage) {
            Ok(Some(frame)) => frames.push(frame),
            Ok(None) => {}
            Err(error) => {
                self.pending_remote = None;
                report(events, phase, error.public_message())?;
            }
        }
        if self.last_timeout_tick.elapsed() >= TIMEOUT_TICK {
            let messages = clipboard(stage)?.drive_timeouts().map_err(|error| {
                AppError::infrastructure_with_source("处理 RDP 剪贴板超时失败", error)
            })?;
            frames.push(
                stage
                    .process_svc_processor_messages(messages)
                    .map_err(|error| {
                        AppError::infrastructure_with_source("编码 RDP 剪贴板超时响应失败", error)
                    })?,
            );
            self.last_timeout_tick = Instant::now();
        }
        Ok(frames)
    }

    /// Upon receiving a matching ACK or failing to complete the drag-and-drop operation, the system will automatically retire the process. This prevents duplicate reports during shutdown processes.
    pub(super) fn finish_drop(&mut self) {
        self.pending_drop = false;
    }

    /// The drag-and-drop operation failed at the end of the connection process. The return value is used to indicate the neutral state of the situation.
    pub(super) fn cancel_drop(&mut self) -> bool {
        let pending = self.pending_drop;
        self.pending_drop = false;
        pending
    }

    /// Reactivate by canceling the file tasks and old ACK targets. The locally published cache remains available for pasting.
    pub(super) fn reactivate(&mut self, stage: &mut ActiveStage) -> AppResult<bool> {
        let pending = self.cancel_drop() | backend(stage)?.reset_file_transfers();
        self.synchronize(stage)?;
        Ok(pending)
    }

    /// Wait for the file thread to be reclaimed when the connection is terminated. The timeout is controlled by a unified closing deadline set at the upper level.
    pub(super) async fn shutdown(self) -> AppResult<()> {
        self.current_cancel.cancel();
        if let Some(worker) = self.worker {
            worker.shutdown().await
        } else {
            Ok(())
        }
    }

    /// Only the first real file operation will occupy a blocking thread. Plain text and image sessions do not retain idle threads.
    fn ensure_worker(&mut self) -> AppResult<&FileWorker> {
        if self.worker.is_none() {
            self.worker = Some(FileWorker::start(
                self.session_id,
                self.cache_root.clone(),
                self.close.clone(),
            ));
        }
        self.worker
            .as_ref()
            .ok_or_else(|| AppError::infrastructure("RDP 文件剪贴板工作线程不可用"))
    }

    /// Changes in the server-side or local clipboard will cancel the old tasks, preventing expired results from overwriting new content.
    fn synchronize(&mut self, stage: &mut ActiveStage) -> AppResult<()> {
        let generation = backend(stage)?.current_generation();
        if generation != self.generation {
            self.reset_generation(generation)?;
        }
        Ok(())
    }

    /// Keep the same stream ID to prevent conflicts between old files and the next download.
    fn allocate_stream(&mut self) -> AppResult<u32> {
        let stream = self.next_stream;
        self.next_stream = self
            .next_stream
            .checked_add(1)
            .ok_or_else(|| AppError::conflict("RDP 文件流编号耗尽"))?;
        Ok(stream)
    }

    /// Before advancing to the next generation, cancel any old I/O operations and delayed drag-and-drop actions. The results of the old cache cannot be published again.
    fn reset_generation(&mut self, generation: u64) -> AppResult<()> {
        self.cancel_download()?;
        self.pending_local = None;
        self.pending_remote = None;
        self.local = None;
        self.remote_paths.clear();
        self.generation = generation;
        Ok(())
    }
}
