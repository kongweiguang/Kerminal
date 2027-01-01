//! When verifying the SSH parser response fails to write, the read pump will not be canceled first. The read pump ensures that a real exit is confirmed and retains the typed breakpoints as well as automatic reconnection.
//!
//! @author kongweiguang

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use kerminal_application::sessions::{
    CreateSessionRequest, SessionService, SessionTransport, SessionTransportControl,
    SessionTransportFactory,
};
use kerminal_application::{AppError, AppResult};
use kerminal_domain::identity::{HostId, PaneId, TabId};
use kerminal_domain::sessions::{
    SessionExitStatus, SessionLifecycle, SessionOwner, SessionTarget, SshSessionTarget,
    TerminalSize,
};
use kerminal_infrastructure::sessions::{SessionManager, SessionRuntimeConfig};
use tokio::io::{AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::sync::{Mutex, Notify};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// The first attempt to write data via the transport mechanism failed immediately. The read endpoint remains active until the test session is terminated, simulating a situation where the SSH communication between the sender and receiver fails first.
struct Factory {
    opens: AtomicUsize,
    opened: Arc<Notify>,
    exit_observed: Arc<AtomicUsize>,
    exit_notified: Arc<Notify>,
    first_peer: Mutex<Option<DuplexStream>>,
    replacement_peer: Mutex<Option<DuplexStream>>,
    first_write_failed: Arc<Notify>,
}

impl Default for Factory {
    /// The test only requires counting and two controllable peers. No connection states need to be preset.
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            opens: AtomicUsize::new(0),
            opened: Arc::new(Notify::new()),
            exit_observed: Arc::new(AtomicUsize::new(0)),
            exit_notified: Arc::new(Notify::new()),
            first_peer: Mutex::new(None),
            replacement_peer: Mutex::new(None),
            first_write_failed: Arc::new(Notify::new()),
        }
    }
}

/// The first attempt at writing back to the fixed location failed. It’s important to avoid relying on scheduling timing or real-world network issues as basis for testing.
struct FailingWriter {
    failed: Arc<Notify>,
    shutdown_attempted: bool,
}

impl AsyncWrite for FailingWriter {
    /// notified that the "parser response" had been attempted to be written back, followed by an error message indicating a broken link.
    ///
    /// @author kongweiguang
    fn poll_write(
        self: Pin<&mut Self>,
        _context: &mut Context<'_>,
        _bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.failed.notify_one();
        Poll::Ready(Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "ssh channel closed",
        )))
    }

    /// Failed to determine the write path. Flush will no longer generate any additional errors.
    ///
    /// @author kongweiguang
    fn poll_flush(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    /// If the first attempt to close fails, it will help determine the cause of the failure. This result cannot be overwritten by subsequent attempts at closing. It is still necessary to obtain a valid closure confirmation after attempting to close multiple times.
    ///
    /// @author kongweiguang
    fn poll_shutdown(mut self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
        if std::mem::replace(&mut self.shutdown_attempted, true) {
            return Poll::Ready(Ok(()));
        }
        Poll::Ready(Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "ssh channel closed",
        )))
    }
}

#[async_trait]
impl SessionTransportFactory for Factory {
    /// The first transport uses a failed writer, but the reconnection of the transport still allows for read operations, enabling assertion to be restored with the same SessionId.
    ///
    /// @author kongweiguang
    async fn open(
        &self,
        _target: &SessionTarget,
        _size: TerminalSize,
        cancellation: CancellationToken,
    ) -> Result<SessionTransport, kerminal_application::sessions::SessionTransportOpenError> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("test open cancelled").into());
        }
        let open_number = self.opens.fetch_add(1, Ordering::AcqRel) + 1;
        self.opened.notify_waiters();
        let (reader, peer) = tokio::io::duplex(4096);
        if open_number == 1 {
            *self.first_peer.lock().await = Some(peer);
            Ok(SessionTransport::new(
                reader,
                FailingWriter {
                    failed: Arc::clone(&self.first_write_failed),
                    shutdown_attempted: false,
                },
                FirstControl {
                    exit_observed: Arc::clone(&self.exit_observed),
                    exit_notified: Arc::clone(&self.exit_notified),
                },
            ))
        } else {
            *self.replacement_peer.lock().await = Some(peer);
            Ok(SessionTransport::new(
                reader,
                tokio::io::sink(),
                StableControl,
            ))
        }
    }
}

