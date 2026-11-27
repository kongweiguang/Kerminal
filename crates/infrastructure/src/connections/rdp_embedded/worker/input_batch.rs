//! 有界合批 RDP 键鼠输入，并按原顺序处理显示和剪贴板命令。
//!
//! @author kongweiguang

use std::time::Duration;

use ironrdp_core::WriteBuf;
use ironrdp_pdu::{
    input::fast_path::{FastPathInput, FastPathInputEvent},
    rdp::headers::ShareDataPdu,
};
use kerminal_application::{
    AppError,
    connections::rdp_session::{RdpInputCommand, RdpSessionEvent},
};
use tokio::{sync::mpsc, time::Instant};
use tokio_util::sync::CancellationToken;

use super::{ActiveConnection, ActiveResult, network_failure, protocol_failure};
use crate::connections::rdp_embedded::{
    events::EventHub,
    input::{RdpInputTranslator, coalesce_mouse_moves, slow_path_input},
    worker_clipboard,
    worker_clipboard_files::ClipboardFileManager,
    worker_clipboard_io::report,
};

const INPUT_BATCH_LIMIT: usize = 64;

/// 有界读取队列并只合并连续鼠标移动；通道边界及每次写入之间检查取消，防止长批次延迟关闭。
pub(super) async fn process(
    connection: &mut ActiveConnection,
    actors: (&mut RdpInputTranslator, &mut ClipboardFileManager),
    input: &mut mpsc::Receiver<RdpInputCommand>,
    first: RdpInputCommand,
    pending_resize: &mut Option<(u16, u16, u16, Instant)>,
    events: &EventHub,
    cancellations: (&CancellationToken, &CancellationToken),
) -> ActiveResult<()> {
    let (translator, files) = actors;
    let mut commands = Vec::with_capacity(INPUT_BATCH_LIMIT);
    commands.push(first);
    while commands.len() < INPUT_BATCH_LIMIT {
        match input.try_recv() {
            Ok(command) => commands.push(command),
            Err(_) => break,
        }
    }
    let mut batch = Vec::new();
    for command in coalesce_mouse_moves(commands) {
        if cancelled(cancellations) {
            return Ok(());
        }
        match command {
            RdpInputCommand::RequestResize {
                width,
                height,
                scale_percent,
            } => {
                send_input(connection, &batch, events, cancellations).await?;
                if cancelled(cancellations) {
                    return Ok(());
                }
                batch.clear();
                *pending_resize = Some((
                    width,
                    height,
                    scale_percent,
                    Instant::now() + Duration::from_millis(350),
                ));
            }
            RdpInputCommand::SetClipboardText(text) => {
                send_input(connection, &batch, events, cancellations).await?;
                if cancelled(cancellations) {
                    return Ok(());
                }
                batch.clear();
                match worker_clipboard::set_text(&mut connection.stage, text) {
                    Ok(Some(frame)) => connection
                        .write_frame(&frame)
                        .await
                        .map_err(network_failure)?,
                    Ok(None) => {}
                    Err(error) => {
                        connection.metadata.clipboard_ready = false;
                        events
                            .publish(RdpSessionEvent::MetadataUpdated(
                                connection.metadata.clone(),
                            ))
                            .map_err(protocol_failure)?;
                        events
                            .publish(RdpSessionEvent::PhaseChanged {
                                phase: connection.phase(),
                                detail: Some(error.to_string()),
                            })
                            .map_err(protocol_failure)?;
                    }
                }
            }
            RdpInputCommand::SetClipboardImagePng(png) => {
                send_input(connection, &batch, events, cancellations).await?;
                if cancelled(cancellations) {
                    return Ok(());
                }
                batch.clear();
                // 等待阻塞任务回收，关闭超时不会伪装成图片转换已停止。
                let prepared = tokio::task::spawn_blocking(move || {
                    crate::connections::rdp_embedded::cliprdr_image::ClipboardImage::from_png(png)
                })
                .await
                .map_err(|error| {
                    AppError::infrastructure_with_source("RDP 剪贴板图片任务失败", error)
                })
                .and_then(|result| result);
                if cancelled(cancellations) {
                    return Ok(());
                }
                let result = prepared
                    .and_then(|image| worker_clipboard::set_image(&mut connection.stage, image));
                match result {
                    Ok(Some(frame)) => connection
                        .write_frame(&frame)
                        .await
                        .map_err(network_failure)?,
                    Ok(None) => {}
                    Err(error) => {
                        connection.metadata.clipboard_ready = false;
                        events
                            .publish(RdpSessionEvent::MetadataUpdated(
                                connection.metadata.clone(),
                            ))
                            .map_err(protocol_failure)?;
                        events
                            .publish(RdpSessionEvent::PhaseChanged {
                                phase: connection.phase(),
                                detail: Some(error.to_string()),
                            })
                            .map_err(protocol_failure)?;
                    }
                }
            }
            RdpInputCommand::SetClipboardFiles(paths) => {
                send_input(connection, &batch, events, cancellations).await?;
                if cancelled(cancellations) {
                    return Ok(());
                }
                batch.clear();
                if connection.clipboard_id.is_none() {
                    report(events, connection.phase(), "远端未提供 RDP 剪贴板通道")
                        .map_err(protocol_failure)?;
                    continue;
                }
                if let Err(error) = files.begin_local(&mut connection.stage, paths, None) {
                    report(events, connection.phase(), error.public_message())
                        .map_err(protocol_failure)?;
                }
            }
            RdpInputCommand::DropLocalFiles { paths, x, y } => {
                send_input(connection, &batch, events, cancellations).await?;
                if cancelled(cancellations) {
                    return Ok(());
                }
                batch.clear();
                if connection.clipboard_id.is_none() {
                    report(events, connection.phase(), "远端未提供 RDP 剪贴板通道")
                        .map_err(protocol_failure)?;
                    continue;
                }
                if let Err(error) = files.begin_local(&mut connection.stage, paths, Some((x, y))) {
                    report(events, connection.phase(), error.public_message())
                        .map_err(protocol_failure)?;
                }
            }
            command => batch.extend(translator.translate(&command).map_err(protocol_failure)?),
        }
    }
    send_input(connection, &batch, events, cancellations).await
}

