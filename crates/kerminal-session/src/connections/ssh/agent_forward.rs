//! Bounded admission, PTY authorization, and connection-level reclamation for SSH Agent channels.
//!
//! @author kongweiguang

use std::{
    future::Future,
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use kerminal_application::{AppError, AppResult, connections::AsyncDuplex};
use russh::{
    Channel, ChannelOpenFailure,
    client::{ChannelOpenHandle, Msg},
};
use tokio::sync::Semaphore;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

const MAX_AGENT_CHANNELS: usize = 16;
const AGENT_BUFFER_BYTES: usize = 16 * 1024;
const AGENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(windows)]
const WINDOWS_ERROR_PIPE_BUSY: i32 = 231;

/// Separates the platform connection step from byte bridging so the same protocol path can be verified without touching a real system Agent.
type AgentConnectFuture = Pin<Box<dyn Future<Output = io::Result<Box<dyn AsyncDuplex>>> + Send>>;
type AgentConnector = dyn Fn() -> AgentConnectFuture + Send + Sync;

/// Per-SSH-peer forwarding admission and task owner; all inbound, authorization, and close operations share a single lock.
pub(super) struct AgentForward {
    enabled: bool,
    state: Mutex<AgentState>,
    cancel: CancellationToken,
    tasks: TaskTracker,
    permits: Arc<Semaphore>,
    connector: Arc<AgentConnector>,
}

#[derive(Default)]
struct AgentState {
    grants: usize,
    closed: bool,
    current: Option<Arc<AgentEpoch>>,
    retired: Vec<Arc<AgentEpoch>>,
}

/// Inbound SSH Agent channels carry no originating PTY; each revocation retires the current batch for conservative isolation.
struct AgentEpoch {
    cancel: CancellationToken,
    tasks: TaskTracker,
}

impl AgentEpoch {
    /// Child tokens let connection close cover all batches, while closing one batch does not cancel later PTYs on the same connection.
    fn new(parent: &CancellationToken) -> Arc<Self> {
        Arc::new(Self {
            cancel: parent.child_token(),
            tasks: TaskTracker::new(),
        })
    }

    /// Blocks new task registration first, then cancels existing byte bridges; callers must run this inside the owner lock.
    fn retire(&self) {
        self.cancel.cancel();
        self.tasks.close();
    }
}

/// The authorization follows a single PTY's controller and read pump; revoked synchronously on failure or Drop, close may be awaited repeatedly.
pub(in crate::connections) struct AgentGrant {
    owner: Arc<AgentForward>,
    retired: Mutex<Option<Vec<Arc<AgentEpoch>>>>,
}

impl AgentGrant {
    /// Atomically revokes one authorization and saves the batch that must be confirmed reclaimed, for retry after timeout.
    pub(in crate::connections) fn revoke(&self) {
        let mut retired = self
            .retired
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if retired.is_none() {
            *retired = Some(self.owner.revoke());
        }
    }

    /// Shares the caller's absolute deadline; any batch not yet finished must not masquerade as a successful close.
    pub(in crate::connections) async fn close_until(
        &self,
        deadline: tokio::time::Instant,
    ) -> AppResult<()> {
        self.revoke();
        let epochs = self
            .retired
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
            .unwrap_or_default();
        for epoch in epochs {
            tokio::time::timeout_at(deadline, epoch.tasks.wait())
                .await
                .map_err(|_| AppError::timeout("SSH Agent PTY 转发任务回收"))?;
        }
        Ok(())
    }
}

impl Drop for AgentGrant {
    /// Even a Drop that cannot be awaited revokes admission first; the connection-level tracker keeps unfinished tasks.
    fn drop(&mut self) {
        self.revoke();
    }
}

impl AgentForward {
    /// Uses the system Agent connector; callers must explicitly enable it before creating authorizations.
    pub(super) fn new(enabled: bool) -> Arc<Self> {
        Self::with_connector(enabled, Arc::new(system_agent_connector))
    }

    /// The connector belongs to the current peer and shares no global environment or test state; all byte transfers still reuse the same owner.
    fn with_connector(enabled: bool, connector: Arc<AgentConnector>) -> Arc<Self> {
        Arc::new(Self {
            enabled,
            state: Mutex::new(AgentState::default()),
            cancel: CancellationToken::new(),
            tasks: TaskTracker::new(),
            permits: Arc::new(Semaphore::new(MAX_AGENT_CHANNELS)),
            connector,
        })
    }

