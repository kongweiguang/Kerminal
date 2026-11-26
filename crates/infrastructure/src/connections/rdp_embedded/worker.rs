//! 单会话 IronRDP actor：连接、输入、帧更新与取消都在同一所有权域内。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use ironrdp_cliprdr::CliprdrClient;
use ironrdp_connector::connection_activation::ConnectionActivationFactory;
use ironrdp_core::WriteBuf;
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_pdu::rdp::{
    autodetect::AutoDetectRequest, capability_sets::InputFlags, headers::ShareDataPdu,
};
use ironrdp_rdpdr::Rdpdr;
use ironrdp_session::{ActiveStage, ActiveStageBuilder, ActiveStageOutput, image::DecodedImage};
use ironrdp_tokio::{FramedWrite, TokioFramed};
use kerminal_application::{
    AppError, AppResult,
    connections::rdp_session::{
        RdpCloseReason, RdpCursorUpdate, RdpInputCommand, RdpSessionEvent, RdpSessionMetadata,
        RdpSessionPhase, RdpSessionTarget,
    },
};
use tokio::{
    net::TcpStream,
    sync::{mpsc, oneshot},
    time::{MissedTickBehavior, timeout},
};
use tokio_util::sync::CancellationToken;

use super::{
    channels::encode_display_control_resize,
    cliprdr_limit::ClipboardPduLimit,
    diagnostics::{failure_reason, logon_error_is_auth_failure, remote_disconnect_message},
    events::EventHub,
    framebuffer::{TILE_SIZE, TileFramebuffer},
    handshake,
    input::{RdpInputTranslator, slow_path_input},
    worker_clipboard,
};

mod drive;
mod folders;
mod limits;
mod reactivation;

