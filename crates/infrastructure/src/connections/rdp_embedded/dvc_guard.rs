//! 在上游动态通道重组前限制服务端声明的消息长度。
//!
//! @author kongweiguang

use ironrdp_core::{Decode, ReadCursor, decode};
use ironrdp_dvc::pdu::{DrdynvcDataPdu, DrdynvcServerPdu};
use ironrdp_pdu::rdp::vc::{ChannelControlFlags, ChannelPduHeader};
use kerminal_application::{AppError, AppResult};

// DRDYNVC 正常数据 PDU 通常约 1600 字节；保留较大余量兼容协商的静态通道分片。
const MAX_STATIC_PDU: usize = 2 * 1024 * 1024;
const MAX_DYNAMIC_MESSAGE: u32 = 256 * 1024 * 1024;
const MAX_FRAGMENTS: usize = 16_384;

/// 单条正常消息无需额外缓存；拆开的静态通道消息在校验后按原顺序交回上游。
pub(super) enum DvcDecision {
    Direct,
    Pending,
    Buffered(Vec<Vec<u8>>),
}

/// 静态通道完整性与动态通道总长分别验证，避免上游无界累积分片。
#[derive(Default)]
pub(super) struct DvcGate {
    expected: Option<usize>,
    bytes: Vec<u8>,
    frames: Vec<Vec<u8>>,
    graphics_channel: Option<u32>,
}

impl DvcGate {
    /// 不信任服务端的静态通道长度，且在解析 DVC DataFirst 后才放行给上游重组。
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

    /// 同一会话只允许一个图形 DVC；服务端关闭后仍可用新 ID 重建。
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

/// 上游对每个 DataFirst 按声明长度累计，必须在第一个分片进入前检查上限。
fn validate_dynamic_pdu(payload: &[u8]) -> AppResult<Option<GraphicsTransition>> {
    let command = payload
        .first()
        .ok_or_else(|| AppError::invalid("RDP 动态通道消息为空"))?
        >> 4;
    // 高频 Data 分片无需复制其像素载荷；仅检查创建、关闭及带总长的首片。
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
