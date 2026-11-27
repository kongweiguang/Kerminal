//! 文件剪贴板 SVC 编码与非致命状态上报。
//!
//! @author kongweiguang

use ironrdp_cliprdr::pdu::{FileContentsRequest, FileContentsResponse};
use ironrdp_session::ActiveStage;
use kerminal_application::{
    AppError, AppResult,
    connections::rdp_session::{RdpSessionEvent, RdpSessionPhase},
};

use super::{cliprdr::TextClipboardBackend, events::EventHub, worker_clipboard::clipboard};

/// 验证通道后端身份，避免文件状态被投递到其他 SVC。
pub(super) fn backend(stage: &mut ActiveStage) -> AppResult<&mut TextClipboardBackend> {
    clipboard(stage)?
        .downcast_backend_mut::<TextClipboardBackend>()
        .ok_or_else(|| AppError::infrastructure("RDP 剪贴板后端不可用"))
}

/// 文件响应统一通过 IronRDP 和 ActiveStage 编码，保留原 stream ID。
pub(super) fn submit_file_response(
    stage: &mut ActiveStage,
    response: FileContentsResponse<'static>,
) -> AppResult<Vec<u8>> {
    let messages = clipboard(stage)?
        .submit_file_contents(response)
        .map_err(|error| AppError::infrastructure_with_source("RDP 文件剪贴板响应失败", error))?;
    stage
        .process_svc_processor_messages(messages)
        .map_err(|error| AppError::infrastructure_with_source("编码 RDP 文件响应失败", error))
}

/// 只在前一块已写入后请求下一块，协议层负责关联和超时回调。
pub(super) fn request_file(
    stage: &mut ActiveStage,
    request: FileContentsRequest,
) -> AppResult<Vec<u8>> {
    let messages = clipboard(stage)?
        .request_file_contents(request)
        .map_err(|error| AppError::infrastructure_with_source("请求远端 RDP 文件失败", error))?;
    stage
        .process_svc_processor_messages(messages)
        .map_err(|error| AppError::infrastructure_with_source("编码远端 RDP 文件请求失败", error))
}

/// 文件失败只发布简短状态，不能把一次复制失败冒充会话断开。
pub(super) fn report(
    events: &EventHub,
    phase: RdpSessionPhase,
    message: &'static str,
) -> AppResult<()> {
    events.publish(RdpSessionEvent::PhaseChanged {
        phase,
        detail: Some(message.to_owned()),
    })
}
