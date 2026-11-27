//! 在 IronRDP 静态通道重组之前限制服务器消息大小。
//!
//! @author kongweiguang

use ironrdp_core::{Decode, ReadCursor};
use ironrdp_pdu::{Action, rdp::vc::ChannelPduHeader};
use kerminal_application::{AppError, AppResult};

use super::ActiveConnection;
use crate::connections::rdp_embedded::{
    cliprdr::TextClipboardBackend, cliprdr_download::DOWNLOAD_CHUNK_BYTES,
    cliprdr_raw_frames::RawFrameDecision, dvc_guard::DvcDecision, worker_clipboard::clipboard,
};
use crate::platform::rdp_clipboard::image::MAX_IMAGE_BYTES;

/// 普通帧直接处理；文件列表及超大文件块先经过有界安全门禁。
pub(super) enum FrameDisposition {
    Direct,
    Pending,
    Buffered {
        frames: Vec<Vec<u8>>,
        rejected: bool,
    },
}

impl ActiveConnection {
    /// 文件列表验证原始名称；超大文件块转为对应 stream 的失败而不结束会话。
    pub(super) fn inspect_svc_frame(
        &mut self,
        action: Action,
        frame: &[u8],
        remote_stream: Option<u32>,
    ) -> AppResult<FrameDisposition> {
        if action != Action::X224 {
            return Ok(FrameDisposition::Direct);
        }
        let Ok(indication) = ironrdp_pdu::mcs::decode_send_data_indication(frame) else {
            // 断连等非数据 PDU 仍交由 ActiveStage 识别。
            return Ok(FrameDisposition::Direct);
        };
        if Some(indication.channel_id) == self.dvc_id {
            return Ok(match self.dvc_guard.inspect(indication.user_data, frame)? {
                DvcDecision::Direct => FrameDisposition::Direct,
                DvcDecision::Pending => FrameDisposition::Pending,
                DvcDecision::Buffered(frames) => FrameDisposition::Buffered {
                    frames,
                    rejected: false,
                },
            });
        }
        if Some(indication.channel_id) == self.clipboard_id {
            let expected = clipboard(&mut self.stage)?
                .downcast_backend_mut::<TextClipboardBackend>()
                .ok_or_else(|| AppError::infrastructure("RDP 剪贴板后端不可用"))?
                .expecting_file_response();
            if self.clipboard_raw.is_buffering() {
                if self.clipboard_limit.is_active() {
                    self.clipboard_limit.inspect(indication.user_data)?;
                }
                return Ok(disposition(
                    self.clipboard_raw.push(frame.to_vec(), expected)?,
                ));
            }
            if let Some(active_stream) = remote_stream {
                let mut cursor = ReadCursor::new(indication.user_data);
                let header = ChannelPduHeader::decode(&mut cursor).map_err(|error| {
                    AppError::infrastructure_with_source("RDP 剪贴板分片无效", error)
                })?;
                let payload = cursor.remaining();
                let file_response = payload.starts_with(&9u16.to_le_bytes());
                let declared = usize::try_from(header.length)
                    .map_err(|_| AppError::invalid("RDP 剪贴板分片过大"))?;
                if (file_response && declared > DOWNLOAD_CHUNK_BYTES as usize + 12)
                    || (!expected && declared > MAX_IMAGE_BYTES + 8)
                {
                    let stream = if file_response && payload.len() >= 12 {
                        u32::from_le_bytes([payload[8], payload[9], payload[10], payload[11]])
                    } else {
                        active_stream
                    };
                    return Ok(disposition(
                        self.clipboard_raw
                            .push_oversized_content(frame.to_vec(), stream)?,
                    ));
                }
            }
            if !expected {
                self.clipboard_limit.inspect(indication.user_data)?;
            }
            return Ok(disposition(
                self.clipboard_raw.push(frame.to_vec(), expected)?,
            ));
        } else if Some(indication.channel_id) == self.rdpdr_id {
            self.rdpdr_limit.inspect(indication.user_data)?;
        }
        Ok(FrameDisposition::Direct)
    }
}

/// 将门禁结果映射为 actor 决策，避免不同拒绝路径产生不同的分片顺序。
fn disposition(decision: RawFrameDecision) -> FrameDisposition {
    match decision {
        RawFrameDecision::Pending => FrameDisposition::Pending,
        RawFrameDecision::Forward { frames, rejected } => {
            FrameDisposition::Buffered { frames, rejected }
        }
    }
}
