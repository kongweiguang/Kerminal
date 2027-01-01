//! It refers to the read-only ports at the application layer, as well as the typed observers, which are associated with the startup status of RDP external clients.
//!
//! @author kongweiguang

use tokio::sync::{Mutex, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{AppError, AppResult, PublicErrorCode};

/// The short-term identity of each RDP startup attempt is opaque; it does not reveal the host computer, username, or temporary file path.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct RdpLaunchId(Uuid);

impl RdpLaunchId {
    /// Each new client request generates a unique ID, preventing the need to reuse IDs based on endpoints or exposing configuration details.
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    /// This is a key that the adapter uses to store opaque identities in the internal registry. It’s only intended for use by adapters.
    pub const fn as_uuid(self) -> Uuid {
        self.0
    }
}

impl Default for RdpLaunchId {
    /// The default value must still be the newly created v4 startup identity. It cannot be set to an empty marker like `Uuid::default()`.
    /// @author kongweiguang
    fn default() -> Self {
        Self::new()
    }
}

/// RDP local startup is related to the resource lifecycle status; system delegation does not reflect the status of remote login or client processes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RdpLaunchStatus {
    /// The startup request has been registered. The system’s broker may still fail during the asynchronous processing phase.
    Requested,
    /// The fact that the request has been successfully processed by the system broker, and all temporary files have been cleared, does not mean that the RDP client has been started or that the user is currently logged in.
    DelegatedToSystem,
    /// Failed to start locally or exit under managed conditions. Only the error code is provided; commands, paths, or credentials are not included.
    Failed { code: PublicErrorCode },
    /// The client process that was being managed has now terminated, and all related temporary files have been cleaned up.
    Closed,
}

impl RdpLaunchStatus {
    /// The final state no longer accepts updates; successful system delegation indicates that the Kerminal request has been completed, but it does not mean that the remote session has ended.
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::DelegatedToSystem | Self::Failed { .. } | Self::Closed
        )
    }
}

/// An immutable snapshot of the state at a single point in time; revisions increase monotonically within a single launch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RdpLaunchStatusMessage {
    pub launch_id: RdpLaunchId,
    pub revision: u64,
    pub status: RdpLaunchStatus,
}

/// The UI and other application callers use this port to query or subscribe to the startup status. They do not rely directly on the infra registry for this purpose.
pub trait RdpLaunchStatusService: Send + Sync + 'static {
    /// The query still returns the latest status available in the window. Final states that have been eliminated are reported as “not found”.
    fn query(&self, launch_id: RdpLaunchId) -> AppResult<RdpLaunchStatusMessage>;

    /// Subscribe to the latest values for the specified startup IDs. Invalid or outdated identities cannot be reverted to any other startup records.
    fn subscribe(&self, launch_id: RdpLaunchId) -> AppResult<RdpLaunchStatusSubscription>;
}

struct SubscriptionState {
    receiver: watch::Receiver<RdpLaunchStatusMessage>,
    initial_pending: bool,
}

/// Single consumer subscribes to the latest value; canceling only stops observing, and does not cancel or shut down the observed client.
pub struct RdpLaunchStatusSubscription {
    state: Mutex<SubscriptionState>,
}

impl RdpLaunchStatusSubscription {
    /// The watch receiver is packaged by the application port adapter. The UI does not need to directly manage Tokio watch instances.
    pub fn from_receiver(receiver: watch::Receiver<RdpLaunchStatusMessage>) -> Self {
        Self {
            state: Mutex::new(SubscriptionState {
                receiver,
                initial_pending: true,
            }),
        }
    }

    /// Return to the current snapshot immediately for the first time, and wait for updates later. Canceling will only end the observation process and return to the masking cancel error state.
    pub async fn recv(&self, cancellation: CancellationToken) -> AppResult<RdpLaunchStatusMessage> {
        let mut state = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                return Err(AppError::cancelled("RDP 启动状态订阅已取消"));
            }
            state = self.state.lock() => state,
        };
        let current = *state.receiver.borrow_and_update();
        if state.initial_pending || current.status.is_terminal() {
            state.initial_pending = false;
            return Ok(current);
        }

        tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                Err(AppError::cancelled("RDP 启动状态订阅已取消"))
            }
            changed = state.receiver.changed() => {
                changed
                    .map(|()| *state.receiver.borrow_and_update())
                    .map_err(|_| AppError::not_found("RDP 启动状态已过期"))
            }
        }
    }
}
