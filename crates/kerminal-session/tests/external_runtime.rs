//! Credential isolation, lifecycle, and capacity boundary tests for the external ephemeral connection registry.
//!
//! @author kongweiguang

use std::sync::Arc;

use async_trait::async_trait;
use kerminal_core::model::{
    connections::{CredentialRef, HostConnectionProfile, HostEndpoint, RemoteProtocol},
    identity::HostId,
};
use kerminal_core::{
    AppError, AppResult,
    connections::{
        CredentialResolver, HostConnectionRepository, ResolvedCredential,
        management::RdpSharedFolder, rdp_session::RdpHostSnapshot,
    },
    platform::external_launch::{
        ExternalAuthenticationHint, ExternalTargetIdentity, ExternalTemporaryTargetRegistry,
        ExternalTemporaryTargetSpec,
    },
};
use kerminal_session::connections::external_runtime::ExternalRuntimeRegistry;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

struct MissingSavedHosts;

#[async_trait]
impl HostConnectionRepository for MissingSavedHosts {
    /// The test only accepts ephemeral IDs hitting the registry; regular IDs are explicitly delegated as not found.
    async fn load(&self, _host_id: &HostId) -> AppResult<HostConnectionProfile> {
        Err(AppError::not_found("测试中无保存主机"))
    }
}

struct MissingSavedCredentials;

#[async_trait]
impl CredentialResolver for MissingSavedCredentials {
    /// The test only resolves ephemeral external credentials; persisted references are explicitly rejected by the fake repository.
    async fn resolve(
        &self,
        _reference: &CredentialRef,
        _cancel: &CancellationToken,
    ) -> AppResult<ResolvedCredential> {
        Err(AppError::not_found("测试中无保存凭据"))
    }
}

/// Builds a registry with only the fake fallback, avoiding any contact with real host files or the vault.
fn isolated_registry() -> ExternalRuntimeRegistry {
    ExternalRuntimeRegistry::new(
        Arc::new(MissingSavedHosts),
        Arc::new(MissingSavedCredentials),
    )
}

struct RdpSavedHost(RdpHostSnapshot);

#[async_trait]
impl HostConnectionRepository for RdpSavedHost {
    /// The new snapshot must not borrow the legacy read method that only contains connection fields.
    async fn load(&self, _host_id: &HostId) -> AppResult<HostConnectionProfile> {
        Err(AppError::not_found("测试只提供 RDP 快照"))
    }

    /// Returns the saved complete test snapshot, used to verify the proxy layer did not drop shared directories.
    async fn load_rdp_host(&self, host_id: &HostId) -> AppResult<RdpHostSnapshot> {
        if &self.0.host_id != host_id {
            return Err(AppError::not_found("测试主机不存在"));
        }
        Ok(self.0.clone())
    }
}

/// The composite repository forwards RDP snapshots for saved hosts; external ephemeral identities must not borrow that target.
#[tokio::test]
async fn rdp_external_runtime_delegates_saved_host_snapshot() {
    let host_id = HostId::new();
    let snapshot = RdpHostSnapshot {
        host_id: host_id.clone(),
        host_name: "saved RDP".to_owned(),
        protocol: RemoteProtocol::Rdp,
        endpoint: HostEndpoint {
            host: "example.test".to_owned(),
            port: 3389,
            username: "user".to_owned(),
        },
        password_ref: None,
        shared_folders: vec![RdpSharedFolder {
            name: "documents".to_owned(),
            path: std::env::current_dir().expect("absolute test path"),
            read_only: true,
        }],
    };
    let registry = ExternalRuntimeRegistry::new(
        Arc::new(RdpSavedHost(snapshot.clone())),
        Arc::new(MissingSavedCredentials),
    );
    assert_eq!(
        registry.load_rdp_host(&host_id).await.expect("saved RDP"),
        snapshot
    );
    let external_id = HostId::parse("external:test").expect("temporary id");
    assert!(registry.load_rdp_host(&external_id).await.is_err());
}

/// Generates a valid external SSH password-prompt target that carries no actual credential material.
fn password_target() -> ExternalTemporaryTargetSpec {
    ExternalTemporaryTargetSpec {
        identity: ExternalTargetIdentity {
            protocol: RemoteProtocol::Ssh,
            endpoint: HostEndpoint {
                host: "example.test".to_owned(),
                port: 22,
                username: "tester".to_owned(),
            },
            jump_hosts: Vec::new(),
        },
        display_name: Some("temporary test".to_owned()),
        authentication: ExternalAuthenticationHint::PasswordPrompt,
    }
}

