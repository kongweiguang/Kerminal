//! Send the delayed response from the managed directory thread back to the RDPDR static channel.
//!
//! @author kongweiguang

use ironrdp_rdpdr::Rdpdr;
use ironrdp_session::ActiveStage;
use ironrdp_svc::SvcProcessorMessages;
use kerminal_application::{
    AppError, AppResult,
    connections::rdp_session::{RdpSessionEvent, RdpSessionMetadata},
};

use super::super::{events::EventHub, rdpdr_worker::BlockingFolderBackend};

/// The actual directory names are projected into the metadata, and the threads are numbered according to the original ordering scheme before returning any responses.
pub(super) fn drain(
    stage: &mut ActiveStage,
    metadata: &mut RdpSessionMetadata,
    events: &EventHub,
) -> AppResult<Option<Vec<u8>>> {
    let Some(channel) = stage.get_svc_processor_mut::<Rdpdr>() else {
        return Ok(None);
    };
    let messages = channel.poll_deferred_messages().map_err(|error| {
        AppError::infrastructure_with_source("读取 RDP 共享目录回复失败", error)
    })?;
    let backend = channel
        .downcast_backend_mut::<BlockingFolderBackend>()
        .ok_or_else(|| AppError::infrastructure("RDP 共享目录后端不可用"))?;
    if let Some(names) = backend.take_mounted_names() {
        metadata.shared_folder_names = names;
        events.publish(RdpSessionEvent::MetadataUpdated(metadata.clone()))?;
    }
    if messages.is_empty() {
        return Ok(None);
    }
    let messages = SvcProcessorMessages::<Rdpdr>::new(messages);
    stage
        .process_svc_processor_messages(messages)
        .map(Some)
        .map_err(|error| AppError::infrastructure_with_source("编码 RDP 共享目录回复失败", error))
}
