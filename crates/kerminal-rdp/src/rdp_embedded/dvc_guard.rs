//! Limit the length of messages declared by the server before the reconfiguration of upstream channels.
//!
//! @author kongweiguang

use ironrdp_core::{Decode, ReadCursor, decode};
use ironrdp_dvc::pdu::{DrdynvcDataPdu, DrdynvcServerPdu};
use ironrdp_pdu::rdp::vc::{ChannelControlFlags, ChannelPduHeader};
use kerminal_application::{AppError, AppResult};

// The normal data PDU of DRDYNVC usually consists of approximately 1600 bytes. A sufficient margin is left to accommodate static channel fragments that are negotiated through standard procedures.
const MAX_STATIC_PDU: usize = 2 * 1024 * 1024;
const MAX_DYNAMIC_MESSAGE: u32 = 256 * 1024 * 1024;
const MAX_FRAGMENTS: usize = 16_384;

/// Single normal messages do not require additional caching. The split static channel messages are verified and then returned to the upstream in their original order.
pub(super) enum DvcDecision {
    Direct,
    Pending,
    Buffered(Vec<Vec<u8>>),
}

/// Verified both the integrity of static channels and the total length of dynamic channels to avoid unbounded accumulation in the upstream domain.
#[derive(Default)]
pub(super) struct DvcGate {
    expected: Option<usize>,
    bytes: Vec<u8>,
    frames: Vec<Vec<u8>>,
    graphics_channel: Option<u32>,
}

impl DvcGate {
    /// The length of the static channel with the server is not trusted, and it is only allowed to be recombined after parsing the DVC DataFirst.
    pub(super) fn inspect(&mut self, user_data: &[u8], frame: &[u8]) -> AppResult<DvcDecision> {
        let mut cursor = ReadCursor::new(user_data);
        let header = ChannelPduHeader::decode(&mut cursor)
            .map_err(|error| AppError::infrastructure_with_source("RDP 动态通道分片无效", error))?;
        let length = usize::try_from(header.length)
            .map_err(|_| AppError::invalid("RDP 动态通道分片过大"))?;
        if length > MAX_STATIC_PDU
            || header
                .flags
                .contains(ChannelControlFlags::PACKET_COMPRESSED)
        {
            return Err(AppError::invalid("RDP 动态通道分片不受支持或过大"));
        }
        let first = header.flags.contains(ChannelControlFlags::FLAG_FIRST);
        let last = header.flags.contains(ChannelControlFlags::FLAG_LAST);
        let payload = cursor.remaining();
        if self.expected.is_none() && ((first && last) || (!first && !last)) {
            if payload.len() != length {
                return Err(AppError::invalid("RDP 动态通道长度不一致"));
            }
            let transition = validate_dynamic_pdu(payload)?;
            self.track_graphics_channel(transition)?;
            return Ok(DvcDecision::Direct);
        }
        if first {
            if self.expected.is_some() {
                return Err(AppError::invalid("RDP 动态通道分片顺序无效"));
            }
            self.expected = Some(length);
        } else if self.expected != Some(length) {
            return Err(AppError::invalid("RDP 动态通道分片长度不一致"));
        }
        let total = self
            .bytes
            .len()
            .checked_add(payload.len())
            .filter(|total| *total <= length)
            .ok_or_else(|| AppError::invalid("RDP 动态通道分片过大"))?;
        if self.frames.len() >= MAX_FRAGMENTS {
            return Err(AppError::invalid("RDP 动态通道分片过多"));
        }
        self.bytes.extend_from_slice(payload);
        self.frames.push(frame.to_vec());
        if !last {
            return Ok(DvcDecision::Pending);
        }
        if total != length {
            return Err(AppError::invalid("RDP 动态通道分片不完整"));
        }
        let transition = validate_dynamic_pdu(&self.bytes)?;
        self.track_graphics_channel(transition)?;
        self.expected = None;
        self.bytes.clear();
        Ok(DvcDecision::Buffered(std::mem::take(&mut self.frames)))
    }

    /// Only one graphical DVC is allowed per session. After the server closes, it can be recreated with a new ID.
    fn track_graphics_channel(&mut self, transition: Option<GraphicsTransition>) -> AppResult<()> {
        match transition {
            Some(GraphicsTransition::Open(id)) => {
                if self.graphics_channel.is_some() {
                    return Err(AppError::invalid("RDP 图形通道重复打开"));
                }
                self.graphics_channel = Some(id);
            }
            Some(GraphicsTransition::Close(id)) if self.graphics_channel == Some(id) => {
                self.graphics_channel = None;
            }
            _ => {}
        }
        Ok(())
    }
}

enum GraphicsTransition {
    Open(u32),
    Close(u32),
}

/// The upstream system accumulates the total length of each DataFirst component. It is necessary to check the upper limit before the first shard enters the system.
fn validate_dynamic_pdu(payload: &[u8]) -> AppResult<Option<GraphicsTransition>> {
    let command = payload
        .first()
        .ok_or_else(|| AppError::invalid("RDP 动态通道消息为空"))?
        >> 4;
    // High-frequency data slices do not require copying their pixel data. Only the creation, deletion, and those with lengths are checked.
    if !matches!(command, 0x01 | 0x02 | 0x04 | 0x06) {
        return Ok(None);
    }
    let pdu: DrdynvcServerPdu = decode(payload)
        .map_err(|error| AppError::infrastructure_with_source("RDP 动态通道消息无效", error))?;
    let length = match &pdu {
        DrdynvcServerPdu::Data(DrdynvcDataPdu::DataFirst(data)) => Some(data.length()),
        DrdynvcServerPdu::Data(DrdynvcDataPdu::DataFirstCompressed(data)) => Some(data.length()),
        _ => None,
    };
    if length.is_some_and(|length| length > MAX_DYNAMIC_MESSAGE) {
        return Err(AppError::invalid("RDP 动态通道消息过大"));
    }
    Ok(match pdu {
        DrdynvcServerPdu::Create(create) if create.channel_name() == ironrdp_egfx::CHANNEL_NAME => {
            Some(GraphicsTransition::Open(create.channel_id()))
        }
        DrdynvcServerPdu::Close(close) => Some(GraphicsTransition::Close(close.channel_id())),
        _ => None,
    })
}