    /// Creates a PTY authorization after the server confirms the request; one connection may host multiple independent PTYs.
    pub(super) fn arm(self: &Arc<Self>) -> Option<Arc<AgentGrant>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !self.enabled || state.closed {
            return None;
        }
        state.grants = state.grants.checked_add(1)?;
        if state.current.is_none() {
            state.current = Some(AgentEpoch::new(&self.cancel));
        }
        Some(Arc::new(AgentGrant {
            owner: Arc::clone(self),
            retired: Mutex::new(None),
        }))
    }

    /// Revoking one PTY retires all current bridges; protocol channels whose origin cannot be identified must not be left for other PTYs.
    fn revoke(&self) -> Vec<Arc<AgentEpoch>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.grants = state.grants.saturating_sub(1);
        state.retired.retain(|epoch| !epoch.tasks.is_empty());
        if let Some(epoch) = state.current.take() {
            epoch.retire();
            state.retired.push(epoch);
        }
        if state.grants > 0 && !state.closed {
            state.current = Some(AgentEpoch::new(&self.cancel));
        }
        state.retired.clone()
    }

    /// Registers the task and its batch in the same critical section, so a close cannot slip past a not-yet-registered forwarding task.
    pub(super) fn accept(&self, channel: Channel<Msg>, reply: ChannelOpenHandle) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(epoch) = state
            .current
            .as_ref()
            .filter(|_| self.enabled && state.grants > 0 && !state.closed)
            .cloned()
        else {
            drop(state);
            drop(reply);
            return;
        };
        let Ok(permit) = Arc::clone(&self.permits).try_acquire_owned() else {
            drop(state);
            drop(reply);
            return;
        };
        let cancel = epoch.cancel.clone();
        let connector = Arc::clone(&self.connector);
        self.tasks.spawn(epoch.tasks.track_future(async move {
            let _permit = permit;
            let connected = tokio::select! {
                _ = cancel.cancelled() => return,
                result = tokio::time::timeout(AGENT_CONNECT_TIMEOUT, connector()) => match result {
                    Ok(result) => result,
                    Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "SSH Agent connection timed out")),
                },
            };
            let mut agent = match connected {
                Ok(agent) => agent,
                Err(error) => {
                    tracing::debug!(kind = ?error.kind(), "SSH Agent 连接不可用，拒绝转发通道");
                    tokio::select! {
                        _ = cancel.cancelled() => {},
                        () = reply.reject(ChannelOpenFailure::ConnectFailed) => {},
                    }
                    return;
                }
            };
            tokio::select! {
                _ = cancel.cancelled() => return,
                () = reply.accept() => {},
            }
            let mut remote = channel.into_stream();
            bridge(&mut remote, &mut agent, &cancel).await;
        }));
    }

    /// Connection end synchronously stops all batches; the actual tasks remain in the same tracker until explicitly awaited.
    pub(super) fn cancel(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.closed = true;
        self.cancel.cancel();
        if let Some(epoch) = state.current.as_ref() {
            epoch.retire();
        }
        self.tasks.close();
    }

    /// The lease may only report closed once all bridge tasks on the connection have completed.
    pub(super) async fn close_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        self.cancel();
        tokio::time::timeout_at(deadline, self.tasks.wait())
            .await
            .map_err(|_| AppError::timeout("SSH Agent 转发任务回收"))
    }
}

/// The platform connector only passes byte streams, never records key material, and never switches targets when the system Agent is unavailable.
fn system_agent_connector() -> AgentConnectFuture {
    Box::pin(async {
        connect_system_agent()
            .await
            .map(|agent| Box::new(agent) as Box<dyn AsyncDuplex>)
    })
}

/// Fixed per-direction buffer bound; cancellation immediately ends I/O in both directions.
async fn bridge<A, B>(remote: &mut A, agent: &mut B, cancel: &CancellationToken)
where
    A: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    B: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    tokio::select! {
        _ = cancel.cancelled() => {},
        result = tokio::io::copy_bidirectional_with_sizes(remote, agent, AGENT_BUFFER_BYTES, AGENT_BUFFER_BYTES) => {
            if let Err(error) = result {
                tracing::debug!(kind = ?error.kind(), "SSH Agent 转发通道已结束");
            }
        },
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/ssh_agent_forward_lifecycle.rs"]
mod tests;

/// On Windows uses the OpenSSH standard named pipe, never reading or recording Agent protocol payloads.
#[cfg(windows)]
async fn connect_system_agent() -> io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    connect_named_agent(r"\\.\pipe\openssh-ssh-agent").await
}

/// Briefly retries a busy pipe; the outer connection deadline and cancellation signal jointly bound the wait.
#[cfg(windows)]
async fn connect_named_agent(
    path: &str,
) -> io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    loop {
        match tokio::net::windows::named_pipe::ClientOptions::new().open(path) {
            Ok(agent) => return Ok(agent),
            Err(error) if error.raw_os_error() == Some(WINDOWS_ERROR_PIPE_BUSY) => {
                tokio::time::sleep(Duration::from_millis(50)).await
            }
            Err(error) => return Err(error),
        }
    }
}

/// On Unix only connects to the system-provided SSH_AUTH_SOCK; unconfigured or invalid sockets reject the channel.
#[cfg(unix)]
async fn connect_system_agent() -> io::Result<tokio::net::UnixStream> {
    let path = std::env::var_os("SSH_AUTH_SOCK")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "SSH_AUTH_SOCK unavailable"))?;
    tokio::net::UnixStream::connect(path).await
}