struct FirstControl {
    exit_observed: Arc<AtomicUsize>,
    exit_notified: Arc<Notify>,
}

#[async_trait]
impl SessionTransportControl for FirstControl {
    /// The testing of the transport mechanism does not rely on native geometry features.
    ///
    /// @author kongweiguang
    async fn resize(&self, _size: TerminalSize) -> AppResult<()> {
        Ok(())
    }

    /// The read endpoint is released by the testing partner, and no additional resources need to be disabled.
    ///
    /// @author kongweiguang
    async fn close_until(&self, _deadline: Instant) -> AppResult<()> {
        Ok(())
    }

    /// Simulate a confirmed SSH remote disconnection; only after the actual read end completes the typed error is automatic reconnection allowed.
    ///
    /// @author kongweiguang
    async fn wait_exit(&self) -> AppResult<SessionExitStatus> {
        self.exit_observed.fetch_add(1, Ordering::AcqRel);
        self.exit_notified.notify_waiters();
        Err(AppError::retryable_remote_disconnect(io::Error::other(
            "test remote channel closed",
        )))
    }
}

struct StableControl;

#[async_trait]
impl SessionTransportControl for StableControl {
    /// The size of the transport after reconnection does not affect the assertion.
    ///
    /// @author kongweiguang
    async fn resize(&self, _size: TerminalSize) -> AppResult<()> {
        Ok(())
    }

    /// When the reconnection of the transport is disabled, only the saved peer can release the reader.
    ///
    /// @author kongweiguang
    async fn close_until(&self, _deadline: Instant) -> AppResult<()> {
        Ok(())
    }

    /// The stable connection returns a success exit status, preventing further entry into the retry queue.
    ///
    /// @author kongweiguang
    async fn wait_exit(&self) -> AppResult<SessionExitStatus> {
        Ok(SessionExitStatus {
            code: Some(0),
            signal: None,
            success: true,
        })
    }
}

/// Create a session using the interactive SSH target provided by the UI, ensuring that the eligibility for automatic reconnection matches the actual usage path.
///
/// @author kongweiguang
fn create_request() -> CreateSessionRequest {
    CreateSessionRequest {
        target: SessionTarget::Ssh(SshSessionTarget {
            host_id: HostId::new(),
            working_directory: None,
            command: None,
        }),
        owner: SessionOwner::Ui {
            tab_id: TabId::new(),
            pane_id: PaneId::new(),
        },
        size: TerminalSize::new(80, 24, 0, 0).expect("valid test terminal size"),
        initial_palette: None,
    }
}

/// Waiting for the provider to be called again. Subscribe to notifications first, then check the count to avoid missing any brief notifications that occur between two opens.
///
/// @author kongweiguang
async fn wait_for_open_count(factory: &Factory, expected: usize) {
    let opened = factory.opened.clone();
    tokio::time::timeout(Duration::from_secs(10), async {
        while factory.opens.load(Ordering::Acquire) < expected {
            opened.notified().await;
        }
    })
    .await
    .expect("provider reaches expected open count");
}

