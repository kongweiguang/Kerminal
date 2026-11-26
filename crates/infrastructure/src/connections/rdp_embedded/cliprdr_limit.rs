//! 在静态通道重组之前限制远端剪贴板消息的内存占用。
//!
//! @author kongweiguang

use ironrdp_core::{Decode, ReadCursor};
use ironrdp_pdu::rdp::vc::{ChannelControlFlags, ChannelPduHeader};
use kerminal_application::{AppError, AppResult};

use super::cliprdr::MAX_CLIPBOARD_BYTES;

// CLIPRDR PDU 自身还有 8 字节头；文本内容上限不包括该头。
const MAX_CHANNEL_MESSAGE: usize = MAX_CLIPBOARD_BYTES + 8;

/// 跟踪分片累计长度，避免恶意声明或压缩标记绕过重组前的内存边界。
#[derive(Default)]
pub struct ClipboardPduLimit {
    accumulated: usize,
    active: bool,
}

impl ClipboardPduLimit {
    /// 在上游 ChunkProcessor 分配或追加前检查声明长度及实际分片总量。
    pub fn inspect(&mut self, payload: &[u8]) -> AppResult<()> {
        let mut cursor = ReadCursor::new(payload);
        let header = ChannelPduHeader::decode(&mut cursor)
            .map_err(|error| AppError::infrastructure_with_source("RDP 剪贴板通道头无效", error))?;
        if usize::try_from(header.length).map_or(true, |length| length > MAX_CHANNEL_MESSAGE) {
            return Err(AppError::invalid("RDP 剪贴板消息过大"));
        }
        let first = header.flags.contains(ChannelControlFlags::FLAG_FIRST);
        let last = header.flags.contains(ChannelControlFlags::FLAG_LAST);
        if first {
            if self.active {
                return Err(AppError::invalid("RDP 剪贴板分片顺序无效"));
            }
            self.accumulated = 0;
            self.active = true;
        } else if last && !self.active {
            return Err(AppError::invalid("RDP 剪贴板分片缺少起始块"));
        }
        let total = self
            .accumulated
            .checked_add(cursor.remaining().len())
            .ok_or_else(|| AppError::invalid("RDP 剪贴板消息过大"))?;
        if total > MAX_CHANNEL_MESSAGE {
            return Err(AppError::invalid("RDP 剪贴板消息过大"));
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
