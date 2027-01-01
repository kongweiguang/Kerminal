//! Limit the size of server messages before IronRDP's static channel reconfiguration.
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

/// Regular frames are processed directly; file lists and large files are first filtered through a bounded security gate.
pub(super) enum FrameDisposition {
    Direct,
    Pending,
    Buffered {
        frames: Vec<Vec<u8>>,
        rejected: bool,
    },
}

impl ActiveConnection {
    /// The verification of the file list using the original name failed. Large files were converted into corresponding streams, but the session did not end as expected.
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
            // Non-data PDUs such as connection breaks are still processed by ActiveStage.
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

/// Map the gate results to actor decisions, to avoid different shard orders caused by different rejection paths.
fn disposition(decision: RawFrameDecision) -> FrameDisposition {
    match decision {
        RawFrameDecision::Pending => FrameDisposition::Pending,
        RawFrameDecision::Forward { frames, rejected } => {
            FrameDisposition::Buffered { frames, rejected }
        }
    }
}
