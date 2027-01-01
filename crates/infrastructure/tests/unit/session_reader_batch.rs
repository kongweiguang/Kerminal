//! It has been verified that the reader batch publishes the final state only once on both sides of the private frame. There is no intermediate redrawing between the hidden/restored states.
//!
//! @author kongweiguang

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex as StdMutex};
use std::task::Poll;
use std::time::Duration;

use async_trait::async_trait;
use kerminal_application::AppResult;
use kerminal_application::sessions::{SessionChange, SessionChangeKind, SessionTransportControl};
use kerminal_domain::connections::RemoteShellDialect;
use kerminal_domain::identity::{HostId, SessionId};
use kerminal_domain::sessions::{
    LocalSessionTarget, SessionExitStatus, SessionInfo, SessionLifecycle, SessionOwner,
    SessionTarget, SshSessionTarget, TerminalSize,
};
use kerminal_terminal::engine::{TerminalEngine, TerminalLimits};
use kerminal_terminal::shell_editing::ShellEditingFrame;
use kerminal_terminal::snapshot::PlainTextSnapshotRequest;
use tokio::io::AsyncWrite;
use tokio::sync::{Mutex, Notify, RwLock, Semaphore, broadcast, watch};
use tokio_util::sync::CancellationToken;

use super::{
    AutoReconnectRuntime, ManagedSession, ReaderDeliveryContext, SessionState,
    deliver_reader_batch, editing_runtime, ssh_parser_failure_keeps_reader,
};

const NONCE: &str = "0123456789abcdef0123456789abcdef";

/// Only the minimum level of transport control required for delivery path is provided; the batch content itself does not trigger a close operation.
pub(super) struct NoopControl;

#[async_trait]
impl SessionTransportControl for NoopControl {
    /// The testing does not rely on native dimensions; it only ensures that the results for each port are consistent.
    ///
    /// @author kongweiguang
    async fn resize(&self, _: TerminalSize) -> AppResult<()> {
        Ok(())
    }

    /// The test results show that no shutdown requests were issued, so the controller does not need to actually shut down the resources.
    ///
    /// @author kongweiguang
    async fn close_until(&self, _: tokio::time::Instant) -> AppResult<()> {
        Ok(())
    }

