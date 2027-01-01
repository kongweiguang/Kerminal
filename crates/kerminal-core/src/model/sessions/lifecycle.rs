//! The single state transition rule for the session lifecycle.
//!
//! @author kongweiguang

use std::fmt;

use super::SessionLifecycle;

/// Lifecycle events the session runtime can report.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionLifecycleEvent {
    CloseRequested,
    CloseSucceeded,
    /// After a Close cleanup failure, restores only the historical state that had ended before this close.
    CloseFailedToHistory {
        previous: SessionLifecycle,
    },
    TransportExited,
    TransportFailed,
    ReconnectStarted,
    RestartStarted,
    ReconnectSucceeded,
    ReconnectFailed,
}

/// Keeps the original state and triggering event when rejecting an illegal transition, for the infrastructure to decide whether to ignore a stale receipt.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SessionLifecycleTransitionError {
    pub current: SessionLifecycle,
    pub event: SessionLifecycleEvent,
}

impl SessionLifecycle {
    /// Advances the lifecycle through explicit domain events, preventing the infrastructure from assigning directly and bypassing reconnect/close constraints.
    ///
    /// Starting represents starting, reconnecting, or actively restarting; RestartStarted separately allows the running state to enter it,
    /// without loosening the original gate of ReconnectStarted. A transport receipt can only affect a valid running instance, so Closing
    /// and Closed reject late events instead of overriding the close result.
    ///
    /// @author kongweiguang
    pub const fn transition(
        self,
        event: SessionLifecycleEvent,
    ) -> Result<Self, SessionLifecycleTransitionError> {
        use SessionLifecycle::{Closed, Closing, Exited, Failed, Running, Starting};
        use SessionLifecycleEvent::{
            CloseFailedToHistory, CloseRequested, CloseSucceeded, ReconnectFailed,
            ReconnectStarted, ReconnectSucceeded, RestartStarted, TransportExited, TransportFailed,
        };

        let next = match (self, event) {
            (Starting | Running | Exited | Failed, CloseRequested) | (Closing, CloseRequested) => {
                Closing
            }
            (Closing, CloseSucceeded) => Closed,
            (Closing, CloseFailedToHistory { previous }) if matches!(previous, Exited | Failed) => {
                previous
            }
            (Running, TransportExited) => Exited,
            (Starting | Running, TransportFailed) => Failed,
            (Exited | Failed, ReconnectStarted) => Starting,
            (Running | Exited | Failed, RestartStarted) => Starting,
            (Starting, ReconnectSucceeded) => Running,
            (Starting, ReconnectFailed) => Failed,
            _ => {
                return Err(SessionLifecycleTransitionError {
                    current: self,
                    event,
                });
            }
        };

        Ok(next)
    }
}

impl fmt::Display for SessionLifecycleTransitionError {
    /// Outputs stable diagnostics without session identifiers or runtime data, avoiding domain errors leaking connection information.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "会话生命周期 {:?} 不允许事件 {:?}",
            self.current, self.event
        )
    }
}

impl std::error::Error for SessionLifecycleTransitionError {}
