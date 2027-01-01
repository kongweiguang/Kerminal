//! The SessionId of the real serial port actor is registered in the contract, using memory devices to avoid hardware dependencies.
//!
//! @author kongweiguang

use super::*;
use kerminal_application::sessions::{
    SerialDebugRegistry, SessionTransportFactory, SessionTransportOpenError,
};
use kerminal_domain::identity::SessionId;

/// Only one real serial port test transport is delivered to the SessionManager at a time. This ensures that the connection is established based on the resource name, rather than the device name.
struct SingleSerialFactory(Mutex<Option<SessionTransport>>);

#[async_trait::async_trait]
impl SessionTransportFactory for SingleSerialFactory {
    /// Once the transport has been removed, it cannot be re-delivered. A reconnection is necessary to obtain a new device instance.
    ///
    /// @author kongweiguang
    async fn open(
        &self,
        _: &kerminal_domain::sessions::SessionTarget,
        _: kerminal_domain::sessions::TerminalSize,
        _: tokio_util::sync::CancellationToken,
    ) -> Result<SessionTransport, SessionTransportOpenError> {
        self.0
            .lock()
            .expect("测试工厂锁")
            .take()
            .ok_or_else(|| AppError::conflict("测试设备已取走").into())
    }
}

/// After the SessionManager is officially released, the registry must be able to locate devices based on the returned session and application generation numbers. This functionality will become ineffective once the process is stopped.
///
/// @author kongweiguang
#[tokio::test]
async fn manager_publishes_and_removes_serial_session_binding() {
    use kerminal_application::sessions::{CreateSessionRequest, SessionService};
    use kerminal_domain::{
        identity::{PaneId, TabId},
        sessions::{SerialSessionTarget, SessionOwner, SessionTarget, TerminalSize},
    };
    use kerminal_infrastructure::sessions::{SessionManager, SessionRuntimeConfig};
    let (transport, peer, registry, _) = mock_session(None, None);
    let manager = SessionManager::new(
        Arc::new(SingleSerialFactory(Mutex::new(Some(transport)))),
        tokio::runtime::Handle::current(),
        SessionRuntimeConfig::default(),
    );
    let session = manager
        .create(CreateSessionRequest {
            target: SessionTarget::Serial(SerialSessionTarget::new("virtual-device".into())),
            owner: SessionOwner::Ui {
                tab_id: TabId::new(),
                pane_id: PaneId::new(),
            },
            size: TerminalSize::new(80, 24, 0, 0).expect("合法尺寸"),
            initial_palette: None,
        })
        .await
        .expect("会话发布成功");
    let context = manager
        .terminal_command_context(session.session_id.clone())
        .await
        .expect("会话上下文");
    assert!(
        registry
            .for_session(&session.session_id, context.session_generation)
            .is_some()
    );
    manager
        .close(session.session_id.clone())
        .await
        .expect("会话关闭");
    assert!(
        registry
            .for_session(&session.session_id, context.session_generation)
            .is_none()
    );
    drop(peer);
}

/// Two devices with the same name must be distinguished by their instance UUIDs. If an old instance is terminated, the new generation cannot be removed. After it is closed, the old handle becomes unwriteable.
///
/// @author kongweiguang
#[tokio::test]
async fn session_binding_is_generation_exact_and_unbinds_on_close() {
    let registry = serial_source::SerialControlRegistry::default();
    let create = || {
        let (device, peer) = io::duplex(512);
        let transport = serial_source::make_serial_transport(
            MockSerial {
                stream: device,
                signals: Arc::new(Mutex::new(MockSignals::default())),
                gate: None,
                started: None,
            },
            128,
            "same-device".to_owned(),
            registry.clone(),
        );
        (transport, peer)
    };
    let session_id = SessionId::new();
    let (first, first_peer) = create();
    first.control.bind_session(&session_id, 3);
    let old = registry
        .for_session(&session_id, 3)
        .expect("原代次精确绑定");
    assert!(registry.for_session(&session_id, 4).is_none());
    let (second, second_peer) = create();
    second.control.bind_session(&session_id, 4);
    assert!(registry.for_session(&session_id, 3).is_none());
    assert!(registry.for_session(&session_id, 4).is_some());
    first
        .control
        .close_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("关闭旧实例");
    assert!(old.snapshot().is_err());
    assert!(registry.for_session(&session_id, 4).is_some());
    second
        .control
        .close_until(tokio::time::Instant::now() + Duration::from_secs(2))
        .await
        .expect("关闭新实例");
    assert!(registry.for_session(&session_id, 4).is_none());
    drop((first_peer, second_peer));
}
