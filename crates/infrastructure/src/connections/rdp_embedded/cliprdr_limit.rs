//! Limit the memory usage of the remote clipboard and directory messages before the static channel reconfiguration.
//!
//! @author kongweiguang

use ironrdp_core::{Decode, ReadCursor};
use ironrdp_pdu::rdp::vc::{ChannelControlFlags, ChannelPduHeader};
use kerminal_application::{AppError, AppResult};

use crate::platform::rdp_clipboard::image::MAX_IMAGE_BYTES;

// Images can exceed 16 MiB in size; text data, however, is still limited to 2 MiB per entry, with decoding and writing operations being constrained accordingly.
const MAX_CHANNEL_MESSAGE: usize = MAX_IMAGE_BYTES + 8;
// The single read/write limit for native RDPDR is 1 MiB, with additional space available for channels and device headers.
const MAX_DRIVE_MESSAGE: usize = 1024 * 1024 + 64 * 1024;

/// Track the cumulative length of fragments, to prevent any attempts at malicious manipulation or compression markers from bypassing the memory boundaries before recombination.
pub struct ClipboardPduLimit {
    accumulated: usize,
    active: bool,
    max_message: usize,
}

impl Default for ClipboardPduLimit {
    /// By default, clipboard messages are restricted to maintain the existing call semantics.
    fn default() -> Self {
        Self {
            accumulated: 0,
            active: false,
            max_message: MAX_CHANNEL_MESSAGE,
        }
    }
}

impl ClipboardPduLimit {
    /// The directory channel maintains the status of shards separately and uses a bounded message budget with native file I/O.
    pub fn for_rdpdr() -> Self {
        Self {
            accumulated: 0,
            active: false,
            max_message: MAX_DRIVE_MESSAGE,
        }
    }

    /// The shards that have been handed over to the upstream party must continue to use the same quota path and cannot switch gate midway.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Before allocating or adding chunks to the upstream ChunkProcessor, check the declared length of the data and the total number of fragments involved.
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
