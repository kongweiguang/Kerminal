//! 会话网络帧的安全门禁、上游处理和重激活。
//!
//! @author kongweiguang

use std::borrow::Cow;

use ironrdp_core::MonotonicInstant;
use ironrdp_pdu::Action;
use kerminal_application::{AppError, connections::rdp_session::RdpCloseReason};
use tokio_util::sync::CancellationToken;

use super::{ActiveConnection, ActiveResult, limits::FrameDisposition, protocol_failure};
use crate::connections::rdp_embedded::{
    events::EventHub, worker_clipboard_files::ClipboardFileManager, worker_clipboard_io::report,
};

/// 缓存中的静态通道分片不能提前交给上游；其它帧保持原有无复制路径。
pub(super) enum FrameOutcome {
    Pending,
    Continue,
    Closed(RdpCloseReason, Option<&'static str>),
}

/// 先验证文件列表和内容上限，再处理帧及重激活，避免文件拒绝中断会话。
pub(super) async fn process(
    connection: &mut ActiveConnection,
    frame: (Action, &[u8], Option<MonotonicInstant>),
    files: &mut ClipboardFileManager,
    events: &EventHub,
    cancellations: (&CancellationToken, &CancellationToken),
) -> ActiveResult<FrameOutcome> {
    let (action, frame, received) = frame;
    let (open_cancel, close) = cancellations;
    let disposition = connection
        .inspect_svc_frame(action, frame, files.active_stream())
        .map_err(protocol_failure)?;
    let packets: Vec<Cow<'_, [u8]>> = match disposition {
        FrameDisposition::Direct => vec![Cow::Borrowed(frame)],
        FrameDisposition::Pending => return Ok(FrameOutcome::Pending),
        FrameDisposition::Buffered { frames, rejected } => {
            if rejected {
                report(
                    events,
                    connection.phase(),
                    "远端 RDP 文件剪贴板数据无效或过大",
                )
                .map_err(protocol_failure)?;
            }
            frames.into_iter().map(Cow::Owned).collect()
        }
    };
    for packet in packets {
        // 多线程运行时时将动态通道的同步解码标记为阻塞，避免占住共享执行器线程。
        let dynamic = action == Action::X224
            && ironrdp_pdu::mcs::decode_send_data_indication(&packet)
                .is_ok_and(|indication| Some(indication.channel_id) == connection.dvc_id);
        let mut decode = || {
            connection
                .stage
                .process(&mut connection.image, action, &packet, received)
        };
        let output = if dynamic
            && matches!(
                tokio::runtime::Handle::current().runtime_flavor(),
                tokio::runtime::RuntimeFlavor::MultiThread
            ) {
            tokio::task::block_in_place(decode)
        } else {
            decode()
        }
        .map_err(|error| {
            protocol_failure(AppError::infrastructure_with_source(
                "解码 RDP 数据失败",
                error,
            ))
        })?;
        let outcome = connection
            .process_outputs(output, events)
            .await
            .map_err(protocol_failure)?;
        // EGFX 回复先写回服务器，再逐帧交付已经由合成器提交的输出。
        connection
            .drain_graphics(events)
            .map_err(protocol_failure)?;
        if let Some(message) = outcome.terminated {
            return Ok(FrameOutcome::Closed(
                RdpCloseReason::RemoteDisconnected,
                Some(message),
            ));
        }
        if outcome.reactivate {
            match files.reactivate(&mut connection.stage) {
                Ok(true) => report(events, connection.phase(), "RDP 文件拖放因连接重建取消")
                    .map_err(protocol_failure)?,
                Ok(false) => {}
                Err(error) => report(events, connection.phase(), error.public_message())
                    .map_err(protocol_failure)?,
            }
            if let Err(error) = connection.reactivate(open_cancel, close, events).await {
                if close.is_cancelled() {
                    return Ok(FrameOutcome::Closed(RdpCloseReason::UserRequested, None));
                }
                if open_cancel.is_cancelled() {
                    return Ok(FrameOutcome::Closed(RdpCloseReason::Cancelled, None));
                }
                return Err(protocol_failure(error));
            }
        }
    }
    Ok(FrameOutcome::Continue)
}
