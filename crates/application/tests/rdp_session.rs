//! Verify the configuration snapshot, credentials, and cancel boundaries of the RDP session use case.
//!
//! @author kongweiguang

use std::{
    future::{Future, pending},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::{
        CredentialResolver, HostConnectionRepository, ResolvedCredential,
        management::RdpSharedFolder,
        rdp_session::{
            RdpHostSnapshot, RdpInputCommand, RdpSessionEventStream, RdpSessionFactory,
            RdpSessionHandle, RdpSessionOpenRequest, RdpSessionService, RdpSessionTarget,
        },
    },
    plugins::PluginRegistry,
};
use kerminal_domain::{
    connections::{CredentialRef, HostConnectionProfile, HostEndpoint, RemoteProtocol},
    identity::HostId,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zeroize::Zeroizing;

struct Hosts {
    snapshot: RdpHostSnapshot,
    calls: AtomicUsize,
    wait: bool,
    started: Notify,
}

#[async_trait]
impl HostConnectionRepository for Hosts {
    /// Avoid testing on old profile paths that only contain connection-related fields.
    async fn load(&self, _host_id: &HostId) -> AppResult<HostConnectionProfile> {
        Err(AppError::capability_not_supported("test profile"))
    }

    /// It can be paused for inspection to ensure that credentials are not decrypted or sessions are not created after cancellation.
    async fn load_rdp_host(&self, _host_id: &HostId) -> AppResult<RdpHostSnapshot> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.started.notify_one();
        if self.wait {
            pending::<()>().await;
        }
        Ok(self.snapshot.clone())
    }
}

struct Credentials {
    calls: AtomicUsize,
    wrong_type: bool,
}

#[async_trait]
impl CredentialResolver for Credentials {
    /// The number of reads recorded serves as proof that the one-time password does not exceed the limit set by the vault.
    async fn resolve(
        &self,
        _reference: &CredentialRef,
        _cancel: &CancellationToken,
    ) -> AppResult<ResolvedCredential> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.wrong_type {
            Ok(ResolvedCredential::PrivateKey(Zeroizing::new(vec![1])))
        } else {
            Ok(ResolvedCredential::Password(Zeroizing::new(
                "vault-secret".to_owned(),
            )))
        }
    }
}

#[derive(Default)]
struct Factory {
    targets: Mutex<Vec<RdpSessionTarget>>,
}

struct Handle;
struct EmptyStream;

#[async_trait]
impl RdpSessionEventStream for EmptyStream {
    /// Empty flow is used to isolate service use cases from protocol event implementations.
    async fn recv(
        &mut self,
        _cancel: CancellationToken,
    ) -> AppResult<Option<kerminal_application::connections::rdp_session::RdpSessionEvent>> {
        Ok(None)
    }
}

impl RdpSessionHandle for Handle {
    /// Testing requires only a recognizable session identity.
    fn session_id(&self) -> Uuid {
        Uuid::nil()
    }
    /// The actual processing of inputs is handled by the respective factories. There is no need to rely on the input path here.
    fn try_send_input(&self, _command: RdpInputCommand) -> AppResult<()> {
        Ok(())
    }
    /// Returning an independent observer to meet the port constraints.
    fn subscribe(&self) -> Box<dyn RdpSessionEventStream> {
        Box::new(EmptyStream)
    }
    /// The test handle does not hold any external resources, and can be closed immediately.
    fn close_until(
        &self,
        _deadline: Instant,
    ) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
}

#[async_trait]
impl RdpSessionFactory for Factory {
    /// Save the actual target and verify that the service delivers the same snapshot and short-term password.
    async fn open(
        &self,
        target: RdpSessionTarget,
        _cancel: CancellationToken,
    ) -> AppResult<Arc<dyn RdpSessionHandle>> {
        self.targets.lock().expect("factory mutex").push(target);
        Ok(Arc::new(Handle))
    }
}

