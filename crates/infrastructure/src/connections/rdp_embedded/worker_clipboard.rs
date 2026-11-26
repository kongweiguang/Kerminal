//! 将剪贴板回调转换为实际 SVC 消息，避免在 IronRDP 回调中重入通道。
//!
//! @author kongweiguang

use ironrdp_cliprdr::{CliprdrClient, pdu::ClipboardFormatId};
use ironrdp_session::ActiveStage;
use kerminal_application::{
    AppError, AppResult,
    connections::rdp_session::{RdpSessionEvent, RdpSessionMetadata, RdpSessionPhase},
};

use super::{
    cliprdr::{ClipboardAction, TextClipboardBackend},
    events::EventHub,
};

/// 读取可变通道时明确验证 backend 身份，避免误投其他静态通道。
fn clipboard(stage: &mut ActiveStage) -> AppResult<&mut CliprdrClient> {
    stage
        .get_svc_processor_mut::<CliprdrClient>()
        .ok_or_else(|| AppError::capability_not_supported("RDP clipboard channel"))
}

/// 缓存本地文本后按真实就绪状态发送格式列表；初始化期间由通道回调完成通告。
pub(super) fn set_text(stage: &mut ActiveStage, text: String) -> AppResult<Option<Vec<u8>>> {
    let channel = clipboard(stage)?;
    let backend = channel
        .downcast_backend_mut::<TextClipboardBackend>()
        .ok_or_else(|| AppError::infrastructure("RDP 剪贴板后端不可用"))?;
    let advertise = backend.set_local_text(text)?;
    let formats = backend.local_formats();
    if !advertise || !channel.is_ready() {
        return Ok(None);
    }
    let messages = channel
        .initiate_copy(&formats)
        .map_err(|error| AppError::infrastructure_with_source("RDP 剪贴板通告失败", error))?;
    channel
        .downcast_backend_mut::<TextClipboardBackend>()
        .ok_or_else(|| AppError::infrastructure("RDP 剪贴板后端不可用"))?
        .mark_local_advertised();
    stage
        .process_svc_processor_messages(messages)
        .map(Some)
        .map_err(|error| AppError::infrastructure_with_source("编码 RDP 剪贴板通告失败", error))
}

/// 按回调顺序处理格式、响应和文本，所有 wire 数据仍通过 ActiveStage 编码。
pub(super) fn drain(
    stage: &mut ActiveStage,
    metadata: &mut RdpSessionMetadata,
    events: &EventHub,
    phase: RdpSessionPhase,
) -> AppResult<Vec<Vec<u8>>> {
    let mut frames = Vec::new();
    for _ in 0..128 {
        let actions = clipboard(stage)?
            .downcast_backend_mut::<TextClipboardBackend>()
            .ok_or_else(|| AppError::infrastructure("RDP 剪贴板后端不可用"))?
            .take_actions()?;
        if actions.is_empty() {
            return Ok(frames);
        }
        for action in actions {
            match action {
                ClipboardAction::Ready => {
                    metadata.clipboard_ready = true;
                    events.publish(RdpSessionEvent::MetadataUpdated(metadata.clone()))?;
                }
                ClipboardAction::RemoteText(text) => {
                    events.publish(RdpSessionEvent::ClipboardTextReceived(text))?
                }
                ClipboardAction::Failed(message) => {
                    metadata.clipboard_ready = false;
                    events.publish(RdpSessionEvent::MetadataUpdated(metadata.clone()))?;
                    events.publish(RdpSessionEvent::PhaseChanged {
                        phase,
                        detail: Some(message.to_owned()),
                    })?;
                }
                ClipboardAction::Advertise(formats) => {
                    let messages = clipboard(stage)?.initiate_copy(&formats).map_err(|error| {
                        AppError::infrastructure_with_source("RDP 剪贴板格式通告失败", error)
                    })?;
                    frames.push(stage.process_svc_processor_messages(messages).map_err(
                        |error| {
                            AppError::infrastructure_with_source("编码 RDP 剪贴板格式失败", error)
                        },
                    )?);
                }
                ClipboardAction::RequestText { generation } => {
                    let channel = clipboard(stage)?;
                    let backend = channel
                        .downcast_backend_mut::<TextClipboardBackend>()
                        .ok_or_else(|| AppError::infrastructure("RDP 剪贴板后端不可用"))?;
                    if !backend.mark_text_requested(generation)? {
                        continue;
                    }
                    let messages = channel
                        .initiate_paste(ClipboardFormatId::CF_UNICODETEXT)
                        .map_err(|error| {
                            AppError::infrastructure_with_source("请求 RDP 剪贴板文本失败", error)
                        })?;
                    frames.push(stage.process_svc_processor_messages(messages).map_err(
                        |error| {
                            AppError::infrastructure_with_source("编码 RDP 剪贴板请求失败", error)
                        },
                    )?);
                }
                ClipboardAction::SendText(response) => {
                    let messages =
                        clipboard(stage)?
                            .submit_format_data(response)
                            .map_err(|error| {
                                AppError::infrastructure_with_source("RDP 剪贴板响应失败", error)
                            })?;
                    frames.push(stage.process_svc_processor_messages(messages).map_err(
                        |error| {
                            AppError::infrastructure_with_source("编码 RDP 剪贴板响应失败", error)
                        },
                    )?);
                }
                ClipboardAction::SendFileError(response) => {
                    let messages =
                        clipboard(stage)?
                            .submit_file_contents(response)
                            .map_err(|error| {
                                AppError::infrastructure_with_source(
                                    "拒绝 RDP 剪贴板文件失败",
                                    error,
                                )
                            })?;
                    frames.push(stage.process_svc_processor_messages(messages).map_err(
                        |error| {
                            AppError::infrastructure_with_source(
                                "编码 RDP 剪贴板文件响应失败",
                                error,
                            )
                        },
                    )?);
                }
            }
        }
    }
    Err(AppError::conflict("RDP 剪贴板回调循环超限"))
}
