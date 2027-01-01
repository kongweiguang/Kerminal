//! Verify the binding verification and session lifecycle by generating a SessionManager.
//!
//! @author kongweiguang

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use kerminal_application::AppResult;
use kerminal_application::sessions::{
    CreateSessionRequest, RenderSnapshotRequest, SessionService, SessionTransport,
    SessionTransportControl, SessionTransportFactory, SessionTransportOpenError, UiSessionBinding,
};
use kerminal_domain::identity::{PaneId, SessionId, TabId};
use kerminal_domain::sessions::{
    LocalSessionTarget, SessionExitStatus, SessionOwner, SessionTarget, TerminalSize,
};
use kerminal_infrastructure::sessions::{SessionManager, SessionRuntimeConfig};
use tokio::io::{AsyncWriteExt, DuplexStream};
use tokio::sync::Mutex;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

struct SelectAllFactory {
    peer: Arc<Mutex<Option<DuplexStream>>>,
}

#[async_trait]
impl SessionTransportFactory for SelectAllFactory {
    /// Create a valid SessionManager reader/writer path, and ensure that the test explicitly controls PTY output and EOF operations.
    ///
    /// @author kongweiguang
    async fn open(
        &self,
        _target: &SessionTarget,
        _size: TerminalSize,
        _cancellation: CancellationToken,
    ) -> Result<SessionTransport, SessionTransportOpenError> {
        let (manager_side, peer) = tokio::io::duplex(4096);
        *self.peer.lock().await = Some(peer);
        let (reader, writer) = tokio::io::split(manager_side);
        Ok(SessionTransport::new(
            reader,
            writer,
            SelectAllControl {
                peer: Arc::clone(&self.peer),
            },
        ))
    }
}

struct SelectAllControl {
    peer: Arc<Mutex<Option<DuplexStream>>>,
}

#[async_trait]
impl SessionTransportControl for SelectAllControl {
    /// For fake transports, there is no need to adjust the capacity; however, the behavior of the control ports must be maintained intact.
    ///
    /// @author kongweiguang
    async fn resize(&self, _size: TerminalSize) -> AppResult<()> {
        Ok(())
    }

    /// Only discard the peer during the actual close process, so that the manager reader can see EOF and complete the cleanup.
    ///
    /// @author kongweiguang
    async fn close_until(&self, _deadline: Instant) -> AppResult<()> {
        self.peer.lock().await.take();
        Ok(())
    }