type RdpFramed = TokioFramed<ironrdp_tls::TlsStream<TcpStream>>;
/// 成功终态携带可展示状态，失败终态携带类型化错误，避免取消和远端断开误报为失败。
type CloseOutcome =
    Result<(RdpCloseReason, Option<&'static str>), (RdpCloseReason, Option<AppError>)>;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// 统一上报终态；连接失败和资源回收是不同事实，任务退出后 socket 才被释放。
pub(super) async fn run(
    target: RdpSessionTarget,
    open_cancel: CancellationToken,
    close: CancellationToken,
    input: mpsc::Receiver<RdpInputCommand>,
    events: Arc<EventHub>,
    ready: Option<oneshot::Sender<AppResult<()>>>,
) -> AppResult<()> {
    let prepared =
        folders::prepare(target.shared_folders.clone(), &open_cancel, &close, ready).await;
    let (channels, folder_task) = match prepared {
        Ok(Some((channels, task))) => (Some(channels), Some(task)),
        Ok(None) => (None, None),
        Err(failure) => {
            let cleanup_error = if failure.cleanup_failed {
                Some(
                    failure
                        .error
                        .clone()
                        .unwrap_or_else(|| AppError::infrastructure("RDP 共享目录清理失败")),
                )
            } else {
                None
            };
            publish_terminal(&events, Err((failure.reason, failure.error)))?;
            return cleanup_error.map_or(Ok(()), Err);
        }
    };
    let outcome = tokio::select! {
        biased;
        _ = close.cancelled() => Err((RdpCloseReason::UserRequested, None)),
        _ = open_cancel.cancelled() => Err((RdpCloseReason::Cancelled, None)),
        result = timeout(CONNECT_TIMEOUT, handshake::connect(target, &events, channels)) => match result {
            Err(_) => Err((RdpCloseReason::Timeout, Some(AppError::timeout("RDP 连接")))),
            Ok(Err(error)) => Err((failure_reason(&error), Some(error))),
            Ok(Ok(connected)) => run_active(connected, &open_cancel, &close, input, &events).await,
        },
    };
    close.cancel();
    let cleanup = if let Some(task) = folder_task {
        task.await.map_err(|error| {
            AppError::infrastructure_with_source("RDP 共享目录工作线程异常终止", error)
        })
    } else {
        Ok(())
    };
    let outcome = match &cleanup {
        Ok(()) => outcome,
        Err(error) => Err((RdpCloseReason::ProtocolError, Some(error.clone()))),
    };
    publish_terminal(&events, outcome)?;
    cleanup
}

/// 只在协议和目录线程退出后发布终态；事件失败也不能伪装成已确认关闭。
fn publish_terminal(events: &EventHub, outcome: CloseOutcome) -> AppResult<()> {
    let (reason, error, status) = match outcome {
        Ok((reason, status)) => (reason, None, status),
        Err((reason, error)) => (reason, error, None),
    };
    let failed = error.is_some();
    let message = error
        .as_ref()
        .map(|error| error.public_message().to_owned())
        .or_else(|| status.map(str::to_owned))
        .or_else(|| match reason {
            RdpCloseReason::UserRequested => Some("RDP 会话已断开".to_owned()),
            RdpCloseReason::Cancelled => Some("RDP 会话已取消".to_owned()),
            _ => None,
        });
    events.publish(RdpSessionEvent::PhaseChanged {
        phase: if failed {
            RdpSessionPhase::Failed
        } else {
            RdpSessionPhase::Disconnected
        },
        detail: message.clone(),
    })?;
    events.publish(RdpSessionEvent::Closed { reason, message })
}

struct ActiveConnection {
    framed: RdpFramed,
    stage: ActiveStage,
    activation: ConnectionActivationFactory,
    image: DecodedImage,
    framebuffer: TileFramebuffer,
    metadata: RdpSessionMetadata,
    fast_input: bool,
    clipboard_id: Option<u16>,
    clipboard_limit: ClipboardPduLimit,
    rdpdr_id: Option<u16>,
    rdpdr_limit: ClipboardPduLimit,
    first_frame: bool,
    reconnecting: bool,
    generation: u64,
}

/// 只在收到真实首帧后发布 Connected；新分辨率在新帧到达前不会替换旧快照。
async fn run_active(
    connected: handshake::Connected,
    open_cancel: &CancellationToken,
    close: &CancellationToken,
    mut input: mpsc::Receiver<RdpInputCommand>,
    events: &EventHub,
) -> CloseOutcome {
    let handshake::Connected {
        framed,
        result,
        metadata,
    } = connected;
    let width = result.desktop_size.width;
    let height = result.desktop_size.height;
    let framebuffer = TileFramebuffer::new(width, height).map_err(protocol_failure)?;
    let image = DecodedImage::new(PixelFormat::RgbA32, width, height);
    let fast_input = supports_fast_input(result.input_flags);
    let clipboard_id = result
        .static_channels
        .get_channel_id_by_type::<CliprdrClient>();
    let rdpdr_id = result.static_channels.get_channel_id_by_type::<Rdpdr>();
    let activation = result.activation_factory;
    let mut stage = ActiveStageBuilder {
        static_channels: result.static_channels,
        user_channel_id: result.user_channel_id,
        io_channel_id: result.io_channel_id,
        message_channel_id: result.message_channel_id,
        share_id: result.share_id,
        compression_type: result.compression_type,
        enable_server_pointer: result.enable_server_pointer,
        pointer_software_rendering: result.pointer_software_rendering,
    }
    .build();
    stage.set_window_support_level(result.window_support_level);
    let mut connection = ActiveConnection {
        framed,
        stage,
        activation,
        image,
        framebuffer,
        metadata,
        fast_input,
        clipboard_id,
        clipboard_limit: ClipboardPduLimit::default(),
        rdpdr_id,
        rdpdr_limit: ClipboardPduLimit::for_rdpdr(),
        first_frame: false,
        reconnecting: false,
        generation: 0,
    };
    let mut translator = RdpInputTranslator::default();
    let mut tick = tokio::time::interval(Duration::from_millis(16));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut pending_resize = None;
    loop {
        tokio::select! {
            biased;
            _ = close.cancelled() => {
                connection.graceful_shutdown().await.map_err(network_failure)?;
                return Ok((RdpCloseReason::UserRequested, None));
            }
            _ = open_cancel.cancelled() => {
                connection.graceful_shutdown().await.map_err(network_failure)?;
                return Ok((RdpCloseReason::Cancelled, None));
            }
            frame = connection.framed.read_pdu() => {
                let (action, frame) = frame.map_err(|error| network_failure(AppError::infrastructure_with_source("RDP 连接已中断，请检查网络后重试", error)))?;
                let received = connection.framed.last_read_at();
                connection.inspect_svc_frame(action, &frame).map_err(protocol_failure)?;
                let output = connection.stage.process(&mut connection.image, action, &frame, received)
                    .map_err(|error| protocol_failure(AppError::infrastructure_with_source("解码 RDP 数据失败", error)))?;
                let outcome = connection.process_outputs(output, events).await.map_err(protocol_failure)?;
                if let Some(message) = outcome.terminated { return Ok((RdpCloseReason::RemoteDisconnected, Some(message))); }
                if outcome.reactivate
                    && let Err(error) = connection.reactivate(open_cancel, close, events).await
                {
                    if close.is_cancelled() { return Ok((RdpCloseReason::UserRequested, None)); }
                    if open_cancel.is_cancelled() { return Ok((RdpCloseReason::Cancelled, None)); }
                    return Err(protocol_failure(error));
                }
                let phase = connection.phase();
                let frames = worker_clipboard::drain(&mut connection.stage, &mut connection.metadata, events, phase).map_err(protocol_failure)?;
                connection.write_frames(frames).await.map_err(network_failure)?;
                if let Some(frame) = drive::drain(&mut connection.stage, &mut connection.metadata, events).map_err(protocol_failure)? {
                    connection.write_frame(&frame).await.map_err(network_failure)?;
                }
            }
            command = input.recv() => {
                let Some(command) = command else { connection.graceful_shutdown().await.map_err(network_failure)?; return Ok((RdpCloseReason::UserRequested, None)); };
                match command {
                    RdpInputCommand::RequestResize { width, height, scale_percent } => {
                        pending_resize = Some((width, height, scale_percent, tokio::time::Instant::now() + Duration::from_millis(350)));
                    }
                    RdpInputCommand::SetClipboardText(text) => {
                        match worker_clipboard::set_text(&mut connection.stage, text) {
                            Ok(Some(frame)) => connection.write_frame(&frame).await.map_err(network_failure)?,
                            Ok(None) => {},
                            Err(error) => {
                                connection.metadata.clipboard_ready = false;
                                events.publish(RdpSessionEvent::MetadataUpdated(connection.metadata.clone())).map_err(protocol_failure)?;
                                events.publish(RdpSessionEvent::PhaseChanged { phase: connection.phase(), detail: Some(error.to_string()) }).map_err(protocol_failure)?;
                            }
                        }
                    }
                    command => {
                        let input = translator.translate(&command).map_err(protocol_failure)?;
                        if connection.fast_input {
                            let output = connection.stage.process_fastpath_input(&mut connection.image, &input)
                                .map_err(|error| protocol_failure(AppError::infrastructure_with_source("编码 RDP 输入失败", error)))?;
                            connection.process_outputs(output, events).await.map_err(protocol_failure)?;
                        } else if !input.is_empty() {
                            let mut output = WriteBuf::new();
                            connection.stage.encode_static(&mut output, ShareDataPdu::Input(slow_path_input(&input).map_err(protocol_failure)?))
                                .map_err(|error| protocol_failure(AppError::infrastructure_with_source("编码 RDP 慢速输入失败", error)))?;
                            connection.write_frame(output.filled()).await.map_err(network_failure)?;
                        }
                    }
                }
            }
            _ = tick.tick() => {
                connection.flush_tiles(events).map_err(protocol_failure)?;
                if let Some(frame) = drive::drain(&mut connection.stage, &mut connection.metadata, events).map_err(protocol_failure)? {
                    connection.write_frame(&frame).await.map_err(network_failure)?;
                }
                if let Some((width, height, scale_percent, deadline)) = pending_resize
                    && tokio::time::Instant::now() >= deadline
                {
                    match connection.stage.display_control_ready() {
                        Some(true) => {
                            let frame = encode_display_control_resize(&mut connection.stage, width, height, scale_percent).map_err(protocol_failure)?;
                            connection.write_frame(&frame).await.map_err(network_failure)?;
                            pending_resize = None;
                        }
                        Some(false) => {}
                        None => {
                            events.publish(RdpSessionEvent::PhaseChanged {
                                phase: connection.phase(),
                                detail: Some("远端未提供 RDP 显示控制通道".to_owned()),
                            }).map_err(protocol_failure)?;
                            pending_resize = None;
                        }
                    }
                }
            },
        }
    }
}

#[derive(Default)]
struct OutputState {
    terminated: Option<&'static str>,
    reactivate: bool,
}

impl ActiveConnection {
    /// 保持诊断事件与真实首帧和重新激活阶段一致。
    fn phase(&self) -> RdpSessionPhase {
        if self.reconnecting {
            RdpSessionPhase::Reconnecting
        } else if self.first_frame {
            RdpSessionPhase::Connected
        } else {
            RdpSessionPhase::WaitingFirstFrame
        }
    }

    /// 按输出顺序处理协议回包和画面，证书/剪贴板等元数据不包含认证材料。
    async fn process_outputs(
        &mut self,
        output: Vec<ActiveStageOutput>,
        events: &EventHub,
    ) -> AppResult<OutputState> {
        let mut outcome = OutputState::default();
        for item in output {
            match item {
                ActiveStageOutput::ResponseFrame(frame) if !frame.is_empty() => {
                    self.write_frame(&frame).await?
                }
                ActiveStageOutput::GraphicsUpdate(rect) => {
                    self.framebuffer.update_decoded(&self.image, rect)?;
                    if !self.first_frame {
                        self.first_frame = true;
                        self.reconnecting = false;
                        events.publish(RdpSessionEvent::FrameResized {
                            width: self.image.width(),
                            height: self.image.height(),
                            tile_size: TILE_SIZE,
                        })?;
                        self.flush_tiles(events)?;
                        events.publish(RdpSessionEvent::PhaseChanged {
                            phase: RdpSessionPhase::Connected,
                            detail: None,
                        })?;
                    }
                }
                ActiveStageOutput::AutoDetect(
                    AutoDetectRequest::NetworkCharacteristicsResult { average_rtt_ms, .. },
                ) => {
                    self.metadata.rtt_ms = Some(average_rtt_ms);
                    events.publish(RdpSessionEvent::MetadataUpdated(self.metadata.clone()))?;
                }
                ActiveStageOutput::PointerBitmap(pointer) => {
                    let mut bytes = pointer.bitmap_data.clone();
                    for pixel in bytes.as_chunks_mut::<4>().0 {
                        pixel.swap(0, 2);
                    }
                    events.publish(RdpSessionEvent::CursorUpdated(RdpCursorUpdate {
                        visible: true,
                        hotspot_x: pointer.hotspot_x,
                        hotspot_y: pointer.hotspot_y,
                        width: pointer.width,
                        height: pointer.height,
                        bgra_bytes: Some(Arc::from(bytes)),
                    }))?;
                }
                ActiveStageOutput::PointerHidden => {
                    events.publish(RdpSessionEvent::CursorUpdated(RdpCursorUpdate {
                        visible: false,
                        hotspot_x: 0,
                        hotspot_y: 0,
                        width: 0,
                        height: 0,
                        bgra_bytes: None,
                    }))?
                }
                ActiveStageOutput::PointerDefault => {
                    events.publish(RdpSessionEvent::CursorUpdated(RdpCursorUpdate {
                        visible: true,
                        hotspot_x: 0,
                        hotspot_y: 0,
                        width: 0,
                        height: 0,
                        bgra_bytes: None,
                    }))?
                }
                ActiveStageOutput::LogonErrors(info) if logon_error_is_auth_failure(&info) => {
                    return Err(AppError::authentication_failed());
                }
                ActiveStageOutput::Terminate(reason) => {
                    outcome.terminated = Some(remote_disconnect_message(&reason));
                }
                ActiveStageOutput::DeactivateAll => outcome.reactivate = true,
                _ => {}
            }
        }
        Ok(outcome)
    }

    /// 以约 16ms 为界合批，单次发布只复制脏瓦片并单调推进代次。
    fn flush_tiles(&mut self, events: &EventHub) -> AppResult<()> {
        if !self.first_frame {
            return Ok(());
        }
        let tiles = self.framebuffer.take_dirty_tiles();
        if !tiles.is_empty() {
            self.generation = self
                .generation
                .checked_add(1)
                .ok_or_else(|| AppError::conflict("RDP 画面代次耗尽"))?;
            events.publish(RdpSessionEvent::TilesUpdated {
                generation: self.generation,
                tiles,
            })?;
        }
        Ok(())
    }

    /// 直接写入同一帧流，超时结束连接，避免部分写入后重复发送损坏协议。
    async fn write_frame(&mut self, frame: &[u8]) -> AppResult<()> {
        timeout(WRITE_TIMEOUT, self.framed.write_all(frame))
            .await
            .map_err(|_| AppError::timeout("写入 RDP 数据"))?
            .map_err(|error| AppError::infrastructure_with_source("写入 RDP 数据失败", error))
    }

    /// 顺序发送通道响应，保持服务端请求与回复顺序。
    async fn write_frames(&mut self, frames: Vec<Vec<u8>>) -> AppResult<()> {
        for frame in frames {
            if !frame.is_empty() {
                self.write_frame(&frame).await?;
            }
        }
        Ok(())
    }

    /// 尽力发送 RDP ShutdownRequest，发送完成或失败后都由 actor 释放连接。
    async fn graceful_shutdown(&mut self) -> AppResult<()> {
        let output = self.stage.graceful_shutdown().map_err(|error| {
            AppError::infrastructure_with_source("创建 RDP 关闭请求失败", error)
        })?;
        for item in output {
            if let ActiveStageOutput::ResponseFrame(frame) = item {
                self.write_frame(&frame).await?;
            }
        }
        Ok(())
    }
}

/// 只在服务端明确声明任一 Fast-Path 输入能力时启用该编码。
fn supports_fast_input(flags: InputFlags) -> bool {
    flags.intersects(InputFlags::FASTPATH_INPUT | InputFlags::FASTPATH_INPUT_2)
}

/// 传输错误和协议错误分别归类，便于调用方展示重试状态。
fn network_failure(error: AppError) -> (RdpCloseReason, Option<AppError>) {
    let reason = if error.public_code() == kerminal_application::PublicErrorCode::Timeout {
        RdpCloseReason::Timeout
    } else {
        RdpCloseReason::NetworkError
    };
    (reason, Some(error))
}

/// 协议处理中的认证、传输和超时分别保留原有语义，不能统一误报为协议错误。
fn protocol_failure(error: AppError) -> (RdpCloseReason, Option<AppError>) {
    (failure_reason(&error), Some(error))
}
