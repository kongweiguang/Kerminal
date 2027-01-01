//! Verify that the autoReconnect setting is applied during the SessionManager’s execution, and ensure that the original SessionId is reused.
//!
//! @author kongweiguang

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;

use async_trait::async_trait;
use kerminal_application::sessions::{
    CreateSessionRequest, SessionService, SessionTransport, SessionTransportControl,
    SessionTransportFactory,
};
use kerminal_application::{AppError, AppResult};
use kerminal_domain::identity::{HostId, PaneId, SessionId, TabId};
use kerminal_domain::sessions::{
    SessionExitStatus, SessionLifecycle, SessionOwner, SessionTarget, SshSessionTarget,
    TerminalSize,
};
use kerminal_infrastructure::sessions::{SessionManager, SessionRuntimeConfig};
use tokio::sync::Mutex;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

struct ReconnectingFactory {
    open_count: AtomicUsize,
    failures_before_stable: usize,
    latest_control: Mutex<Option<ReconnectingControl>>,
}

impl ReconnectingFactory {
    /// Retain the most recent transport control handle to test for independent disconnection without changing the resource ownership of the manager.
    ///
    /// @author kongweiguang
    fn new(failures_before_stable: usize) -> Self {
        Self {
            open_count: AtomicUsize::new(0),
            failures_before_stable,
            latest_control: Mutex::new(None),
        }
    }
}

#[async_trait]
impl SessionTransportFactory for ReconnectingFactory {
    /// Trigger a disconnection after a set number of attempts, and retain the last controlled handle to simulate a disconnection after a stable connection.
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
        let open_number = self.open_count.fetch_add(1, Ordering::AcqRel) + 1;
        let (reader, peer) = tokio::io::duplex(128);
        let retryable_disconnect = open_number <= self.failures_before_stable;
        let keep_peer = if retryable_disconnect {
            drop(peer);
            None
        } else {
            Some(peer)
        };
        let control = ReconnectingControl {
            peer: Arc::new(Mutex::new(keep_peer)),
            retryable_disconnect: Arc::new(AtomicBool::new(retryable_disconnect)),
        };
        *self.latest_control.lock().await = Some(control.clone());
        Ok(SessionTransport::new(reader, tokio::io::sink(), control))
    }
}

#[derive(Clone)]
struct ReconnectingControl {
    peer: Arc<Mutex<Option<tokio::io::DuplexStream>>>,
    retryable_disconnect: Arc<AtomicBool>,
}

#[async_trait]
impl SessionTransportControl for ReconnectingControl {
    /// The tested transport does not have a separate PTY geometry. The resize operation merely confirms that the manager has called the provider properly.
    ///
    /// @author kongweiguang
    async fn resize(&self, _size: TerminalSize) -> AppResult<()> {
        Ok(())
    }

    /// Disabling the reader side allows for the termination of the duplex testing process. The actual resources are still collected by the unique SessionManager.
    ///
    /// @author kongweiguang
    async fn close_until(&self, _deadline: Instant) -> AppResult<()> {
        self.peer.lock().await.take();
        Ok(())
    }

    /// A typed error is only reported when explicitly simulating a remote connection failure. This prevents the system from attempting to disconnect the connection falsely.
    ///
    /// @author kongweiguang
    async fn wait_exit(&self) -> AppResult<SessionExitStatus> {
        if self.retryable_disconnect.load(Ordering::Acquire) {
            return Err(AppError::retryable_remote_disconnect(
                std::io::Error::other("test remote channel closed"),
            ));
        }
        Ok(SessionExitStatus {
            code: Some(0),
            signal: None,
            success: true,
        })
    }
}

/// It specifies that the UI owner should create an interactive SSH session, and ensure that the session matches the actual domain type of the target.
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