/// Use independent host identities and absolute paths to avoid relying on user-configured settings during testing.
fn fixture(protocol: RemoteProtocol) -> (Arc<Hosts>, Arc<Credentials>, Arc<Factory>) {
    let host_id = HostId::new();
    let hosts = Arc::new(Hosts {
        snapshot: RdpHostSnapshot {
            host_id,
            host_name: "test host".to_owned(),
            protocol,
            endpoint: HostEndpoint {
                host: "example.test".to_owned(),
                port: 3389,
                username: "user".to_owned(),
            },
            password_ref: Some(
                CredentialRef::new("credential:test:rdp").expect("credential reference"),
            ),
            shared_folders: vec![RdpSharedFolder {
                name: "docs".to_owned(),
                path: std::env::current_dir().expect("current dir"),
                read_only: true,
            }],
        },
        calls: AtomicUsize::new(0),
        wait: false,
        started: Notify::new(),
    });
    (
        hosts,
        Arc::new(Credentials {
            calls: AtomicUsize::new(0),
            wrong_type: false,
        }),
        Arc::new(Factory::default()),
    )
}

/// The verification of alignment and clamping processes is the responsibility of the service provider, not the factory. The dimensions used for validation should be those applicable to areas located outside the boundary.
fn request(host_id: HostId) -> RdpSessionOpenRequest {
    RdpSessionOpenRequest {
        host_id,
        override_password: None,
        initial_width: 641,
        initial_height: 10,
        scale_percent: 501,
    }
}

/// Protocols that are not based on the RDP protocol must be rejected before access is granted, including those related to factory settings.
#[tokio::test]
async fn rdp_session_protocol_gate_precedes_side_effects() {
    let (hosts, credentials, factory) = fixture(RemoteProtocol::Ssh);
    let service = RdpSessionService::new(hosts.clone(), credentials.clone(), factory.clone())
        .with_plugins(Arc::new(
            PluginRegistry::builtin().expect("enabled builtins"),
        ));
    assert!(
        service
            .open(
                request(hosts.snapshot.host_id.clone()),
                CancellationToken::new()
            )
            .await
            .is_err()
    );
    assert_eq!(credentials.calls.load(Ordering::SeqCst), 0);
    assert!(factory.targets.lock().expect("mutex").is_empty());
}

/// Both the Vault and overlay password methods involve verifying the target, scope, and log data for masking purposes.
#[tokio::test]
async fn rdp_session_password_precedence_and_dimensions() {
    let (hosts, credentials, factory) = fixture(RemoteProtocol::Rdp);
    let service = RdpSessionService::new(hosts.clone(), credentials.clone(), factory.clone())
        .with_plugins(Arc::new(
            PluginRegistry::builtin().expect("enabled builtins"),
        ));
    let first = request(hosts.snapshot.host_id.clone());
    service
        .open(first, CancellationToken::new())
        .await
        .expect("vault open");
    let mut second = request(hosts.snapshot.host_id.clone());
    second.override_password = Some(Zeroizing::new("override-secret".to_owned()));
    second.initial_width = u16::MAX;
    second.initial_height = u16::MAX;
    second.scale_percent = 0;
    assert!(!format!("{second:?}").contains("override-secret"));
    service
        .open(second, CancellationToken::new())
        .await
        .expect("override open");
    assert_eq!(credentials.calls.load(Ordering::SeqCst), 1);
    let targets = factory.targets.lock().expect("mutex");
    assert_eq!(
        targets[0].password.as_deref().map(String::as_str),
        Some("vault-secret")
    );
    assert_eq!(
        (
            targets[0].initial_width,
            targets[0].initial_height,
            targets[0].scale_percent
        ),
        (640, 480, 500)
    );
    assert_eq!(targets[0].shared_folders, hosts.snapshot.shared_folders);
    assert_eq!(targets[0].host_name, "test host");
    assert_eq!(
        targets[1].password.as_deref().map(String::as_str),
        Some("override-secret")
    );
    assert_eq!(
        (
            targets[1].initial_width,
            targets[1].initial_height,
            targets[1].scale_percent
        ),
        (8192, 8192, 100)
    );
    assert!(!format!("{:?}", targets[1]).contains("override-secret"));
}

