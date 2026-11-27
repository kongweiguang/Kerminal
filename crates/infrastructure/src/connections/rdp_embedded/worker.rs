//! 单会话 IronRDP actor：连接、输入、帧更新与取消都在同一所有权域内。
//!
//! @author kongweiguang

use std::{path::PathBuf, sync::Arc, time::Duration};

use ironrdp_cliprdr::CliprdrClient;
use ironrdp_connector::connection_activation::ConnectionActivationFactory;
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_pdu::rdp::{autodetect::AutoDetectRequest, capability_sets::InputFlags};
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
    time::{Instant, MissedTickBehavior, timeout},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    channels::{display_control_ready, encode_display_control_resize},
    cliprdr_limit::ClipboardPduLimit,
    cliprdr_raw_frames::RawClipboardGate,
    diagnostics::{failure_reason, logon_error_is_auth_failure, remote_disconnect_message},
    dvc_channel::DvcChannel,
    dvc_guard::DvcGate,
    egfx::{DecoderInitialization, GraphicsChannel, GraphicsEvent},
    events::EventHub,
    handshake,
    input::RdpInputTranslator,
    presentation::FramePresentation,
    worker_clipboard_files::ClipboardFileManager,
    worker_clipboard_io::report,
};

mod clipboard;
mod drive;
mod folders;
mod frame;
mod input_batch;
mod limits;
mod reactivation;