/// Confirms multiple consumers each hold a reference; only after the last lease drops do the profile and password become inaccessible.
#[tokio::test]
async fn temporary_password_exists_until_last_consumer_releases_lease() {
    let registry = isolated_registry();
    let lease = registry.register(password_target()).await.unwrap();
    let retained = lease.retain().unwrap();
    let host_id = lease.host_id().clone();
    assert!(host_id.as_str().starts_with("external:"));
    assert_eq!(registry.active_target_count().await, 1);

    let profile = HostConnectionRepository::load(&registry, &host_id)
        .await
        .unwrap();
    assert_eq!(profile.protocol, RemoteProtocol::Ssh);
    assert_eq!(profile.endpoint.host, "example.test");
    let credential_ref = match profile.authentication.unwrap() {
        kerminal_core::model::connections::SshAuthentication::Password { secret } => secret,
        _ => panic!("密码提示必须生成密码认证 profile"),
    };
    let cancel = CancellationToken::new();
    assert!(
        CredentialResolver::resolve(&registry, &credential_ref, &cancel)
            .await
            .is_err()
    );

    registry
        .set_password(&host_id, Zeroizing::new("temporary-secret".to_owned()))
        .await
        .unwrap();
    match CredentialResolver::resolve(&registry, &credential_ref, &cancel)
        .await
        .unwrap()
    {
        ResolvedCredential::Password(secret) => assert_eq!(secret.as_str(), "temporary-secret"),
        _ => panic!("临时外部凭据必须以密码材料返回"),
    }

    drop(lease);
    assert_eq!(registry.active_target_count().await, 1);
    assert!(
        HostConnectionRepository::load(&registry, &host_id)
            .await
            .is_ok()
    );
    drop(retained);
    assert_eq!(registry.active_target_count().await, 0);
    assert!(
        HostConnectionRepository::load(&registry, &host_id)
            .await
            .is_err()
    );
    assert!(
        CredentialResolver::resolve(&registry, &credential_ref, &cancel)
            .await
            .is_err()
    );
}

/// Only on explicit user retry does the same agent target switch to a zeroized password; saved hosts and other leases are untouched.
///
/// @author kongweiguang
#[tokio::test]
async fn explicit_password_retry_updates_only_the_same_agent_target() {
    let registry = isolated_registry();
    let mut agent_target = password_target();
    agent_target.authentication = ExternalAuthenticationHint::Agent;
    let lease = registry
        .register(agent_target)
        .await
        .expect("register agent target");
    let host_id = lease.host_id().clone();
    let original = HostConnectionRepository::load(&registry, &host_id)
        .await
        .expect("load agent target");
    assert!(matches!(
        original.authentication,
        Some(kerminal_core::model::connections::SshAuthentication::Agent)
    ));

    registry
        .set_password(&host_id, Zeroizing::new("retry-secret".to_owned()))
        .await
        .expect("explicit retry accepts a temporary password");
    let profile = HostConnectionRepository::load(&registry, &host_id)
        .await
        .expect("load password retry target");
    let reference = match profile.authentication {
        Some(kerminal_core::model::connections::SshAuthentication::Password { secret }) => secret,
        _ => panic!("explicit retry should select password authentication"),
    };
    match CredentialResolver::resolve(&registry, &reference, &CancellationToken::new())
        .await
        .expect("temporary password is available to the same target")
    {
        ResolvedCredential::Password(secret) => assert_eq!(secret.as_str(), "retry-secret"),
        _ => panic!("retry secret must remain a password"),
    }
    drop(lease);
    assert!(
        CredentialResolver::resolve(&registry, &reference, &CancellationToken::new())
            .await
            .is_err()
    );
}

/// An explicitly selected private key identity must not be silently overridden by password entry.
///
/// @author kongweiguang
#[tokio::test]
async fn password_retry_cannot_replace_an_explicit_private_key() {
    let registry = isolated_registry();
    let mut key_target = password_target();
    key_target.authentication = ExternalAuthenticationHint::PrivateKey {
        path: "C:/test/id_ed25519".into(),
    };
    let lease = registry
        .register(key_target)
        .await
        .expect("register key target");
    let host_id = lease.host_id().clone();
    assert!(
        registry
            .set_password(&host_id, Zeroizing::new("retry-secret".to_owned()))
            .await
            .is_err()
    );
    let profile = HostConnectionRepository::load(&registry, &host_id)
        .await
        .expect("original key target remains available");
    assert!(matches!(
        profile.authentication,
        Some(kerminal_core::model::connections::SshAuthentication::PrivateKey { .. })
    ));
}