/// Both incorrect credential types and illegal shared directories cannot be used to launch network resources.
#[tokio::test]
async fn rdp_session_invalid_folder_and_credential_are_rejected() {
    let (mut hosts, _, factory) = fixture(RemoteProtocol::Rdp);
    Arc::get_mut(&mut hosts)
        .expect("unique")
        .snapshot
        .shared_folders[0]
        .name = "../escape".to_owned();
    let credentials = Arc::new(Credentials {
        calls: AtomicUsize::new(0),
        wrong_type: true,
    });
    let service = RdpSessionService::new(hosts.clone(), credentials.clone(), factory.clone());
    assert!(
        service
            .open(
                request(hosts.snapshot.host_id.clone()),
                CancellationToken::new()
            )
            .await
            .is_err()
    );
    assert_eq!(credentials.calls.load(Ordering::SeqCst), 0);
    let (hosts2, _, _) = fixture(RemoteProtocol::Rdp);
    let service = RdpSessionService::new(hosts2.clone(), credentials.clone(), factory.clone());
    assert!(
        service
            .open(
                request(hosts2.snapshot.host_id.clone()),
                CancellationToken::new()
            )
            .await
            .is_err()
    );
    assert_eq!(credentials.calls.load(Ordering::SeqCst), 1);
    assert!(factory.targets.lock().expect("mutex").is_empty());
}

/// The factory is responsible for canceling the handshake phase; testing ensures that the same token is used to avoid the application layer from discarding the cancellation signal.
struct WaitingFactory {
    started: Notify,
}

#[async_trait]
impl RdpSessionFactory for WaitingFactory {
    /// The handle will not be returned until the cancel is received, simulating a protocol resource that is still being established.
    async fn open(
        &self,
        _target: RdpSessionTarget,
        cancel: CancellationToken,
    ) -> AppResult<Arc<dyn RdpSessionHandle>> {
        self.started.notify_one();
        cancel.cancelled().await;
        Err(AppError::cancelled("测试工厂已取消"))
    }
}

/// Even if the cancel occurs after the factory starts, it must still be transmitted to the original connection attempt.
#[tokio::test]
async fn rdp_session_cancellation_reaches_the_factory() {
    let (hosts, credentials, _) = fixture(RemoteProtocol::Rdp);
    let factory = Arc::new(WaitingFactory {
        started: Notify::new(),
    });
    let service = Arc::new(RdpSessionService::new(
        hosts.clone(),
        credentials,
        factory.clone(),
    ));
    let cancel = CancellationToken::new();
    let running = tokio::spawn({
        let cancel = cancel.clone();
        let host_id = hosts.snapshot.host_id.clone();
        async move { service.open(request(host_id), cancel).await }
    });
    factory.started.notified().await;
    cancel.cancel();
    assert!(matches!(
        running.await.expect("task completed"),
        Err(AppError::Cancelled { .. })
    ));
}

/// Canceling during the waiting period in the warehouse must also be terminated, and it is not allowed for late results to continue entering the factory.
#[tokio::test]
async fn rdp_session_cancellation_before_and_during_host_load() {
    let (mut hosts, credentials, factory) = fixture(RemoteProtocol::Rdp);
    Arc::get_mut(&mut hosts).expect("unique").wait = true;
    let service = Arc::new(RdpSessionService::new(
        hosts.clone(),
        credentials.clone(),
        factory.clone(),
    ));
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(
        service
            .open(request(hosts.snapshot.host_id.clone()), cancelled)
            .await
            .is_err()
    );
    assert_eq!(hosts.calls.load(Ordering::SeqCst), 0);
    let cancel = CancellationToken::new();
    let running = tokio::spawn({
        let service = service.clone();
        let cancel = cancel.clone();
        let host_id = hosts.snapshot.host_id.clone();
        async move { service.open(request(host_id), cancel).await }
    });
    hosts.started.notified().await;
    cancel.cancel();
    assert!(running.await.expect("task completed").is_err());
    assert_eq!(credentials.calls.load(Ordering::SeqCst), 0);
    assert!(factory.targets.lock().expect("mutex").is_empty());
}