    /// The test session does not wait for the real process to exit, and returns a confirmed successful status.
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

/// The explicit poll operation returns results immediately, making it easy to check the published revisions during backpressure situations.
///
/// @author kongweiguang
async fn poll_once<F: Future>(mut future: Pin<&mut F>) -> Poll<F::Output> {
    std::future::poll_fn(|context| Poll::Ready(future.as_mut().poll(context))).await
}

/// Construct sessions that only include the fields required for delivery paths. The engine starts from revision 0, making it easy to track the number of batch releases.
///
/// @author kongweiguang
pub(super) async fn test_session() -> (
    Arc<ManagedSession>,
    watch::Receiver<SessionChange>,
    TerminalSize,
) {
    let size = TerminalSize::new(80, 24, 0, 0).expect("size");
    let session_id = SessionId::new();
    let engine =
        TerminalEngine::new(session_id.clone(), size, TerminalLimits::default()).expect("engine");
    let (changes, _) = watch::channel(SessionChange {
        revision: 0,
        kind: SessionChangeKind::Lifecycle,
    });
    let mut receiver = changes.subscribe();
    // The initial value is set for early consumption. The subsequent "has_changed" indicator only reflects whether this batch of releases actually took place or not.
    let _ = receiver.borrow_and_update();
    let (shell_events, _shell_receiver) = broadcast::channel(8);
    let permit = Arc::new(Semaphore::new(1))
        .try_acquire_owned()
        .expect("permit");
    let info = SessionInfo {
        session_id: session_id.clone(),
        target: SessionTarget::Local(LocalSessionTarget {
            program: "test-shell".into(),
            args: Vec::new(),
            working_directory: None,
            environment: Default::default(),
        }),
        owner: SessionOwner::Mcp,
        size,
        lifecycle: SessionLifecycle::Running,
        exit_status: None,
    };
    let session = Arc::new(ManagedSession {
        session_id,
        transport_generation: AtomicU64::new(1),
        retiring_transport_generation: Mutex::new(None),
        resize_diagnostic_session_sequence: 1,
        resize_diagnostic_generation: AtomicU64::new(0),
        resize_diagnostic_cpr_generation: AtomicU64::new(0),
        resize_diagnostic_reader_budget: AtomicU64::new(0),
        native_exit_deadline: Mutex::new(None),
        process_id: RwLock::new(None),
        shell_integration_enabled: RwLock::new(false),
        shell_dialect: RwLock::new(RemoteShellDialect::Posix),
        state: Mutex::new(SessionState {
            engine,
            info,
            close_history_proof: None,
        }),
        writer: Mutex::new(Box::pin(tokio::io::sink()) as Pin<Box<dyn AsyncWrite + Send>>),
        writer_shutdown: AtomicBool::new(false),
        control: RwLock::new(Arc::new(NoopControl)),
        cancellation: Mutex::new(CancellationToken::new()),
        changes,
        host_signals: super::HostSignalPublisher::new(broadcast::channel(256).0),
        input_gate: Mutex::new(()),
        zmodem: Mutex::default(),
        shell_session_generation: AtomicU64::new(0),
        frame_slot: super::FrameSlot::new(),
        shell_integration: Mutex::new(Default::default()),
        shell_editing: Arc::new(StdMutex::new(editing_runtime::EditingRuntime::new(
            1,
            Some(NONCE.to_owned()),
        ))),
        shell_events,
        child_exit_task: Mutex::new(None),
        reader_task: Mutex::new(None),
        output_sequence: AtomicU64::new(0),
        auto_reconnect: Mutex::new(AutoReconnectRuntime::default()),
        auto_reconnect_changed: Notify::new(),
        operation_gate: Mutex::new(()),
        _slot: permit,
    });
    (session, receiver, size)
}

/// When a private frame is split into two parts for output, the UI can only receive the final
/// version of the result after both parts have been processed. The PTY response generated for the
/// first part continues to wait for transmission in its original order; it cannot be written during
/// the locking period.
///
/// In the old implementation, the intermediate state was immediately released after the first
/// segment was delivered. This process involved waiting for the writer along this path. As a
/// result, the revisions observed during backpressure situations actually correspond to the values
/// from the first segment. Therefore, this test will fail.
///
/// @author kongweiguang
#[tokio::test]
async fn private_frame_between_visible_segments_publishes_only_final_state() {
    let (session, mut receiver, _size) = test_session().await;
    // The first section includes information about the cursor’s position. This ensures that after the changes are applied, the old implementation still remains on the same writer.
    let visible = b"\x1b[6nleftright";
    let frames = [ShellEditingFrame {
        visible_offset: 8,
        payload: format!("1;H;{NONCE};bash;1;5.2").into_bytes(),
    }];
    let writer = session.writer.lock().await;
    let batch = deliver_reader_batch(
        &session,
        visible,
        &frames,
        ReaderDeliveryContext {
            output_recorder: None,
            control: &NoopControl,
            transport_generation: 1,
            close_wait: Duration::from_secs(1),
            editing_invalidated: false,
            write_responses: true,
        },
    );
    tokio::pin!(batch);
    assert!(
        poll_once(batch.as_mut()).await.is_pending(),
        "the batch must wait for the transport writer"
    );
    assert!(
        receiver.has_changed().expect("change sender alive"),
        "the completed batch must publish its final state"
    );
    assert_eq!(
        receiver.borrow_and_update().revision,
        2,
        "only the final segment revision may be published; an intermediate revision means \
         hidden output was exposed between a private frame"
    );
    assert_eq!(
        session
            .output_sequence
            .load(std::sync::atomic::Ordering::Acquire),
        2,
        "both visible segments must be recorded before the transport write"
    );
    drop(writer);
    batch.await.expect("batch delivery");
}

/// Only the titles are changed. This ensures that the existing semantic structure of titles remains intact, thereby avoiding the need to upgrade all notifications related to titles.
///
/// @author kongweiguang
#[tokio::test]
async fn pure_title_batch_keeps_title_kind() {
    let (session, mut receiver, _size) = test_session().await;
    deliver_reader_batch(
        &session,
        b"\x1b]2;hello\x07",
        &[],
        ReaderDeliveryContext {
            output_recorder: None,
            control: &NoopControl,
            transport_generation: 1,
            close_wait: Duration::from_secs(1),
            editing_invalidated: false,
            write_responses: true,
        },
    )
    .await
    .expect("title batch");
    let change = *receiver.borrow_and_update();
    assert_eq!(change.kind, SessionChangeKind::Title);
}

/// When the title and Shell events arrive together, it’s necessary to send an output message immediately. Otherwise, consumers will miss the progress updates related to the prompt status.
///
/// @author kongweiguang
#[tokio::test]
async fn title_with_output_events_publishes_output_kind() {
    let (session, mut receiver, _size) = test_session().await;
    deliver_reader_batch(
        &session,
        b"\x1b]2;hello\x07\x1b]133;A\x07",
        &[],
        ReaderDeliveryContext {
            output_recorder: None,
            control: &NoopControl,
            transport_generation: 1,
            close_wait: Duration::from_secs(1),
            editing_invalidated: false,
            write_responses: true,
        },
    )
    .await
    .expect("title and marker batch");
    let change = *receiver.borrow_and_update();
    assert_eq!(change.kind, SessionChangeKind::Output);
}

/// When the number of visible bytes in a batch of private frames exceeds the limit, no visible data is displayed. It’s necessary to reuse the batch for publishing changes, thereby rendering any editing capabilities ineffective.
///
/// @author kongweiguang
#[tokio::test]
async fn private_frame_overflow_publishes_output_kind() {
    let (session, mut receiver, _size) = test_session().await;
    deliver_reader_batch(
        &session,
        &[],
        &[],
        ReaderDeliveryContext {
            output_recorder: None,
            control: &NoopControl,
            transport_generation: 1,
            close_wait: Duration::from_secs(1),
            editing_invalidated: true,
            write_responses: true,
        },
    )
    .await
    .expect("overflow batch");
    let change = *receiver.borrow_and_update();
    assert_eq!(change.kind, SessionChangeKind::Output);
}

/// It has been confirmed that all resolutions and notifications have been completed. Only those responses from failed writers are being skipped; all subsequent data packets must be preserved.
///
/// @author kongweiguang
#[tokio::test]
async fn suppressed_parser_responses_still_deliver_output() {
    let (session, receiver, _size) = test_session().await;
    let writer = session.writer.lock().await;
    tokio::time::timeout(
        Duration::from_secs(1),
        deliver_reader_batch(
            &session,
            b"\x1b[6nafter-failure",
            &[],
            ReaderDeliveryContext {
                output_recorder: None,
                control: &NoopControl,
                transport_generation: 1,
                close_wait: Duration::from_secs(1),
                editing_invalidated: false,
                write_responses: false,
            },
        ),
    )
    .await
    .expect("delivery must not wait for the failed transport writer")
    .expect("batch delivery");
    assert!(receiver.has_changed().expect("change sender alive"));
    let text = session
        .state
        .lock()
        .await
        .engine
        .plaintext_snapshot(PlainTextSnapshotRequest::default())
        .text;
    assert!(text.contains("after-failure"));
    drop(writer);
}

/// Even if there are only changes to the title during the editing process, an “Output” request must still be sent. This prevents the UI from updating only the title, while other information remains unchanged.
///
/// @author kongweiguang
#[tokio::test]
async fn accepted_editing_frame_with_title_publishes_output_kind() {
    let (session, mut receiver, _size) = test_session().await;
    let frames = [ShellEditingFrame {
        visible_offset: 0,
        payload: format!("1;H;{NONCE};bash;1;5.2").into_bytes(),
    }];
    deliver_reader_batch(
        &session,
        b"\x1b]2;hello\x07",
        &frames,
        ReaderDeliveryContext {
            output_recorder: None,
            control: &NoopControl,
            transport_generation: 1,
            close_wait: Duration::from_secs(1),
            editing_invalidated: false,
            write_responses: true,
        },
    )
    .await
    .expect("editing and title batch");
    let change = *receiver.borrow_and_update();
    assert_eq!(change.kind, SessionChangeKind::Output);
}

/// The confirmation window for failed write operations is only available for current and running
/// SSH sessions. Old sessions and those that have been actively closed are not allowed to be
/// reattempted, to avoid misinterpreting the receipts from old readers or sessions that are being
/// closed as retryable disconnects.
///
/// @author kongweiguang
#[tokio::test]
async fn parser_write_failure_guard_requires_current_running_ssh_generation() {
    let (session, _receiver, _size) = test_session().await;
    session.state.lock().await.info.target = SessionTarget::Ssh(SshSessionTarget {
        host_id: HostId::new(),
        working_directory: None,
        command: None,
    });
    assert!(ssh_parser_failure_keeps_reader(&session, 1).await);
    // For the failure of the old-generation write-back mechanism, the confirmation window should not be extended.
    assert!(!ssh_parser_failure_keeps_reader(&session, 0).await);
    *session.retiring_transport_generation.lock().await = Some(1);
    assert!(!ssh_parser_failure_keeps_reader(&session, 1).await);
    *session.retiring_transport_generation.lock().await = None;
    // Session that is actively closed or already ended no longer waits for confirmation from the reader pump.
    session.state.lock().await.info.lifecycle = SessionLifecycle::Closing;
    assert!(!ssh_parser_failure_keeps_reader(&session, 1).await);
    session.state.lock().await.info.lifecycle = SessionLifecycle::Running;
    // Those processes that do not use SSH as the transport method will still fail immediately.
    let (local, _local_receiver, _local_size) = test_session().await;
    assert!(!ssh_parser_failure_keeps_reader(&local, 1).await);
}

/// The “writer” that remains blocked indefinitely… It simulates the situation where a semi-open SSH connection causes backpressure, resulting in a crash.
struct PendingWriter;

impl AsyncWrite for PendingWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        _buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Poll::Pending
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Poll::Pending
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Poll::Pending
    }
}

/// When the VT query returns a response from a suspended writer, it must time out within `close_wait`, to prevent the reader loop from getting stuck permanently.
///
/// @author kongweiguang
#[tokio::test]
async fn parser_response_write_times_out_on_stalled_writer() {
    let (session, _receiver, _size) = test_session().await;
    *session.writer.lock().await = Box::pin(PendingWriter);

    let error = deliver_reader_batch(
        &session,
        b"\x1b[6n",
        &[],
        ReaderDeliveryContext {
            output_recorder: None,
            control: &NoopControl,
            transport_generation: 1,
            close_wait: Duration::from_millis(50),
            editing_invalidated: false,
            write_responses: true,
        },
    )
    .await
    .expect_err("stalled writer must time out instead of hanging reader");
    assert_eq!(
        error.public_code(),
        kerminal_application::PublicErrorCode::Timeout
    );
}
