//! 将剪贴板回调转换为实际 SVC 消息，避免在 IronRDP 回调中重入通道。
//!
//! @author kongweiguang

use ironrdp_cliprdr::{CliprdrClient, pdu::ClipboardFormatId};
use ironrdp_session::ActiveStage;
use kerminal_application::{
    AppError, AppResult,
    connections::rdp_session::{
        RdpInputCommand, RdpSessionEvent, RdpSessionMetadata, RdpSessionPhase,
    },
};

use super::{
    cliprdr::{ClipboardAction, TextClipboardBackend},
    cliprdr_image::ClipboardImage,
    events::EventHub,
    worker_clipboard_files::ClipboardFileManager,
    worker_clipboard_io::{report, submit_file_response},
};

/// 读取可变通道时明确验证 backend 身份，避免误投其他静态通道。
pub(super) fn clipboard(stage: &mut ActiveStage) -> AppResult<&mut CliprdrClient> {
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
        .mark_local_advertised()?;
    stage
        .process_svc_processor_messages(messages)
        .map(Some)
        .map_err(|error| AppError::infrastructure_with_source("编码 RDP 剪贴板通告失败", error))
}

/// 图片已在阻塞线程完成转码，通道就绪时立即按两个原生格式通告。
pub(super) fn set_image(
    stage: &mut ActiveStage,
    image: ClipboardImage,
) -> AppResult<Option<Vec<u8>>> {
    let channel = clipboard(stage)?;
    let backend = channel
        .downcast_backend_mut::<TextClipboardBackend>()
        .ok_or_else(|| AppError::infrastructure("RDP 剪贴板后端不可用"))?;
    let advertise = backend.set_local_image(image);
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
        .mark_local_advertised()?;
    stage
        .process_svc_processor_messages(messages)
        .map(Some)
        .map_err(|error| AppError::infrastructure_with_source("编码 RDP 剪贴板通告失败", error))
}

/// 已编码帧与拖放输入分开返回，actor 在同一连接上保持发送顺序。
pub(super) struct ClipboardDrain {
    pub(super) frames: Vec<Vec<u8>>,
    pub(super) input: Vec<RdpInputCommand>,
}

/// 按回调顺序处理格式和响应；文件 I/O 交给受管阻塞线程。
pub(super) async fn drain(
    stage: &mut ActiveStage,
    metadata: &mut RdpSessionMetadata,
    events: &EventHub,
    phase: RdpSessionPhase,
    files: &mut ClipboardFileManager,
) -> AppResult<ClipboardDrain> {
    let mut frames = Vec::new();
    let mut input = Vec::new();
    for _ in 0..128 {
        let actions = clipboard(stage)?
            .downcast_backend_mut::<TextClipboardBackend>()
            .ok_or_else(|| AppError::infrastructure("RDP 剪贴板后端不可用"))?
            .take_actions()?;
        if actions.is_empty() {
            return Ok(ClipboardDrain { frames, input });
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
                    let channel = clipboard(stage)?;
                    let messages = channel.initiate_copy(&formats).map_err(|error| {
                        AppError::infrastructure_with_source("RDP 剪贴板格式通告失败", error)
                    })?;
                    channel
                        .downcast_backend_mut::<TextClipboardBackend>()
                        .ok_or_else(|| AppError::infrastructure("RDP 剪贴板后端不可用"))?
                        .mark_local_advertised()?;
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
                ClipboardAction::RequestImage { generation, format } => {
                    let channel = clipboard(stage)?;
                    let backend = channel
                        .downcast_backend_mut::<TextClipboardBackend>()
                        .ok_or_else(|| AppError::infrastructure("RDP 剪贴板后端不可用"))?;
                    if !backend.mark_image_requested(generation, format)? {
                        continue;
                    }
                    let messages = channel.initiate_paste(format).map_err(|error| {
                        AppError::infrastructure_with_source("请求 RDP 剪贴板图片失败", error)
                    })?;
                    frames.push(stage.process_svc_processor_messages(messages).map_err(
                        |error| {
                            AppError::infrastructure_with_source("编码 RDP 剪贴板请求失败", error)
                        },
                    )?);
                }
                ClipboardAction::DecodeImage {
                    generation,
                    format,
                    bytes,
                } => {
                    let decoded = tokio::task::spawn_blocking(move || {
                        if format == ClipboardFormatId::CF_DIB {
                            ClipboardImage::from_dib(&bytes)
                        } else {
                            ClipboardImage::from_png(std::sync::Arc::from(bytes))
                        }
                    })
                    .await
                    .map_err(|error| {
                        AppError::infrastructure_with_source("RDP 剪贴板图片任务失败", error)
                    })?;
                    match decoded {
                        Ok(image) => {
                            let backend = clipboard(stage)?
                                .downcast_backend_mut::<TextClipboardBackend>()
                                .ok_or_else(|| AppError::infrastructure("RDP 剪贴板后端不可用"))?;
                            if backend.accept_remote_image(generation, &image) {
                                events
                                    .publish(RdpSessionEvent::ClipboardImageReceived(image.png))?;
                            }
                        }
                        Err(_) => {
                            events.publish(RdpSessionEvent::PhaseChanged {
                                phase,
                                detail: Some("远端剪贴板图片无效或过大".to_owned()),
                            })?;
                        }
                    }
                }
                ClipboardAction::RequestFiles { generation, format } => {
                    match files.request_remote_list(stage, generation, format) {
                        Ok(Some(frame)) => frames.push(frame),
                        Ok(None) => {}
                        Err(error) => report(events, phase, error.public_message())?,
                    }
                }
                ClipboardAction::RemoteFiles {
                    generation,
                    files: descriptors,
                    data_id,
                } => {
                    if let Err(error) = files.start_remote(stage, generation, descriptors, data_id)
                    {
                        report(events, phase, error.public_message())?;
                    }
                }
                ClipboardAction::LocalFileRequest {
                    generation,
                    request,
                } => {
                    if let Some(response) = files.local_request(generation, request)? {
                        frames.push(submit_file_response(stage, response)?);
                    }
                }
                ClipboardAction::RemoteFileResponse {
                    generation,
                    response,
                } => {
                    if let Err(error) = files.remote_response(generation, response) {
                        report(events, phase, error.public_message())?;
                    }
                }
                ClipboardAction::CancelFileDownload { generation } => {
                    if let Err(error) = files.cancel_remote_generation(generation) {
                        report(events, phase, error.public_message())?;
                    }
                }
                ClipboardAction::DropInput(commands) => {
                    files.finish_drop();
                    input.extend(commands);
                }
                ClipboardAction::DropFailed(message) => {
                    files.finish_drop();
                    report(events, phase, message)?;
                }
                ClipboardAction::FileFailed(message) => report(events, phase, message)?,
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
