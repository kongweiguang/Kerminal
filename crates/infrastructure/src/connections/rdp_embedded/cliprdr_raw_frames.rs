//! Cache the clipboard slices that need verification. In case of rejection, only a failure response will be sent to IronRDP.
//!
//! @author kongweiguang

use std::borrow::Cow;

use ironrdp_cliprdr::pdu::{ClipboardPdu, FileContentsResponse, FormatDataResponse};
use ironrdp_core::{Decode, ReadCursor, encode_vec};
use ironrdp_pdu::{
    mcs::{SendDataIndication, decode_send_data_indication},
    rdp::vc::{ChannelControlFlags, ChannelPduHeader},
    x224::X224,
};
use kerminal_application::{AppError, AppResult};

use super::cliprdr_raw::validate_file_list_pdu;
use crate::platform::rdp_clipboard::image::MAX_IMAGE_BYTES;

const MAX_FRAGMENTS: usize = 16_384;

/// Maintain the original order of the MCS frames; only replacing the entire file list at once is allowed.
pub enum RawFrameDecision {
    Pending,
    Forward {
        frames: Vec<Vec<u8>>,
        rejected: bool,
    },
}

/// All clipboard PDUs are subject to bounded recombination. Only after confirming the request type can the upstream data be released.
#[derive(Default)]
pub struct RawClipboardGate {
    frames: Vec<Vec<u8>>,
    bytes: Vec<u8>,
    expected: Option<usize>,
    fragments: usize,
    discard: bool,
    failure_stream: Option<u32>,
    expected_file_seen: bool,
    compressed: bool,
    route: Option<(u16, u16)>,
}

impl RawClipboardGate {
    /// The started shards must continue to be processed by the same gate, even if the clipboard generation changes during the process.
    pub fn is_buffering(&self) -> bool {
        self.expected.is_some()
    }

    /// Even unfragmented messages are checked first. After all other messages are fully released, they are then sent to the upstream system in their original order.
    pub fn push(&mut self, frame: Vec<u8>, expecting_file: bool) -> AppResult<RawFrameDecision> {
        self.push_inner(frame, expecting_file, None)
    }

    /// For identified oversized file blocks, only the stream ID is retained. All subsequent fragments are discarded and converted into failure responses for that stream.
    pub fn push_oversized_content(
        &mut self,
        frame: Vec<u8>,
        stream_id: u32,
    ) -> AppResult<RawFrameDecision> {
        self.push_inner(frame, true, Some(stream_id))
    }

    /// During the sharding process, the initial failure type should be retained. This ensures that changes in the clipboard generation do not lead to incorrect responses for other requests.
    fn push_inner(
        &mut self,
        frame: Vec<u8>,
        expecting_file: bool,
        failure_stream: Option<u32>,
    ) -> AppResult<RawFrameDecision> {
        let active = self.expected.is_some();
        self.expected_file_seen |= expecting_file;
        let indication = decode_send_data_indication(&frame)
            .map_err(|error| AppError::infrastructure_with_source("RDP 剪贴板通道帧无效", error))?;
        let mut cursor = ReadCursor::new(indication.user_data);
        let header = ChannelPduHeader::decode(&mut cursor)
            .map_err(|error| AppError::infrastructure_with_source("RDP 剪贴板分片无效", error))?;
        let length = usize::try_from(header.length).map_err(|_| invalid())?;
        let first = header.flags.contains(ChannelControlFlags::FLAG_FIRST);
        let last = header.flags.contains(ChannelControlFlags::FLAG_LAST);
        if !active {
            if last && !first {
                return Err(invalid());
            }
            self.expected = Some(length);
            self.route = Some((indication.initiator_id, indication.channel_id));
            self.failure_stream = failure_stream;
            self.discard = failure_stream.is_some() || length > MAX_IMAGE_BYTES + 8;
        } else if first
            || self.expected != Some(length)
            || self.route != Some((indication.initiator_id, indication.channel_id))
        {
            return Err(invalid());
        }
        self.fragments = self.fragments.saturating_add(1);
        if self.fragments > MAX_FRAGMENTS {
            self.discard = true;
        }
        self.compressed |= header
            .flags
            .contains(ChannelControlFlags::PACKET_COMPRESSED);
        if !self.discard {
            let total = self
                .bytes
                .len()
                .checked_add(cursor.remaining().len())
                .ok_or_else(invalid)?;
            if total > MAX_IMAGE_BYTES + 8 || (!self.compressed && total > length) {
                self.discard = true;
            } else {
                self.bytes.extend_from_slice(cursor.remaining());
                self.frames.push(frame);
            }
        }
        if self.discard {
            self.bytes.clear();
            self.frames.clear();
        }
        let complete = last || (!active && !first);
        if !complete {
            return Ok(RawFrameDecision::Pending);
        }
        let is_response = self.bytes.starts_with(&5u16.to_le_bytes());
        let malformed = !self.compressed && (self.bytes.len() != length || self.bytes.len() < 8);
        let rejected = self.failure_stream.is_some()
            || (self.expected_file_seen
                && (self.discard
                    || self.compressed
                    || malformed
                    || (is_response && validate_file_list_pdu(&self.bytes).is_err())));
        if !rejected && (self.discard || malformed) {
            return Err(invalid());
        }
        let frames = if rejected {
            let (initiator, channel) = self.route.ok_or_else(invalid)?;
            vec![failure_frame(initiator, channel, self.failure_stream)?]
        } else {
            std::mem::take(&mut self.frames)
        };
        self.frames.clear();
        self.bytes.clear();
        self.expected = None;
        self.fragments = 0;
        self.discard = false;
        self.failure_stream = None;
        self.expected_file_seen = false;
        self.compressed = false;
        self.route = None;
        Ok(RawFrameDecision::Forward { frames, rejected })
    }
}

/// Failed to construct the format or file stream for the same channel. Unsafe data is not delivered upstream.
fn failure_frame(initiator: u16, channel: u16, stream_id: Option<u32>) -> AppResult<Vec<u8>> {
    let response = match stream_id {
        Some(stream_id) => {
            ClipboardPdu::FileContentsResponse(FileContentsResponse::new_error(stream_id))
        }
        None => ClipboardPdu::FormatDataResponse(FormatDataResponse::new_error()),
    };
    let pdu = encode_vec(&response).map_err(|error| {
        AppError::infrastructure_with_source("编码 RDP 剪贴板拒绝响应失败", error)
    })?;
    let header = ChannelPduHeader {
        length: u32::try_from(pdu.len()).map_err(|_| invalid())?,
        flags: ChannelControlFlags::FLAG_FIRST | ChannelControlFlags::FLAG_LAST,
    };
    let mut data = encode_vec(&header)
        .map_err(|error| AppError::infrastructure_with_source("编码 RDP 剪贴板分片失败", error))?;
    data.extend_from_slice(&pdu);
    encode_vec(&X224(SendDataIndication {
        initiator_id: initiator,
        channel_id: channel,
        user_data: Cow::Owned(data),
    }))
    .map_err(|error| AppError::infrastructure_with_source("编码 RDP 剪贴板通道帧失败", error))
}

/// Protocol frame errors only reveal the fixed context, without disclosing the names of remote files.
fn invalid() -> AppError {
    AppError::invalid("RDP 剪贴板分片无效或过大")
}
