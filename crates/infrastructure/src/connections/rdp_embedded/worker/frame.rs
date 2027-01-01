//! The secure gate management, upstream processing, and reactivation of session network frames.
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

/// The static channel slices in the cache cannot be sent to the upstream in advance; other frames remain with their original copy paths.
pub(super) enum FrameOutcome {
    Pending,
    Continue,
    Closed(RdpCloseReason, Option<&'static str>),
}

/// First, verify the file list and the maximum number of files that can be processed. Then, handle the frames and reactivate them to avoid interrupting the session due to file rejection.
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
        // During multi-thread operation, the synchronization decoding of dynamic channels is marked as blocking to prevent occupation of shared executor threads.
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
        // EGFX sends the generated output back to the server first, and then delivers it frame by frame. The output is already submitted by the synthesizer.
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
