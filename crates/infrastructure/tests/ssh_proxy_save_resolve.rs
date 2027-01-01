//! The proxy credentials are stored in host management, read-back, and then transferred to the SSH resolver through a multi-layer regression process.
//!
//! @author kongweiguang

use std::{collections::HashMap, sync::Arc, time::Duration};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::{
        ConnectionIntent, CredentialResolver, HostConnectionRepository, HostKeyIdentity,
        HostKeyStatus, KnownHostsRepository, RemoteConnectionService, ResolvedCredential,
        credentials::{
            CredentialService, CredentialVaultRepository, CredentialVaultSaveMetadata, SecretValue,
        },
        management::{
            HostAuthenticationMode, HostCredentialChange, HostCredentialSlot, HostDraft,
            HostGroupDraft, HostGroupSnapshot, HostManagementRepository, HostManagementService,
            HostRouteSettings, ManagedHost,
        },
    },
};
use kerminal_domain::{
    connections::{
        CredentialRef, HostConnectionProfile, HostEndpoint, ProxyProfile, ProxyProtocol,
        RemoteProtocol, RemoteShellDialect, SshAuthentication, SshJumpHost, SshRoute,
        credentials::CredentialReference,
    },
    identity::HostId,
    preferences::ConfigRevision,
};
use kerminal_infrastructure::connections::{
    RusshRemoteConnectionDependencies, RusshRemoteConnectionService,
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

#[derive(Default)]
struct MemoryHostRepository {
    hosts: Mutex<HashMap<String, ManagedHost>>,
}

#[async_trait]
impl HostManagementRepository for MemoryHostRepository {
    /// This test only saves newly created hosts, and uses a single mutex to simulate the minimum atomic CAS boundary.
    async fn ensure_host_writable(&self) -> AppResult<()> {
        Ok(())
    }

    /// Return a complete memory snapshot, allowing the host management use case to check for old references that need to be cleaned up.
    async fn list_hosts(&self) -> AppResult<Arc<[ManagedHost]>> {
        Ok(self.hosts.lock().await.values().cloned().collect())
    }

    /// Read-back the just saved typed route based on the stable HostId, simulating runtime and managing shared storage.
    async fn load_host(&self, host_id: &HostId) -> AppResult<Option<ManagedHost>> {
        Ok(self.hosts.lock().await.get(host_id.as_str()).cloned())
    }

    /// Only initial creations are accepted to prevent cross-layer use cases from mixing concurrent updates with proxy reference verification.
    ///
    /// @author kongweiguang
    async fn save_host(
        &self,
        host_id: HostId,
        draft: HostDraft,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<ManagedHost> {
        let mut hosts = self.hosts.lock().await;
        if expected_revision.is_some() || hosts.contains_key(host_id.as_str()) {
            return Err(AppError::conflict("测试主机已存在"));
        }
        let host = ManagedHost {
            id: host_id.clone(),
            group_id: draft.group_id,
            name: draft.name,
            note: draft.note,
            protocol: draft.protocol,
            endpoint: draft.endpoint,
            authentication: draft.authentication,
            authentication_mode: draft.authentication_mode,
            rdp_password: draft.rdp_password,
            route: draft.route,
            serial: draft.serial,
            tags: draft.tags,
            sort_order: draft.sort_order,
            connect_timeout_ms: draft.connect_timeout_ms,
            keepalive_interval_ms: draft.keepalive_interval_ms,
            terminal_options: draft.terminal_options,
            sftp_options: draft.sftp_options,
            rdp_display: draft.rdp_display,
            created_at: "test-created".to_owned(),
            updated_at: "test-updated".to_owned(),
            revision: ConfigRevision::from_sha256("test-revision".to_owned()),
        };
        hosts.insert(host_id.as_str().to_owned(), host.clone());
        Ok(host)
    }

    /// This cross-layer mechanism only handles credential resolution. It does not support host deletion processes that involve proxy verification.
    async fn delete_host(
        &self,
        _host_id: &HostId,
        _expected_revision: &ConfigRevision,
    ) -> AppResult<ManagedHost> {
        Err(AppError::unsupported("测试仓储不支持主机删除"))
    }

    /// The test does not involve any modifications to the groups, so it’s likely that no group files need to be created implicitly on the host.
    async fn load_groups(&self) -> AppResult<HostGroupSnapshot> {
        Ok(HostGroupSnapshot::default())
    }

    /// Prevent the test storage system from performing any writes to groups that have nothing to do with the agent credentials.
    async fn save_group(
        &self,
        _draft: HostGroupDraft,
        _expected_revision: Option<ConfigRevision>,
    ) -> AppResult<HostGroupSnapshot> {
        Err(AppError::unsupported("测试仓储不支持分组编辑"))
    }

    /// This cross-layer fixture does not perform any group migration operations, thereby avoiding any attempts to simulate the semantics of file transactions.
    async fn delete_group_and_reassign(
        &self,
        _group_id: String,
        _destination_group_id: Option<String>,
        _expected_group_revision: ConfigRevision,
        _expected_hosts: Vec<kerminal_application::connections::management::HostDocumentRevision>,
    ) -> AppResult<kerminal_application::connections::management::HostGroupDeletionReceipt> {
        Err(AppError::unsupported("测试仓储不支持分组迁移"))
    }
}

#[async_trait]
impl HostConnectionRepository for MemoryHostRepository {
    /// Project the same snapshot as an SSH runtime profile, without creating a separate proxy configuration for the source.
    async fn load(&self, host_id: &HostId) -> AppResult<HostConnectionProfile> {
        let host = self
            .load_host(host_id)
            .await?
            .ok_or_else(|| AppError::not_found("测试主机不存在"))?;
        let jump_hosts = host
            .route
            .jump_hosts
            .into_iter()
            .map(|jump| {
                Ok(SshJumpHost {
                    endpoint: jump.endpoint,
                    authentication: jump
                        .authentication
                        .ok_or_else(|| AppError::invalid("测试跳板认证缺失"))?,
                })
            })
            .collect::<AppResult<Vec<_>>>()?;
        Ok(HostConnectionProfile {
            host_id: host.id,
            protocol: host.protocol,
            endpoint: host.endpoint,
            authentication: host.authentication,
            rdp_password: host.rdp_password,
            route: SshRoute {
                proxy: host.route.proxy,
                jump_hosts,
            },
            shell_dialect: RemoteShellDialect::Unknown,
            connect_timeout_ms: host.connect_timeout_ms,
            keepalive_interval_ms: host.keepalive_interval_ms,
            forward_agent: host.terminal_options.forward_agent,
            host_key_policy: host.terminal_options.host_key_policy,
        })
    }
}

#[derive(Default)]
struct MemoryVault {
    entries: Mutex<HashMap<String, Zeroizing<String>>>,
    resolved_references: Mutex<Vec<String>>,
}

#[async_trait]
impl CredentialVaultRepository for MemoryVault {
    /// The testing process uses an opaque reference index to zeroize the secrets. The metadata is not copied along with the secrets.
    async fn save(
        &self,
        reference: CredentialReference,
        secret: Zeroizing<String>,
    ) -> AppResult<CredentialVaultSaveMetadata> {
        let reference_text = reference.reference().as_str().to_owned();
        let kind = reference.kind().as_str().to_owned();
        self.entries
            .lock()
            .await
            .insert(reference_text.clone(), secret);
        Ok(CredentialVaultSaveMetadata {
            entry_id: reference_text,
            kind,
            key_id: "test-key".to_owned(),
            updated_at: "test-time".to_owned(),
        })
    }

    /// It only checks whether the “opaque entry” exists. It never returns the test results back to the management system.
    async fn contains(&self, reference: &CredentialRef) -> AppResult<bool> {
        Ok(self.entries.lock().await.contains_key(reference.as_str()))
    }

    /// Delete entries that are not referenced by the host metadata, ensuring that the CAS cleanup of the application storage is still available.
    async fn remove(&self, reference: &CredentialRef) -> AppResult<bool> {
        Ok(self
            .entries
            .lock()
            .await
            .remove(reference.as_str())
            .is_some())
    }
}

#[async_trait]
impl CredentialResolver for MemoryVault {
    /// It only performs temporary decryption during runtime, and records the used opaque references, thereby proving that the saved results have reached the parsing boundary.
    async fn resolve(
        &self,
        reference: &CredentialRef,
        cancel: &CancellationToken,
    ) -> AppResult<ResolvedCredential> {
        if cancel.is_cancelled() {
            return Err(AppError::cancelled("测试凭据解析已取消"));
        }
        let secret = self
            .entries
            .lock()
            .await
            .get(reference.as_str())
            .map(|value| Zeroizing::new(value.to_string()))
            .ok_or_else(|| AppError::not_found("测试 vault entry 不存在"))?;
        self.resolved_references
            .lock()
            .await
            .push(reference.as_str().to_owned());
        Ok(ResolvedCredential::Password(secret))
    }
}

struct UnknownKnownHosts;

#[async_trait]
impl KnownHostsRepository for UnknownKnownHosts {
    /// The test terminates after the proxy handshake process is completed. There is no need to read or write any information related to the known_hosts state.
    async fn inspect(
        &self,
        _endpoint: &HostEndpoint,
        _identity: &HostKeyIdentity,
    ) -> AppResult<HostKeyStatus> {
        Ok(HostKeyStatus::Unknown)
    }

    /// The testing process does not involve any action related to adding entries to the SSH known_hosts database. Therefore, any recorded changes should be performed without any side effects.
    async fn record(&self, _endpoint: &HostEndpoint, _identity: &HostKeyIdentity) -> AppResult<()> {
        Ok(())
    }
}

/// Create a proxy credential from the business use case, then read-back it through the host to resolve the same reference as the production SSH route.
///
/// @author kongweiguang
#[tokio::test]
async fn saved_proxy_reference_survives_readback_and_reaches_runtime_resolver() {
    let hosts = Arc::new(MemoryHostRepository::default());
    let vault = Arc::new(MemoryVault::default());
    let host_id = HostId::new();
    let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback proxy port is available");
    let proxy_port = proxy_listener
        .local_addr()
        .expect("loopback proxy endpoint is readable")
        .port();
    let proxy_accept = tokio::spawn(async move {
        let (stream, _) = tokio::time::timeout(Duration::from_secs(2), proxy_listener.accept())
            .await
            .expect("runtime route reaches the loopback proxy in bounded time")
            .expect("runtime route reaches the loopback proxy");
        drop(stream);
    });

    let management = HostManagementService::with_credentials(
        hosts.clone(),
        CredentialService::new(vault.clone()),
    );
    let receipt = management
        .save_host_with_credentials(
            HostDraft {
                id: Some(host_id.clone()),
                group_id: None,
                name: "isolated proxy fixture".to_owned(),
                note: None,
                protocol: RemoteProtocol::Ssh,
                endpoint: HostEndpoint {
                    host: "target.example".to_owned(),
                    port: 22,
                    username: "target-user".to_owned(),
                },
                authentication: Some(SshAuthentication::Agent),
                authentication_mode: HostAuthenticationMode::Agent,
                rdp_password: None,
                route: HostRouteSettings {
                    proxy: Some(ProxyProfile {
                        protocol: ProxyProtocol::Socks5,
                        endpoint: HostEndpoint {
                            host: "127.0.0.1".to_owned(),
                            port: proxy_port,
                            username: "proxy-user".to_owned(),
                        },
                        password: None,
                    }),
                    jump_hosts: Vec::new(),
                },
                serial: None,
                tags: Vec::new(),
                sort_order: 0,
                connect_timeout_ms: 30_000,
                keepalive_interval_ms: Some(60_000),
                terminal_options: Default::default(),
                sftp_options: Default::default(),
                rdp_display: Default::default(),
            },
            None,
            vec![HostCredentialChange::Replace {
                slot: HostCredentialSlot::ProxyPassword,
                secret: SecretValue::new("loopback-only proxy secret".to_owned()),
            }],
            CancellationToken::new(),
        )
        .await
        .expect("typed proxy secret and host route commit together");
    let saved_reference = receipt
        .host
        .route
        .proxy
        .as_ref()
        .and_then(|proxy| proxy.password.as_ref())
        .expect("host receipt contains the saved proxy reference")
        .clone();
    let read_back = hosts
        .load_host(&host_id)
        .await
        .expect("saved host can be read back")
        .expect("host exists after save");
    assert_eq!(
        read_back
            .route
            .proxy
            .as_ref()
            .and_then(|proxy| proxy.password.as_ref()),
        Some(&saved_reference),
        "the host store preserves the exact reference produced by the credential transaction"
    );

    let remote = RusshRemoteConnectionService::new(RusshRemoteConnectionDependencies {
        hosts: hosts.clone(),
        credentials: vault.clone(),
        known_hosts: Arc::new(UnknownKnownHosts),
    });
    let error = remote
        .connect(host_id, ConnectionIntent::Exec, CancellationToken::new())
        .await
        .err()
        .expect("the test proxy closes the route after credential resolution");
    tokio::time::timeout(Duration::from_secs(2), proxy_accept)
        .await
        .expect("test proxy accept completes")
        .expect("test proxy task joins");

    let parsed = CredentialReference::parse(saved_reference.clone())
        .expect("saved proxy reference remains typed after readback");
    assert_eq!(parsed.kind().as_str(), "proxy-host");
    assert_eq!(
        parsed.scope().as_str().strip_prefix("proxy-").map(str::len),
        Some(32)
    );
    assert!(matches!(error, AppError::Infrastructure { .. }));
    assert_eq!(
        vault.resolved_references.lock().await.as_slice(),
        &[saved_reference.as_str().to_owned()],
        "runtime resolves the precise reference persisted by the host management use case"
    );
}