/// 只在完整帧写入之间响应取消，避免中断 TLS 写入后继续发送关闭帧。
fn cancelled((close, open_cancel): (&CancellationToken, &CancellationToken)) -> bool {
    close.is_cancelled() || open_cancel.is_cancelled()
}

/// 同段输入按序合并；按协议事件上限切分，并保留网络写入失败的分类。
pub(super) async fn send_input(
    connection: &mut ActiveConnection,
    input: &[FastPathInputEvent],
    events: &EventHub,
    cancellations: (&CancellationToken, &CancellationToken),
) -> ActiveResult<()> {
    for chunk in input.chunks(FastPathInput::MAX_EVENTS) {
        if cancelled(cancellations) {
            return Ok(());
        }
        if connection.fast_input {
            let output = connection
                .stage
                .process_fastpath_input(&mut connection.image, chunk)
                .map_err(|error| {
                    protocol_failure(AppError::infrastructure_with_source(
                        "编码 RDP 输入失败",
                        error,
                    ))
                })?;
            connection
                .process_outputs(output, events)
                .await
                .map_err(protocol_failure)?;
        } else {
            let mut output = WriteBuf::new();
            connection
                .stage
                .encode_static(
                    &mut output,
                    ShareDataPdu::Input(slow_path_input(chunk).map_err(protocol_failure)?),
                )
                .map_err(|error| {
                    protocol_failure(AppError::infrastructure_with_source(
                        "编码 RDP 慢速输入失败",
                        error,
                    ))
                })?;
            connection
                .write_frame(output.filled())
                .await
                .map_err(network_failure)?;
        }
    }
    Ok(())
}
