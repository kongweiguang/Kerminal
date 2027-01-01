//! The credentials of the application service are connected to the platform contract.
//!
//! @author kongweiguang

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::{
        CredentialResolver, HostConnectionRepository, RdpLaunchReceipt, RdpLaunchRequest,
        RdpLaunchService, RdpLaunchTarget, RdpPlatformLauncher, ResolvedCredential,
    },
};
use kerminal_domain::{
    connections::{
        CredentialRef, HostConnectionProfile, HostEndpoint, RemoteProtocol, RemoteShellDialect,
        SshRoute,
    },
    identity::HostId,
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

struct StaticHostRepository(HostConnectionProfile);

#[async_trait]
impl HostConnectionRepository for StaticHostRepository {
    /// Only use cases are allowed to read the test profile of the specified HostId, to avoid default fallback.
    async fn load(&self, host_id: &HostId) -> AppResult<HostConnectionProfile> {
        if &self.0.host_id == host_id {
            Ok(self.0.clone())
        } else {
            Err(AppError::not_found("测试主机不存在"))
        }
    }
}

struct StaticCredentials {
    resolve_count: AtomicUsize,
    value: ResolvedCredential,
}

#[async_trait]
impl CredentialResolver for StaticCredentials {
    /// The test results only return those credentials that have been configured with short lifespans and are in a zeroized packaging format.
    async fn resolve(
        &self,
        _reference: &CredentialRef,
        cancel: &CancellationToken,
    ) -> AppResult<ResolvedCredential> {
        self.resolve_count.fetch_add(1, Ordering::Relaxed);
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("测试凭据解析已取消"));
        }
        Ok(match &self.value {
            ResolvedCredential::Password(value) => {
                ResolvedCredential::Password(Zeroizing::new(value.to_string()))
            }
            ResolvedCredential::PrivateKey(value) => {
                ResolvedCredential::PrivateKey(Zeroizing::new(value.to_vec()))
            }
            ResolvedCredential::KeyPassphrase(value) => {
                ResolvedCredential::KeyPassphrase(Zeroizing::new(value.to_string()))
            }
        })
    }
}

struct CapturingRdpLauncher {
    received_password: Mutex<Option<Zeroizing<String>>>,
    launch_count: AtomicUsize,
}

#[async_trait]
impl RdpPlatformLauncher for CapturingRdpLauncher {
    /// Input the capture launch agent ownership credentials to verify that the password is sent over the application’s port security mechanism.
    async fn launch(
        &self,
        target: RdpLaunchTarget,
        _cancel: CancellationToken,
    ) -> AppResult<RdpLaunchReceipt> {
        self.launch_count.fetch_add(1, Ordering::Relaxed);
        *self.received_password.lock().await = target.password;
        Ok(RdpLaunchReceipt {
            launch_id: kerminal_application::connections::RdpLaunchId::new(),
            endpoint: target.endpoint,
            process_id: Some(42),
            lifecycle: kerminal_application::connections::RdpClientLifecycle::ManagedProcess,
        })
    }
}

/// Create a profile that includes a reference to an independent vault. This will override the limitation that RDP does not have access to inline passwords.
fn rdp_profile(protocol: RemoteProtocol) -> HostConnectionProfile {
    HostConnectionProfile {
        host_id: HostId::new(),
        protocol,
        endpoint: HostEndpoint {
            host: "rdp.example.test".to_owned(),
            port: 3389,
            username: String::new(),
        },
        authentication: None,
        rdp_password: Some(CredentialRef::new("credential:test:rdp").expect("valid reference")),
        route: SshRoute::default(),
        shell_dialect: RemoteShellDialect::Unknown,
        connect_timeout_ms: 2_000,
        keepalive_interval_ms: None,
        forward_agent: false,
        host_key_policy: Default::default(),
    }
}

/// The RDP startup process retrieves the saved password from the vault, and only provides short-term secrets to the platform launcher.
#[tokio::test]
async fn rdp_launch_resolves_saved_password_for_platform_adapter() {
    let profile = rdp_profile(RemoteProtocol::Rdp);
    let host_id = profile.host_id.clone();
    let credentials = Arc::new(StaticCredentials {
        resolve_count: AtomicUsize::new(0),
        value: ResolvedCredential::Password(Zeroizing::new("test-secret".to_owned())),
    });
    let launcher = Arc::new(CapturingRdpLauncher {
        received_password: Mutex::new(None),
        launch_count: AtomicUsize::new(0),
    });
    let service = RdpLaunchService::new(
        Arc::new(StaticHostRepository(profile)),
        credentials.clone(),
        launcher.clone(),
    );

    let receipt = service
        .launch(RdpLaunchRequest { host_id }, CancellationToken::new())
        .await
        .expect("platform launch succeeds");

    assert_eq!(receipt.endpoint.port, 3389);
    assert!(receipt.endpoint.username.is_empty());
    assert_eq!(receipt.process_id, Some(42));
    assert_eq!(credentials.resolve_count.load(Ordering::Relaxed), 1);
    assert_eq!(launcher.launch_count.load(Ordering::Relaxed), 1);
    assert_eq!(
        launcher
            .received_password
            .lock()
            .await
            .as_deref()
            .map(String::as_str),
        Some("test-secret")
    );
}

/// The non-RDP profile must fail before the credentials are decrypted and the platform client is accessed.
#[tokio::test]
async fn rdp_launch_rejects_other_protocol_before_secret_lookup() {
    let profile = rdp_profile(RemoteProtocol::Ssh);
    let host_id = profile.host_id.clone();
    let credentials = Arc::new(StaticCredentials {
        resolve_count: AtomicUsize::new(0),
        value: ResolvedCredential::Password(Zeroizing::new("test-secret".to_owned())),
    });
    let launcher = Arc::new(CapturingRdpLauncher {
        received_password: Mutex::new(None),
        launch_count: AtomicUsize::new(0),
    });
    let service = RdpLaunchService::new(
        Arc::new(StaticHostRepository(profile)),
        credentials.clone(),
        launcher.clone(),
    );

    let result = service
        .launch(RdpLaunchRequest { host_id }, CancellationToken::new())
        .await;

    assert!(matches!(
        result,
        Err(AppError::CapabilityNotSupported { .. })
    ));
    assert_eq!(credentials.resolve_count.load(Ordering::Relaxed), 0);
    assert_eq!(launcher.launch_count.load(Ordering::Relaxed), 0);
}
