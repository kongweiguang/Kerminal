//! Cancellation wind-down and retry ordering of the MCP runtime sync task.
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use async_trait::async_trait;
use kerminal_core::model::{agents::AgentTargetBinding, identity::AgentSessionId};
use kerminal_core::{
    AppError, AppResult,
    agents::{
        AgentHistoryProjection, AgentHistoryRequest, AgentLauncherCatalog, AgentService,
        AgentSessionView, AgentTargetContext, AgentTargetResolution, AgentTerminalSnapshotRequest,
        AgentTextPreview, AgentTextSubmissionReceipt, CreateAgentSessionFromHistoryRequest,
        CreateAgentSessionRequest, RenameAgentSessionTitleRequest, SendAgentCommandRequest,
    },
};
use tokio::sync::{Barrier, oneshot};
use tokio_util::sync::CancellationToken;

use super::super::{ActiveShutdown, request_runtime_shutdown, with_running_publication_gate};
use super::run_endpoint_sync;

const TEST_ENDPOINT: &str = "http://127.0.0.1:37657";

/// Used only by the runtime task test; Agent use cases other than endpoint sync must explicitly fail.
struct FakeAgentService {
    calls: Mutex<Vec<Option<String>>>,
    fail_first: AtomicBool,
    entered: Mutex<Option<oneshot::Sender<()>>>,
    cleanup_completed: AtomicBool,
}

impl FakeAgentService {
    /// Create a fake that can fail its first call or wait for cancellation, avoiding the test
    /// depending on a file repository or real CLI.
    fn new(fail_first: bool, entered: Option<oneshot::Sender<()>>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            fail_first: AtomicBool::new(fail_first),
            entered: Mutex::new(entered),
            cleanup_completed: AtomicBool::new(false),
        }
    }

    /// Return the ordered targets actually received by the Agent endpoint use case.
    fn calls(&self) -> Vec<Option<String>> {
        self.calls.lock().expect("test mutex is healthy").clone()
    }
}

#[async_trait]
impl AgentService for FakeAgentService {
    /// A first-call failure verifies the same endpoint can be explicitly retried later; wait mode
    /// verifies cleanup after cancellation.
    async fn configure_mcp_endpoint(
        &self,
        endpoint: Option<String>,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        self.calls
            .lock()
            .map_err(|_| AppError::infrastructure("test mutex poisoned"))?
            .push(endpoint);
        let entered = self
            .entered
            .lock()
            .map_err(|_| AppError::infrastructure("test mutex poisoned"))?
            .take();
        if let Some(entered) = entered {
            let _ = entered.send(());
            cancellation.cancelled().await;
            self.cleanup_completed.store(true, Ordering::Release);
            return Err(AppError::cancelled(
                "fake endpoint sync cancelled after cleanup",
            ));
        }
        if self.fail_first.swap(false, Ordering::AcqRel) {
            return Err(AppError::conflict("fake endpoint CAS conflict"));
        }
        Ok(())
    }

