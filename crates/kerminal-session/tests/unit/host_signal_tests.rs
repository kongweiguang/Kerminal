//! Verifies host events and terminal history cases through the real engine and session delivery path.
//!
//! @author kongweiguang

use super::session_reader_batch_tests::{NoopControl, test_session};
use super::*;

struct UnusedFactory;

#[async_trait]
impl SessionTransportFactory for UnusedFactory {
    /// Tests load controlled sessions directly; accidental local or remote process launches are not allowed.
    ///
    /// @author kongweiguang
    async fn open(
        &self,
        _target: &SessionTarget,
        _size: TerminalSize,
        _cancel: CancellationToken,
    ) -> Result<SessionTransport, SessionTransportOpenError> {
        Err(AppError::unsupported("测试不创建传输").into())
    }
}

/// Delivers complete visible batches so tests cover the real ordering of parsing, events, and snapshot publication.
///
/// @author kongweiguang
async fn deliver(session: &ManagedSession, bytes: &[u8]) {
    deliver_reader_batch(
        session,
        bytes,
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
    .expect("deliver output");
}

/// OSC 52 and OSC 9 pass through the real parser; invalid clipboard content never enters the host broadcast.
///
/// @author kongweiguang
#[tokio::test]
async fn reader_forwards_validated_clipboard_and_desktop_notifications() {
    let (mut session, _, _) = test_session().await;
    let (sender, mut receiver) = broadcast::channel(256);
    Arc::get_mut(&mut session)
        .expect("unique fixture")
        .host_signals = HostSignalPublisher::new(sender);
    session.shell_integration.lock().await.session_generation = 42;
    session.set_shell_session_generation(42);
    deliver(
        &session,
        b"\x1b]52;c;aGVsbG8=\x07\x1b]52;c;YQBi\x07\x1b]9;hello notice\x07\x07",
    )
    .await;
    assert_eq!(
        receiver.try_recv().expect("clipboard"),
        TerminalHostSignal::ClipboardWrite {
            session_id: session.session_id.clone(),
            session_generation: 42,
            text: "hello".to_owned()
        }
    );
    assert_eq!(
        receiver.try_recv().expect("notification"),
        TerminalHostSignal::DesktopNotification {
            session_id: session.session_id.clone(),
            session_generation: 42,
            title: None,
            body: "hello notice".to_owned()
        }
    );
    assert_eq!(
        receiver.try_recv().expect("bell"),
        TerminalHostSignal::Bell {
            session_id: session.session_id.clone(),
            session_generation: 42,
            count: 1,
        }
    );
    assert!(matches!(
        receiver.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
}

/// Commands only arise from real C/D pairs; clearing the screen cancels unfinished timing and notifies the view, and the history API reads the same engine.
///
/// @author kongweiguang
#[tokio::test]
async fn command_completion_clear_and_prompt_navigation_share_session_state() {
    let manager = SessionManager::new(
        Arc::new(UnusedFactory),
        tokio::runtime::Handle::current(),
        SessionRuntimeConfig::default(),
    );
    let (mut session, mut changes, _) = test_session().await;
    Arc::get_mut(&mut session)
        .expect("unique fixture")
        .host_signals = HostSignalPublisher::new(manager.host_signals.clone());
    let session_id = session.session_id.clone();
    session.shell_integration.lock().await.session_generation = 93;
    session.set_shell_session_generation(93);
    manager
        .sessions
        .lock()
        .expect("registry")
        .live
        .insert(session_id.clone(), Arc::clone(&session));
    let mut signals = manager.subscribe_host_signals();
    let mut history = b"\x1b]133;A\x07".to_vec();
    for _ in 0..35 {
        history.extend_from_slice(b"line\r\n");
    }
    history.extend_from_slice(b"\x1b]133;A\x07");
    for _ in 0..35 {
        history.extend_from_slice(b"line\r\n");
    }
    deliver(&session, &history).await;
    let offset = manager
        .jump_prompt(session_id.clone(), true)
        .await
        .expect("jump")
        .expect("previous prompt");
    assert!(offset > 0);
    assert!(changes.has_changed().expect("watch alive"));
    assert!(
        manager
            .jump_prompt(session_id.clone(), false)
            .await
            .expect("next")
            .is_some()
    );
    deliver(&session, b"\x1b]133;C\x07hello\x1b]133;D;7\x07").await;
    assert!(matches!(
        signals.try_recv().expect("completion"),
        TerminalHostSignal::CommandCompleted {
            session_generation: 93,
            exit_code: Some(7),
            ..
        }
    ));
    assert!(
        manager
            .last_command_output(session_id.clone(), 128)
            .await
            .expect("output")
            .expect("complete transcript")
            .contains("hello")
    );
    deliver(&session, b"\x1b]133;C\x07unfinished").await;
    let _ = changes.borrow_and_update();
    manager
        .clear_scrollback(session_id.clone())
        .await
        .expect("clear");
    assert!(changes.has_changed().expect("clear notification"));
    assert_eq!(
        manager
            .last_command_output(session_id.clone(), 128)
            .await
            .expect("cleared transcript"),
        None
    );
    deliver(&session, b"\x1b]133;D;0\x07").await;
    assert!(matches!(
        signals.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
}

/// Broadcasts are capped at 256 entries with oldest-first eviction, so slow consumers observe loss explicitly instead of blocking output.
///
/// @author kongweiguang
#[tokio::test]
async fn host_signal_stream_is_bounded_and_reports_lag() {
    let manager = SessionManager::new(
        Arc::new(UnusedFactory),
        tokio::runtime::Handle::current(),
        SessionRuntimeConfig::default(),
    );
    let mut receiver = manager.subscribe_host_signals();
    for _ in 0..300 {
        let _ = manager.host_signals.send(TerminalHostSignal::Bell {
            session_id: SessionId::new(),
            session_generation: 0,
            count: 1,
        });
    }
    assert!(matches!(
        receiver.try_recv(),
        Err(broadcast::error::TryRecvError::Lagged(44))
    ));
    assert!(matches!(
        receiver.try_recv(),
        Ok(TerminalHostSignal::Bell { .. })
    ));
}
