//! 在 IronRDP 静态通道重组之前限制服务器消息大小。
//!
//! @author kongweiguang

use ironrdp_pdu::Action;
use kerminal_application::AppResult;

use super::ActiveConnection;

impl ActiveConnection {
    /// 对剪贴板和共享目录分片分别计量，避免远端在后端校验前耗尽内存。
    pub(super) fn inspect_svc_frame(&mut self, action: Action, frame: &[u8]) -> AppResult<()> {
        if action != Action::X224 {
            return Ok(());
        }
        let Ok(indication) = ironrdp_pdu::mcs::decode_send_data_indication(frame) else {
            // 断连等非数据 PDU 仍交由 ActiveStage 识别。
            return Ok(());
        };
        if Some(indication.channel_id) == self.clipboard_id {
            self.clipboard_limit.inspect(indication.user_data)?;
        } else if Some(indication.channel_id) == self.rdpdr_id {
            self.rdpdr_limit.inspect(indication.user_data)?;
        }
        Ok(())
    }
}
