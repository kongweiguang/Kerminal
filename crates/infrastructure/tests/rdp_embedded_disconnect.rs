//! Use isolated loopback endpoints to verify RDP connection failures and resource shutdowns.
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use kerminal_application::connections::rdp_session::{
    RdpCloseReason, RdpSessionEvent, RdpSessionFactory, RdpSessionPhase, RdpSessionTarget,
};
use kerminal_domain::{connections::HostEndpoint, identity::HostId};
use kerminal_infrastructure::connections::rdp_embedded::IronRdpSessionFactory;
use tokio::{io::AsyncReadExt, net::TcpListener};
use tokio_util::sync::CancellationToken;

/// The local peer disconnects after receiving the actual negotiation request, thereby avoiding reliance on external servers or fixed ports.
#[tokio::test]
async fn rdp_negotiation_drop_publishes_network_error_and_closes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("local address");
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut request = [0_u8; 1024];
        assert!(socket.read(&mut request).await.expect("RDP request") > 0);
    });
    let factory = IronRdpSessionFactory::new();
    let target = RdpSessionTarget {
        host_id: HostId::new(),
        host_name: "local test".to_owned(),
        endpoint: HostEndpoint {
            host: address.ip().to_string(),
            port: address.port(),
            username: "user".to_owned(),
        },
        password: None,
        initial_width: 640,
        initial_height: 480,
        scale_percent: 100,
        shared_folders: Vec::new(),
    };
    let handle = factory
        .open(target, CancellationToken::new())
        .await
        .expect("open");
    let mut stream = handle.subscribe();
    let (phase, reason, message) = tokio::time::timeout(Duration::from_secs(10), async {
        let mut phase = None;
        loop {
            match stream
                .recv(CancellationToken::new())
                .await
                .expect("event")
                .expect("closed event")
            {
                RdpSessionEvent::PhaseChanged { phase: value, .. } => phase = Some(value),
                RdpSessionEvent::Closed { reason, message } => break (phase, reason, message),
                _ => {}
            }
        }
    })
    .await
    .expect("network failure was published");
    assert_eq!(phase, Some(RdpSessionPhase::Failed));
    assert_eq!(reason, RdpCloseReason::NetworkError);
    assert_eq!(message.as_deref(), Some("RDP 连接已中断，请检查网络后重试"));
    server.await.expect("server completed");
    handle
        .close_until(Instant::now() + Duration::from_secs(5))
        .await
        .expect("actor closed");
    factory
        .shutdown_until(tokio::time::Instant::now() + Duration::from_secs(5))
        .await
        .expect("factory closed");
}
