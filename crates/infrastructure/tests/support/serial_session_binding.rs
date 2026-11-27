//! 真实串口 actor 的 SessionId 与代次登记契约，使用内存设备避免硬件依赖。
//!
//! @author kongweiguang

use super::*;
use kerminal_application::sessions::{
    SerialDebugRegistry, SessionTransportFactory, SessionTransportOpenError,
};
use kerminal_domain::identity::SessionId;

/// 只向 SessionManager 交付一次真实串口测试 transport，确保绑定来自资源发布而非设备名称。
struct SingleSerialFactory(Mutex<Option<SessionTransport>>);

#[async_trait::async_trait]
impl SessionTransportFactory for SingleSerialFactory {
    /// 已取走 transport 不能重复交付；重连必须取得新设备实例。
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

/// SessionManager 正式发布后注册表必须能按返回的 session 和应用 generation 查到设备，关闭后立即失效。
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

/// 两个同名设备必须通过实例 UUID 区分；旧实例退出不能移除新代次，关闭后旧句柄不可写。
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