    /// The test session uses a definitive exit status to avoid relying on the shell on the machine.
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

/// Create a unique, visible UI session. This session will be used to return the service responsible for producing the results, as well as the peer holder responsible for explicitly releasing the readers.
///
/// @author kongweiguang
async fn create_ui_session() -> (
    Arc<SessionManager>,
    Arc<SelectAllFactory>,
    SessionId,
    SessionOwner,
) {
    let factory = Arc::new(SelectAllFactory {
        peer: Arc::new(Mutex::new(None)),
    });
    let manager = Arc::new(SessionManager::new(
        factory.clone(),
        tokio::runtime::Handle::current(),
        SessionRuntimeConfig::default(),
    ));
    let owner = SessionOwner::Ui {
        tab_id: TabId::new(),
        pane_id: PaneId::new(),
    };
    let info = manager
        .create(CreateSessionRequest {
            target: SessionTarget::Local(LocalSessionTarget {
                program: OsString::from("test-shell"),
                args: Vec::new(),
                working_directory: None,
                environment: BTreeMap::new(),
            }),
            owner: owner.clone(),
            size: TerminalSize::new(24, 4, 0, 0).expect("valid test terminal size"),
            initial_palette: None,
        })
        .await
        .expect("create isolated UI session");
    (manager, factory, info.session_id, owner)
}

/// Wait for the production reader to send the specified text to the activity terminal engine. This process does not depend on the number of notifications that can be merged together.
///
/// @author kongweiguang
async fn wait_until_output_contains(
    manager: &dyn SessionService,
    session_id: &SessionId,
    needle: &str,
) {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let snapshot = manager
                .render_snapshot(session_id.clone(), RenderSnapshotRequest::default())
                .await
                .expect("read terminal render snapshot");
            if snapshot
                .rows
                .iter()
                .any(|row| row.runs.iter().any(|run| run.text.contains(needle)))
            {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("reader publishes peer output");
}

/// Wait for the production reader to send the peer’s output to the activity terminal engine. This process does not depend on the number of notifications that can be merged together.
///
/// @author kongweiguang
async fn wait_until_output(manager: &dyn SessionService, session_id: &SessionId) {
    wait_until_output_contains(manager, session_id, "visible-content").await;
}

/// When the precise binding is successful, all selections for the current session are selected.
/// Invalid targets or non-existent targets cannot change the existing selections or redirect the
/// user. Invalid target samples will be copied as owners, and the original bindings will remain
/// intact for use in assertions after the process is terminated. This ensures that the lifecycle
/// coverage is not interrupted by partial moves.
///
/// @author kongweiguang
#[tokio::test]
async fn select_all_requires_exact_visible_session_binding() {
    let (manager, factory, session_id, owner) = create_ui_session().await;
    {
        let mut peer = factory.peer.lock().await;
        peer.as_mut()
            .expect("open test PTY peer")
            .write_all(b"visible-content")
            .await
            .expect("send terminal content");
    }
    wait_until_output(manager.as_ref(), &session_id).await;

    let context = manager
        .terminal_command_context(session_id.clone())
        .await
        .expect("read exact runtime generation");
    let binding = UiSessionBinding {
        session_id: session_id.clone(),
        owner,
        session_generation: context.session_generation,
    };
    manager
        .select_all_ui(binding.clone())
        .await
        .expect("select exact visible session");
    let selected = manager
        .selected_text(session_id.clone())
        .await
        .expect("read selected text")
        .expect("non-empty grid has a selection");
    assert!(selected.contains("visible-content"));

    let mut stale = binding.clone();
    stale.session_generation = stale.session_generation.wrapping_add(1);
    assert!(manager.select_all_ui(stale).await.is_err());
    assert_eq!(
        manager.selected_text(session_id.clone()).await.unwrap(),
        Some(selected.clone()),
        "stale generation must not mutate the current selection"
    );

    let missing_target = UiSessionBinding {
        session_id: SessionId::new(),
        owner: binding.owner.clone(),
        session_generation: binding.session_generation,
    };
    assert!(manager.select_all_ui(missing_target).await.is_err());
    assert_eq!(
        manager.selected_text(session_id).await.unwrap(),
        Some(selected),
        "an invalid target must not redirect to the only live session"
    );

    manager
        .close_all_until(Instant::now() + Duration::from_secs(5))
        .await
        .expect("close fake session and join reader");
    assert!(manager.select_all_ui(binding).await.is_err());
}

/// The atom `clear_scrollback_ui` only accepts visible bindings that match exactly. It refuses any expired generation, incorrect targets, and closed sessions.
///
/// @author kongweiguang
#[tokio::test]
async fn clear_scrollback_ui_requires_exact_visible_session_binding() {
    let (manager, factory, session_id, owner) = create_ui_session().await;
    {
        let mut peer = factory.peer.lock().await;
        peer.as_mut()
            .expect("open test PTY peer")
            .write_all(b"initial-history-line\r\n")
            .await
            .expect("send initial terminal content");
    }
    wait_until_output_contains(manager.as_ref(), &session_id, "initial-history-line").await;

    let context = manager
        .terminal_command_context(session_id.clone())
        .await
        .expect("read exact runtime generation");
    let binding = UiSessionBinding {
        session_id: session_id.clone(),
        owner,
        session_generation: context.session_generation,
    };

    manager
        .clear_scrollback_ui(binding.clone())
        .await
        .expect("clear exact visible session");
    let after_clear = manager
        .render_snapshot(session_id.clone(), RenderSnapshotRequest::default())
        .await
        .expect("read cleared snapshot");
    let has_initial = after_clear.rows.iter().any(|row| {
        row.runs
            .iter()
            .any(|run| run.text.contains("initial-history-line"))
    });
    assert!(!has_initial, "valid binding must clear terminal content");

    {
        let mut peer = factory.peer.lock().await;
        peer.as_mut()
            .expect("open test PTY peer")
            .write_all(b"preserved-after-clear\r\n")
            .await
            .expect("send follow-up content");
    }
    wait_until_output_contains(manager.as_ref(), &session_id, "preserved-after-clear").await;

    let mut stale = binding.clone();
    stale.session_generation = stale.session_generation.wrapping_add(1);
    assert!(manager.clear_scrollback_ui(stale).await.is_err());

    let missing_target = UiSessionBinding {
        session_id: SessionId::new(),
        owner: binding.owner.clone(),
        session_generation: binding.session_generation,
    };
    assert!(manager.clear_scrollback_ui(missing_target).await.is_err());

    let after_rejected = manager
        .render_snapshot(session_id.clone(), RenderSnapshotRequest::default())
        .await
        .expect("read preserved snapshot");
    let has_preserved = after_rejected.rows.iter().any(|row| {
        row.runs
            .iter()
            .any(|run| run.text.contains("preserved-after-clear"))
    });
    assert!(
        has_preserved,
        "stale or mismatched binding must not clear active terminal content"
    );

    manager
        .close_all_until(Instant::now() + Duration::from_secs(5))
        .await
        .expect("close fake session and join reader");
    assert!(manager.clear_scrollback_ui(binding).await.is_err());
}
