//! CLIPRDR 文件代次、请求关联及拖放确认状态。
//!
//! @author kongweiguang

use std::{collections::VecDeque, time::Instant};

use ironrdp_cliprdr::pdu::{ClipboardFormatId, FileDescriptor};
use kerminal_application::{AppError, AppResult};

use super::{ClipboardAction, MAX_PENDING_ACTIONS, TextClipboardBackend};
use crate::connections::rdp_embedded::cliprdr_drop::{ClipboardDropTracker, DropAcknowledgement};

/// 文件状态与文本共用代次，但单独保存 FIFO，避免误把文本响应当作文件列表。
#[derive(Default)]
pub(super) struct FileState {
    pub(super) requests: VecDeque<(u64, ClipboardFormatId)>,
    pub(super) local_generation: Option<u64>,
    pub(super) remote_generation: Option<u64>,
    pub(super) drops: ClipboardDropTracker,
}

impl TextClipboardBackend {
    /// 扫描前先推进代次并失效旧快照，迟到的扫描和读取结果不能接管新复制。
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

    /// actor 使用同一代次门禁扫描、下载和文件范围读取的迟到结果。
    pub fn current_generation(&self) -> u64 {
        self.generation
    }

    /// 只有已编码并交给通道的文件列表才能响应后续文件流请求。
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

    /// 所有文本和图片格式列表也必须进入 ACK 队列，防止旧 ACK 触发拖放。
    pub fn mark_non_file_advertised(&mut self) -> AppResult<()> {
        self.file_state
            .drops
            .announced(self.generation, None, Instant::now())?;
        self.local_pending = false;
        Ok(())
    }

    /// 上游收到旧 FAIL 会清除当前文件表，因此新文件通告必须等前序 ACK。
    pub fn can_advertise_file(&self) -> bool {
        !self.file_state.drops.has_unacknowledged()
    }

    /// 发送前登记格式请求，原始帧拦截器据此识别最早的文件列表响应。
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

    /// 仅当当前待回应队首是文件列表时才启用原始名称检查。
    pub fn expecting_file_response(&self) -> bool {
        self.pending_requests.front().is_some()
            && self.pending_requests.front() == self.file_state.requests.front()
    }

    /// 上游已成功解析列表时消费同一请求；名称安全仍由进入上游前的原始帧门禁保证。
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

    /// 错误响应也必须消费文件 FIFO，否则后续图片或文本会被误认成文件列表。
    pub(super) fn retire_failed_file_request(&mut self, request: (u64, ClipboardFormatId)) -> bool {
        if self.file_state.requests.front() == Some(&request) {
            self.file_state.requests.pop_front();
            true
        } else {
            false
        }
    }

    /// ACK 与通告 FIFO 关联，只有匹配当前代次的成功 ACK 可以触发点击和粘贴。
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

    /// 周期驱动超时；迟到 ACK 仍按原有 FIFO 消费但不能再触发输入。
    pub fn expire_drop(&mut self) -> bool {
        self.file_state.drops.expire(Instant::now())
    }

    /// 通道重激活和连接关闭不保留可触发粘贴的旧目标。
    pub fn reset_file_transfers(&mut self) -> bool {
        self.generation = self.generation.wrapping_add(1);
        self.file_state.local_generation = None;
        self.file_state.remote_generation = None;
        self.file_state.drops.cancel()
    }
}