/// The read pump still needs to wait for the actual EOF even after the parser response writing fails, and passes the typed disconnection of wait_exit to the reconnect gate.
///
/// In the old implementation, it first called `cancel()`. The read pump couldn’t retrieve the actual exit status. The `typed` signal was lost along with the automatic reconnection.
///
/// @author kongweiguang
#[tokio::test]
async fn ssh_parser_write_failure_preserves_typed_disconnect_and_reconnects() {
    let factory = Arc::new(Factory::default());
    let manager = Arc::new(SessionManager::new(
        factory.clone(),
        tokio::runtime::Handle::current(),
        SessionRuntimeConfig::default(),
    ));
    SessionService::set_auto_reconnect_enabled(&*manager, true)
        .await
        .expect("manager accepts the settings snapshot");
    let created = manager
        .create(create_request())
        .await
        .expect("interactive SSH test session opens");

    let mut peer = factory.first_peer.lock().await.take().expect("first peer");
    // The cursor position query requires the reader to generate a CPR response that must be sent back to the transport layer.
    peer.write_all(b"\x1b[6n").await.expect("cpr query");
    tokio::time::timeout(
        Duration::from_secs(2),
        factory.first_write_failed.notified(),
    )
    .await
    .expect("parser response write is attempted");

    // The failure to write back does not trigger a cancel operation; the read pump observes EOF, and then wait_exit causes a typed disconnection.
    drop(peer);
    let exit_notified = factory.exit_notified.clone();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let notified = exit_notified.notified();
            tokio::pin!(notified);
            if factory.exit_observed.load(Ordering::Acquire) > 0 {
                break;
            }
            tokio::time::timeout(Duration::from_secs(1), &mut notified)
                .await
                .expect("wait_exit notification");
        }
    })
    .await
    .expect("reader confirms exit through wait_exit");
    wait_for_open_count(&factory, 2).await;
    // The invoked provider is not the same as the newly released transport. Continue waiting for the same SessionId to become available again.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let sessions = manager
                .list(Default::default())
                .await
                .expect("session list");
            if sessions.iter().any(|session| {
                session.session_id == created.session_id
                    && session.lifecycle == SessionLifecycle::Running
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("replacement transport becomes running");

    let sessions = manager
        .list(Default::default())
        .await
        .expect("session list");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].session_id, created.session_id);
    assert_eq!(sessions[0].lifecycle, SessionLifecycle::Running);
    drop(factory.replacement_peer.lock().await.take());
    manager.close(created.session_id).await.expect("close");
}

/// If the write operation fails, but the reading process has not yet completed, simply mark the operation as failed. No new connection will be established.
///
/// @author kongweiguang
#[tokio::test]
async fn ssh_parser_write_failure_without_eof_does_not_reconnect() {
    let factory = Arc::new(Factory::default());
    let config = SessionRuntimeConfig {
        close_wait: Duration::from_millis(150),
        ..SessionRuntimeConfig::default()
    };
    let manager = SessionManager::new(factory.clone(), tokio::runtime::Handle::current(), config);
    SessionService::set_auto_reconnect_enabled(&manager, true)
        .await
        .expect("enable reconnect");
    let created = manager.create(create_request()).await.expect("open");
    let mut peer = factory.first_peer.lock().await.take().expect("first peer");
    peer.write_all(b"\x1b[6n").await.expect("cpr query");
    tokio::time::timeout(
        Duration::from_secs(2),
        factory.first_write_failed.notified(),
    )
    .await
    .expect("parser response write is attempted");

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let sessions = manager
                .list(Default::default())
                .await
                .expect("session list");
            if sessions[0].lifecycle == SessionLifecycle::Failed {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("unconfirmed failure closes the reader within the budget");
    assert_eq!(factory.exit_observed.load(Ordering::Acquire), 0);
    assert_eq!(factory.opens.load(Ordering::Acquire), 1);
    // Even after explicitly shutting down the system for the first time, write-side errors still occur due to issues with the fixture. Retries must be sufficient to ensure that the system can be decommissioned properly.
    drop(peer);
    assert!(manager.close(created.session_id.clone()).await.is_err());
    manager
        .close(created.session_id)
        .await
        .expect("retry close");
}
