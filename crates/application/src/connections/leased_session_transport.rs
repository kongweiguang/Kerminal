//! Bind an SSH session channel to the same exit point as its exclusive connection lease.
//!
//! @author kongweiguang

use std::sync::Arc;

use async_trait::async_trait;
use kerminal_domain::sessions::{SessionExitStatus, TerminalSize};
use tokio::time::Instant;

use super::RemoteConnectionLease;
use crate::{AppResult, sessions::SessionTransportControl};

/// Let the PTY channel used by the provider and the one-time SSH lease share the same absolute deadline and cleanup responsibilities.
pub struct LeasedSessionTransportControl {
    channel: Arc<dyn SessionTransportControl>,
    lease: RemoteConnectionLease,
    close_reason: &'static str,
}

impl LeasedSessionTransportControl {
    /// Keep a dedicated lease for each time a PTY is created, ensuring that closing one pane does not affect other connections.
    ///
    /// @author kongweiguang
    pub fn new(
        channel: Arc<dyn SessionTransportControl>,
        lease: RemoteConnectionLease,
        close_reason: &'static str,
    ) -> Self {
        Self {
            channel,
            lease,
            close_reason,
        }
    }
}

#[async_trait]
impl SessionTransportControl for LeasedSessionTransportControl {
    /// The `resize` operation is only sent to the PTY channel; it does not affect any other connections or channels.
    ///
    /// @author kongweiguang
    async fn resize(&self, size: TerminalSize) -> AppResult<()> {
        self.channel.resize(size).await
    }

    /// Cancel both the channel and the parent lease within the same deadline. If the cancellation fails, both parties’ owners can be retained for retrying the process.
    ///
    /// @author kongweiguang
    async fn close_until(&self, deadline: Instant) -> AppResult<()> {
        let channel_result = self.channel.close_until(deadline).await;
        let lease_result = self.lease.close_until(deadline, self.close_reason).await;
        match (channel_result, lease_result) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
            (Err(error), Err(lease_error)) => Err(error.with_source(lease_error)),
        }
    }

    /// The exit status comes from the message pump of the current channel. Closing the connection does not actually generate any fake exit codes.
    ///
    /// @author kongweiguang
    async fn wait_exit(&self) -> AppResult<SessionExitStatus> {
        self.channel.wait_exit().await
    }
}