type RdpFramed = TokioFramed<ironrdp_tls::TlsStream<TcpStream>>;
/// 输入及会话终态保留同一错误分类，避免传输故障被折叠为协议错误。
type ActiveResult<T> = Result<T, (RdpCloseReason, Option<AppError>)>;
type CloseOutcome = ActiveResult<(RdpCloseReason, Option<&'static str>)>;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const FRAME_INTERVAL: Duration = Duration::from_millis(16);

/// 缓存身份由工厂生成，文件名和删除范围不由远端数据控制。
pub(super) struct ClipboardSession {
    pub(super) id: Uuid,
    pub(super) root: PathBuf,
}

/// 统一上报终态；连接失败和资源回收是不同事实，任务退出后 socket 才被释放。
pub(super) async fn run(
    target: RdpSessionTarget,
    open_cancel: CancellationToken,
    close: CancellationToken,
    input: mpsc::Receiver<RdpInputCommand>,
    events: Arc<EventHub>,
    ready: Option<oneshot::Sender<AppResult<()>>>,
    clipboard_session: ClipboardSession,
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
    let mut clipboard_files =
        ClipboardFileManager::new(clipboard_session.id, clipboard_session.root, close.clone());
    let mut decoder_init = DecoderInitialization::default();
    let outcome = tokio::select! {
        biased;
        _ = close.cancelled() => Err((RdpCloseReason::UserRequested, None)),
        _ = open_cancel.cancelled() => Err((RdpCloseReason::Cancelled, None)),
        result = timeout(CONNECT_TIMEOUT, handshake::connect(target, &events, channels, &mut decoder_init)) => match result {
            Err(_) => Err((RdpCloseReason::Timeout, Some(AppError::timeout("RDP 连接")))),
            Ok(Err(error)) => Err((failure_reason(&error), Some(error))),
            Ok(Ok(connected)) => run_active(connected, &open_cancel, &close, input, &events, &mut clipboard_files).await,
        },
    };
    // 取消握手不会丢弃正在初始化的系统资源；等待真实结束后再发布关闭。
    drop(decoder_init.finish().await);
    let drop_status = if clipboard_files.cancel_drop() {
        report(&events, RdpSessionPhase::Disconnected, "RDP 文件拖放已取消")
    } else {
        Ok(())
    };
    close.cancel();
    let clipboard_cleanup = clipboard_files.shutdown().await;
    let folder_cleanup = if let Some(task) = folder_task {
        task.await.map_err(|error| {
            AppError::infrastructure_with_source("RDP 共享目录工作线程异常终止", error)
        })
    } else {
        Ok(())
    };
    let cleanup = merge_cleanup(
        merge_cleanup(folder_cleanup, clipboard_cleanup),
        drop_status,
    );
    let outcome = match &cleanup {
        Ok(()) => outcome,
        Err(error) => Err((RdpCloseReason::ProtocolError, Some(error.clone()))),
    };
    publish_terminal(&events, outcome)?;
    cleanup
}

/// 多个受管资源同时失败时保留次要错误链，不能把未完成的清理静默丢掉。
fn merge_cleanup(first: AppResult<()>, second: AppResult<()>) -> AppResult<()> {
    match (first, second) {
        (Ok(()), result) | (result, Ok(())) => result,
        (Err(first), Err(second)) => Err(first.with_source(second)),
    }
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
    presentation: FramePresentation,
    metadata: RdpSessionMetadata,
    fast_input: bool,
    clipboard_id: Option<u16>,
    dvc_id: Option<u16>,
    dvc_guard: DvcGate,
    clipboard_limit: ClipboardPduLimit,
    clipboard_raw: RawClipboardGate,
    rdpdr_id: Option<u16>,
    rdpdr_limit: ClipboardPduLimit,
    reconnecting: bool,
}

/// 只在收到真实首帧后发布 Connected；公平调度网络、输入和刷新，避免持续画面饿死交互。
async fn run_active(
    connected: handshake::Connected,
    open_cancel: &CancellationToken,
    close: &CancellationToken,
    mut input: mpsc::Receiver<RdpInputCommand>,
    events: &EventHub,
    clipboard_files: &mut ClipboardFileManager,
) -> CloseOutcome {
    let handshake::Connected {
        framed,
        result,
        metadata,
    } = connected;
    let width = result.desktop_size.width;
    let height = result.desktop_size.height;
    let presentation = FramePresentation::new(width, height).map_err(protocol_failure)?;
    let image = DecodedImage::new(PixelFormat::BgrA32, width, height);
    let fast_input = supports_fast_input(result.input_flags);
    let clipboard_id = result
        .static_channels
        .get_channel_id_by_type::<CliprdrClient>();
    let dvc_id = result
        .static_channels
        .get_channel_id_by_type::<DvcChannel>();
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
        presentation,
        metadata,
        fast_input,
        clipboard_id,
        dvc_id,
        dvc_guard: DvcGate::default(),
        clipboard_limit: ClipboardPduLimit::default(),
        clipboard_raw: RawClipboardGate::default(),
        rdpdr_id,
        rdpdr_limit: ClipboardPduLimit::for_rdpdr(),
        reconnecting: false,
    };
    let mut translator = RdpInputTranslator::default();
    let mut tick = tokio::time::interval(FRAME_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut pending_resize = None;
    loop {
        // 每轮先检查取消；业务 select 保持公平，避免持续到达的图形包压住输入和时钟。
        if close.is_cancelled() {
            connection
                .graceful_shutdown()
                .await
                .map_err(network_failure)?;
            return Ok((RdpCloseReason::UserRequested, None));
        }
        if open_cancel.is_cancelled() {
            connection
                .graceful_shutdown()
                .await
                .map_err(network_failure)?;
            return Ok((RdpCloseReason::Cancelled, None));
        }
        let legacy_deadline = connection.presentation.legacy_deadline();
        tokio::select! {
            _ = tokio::time::sleep_until(legacy_deadline.unwrap_or_else(Instant::now)), if legacy_deadline.is_some() => {
                if connection.presentation.flush_legacy(events, Instant::now()).map_err(protocol_failure)? {
                    connection.reconnecting = false;
                    let size = connection.presentation.size();
                    if connection.metadata.resolution != size {
                        connection.metadata.resolution = size;
                        events.publish(RdpSessionEvent::MetadataUpdated(connection.metadata.clone())).map_err(protocol_failure)?;
                    }
                }
            }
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
                match frame::process(&mut connection, (action, frame.as_ref(), received), clipboard_files, events, (open_cancel, close)).await? {
                    frame::FrameOutcome::Pending => continue,
                    frame::FrameOutcome::Continue => {}
                    frame::FrameOutcome::Closed(reason, message) => return Ok((reason, message)),
                }
                clipboard::process(&mut connection, &mut translator, clipboard_files, events, (close, open_cancel)).await?;
                if let Some(frame) = drive::drain(&mut connection.stage, &mut connection.metadata, events).map_err(protocol_failure)? {
                    connection.write_frame(&frame).await.map_err(network_failure)?;
                }
            }
            command = input.recv() => {
                let Some(command) = command else { connection.graceful_shutdown().await.map_err(network_failure)?; return Ok((RdpCloseReason::UserRequested, None)); };
                input_batch::process(&mut connection, (&mut translator, clipboard_files), &mut input, command, &mut pending_resize, events, (close, open_cancel)).await?;
            }
            _ = tick.tick() => {
                clipboard::process(&mut connection, &mut translator, clipboard_files, events, (close, open_cancel)).await?;
                if let Some(frame) = drive::drain(&mut connection.stage, &mut connection.metadata, events).map_err(protocol_failure)? {
                    connection.write_frame(&frame).await.map_err(network_failure)?;
                }
                if let Some((width, height, scale_percent, deadline)) = pending_resize
                    && tokio::time::Instant::now() >= deadline
                {
                    match display_control_ready(&mut connection.stage) {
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
        } else if self.presentation.is_ready() {
            RdpSessionPhase::Connected
        } else {
            RdpSessionPhase::WaitingFirstFrame
        }
    }

    /// 先发送协议回复；旧位图只记录脏区，等待静默窗口后再统一提交。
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
                    let egfx_active = self
                        .stage
                        .get_svc_processor::<DvcChannel>()
                        .and_then(|channel| channel.client.get_dvc::<GraphicsChannel>())
                        .is_some_and(|channel| channel.processor().is_active());
                    if !egfx_active {
                        self.presentation
                            .legacy_update(&self.image, rect, Instant::now())?;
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

    /// 网络处理返回后按协议顺序提交完整 EGFX 帧；重置期间视图继续显示旧画面。
    fn drain_graphics(&mut self, events: &EventHub) -> AppResult<()> {
        let Some((mut pending, failure)) = self
            .stage
            .get_svc_processor_mut::<DvcChannel>()
            .and_then(|channel| channel.client.get_dvc_mut::<GraphicsChannel>())
            .map(|mut channel| {
                let channel = channel.processor_mut();
                (channel.take_events(), channel.take_error())
            })
        else {
            return Ok(());
        };
        while let Some(event) = pending.pop_front() {
            let reset = matches!(&event, GraphicsEvent::Reset { .. });
            let frame = matches!(&event, GraphicsEvent::Frame { updates } if !updates.is_empty());
            if self.presentation.graphics_event(event, events)? {
                self.reconnecting = false;
            }
            let (width, height) = self.presentation.size();
            if reset {
                self.image = DecodedImage::new(PixelFormat::BgrA32, width, height);
            }
            if frame && self.metadata.resolution != (width, height) {
                self.metadata.resolution = (width, height);
                events.publish(RdpSessionEvent::MetadataUpdated(self.metadata.clone()))?;
            }
        }
        if let Some(error) = failure {
            return Err(AppError::infrastructure_with_source(
                "解码 RDP 图形帧失败",
                error,
            ));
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
