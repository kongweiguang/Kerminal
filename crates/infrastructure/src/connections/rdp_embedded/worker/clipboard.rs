//! The clipboard is driven in the order of channel frames, file I/O receipts, and drag-and-drop inputs.
//!
//! @author kongweiguang

use tokio_util::sync::CancellationToken;

use super::{ActiveConnection, ActiveResult, input_batch, network_failure, protocol_failure};
use crate::connections::rdp_embedded::{
    events::EventHub, input::RdpInputTranslator, worker_clipboard,
    worker_clipboard_files::ClipboardFileManager, worker_clipboard_io::report,
};

/// File failures are only reported in terms of their status; network encoding and writing still follow the same error classification used for sessions.
pub(super) async fn process(
    connection: &mut ActiveConnection,
    translator: &mut RdpInputTranslator,
    files: &mut ClipboardFileManager,
    events: &EventHub,
    cancellations: (&CancellationToken, &CancellationToken),
) -> ActiveResult<()> {
    if connection.clipboard_id.is_none() {
        return Ok(());
    }
    let phase = connection.phase();
    match files.poll(&mut connection.stage, events, phase) {
        Ok(frames) => connection
            .write_frames(frames)
            .await
            .map_err(network_failure)?,
        Err(error) => report(events, phase, error.public_message()).map_err(protocol_failure)?,
    }
    let drained = worker_clipboard::drain(
        &mut connection.stage,
        &mut connection.metadata,
        events,
        phase,
        files,
    )
    .await
    .map_err(protocol_failure)?;
    connection
        .write_frames(drained.frames)
        .await
        .map_err(network_failure)?;
    let mut input = Vec::new();
    for command in drained.input {
        input.extend(translator.translate(&command).map_err(protocol_failure)?);
    }
    input_batch::send_input(connection, &input, events, cancellations).await
}
