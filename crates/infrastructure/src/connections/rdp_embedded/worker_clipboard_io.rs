//! File clipboard: SVC encoding and reporting of non-fatal states.
//!
//! @author kongweiguang

use ironrdp_cliprdr::pdu::{FileContentsRequest, FileContentsResponse};
use ironrdp_session::ActiveStage;
use kerminal_application::{
    AppError, AppResult,
    connections::rdp_session::{RdpSessionEvent, RdpSessionPhase},
};

use super::{cliprdr::TextClipboardBackend, events::EventHub, worker_clipboard::clipboard};

/// Verify the identity of the channel backend to prevent the file status from being delivered to other SVCs.
pub(super) fn backend(stage: &mut ActiveStage) -> AppResult<&mut TextClipboardBackend> {
    clipboard(stage)?
        .downcast_backend_mut::<TextClipboardBackend>()
        .ok_or_else(|| AppError::infrastructure("RDP 剪贴板后端不可用"))
}

/// File responses are uniformly encoded using IronRDP and ActiveStage, while the original stream ID is retained.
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

/// It only processes the next request after the previous one has been processed. The protocol layer is responsible for associating and handling timeout callbacks.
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

/// If a file fails to be published, only a brief status message is displayed. It is not possible to misrepresent a failed replication as a session disconnect.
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