/// Wait for the provider to reach the specified number of opens. If it fails, a timeout will be imposed instead of continuing to sleep at a fixed slow speed.
///
/// @author kongweiguang
async fn wait_for_open_count(factory: &ReconnectingFactory, expected: usize) {
    tokio::time::timeout(Duration::from_secs(4), async {
        while factory.open_count.load(Ordering::Acquire) < expected {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("provider reaches expected open count");
}

/// After confirming that the new transport has been released, proceed with the testing to avoid triggering race conditions due to simply counting the number of times the factory is opened.
///
/// @author kongweiguang
async fn wait_for_running_session(manager: &SessionManager, session_id: &SessionId) {
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let sessions = manager
                .list(Default::default())
                .await
                .expect("session list");
            if sessions.iter().any(|session| {
                &session.session_id == session_id && session.lifecycle == SessionLifecycle::Running
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the replacement transport becomes running");
}

/// When this option is enabled, only retried connections with the same SessionId and UI owner will be considered.
///
/// @author kongweiguang
#[tokio::test]
async fn enabled_setting_reconnects_same_ui_session_after_typed_disconnect() {
    let factory = Arc::new(ReconnectingFactory::new(1));
    let manager = Arc::new(SessionManager::new(
        factory.clone(),
        tokio::runtime::Handle::current(),
        SessionRuntimeConfig::default(),
    ));
    manager
        .set_auto_reconnect_enabled(true)
        .await
        .expect("manager accepts the settings snapshot");
    let created = manager
        .create(create_request())
        .await
        .expect("interactive SSH test session opens");

    wait_for_open_count(&factory, 2).await;
    let sessions = manager
        .list(Default::default())
        .await
        .expect("session list");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].session_id, created.session_id);
    assert_eq!(sessions[0].owner, created.owner);
    assert_eq!(factory.open_count.load(Ordering::Acquire), 2);

    manager
        .close_until(created.session_id, Instant::now() + Duration::from_secs(5))
        .await
        .expect("reconnected session closes cleanly");
}

/// After the settings are switched to off, the cancellation task is canceled. The SSH channel cannot be re-opened at the end of the waiting period.
///
/// @author kongweiguang
#[tokio::test]
async fn disabling_setting_cancels_a_queued_retry() {
    let factory = Arc::new(ReconnectingFactory::new(1));
    let manager = Arc::new(SessionManager::new(
        factory.clone(),
        tokio::runtime::Handle::current(),
        SessionRuntimeConfig::default(),
    ));
    manager
        .set_auto_reconnect_enabled(true)
        .await
        .expect("manager accepts the settings snapshot");
    manager
        .create(create_request())
        .await
        .expect("interactive SSH test session opens");
    tokio::time::sleep(Duration::from_millis(100)).await;

    manager
        .set_auto_reconnect_enabled(false)
        .await
        .expect("manager cancels the waiting retry");
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(factory.open_count.load(Ordering::Acquire), 1);

    manager
        .close_all_until(Instant::now() + Duration::from_secs(5))
        .await
        .expect("failed session is still explicitly closeable");
}

/// The quick reconnection confirmation does not reset the attempt sequence for the same unstable period, allowing it to continue operating with longer avoidance intervals.
///
/// @author kongweiguang
#[tokio::test]
async fn rapid_disconnects_keep_the_same_backoff_incident() {
    let factory = Arc::new(ReconnectingFactory::new(3));
    let manager = Arc::new(SessionManager::new(
        factory.clone(),
        tokio::runtime::Handle::current(),
        SessionRuntimeConfig::default(),
    ));
    manager
        .set_auto_reconnect_enabled(true)
        .await
        .expect("manager accepts the settings snapshot");
    manager
        .create(create_request())
        .await
        .expect("interactive SSH test session opens");

    let started = Instant::now();
    wait_for_open_count(&factory, 3).await;
    assert!(started.elapsed() >= Duration::from_millis(2800));
    manager
        .close_all_until(Instant::now() + Duration::from_secs(5))
        .await
        .expect("rapidly reconnecting session closes cleanly");
}

/// Once the stable connection exceeds the actual window duration, the next time a disconnection occurs, the initial buffering mechanism must be reapply. Old notifications cannot interrupt the stable timing process.
///
/// @author kongweiguang
#[tokio::test]
async fn stable_reconnect_resets_backoff_before_a_later_disconnect() {
    let factory = Arc::new(ReconnectingFactory::new(1));
    let manager = SessionManager::new(
        factory.clone(),
        tokio::runtime::Handle::current(),
        SessionRuntimeConfig::default(),
    );
    manager
        .set_auto_reconnect_enabled(true)
        .await
        .expect("manager accepts the settings snapshot");
    let created = manager
        .create(create_request())
        .await
        .expect("interactive SSH test session opens");

    wait_for_open_count(&factory, 2).await;
    wait_for_running_session(&manager, &created.session_id).await;
    tokio::time::sleep(Duration::from_secs(31)).await;

    let control = factory
        .latest_control
        .lock()
        .await
        .clone()
        .expect("the replacement transport has a control");
    control.retryable_disconnect.store(true, Ordering::Release);
    control.peer.lock().await.take();
    tokio::time::timeout(Duration::from_millis(1800), async {
        while factory.open_count.load(Ordering::Acquire) < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a separate disconnect starts again with the one-second backoff");
    wait_for_running_session(&manager, &created.session_id).await;

    manager
        .close_until(created.session_id, Instant::now() + Duration::from_secs(5))
        .await
        .expect("reconnected session closes cleanly");
}

/// When multiple UI sessions on the same host disconnect simultaneously, it is necessary to reconnect them at different times to avoid a connection storm within a short period of time.
///
/// @author kongweiguang
#[tokio::test]
async fn same_host_multiple_sessions_pace_auto_reconnect_without_burst() {
    let factory = Arc::new(ReconnectingFactory::new(2));
    let manager = Arc::new(SessionManager::new(
        factory.clone(),
        tokio::runtime::Handle::current(),
        SessionRuntimeConfig::default(),
    ));
    manager
        .set_auto_reconnect_enabled(true)
        .await
        .expect("manager accepts the settings snapshot");

    let shared_host = HostId::new();
    let make_request = || CreateSessionRequest {
        target: SessionTarget::Ssh(SshSessionTarget {
            host_id: shared_host.clone(),
            working_directory: None,
            command: None,
        }),
        owner: SessionOwner::Ui {
            tab_id: TabId::new(),
            pane_id: PaneId::new(),
        },
        size: TerminalSize::new(80, 24, 0, 0).expect("valid test terminal size"),
        initial_palette: None,
    };

    let started = Instant::now();
    let first = manager
        .create(make_request())
        .await
        .expect("first session opens");
    let second = manager
        .create(make_request())
        .await
        .expect("second session opens");

    // Two initial openings + Two automatic reconnections = 4 openings. The same host should be off-peak for at least 2 seconds, and the total time consumed should significantly exceed the 1-second window for simultaneous launches.
    tokio::time::timeout(Duration::from_secs(6), async {
        while factory.open_count.load(Ordering::Acquire) < 4 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("both sessions eventually recover");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(2800),
        "同主机双会话同时断线必须错峰恢复而非第 1 秒齐发，实际耗时 {elapsed:?}"
    );
    wait_for_running_session(&manager, &first.session_id).await;
    wait_for_running_session(&manager, &second.session_id).await;

    manager
        .close_all_until(Instant::now() + Duration::from_secs(5))
        .await
        .expect("all sessions close cleanly");
}
