//! CLIPRDR file generation, request association, and drag-and-drop confirmation status.
//!
//! @author kongweiguang

use std::{collections::VecDeque, time::Instant};

use ironrdp_cliprdr::pdu::{ClipboardFormatId, FileDescriptor};
use kerminal_application::{AppError, AppResult};

use super::{ClipboardAction, MAX_PENDING_ACTIONS, TextClipboardBackend};
use crate::connections::rdp_embedded::cliprdr_drop::{ClipboardDropTracker, DropAcknowledgement};

/// The file status shares the same generation as the text, but is saved in a separate FIFO to prevent mistaking the text response for a file list.
#[derive(Default)]
pub(super) struct FileState {
    pub(super) requests: VecDeque<(u64, ClipboardFormatId)>,
    pub(super) local_generation: Option<u64>,
    pub(super) remote_generation: Option<u64>,
    pub(super) drops: ClipboardDropTracker,
}

impl TextClipboardBackend {
    /// Before scanning, it is necessary to advance the generation and invalidate old snapshots. Late scanning and reading results cannot take over the newly replicated data.
    pub fn begin_file_copy(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.local_text = None;
        self.local_image = None;
        self.local_hash = None;
        self.remote_hash = None;
        self.local_image_hash = None;
        self.remote_image_hash = None;
        self.local_pending = false;
        self.file_state.local_generation = None;
        self.file_state.remote_generation = None;
        self.file_state.drops.cancel();
        self.generation
    }

    /// The actor uses the same generation gate to scan, download, and read file-range results that are delayed.
    pub fn current_generation(&self) -> u64 {
        self.generation
    }

    /// Only the list of files that have been encoded and assigned to the channel can respond to subsequent file stream requests.
    pub fn mark_file_advertised(
        &mut self,
        generation: u64,
        target: Option<(u16, u16)>,
    ) -> AppResult<()> {
        if generation != self.generation {
            return Err(AppError::cancelled("RDP 剪贴板文件复制已过期"));
        }
        self.file_state
            .drops
            .announced(generation, target, Instant::now())?;
        self.file_state.local_generation = Some(generation);
        Ok(())
    }

    /// All text and image files must also be sent to the ACK queue to avoid triggering drag-and-drop operations due to outdated ACK signals.
    pub fn mark_non_file_advertised(&mut self) -> AppResult<()> {
        self.file_state
            .drops
            .announced(self.generation, None, Instant::now())?;
        self.local_pending = false;
        Ok(())
    }

    /// If an old FAIL message is received from the upstream side, the current file table will be cleared. Therefore, new file notifications must wait for the corresponding ACK messages to be sent first.
    pub fn can_advertise_file(&self) -> bool {
        !self.file_state.drops.has_unacknowledged()
    }

    /// Send a request for the registration format before sending the data. The original frame interceptor will then identify the earliest response from the file list.
    pub fn mark_file_requested(
        &mut self,
        generation: u64,
        format: ClipboardFormatId,
    ) -> AppResult<bool> {
        if generation != self.generation {
            return Ok(false);
        }
        if self.pending_requests.len() >= MAX_PENDING_ACTIONS {
            return Err(AppError::conflict("RDP 剪贴板待处理请求过多"));
        }
        self.pending_requests.push_back((generation, format));
        self.file_state.requests.push_back((generation, format));
        Ok(true)
    }

    /// The original name checking mechanism is only activated when the first element in the list to be responded to is a file.
    pub fn expecting_file_response(&self) -> bool {
        self.pending_requests.front().is_some()
            && self.pending_requests.front() == self.file_state.requests.front()
    }

    /// When the upstream list is successfully parsed, the same request is consumed; name security is still ensured by the original frame gate before entering the upstream.
    pub(super) fn accept_file_list(&mut self, files: &[FileDescriptor], data_id: Option<u32>) {
        let Some(request) = self.pending_requests.pop_front() else {
            self.enqueue(ClipboardAction::FileFailed(
                "RDP 剪贴板收到未请求的文件列表",
            ));
            return;
        };
        if self.file_state.requests.pop_front() != Some(request) {
            self.enqueue(ClipboardAction::FileFailed(
                "RDP 剪贴板文件列表响应顺序无效",
            ));
            return;
        }
        if request.0 != self.generation {
            return;
        }
        self.file_state.remote_generation = Some(request.0);
        self.enqueue(ClipboardAction::RemoteFiles {
            generation: request.0,
            files: files.to_vec(),
            data_id,
        });
    }

    /// Error responses also need to be processed through the file FIFO. Otherwise, subsequent images or text messages might be misinterpreted as part of the file list.
    pub(super) fn retire_failed_file_request(&mut self, request: (u64, ClipboardFormatId)) -> bool {
        if self.file_state.requests.front() == Some(&request) {
            self.file_state.requests.pop_front();
            true
        } else {
            false
        }
    }

    /// ACK is associated with the announcement FIFO. Only successful ACKs that match the current generation can trigger clicks and pasting.
    pub(super) fn handle_file_ack(&mut self, ok: bool) -> bool {
        match self
            .file_state
            .drops
            .acknowledge(ok, self.generation, Instant::now())
        {
            DropAcknowledgement::None => false,
            DropAcknowledgement::Paste(input) => {
                self.enqueue(ClipboardAction::DropInput(input));
                false
            }
            DropAcknowledgement::Rejected => {
                self.enqueue(ClipboardAction::DropFailed("远端拒绝 RDP 文件拖放"));
                true
            }
            DropAcknowledgement::TimedOut => {
                self.enqueue(ClipboardAction::DropFailed("RDP 文件拖放等待确认超时"));
                true
            }
        }
    }

    /// Periodic drive timeout; late ACKs will still be processed according to the original FIFO, but no further input events can be triggered.
    pub fn expire_drop(&mut self) -> bool {
        self.file_state.drops.expire(Instant::now())
    }

    /// When the channel is re-activated and the connection is closed, the old targets that could have been pasted are not retained.
    pub fn reset_file_transfers(&mut self) -> bool {
        self.generation = self.generation.wrapping_add(1);
        self.file_state.local_generation = None;
        self.file_state.remote_generation = None;
        self.file_state.drops.cancel()
    }
}