    /// The runtime sync test does not read the Launcher catalog; explicitly reject when called.
    async fn launcher_catalog(
        &self,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentLauncherCatalog> {
        unused_agent_operation()
    }

    /// The runtime sync test does not change the Launcher selection; explicitly reject when called.
    async fn select_launcher(
        &self,
        _key: kerminal_core::model::agents::AgentLauncherKey,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentLauncherCatalog> {
        unused_agent_operation()
    }

    /// Agent creation, not called by this test, explicitly returns unsupported.
    async fn create(
        &self,
        _request: CreateAgentSessionRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        unused_agent_operation()
    }

    /// History listing, not called by this test, explicitly returns unsupported.
    async fn list(&self, _cancellation: CancellationToken) -> AppResult<Vec<AgentSessionView>> {
        unused_agent_operation()
    }

    /// The runtime control test does not access the history projection.
    async fn history(
        &self,
        _request: AgentHistoryRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentHistoryProjection> {
        unused_agent_operation()
    }

    /// The runtime control test does not create Agents from old launch snapshots.
    async fn create_from_history(
        &self,
        _request: CreateAgentSessionFromHistoryRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        unused_agent_operation()
    }

    /// The runtime control test does not rename Agent history.
    async fn rename_title(
        &self,
        _request: RenameAgentSessionTitleRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        unused_agent_operation()
    }

    /// Single-item lookup, not called by this test, explicitly returns unsupported.
    async fn get(
        &self,
        _agent_session_id: AgentSessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        unused_agent_operation()
    }

    /// Resume, not called by this test, explicitly returns unsupported.
    async fn resume(
        &self,
        _agent_session_id: AgentSessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        unused_agent_operation()
    }

    /// Archive, not called by this test, explicitly returns unsupported.
    async fn archive(
        &self,
        _agent_session_id: AgentSessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        unused_agent_operation()
    }

    /// Target binding, not called by this test, explicitly returns unsupported.
    async fn bind_preferred_target(
        &self,
        _agent_session_id: AgentSessionId,
        _binding: AgentTargetBinding,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentSessionView> {
        unused_agent_operation()
    }

    /// Target resolution, not called by this test, explicitly returns unsupported.
    async fn resolve_preferred_target(
        &self,
        _agent_session_id: AgentSessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentTargetResolution> {
        unused_agent_operation()
    }

    /// Context reading, not called by this test, explicitly returns unsupported.
    async fn target_context(
        &self,
        _agent_session_id: AgentSessionId,
        _max_snapshot_bytes: usize,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentTargetContext> {
        unused_agent_operation()
    }

    /// This test only covers the MCP endpoint lifecycle; temporary Agent preview is outside the
    /// business scope of this fake.
    ///
    /// @author kongweiguang
    async fn preview_text(
        &self,
        _agent_session_id: AgentSessionId,
        _text: String,
        _max_bytes: usize,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentTextPreview> {
        unused_agent_operation()
    }

    /// This test does not submit text to the Agent CLI; the fake explicitly rejects to avoid
    /// fabricating a writer ACK.
    ///
    /// @author kongweiguang
    async fn send_command_block_text(
        &self,
        _request: SendAgentCommandRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<AgentTextSubmissionReceipt> {
        unused_agent_operation()
    }

    /// Snapshot writing, not called by this test, explicitly returns unsupported.
    async fn record_terminal_snapshot(
        &self,
        _request: AgentTerminalSnapshotRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<()> {
        unused_agent_operation()
    }
}

/// Reject all Agent operations outside the test scope uniformly, avoiding the fake accidentally
/// producing a success state.
fn unused_agent_operation<T>() -> AppResult<T> {
    Err(AppError::unsupported("unused test Agent operation"))
}

/// After a request cancellation, the runtime sync wrapper must wait for the Agent workspace use
/// case to finish cleanup.
#[tokio::test]
async fn endpoint_sync_cancellation_waits_for_agent_cleanup() {
    let (entered_sender, entered_receiver) = oneshot::channel();
    let agent = Arc::new(FakeAgentService::new(false, Some(entered_sender)));
    let request_cancellation = CancellationToken::new();
    let task = tokio::spawn(run_endpoint_sync(
        agent.clone(),
        Some(TEST_ENDPOINT.to_owned()),
        CancellationToken::new(),
        Some(request_cancellation.clone()),
        CancellationToken::new(),
        false,
    ));

    entered_receiver
        .await
        .expect("endpoint update entered the Agent use case");
    request_cancellation.cancel();
    assert!(task.await.expect("sync task joined").is_err());
    assert!(agent.cleanup_completed.load(Ordering::Acquire));
}

/// A CAS failure keeps the same endpoint for explicit retry, and the final stop sync writes None
/// in order.
#[tokio::test]
async fn endpoint_sync_failure_can_retry_then_clear_in_order() {
    let agent = Arc::new(FakeAgentService::new(true, None));
    let agent_service: Arc<dyn AgentService> = agent.clone();

    let first = run_endpoint_sync(
        Arc::clone(&agent_service),
        Some(TEST_ENDPOINT.to_owned()),
        CancellationToken::new(),
        None,
        CancellationToken::new(),
        false,
    )
    .await;
    assert!(first.is_err());

    run_endpoint_sync(
        Arc::clone(&agent_service),
        Some(TEST_ENDPOINT.to_owned()),
        CancellationToken::new(),
        None,
        CancellationToken::new(),
        false,
    )
    .await
    .expect("same endpoint can be synchronized after explicit retry");
    run_endpoint_sync(
        agent_service,
        None,
        CancellationToken::new(),
        None,
        CancellationToken::new(),
        false,
    )
    .await
    .expect("stopping listener clears the active endpoint");

    assert_eq!(
        agent.calls(),
        vec![
            Some(TEST_ENDPOINT.to_owned()),
            Some(TEST_ENDPOINT.to_owned()),
            None,
        ]
    );
}

/// If shutdown arrives after endpoint sync succeeds but before Running is published, the state
/// must remain Stopping.
#[tokio::test]
async fn shutdown_between_endpoint_ack_and_running_publish_wins() {
    let identity = Arc::new(());
    let cancellation = CancellationToken::new();
    let active_shutdown = Arc::new(Mutex::new(Some(ActiveShutdown {
        identity: identity.clone(),
        cancellation: cancellation.clone(),
    })));
    let shutting_down = Arc::new(AtomicBool::new(false));
    let published_state = Arc::new(Mutex::new("synchronizing"));
    let endpoint_sync_completed = Arc::new(Barrier::new(2));
    let allow_running_publish = Arc::new(Barrier::new(2));

    let task = {
        let active_shutdown = active_shutdown.clone();
        let shutting_down = shutting_down.clone();
        let published_state = published_state.clone();
        let endpoint_sync_completed = endpoint_sync_completed.clone();
        let allow_running_publish = allow_running_publish.clone();
        let identity = identity.clone();
        tokio::spawn(async move {
            // Simulate a real endpoint use case having ACKed, while start has not yet published the
            // final snapshot.
            endpoint_sync_completed.wait().await;
            allow_running_publish.wait().await;
            let running_state = published_state.clone();
            let stopping_state = published_state.clone();
            with_running_publication_gate(
                &active_shutdown,
                &shutting_down,
                &identity,
                move || {
                    *running_state.lock().expect("test mutex is healthy") = "running";
                },
                move || {
                    *stopping_state.lock().expect("test mutex is healthy") = "stopping";
                },
            )
        })
    };

    endpoint_sync_completed.wait().await;
    request_runtime_shutdown(&active_shutdown, &shutting_down);
    allow_running_publish.wait().await;

    assert!(!task.await.expect("publication task joins"));
    assert!(cancellation.is_cancelled());
    assert_eq!(
        *published_state.lock().expect("test mutex is healthy"),
        "stopping"
    );
}

/// An old listener's shutdown token cannot let the next-generation listener publish its own
/// Running state.
#[test]
fn stale_listener_identity_cannot_publish_running() {
    let active_identity = Arc::new(());
    let stale_identity = Arc::new(());
    let active_shutdown = Mutex::new(Some(ActiveShutdown {
        identity: active_identity,
        cancellation: CancellationToken::new(),
    }));
    let shutting_down = AtomicBool::new(false);
    let published_state = Mutex::new("synchronizing");

    let published = with_running_publication_gate(
        &active_shutdown,
        &shutting_down,
        &stale_identity,
        || *published_state.lock().expect("test mutex is healthy") = "running",
        || *published_state.lock().expect("test mutex is healthy") = "stopping",
    );

    assert!(!published);
    assert_eq!(
        *published_state.lock().expect("test mutex is healthy"),
        "stopping"
    );
}
