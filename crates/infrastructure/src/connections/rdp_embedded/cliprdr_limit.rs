//! 在静态通道重组之前限制远端剪贴板和目录消息的内存占用。
//!
//! @author kongweiguang

use ironrdp_core::{Decode, ReadCursor};
use ironrdp_pdu::rdp::vc::{ChannelControlFlags, ChannelPduHeader};
use kerminal_application::{AppError, AppResult};

use crate::platform::rdp_clipboard::image::MAX_IMAGE_BYTES;

// 图片可达 16 MiB；文本仍在解码和写入边界单独限制为 2 MiB。
const MAX_CHANNEL_MESSAGE: usize = MAX_IMAGE_BYTES + 8;
// 原生 RDPDR 单次读写限制 1 MiB，额外空间容纳通道与设备头。
const MAX_DRIVE_MESSAGE: usize = 1024 * 1024 + 64 * 1024;

/// 跟踪分片累计长度，避免恶意声明或压缩标记绕过重组前的内存边界。
pub struct ClipboardPduLimit {
    accumulated: usize,
    active: bool,
    max_message: usize,
}

impl Default for ClipboardPduLimit {
    /// 默认限制剪贴板消息，保留既有调用语义。
    fn default() -> Self {
        Self {
            accumulated: 0,
            active: false,
            max_message: MAX_CHANNEL_MESSAGE,
        }
    }
}

impl ClipboardPduLimit {
    /// 目录通道单独维护分片状态，且使用原生文件 I/O 的有界消息预算。
    pub fn for_rdpdr() -> Self {
        Self {
            accumulated: 0,
            active: false,
            max_message: MAX_DRIVE_MESSAGE,
        }
    }

    /// 已交给上游的分片必须继续使用同一限额路径，不能中途切换门禁。
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// 在上游 ChunkProcessor 分配或追加前检查声明长度及实际分片总量。
    pub fn inspect(&mut self, payload: &[u8]) -> AppResult<()> {
        let mut cursor = ReadCursor::new(payload);
        let header = ChannelPduHeader::decode(&mut cursor)
            .map_err(|error| AppError::infrastructure_with_source("RDP 静态通道头无效", error))?;
        if usize::try_from(header.length).map_or(true, |length| length > self.max_message) {
            return Err(AppError::invalid("RDP 静态通道消息过大"));
        }
        let first = header.flags.contains(ChannelControlFlags::FLAG_FIRST);
        let last = header.flags.contains(ChannelControlFlags::FLAG_LAST);
        if first {
            if self.active {
                return Err(AppError::invalid("RDP 静态通道分片顺序无效"));
            }
            self.accumulated = 0;
            self.active = true;
        } else if last && !self.active {
            return Err(AppError::invalid("RDP 静态通道分片缺少起始块"));
        }
        let total = self
            .accumulated
            .checked_add(cursor.remaining().len())
            .ok_or_else(|| AppError::invalid("RDP 静态通道消息过大"))?;
        if total > self.max_message {
            return Err(AppError::invalid("RDP 静态通道消息过大"));
        }
        if self.active && !last {
            self.accumulated = total;
        } else {
            self.accumulated = 0;
            self.active = false;
        }
        Ok(())
    }
}
