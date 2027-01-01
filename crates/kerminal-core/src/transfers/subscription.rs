//! The bounded queue wake-up subscription can be canceled. The broadcast only prompts for a recheck of the status, without taking responsibility for storing the status information.
//!
//! @author kongweiguang

use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::transfers::TransferQueueEvent;

/// Keep track of cleanup events and frame loss incidents, so that observers won’t miss any temporarily completed directory writes just based on the remaining snapshots.
///
/// @author kongweiguang
pub(crate) async fn receive_transfer_event(
    receiver: &mut broadcast::Receiver<TransferQueueEvent>,
    cancellation: &CancellationToken,
) -> Option<TransferQueueEvent> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => None,
        event = receiver.recv() => match event {
            Ok(event) => Some(event),
            Err(broadcast::error::RecvError::Lagged(_)) => Some(TransferQueueEvent::Resync),
            Err(broadcast::error::RecvError::Closed) => None,
        }
    }
}