/// New registrations are rejected once the target count reaches the fixed cap, rather than auto-evicting ephemeral identities the user may reconnect to.
#[tokio::test]
async fn registry_rejects_capacity_overflow_without_eviction() {
    let registry = isolated_registry();
    let mut registered = Vec::new();
    let mut leases = Vec::new();
    for _ in 0..64 {
        let lease = registry.register(password_target()).await.unwrap();
        registered.push(lease.host_id().clone());
        leases.push(lease);
    }
    assert!(registry.register(password_target()).await.is_err());
    assert_eq!(registry.active_target_count().await, 64);
    assert!(
        HostConnectionRepository::load(&registry, &registered[0])
            .await
            .is_ok()
    );
    drop(leases);
    assert_eq!(registry.active_target_count().await, 0);
}

/// Cancellation takes precedence over secret resolution, so a cancelled external connection never delivers authentication material.
#[tokio::test]
async fn cancelled_credential_resolution_does_not_return_password() {
    let registry = isolated_registry();
    let lease = registry.register(password_target()).await.unwrap();
    let host_id = lease.host_id().clone();
    registry
        .set_password(&host_id, Zeroizing::new("temporary-secret".to_owned()))
        .await
        .unwrap();
    let profile = HostConnectionRepository::load(&registry, &host_id)
        .await
        .unwrap();
    let credential_ref = match profile.authentication.unwrap() {
        kerminal_core::model::connections::SshAuthentication::Password { secret } => secret,
        _ => panic!("密码提示必须生成密码认证 profile"),
    };
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    assert!(
        CredentialResolver::resolve(&registry, &credential_ref, &cancellation)
            .await
            .is_err()
    );
}

/// Process-level clearing zeroizes all entries immediately; retaining an old lease afterwards fails and Drop does not mutate state again.
#[tokio::test]
async fn clear_all_invalidates_existing_leases_and_removes_profiles() {
    let registry = isolated_registry();
    let lease = registry.register(password_target()).await.unwrap();
    let consumer = lease.retain().unwrap();
    let host_id = lease.host_id().clone();

    registry.clear_all().await.unwrap();

    assert_eq!(registry.active_target_count().await, 0);
    assert!(lease.retain().is_err());
    assert!(
        HostConnectionRepository::load(&registry, &host_id)
            .await
            .is_err()
    );
    drop(lease);
    drop(consumer);
    assert_eq!(registry.active_target_count().await, 0);
}

/// Updating an already-set ephemeral external password must refresh the `CredentialRef` version, so the connection pool can evict old connections via profile changes.
///
/// @author kongweiguang
#[tokio::test]
async fn updating_existing_temporary_password_refreshes_credential_reference() {
    let registry = isolated_registry();
    let lease = registry.register(password_target()).await.unwrap();
    let host_id = lease.host_id().clone();
    let cancel = CancellationToken::new();

    let initial_ref = match HostConnectionRepository::load(&registry, &host_id)
        .await
        .unwrap()
        .authentication
        .unwrap()
    {
        kerminal_core::model::connections::SshAuthentication::Password { secret } => secret,
        _ => panic!("密码提示必须生成密码认证 profile"),
    };

    registry
        .set_password(&host_id, Zeroizing::new("first-secret".to_owned()))
        .await
        .unwrap();
    let after_first_ref = match HostConnectionRepository::load(&registry, &host_id)
        .await
        .unwrap()
        .authentication
        .unwrap()
    {
        kerminal_core::model::connections::SshAuthentication::Password { secret } => secret,
        _ => panic!("首次设密后仍应为密码认证 profile"),
    };
    assert_eq!(
        after_first_ref, initial_ref,
        "首次填入预分配密码不应使已加载的初始凭据引用失效"
    );

    registry
        .set_password(&host_id, Zeroizing::new("second-secret".to_owned()))
        .await
        .unwrap();
    let after_second_ref = match HostConnectionRepository::load(&registry, &host_id)
        .await
        .unwrap()
        .authentication
        .unwrap()
    {
        kerminal_core::model::connections::SshAuthentication::Password { secret } => secret,
        _ => panic!("改密后仍应为密码认证 profile"),
    };
    assert_ne!(
        after_second_ref, initial_ref,
        "更新已有密码必须刷新凭据引用以触发连接池淘汰旧连接"
    );
    match CredentialResolver::resolve(&registry, &after_second_ref, &cancel)
        .await
        .unwrap()
    {
        ResolvedCredential::Password(secret) => assert_eq!(secret.as_str(), "second-secret"),
        _ => panic!("更新后的临时外部凭据必须返回新密码"),
    }
    assert!(
        CredentialResolver::resolve(&registry, &initial_ref, &cancel)
            .await
            .is_err(),
        "旧版本凭据引用在改密后不得继续解析"
    );
    drop(lease);
}
