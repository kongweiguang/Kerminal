//! MCP 无认证主机目录投影与省略 authType 更新回归。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::{
        credentials::{CredentialService, CredentialVaultRepository, CredentialVaultSaveMetadata},
        management::{
            HostAuthenticationMode, HostDocumentRevision, HostDraft, HostGroupDeletionReceipt,
            HostGroupDraft, HostGroupSnapshot, HostManagementRepository, HostManagementService,
            HostRouteSettings, ManagedHost,
        },
    },
    sessions::{
        CreateSessionRequest, PlainTextSnapshot, PlainTextSnapshotRequest, RenderSnapshot,
        RenderSnapshotRequest, ScrollRequest, SessionFilter, SessionRuntimeMetadata,
        SessionService, SessionSubscription, ShellCommandOutcome, ShellCommandRequest,
        TerminalCommandContext, TerminalInputEvent, TerminalPalette, TerminalSearchRequest,
        TerminalSearchResult, TerminalSelection, UiCommandLineRequest, UiSessionBinding,
    },
};
use kerminal_domain::{
    connections::{
        CredentialRef, HostEndpoint, RemoteProtocol, SshAuthentication,
        credentials::CredentialReference,
    },
    identity::{HostId, SessionId},
    preferences::ConfigRevision,
    sessions::{SessionInfo, TerminalSize},
};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::{McpServices, protocol::tool_names};

/// MCP 主机目录测试只需要一个可用会话占位，绝不调用终端能力。
struct DummySessionService;

#[async_trait]
impl SessionService for DummySessionService {
    async fn create(&self, _request: CreateSessionRequest) -> AppResult<SessionInfo> {
        Err(AppError::unsupported("unit test"))
    }
    async fn create_cancellable(
        &self,
        _request: CreateSessionRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        Err(AppError::unsupported("unit test"))
    }
    async fn list(&self, _filter: SessionFilter) -> AppResult<Vec<SessionInfo>> {
        Ok(Vec::new())
    }
    async fn runtime_metadata(&self, _session_id: SessionId) -> AppResult<SessionRuntimeMetadata> {
        Err(AppError::unsupported("unit test"))
    }
    async fn write(&self, _session_id: SessionId, _bytes: Vec<u8>) -> AppResult<()> {
        Err(AppError::unsupported("unit test"))
    }
    async fn write_input(
        &self,
        _session_id: SessionId,
        _event: TerminalInputEvent,
    ) -> AppResult<()> {
        Err(AppError::unsupported("unit test"))
    }
    async fn submit_ui_command_line(
        &self,
        _request: UiCommandLineRequest,
    ) -> AppResult<TerminalCommandContext> {
        Err(AppError::unsupported("unit test"))
    }
    async fn resize(&self, _session_id: SessionId, _size: TerminalSize) -> AppResult<()> {
        Err(AppError::unsupported("unit test"))
    }
    async fn set_palette(
        &self,
        _session_id: SessionId,
        _palette: TerminalPalette,
    ) -> AppResult<()> {
        Err(AppError::unsupported("unit test"))
    }
    async fn set_scrollback_limit(
        &self,
        _session_id: SessionId,
        _lines: usize,
    ) -> AppResult<usize> {
        Err(AppError::unsupported("unit test"))
    }
    async fn render_snapshot(
        &self,
        _session_id: SessionId,
        _request: RenderSnapshotRequest,
    ) -> AppResult<RenderSnapshot> {
        Err(AppError::unsupported("unit test"))
    }
    async fn plaintext_snapshot(
        &self,
        _session_id: SessionId,
        _request: PlainTextSnapshotRequest,
    ) -> AppResult<PlainTextSnapshot> {
        Err(AppError::unsupported("unit test"))
    }
    async fn scroll(&self, _session_id: SessionId, _request: ScrollRequest) -> AppResult<()> {
        Err(AppError::unsupported("unit test"))
    }
    async fn scroll_ui(
        &self,
        _binding: UiSessionBinding,
        _request: ScrollRequest,
    ) -> AppResult<()> {
        Err(AppError::unsupported("unit test"))
    }
    async fn set_selection(
        &self,
        _session_id: SessionId,
        _selection: Option<TerminalSelection>,
    ) -> AppResult<()> {
        Err(AppError::unsupported("unit test"))
    }
    async fn selected_text(&self, _session_id: SessionId) -> AppResult<Option<String>> {
        Ok(None)
    }
    async fn search(
        &self,
        _session_id: SessionId,
        _request: TerminalSearchRequest,
    ) -> AppResult<TerminalSearchResult> {
        Err(AppError::unsupported("unit test"))
    }
    async fn reconnect_cancellable(
        &self,
        _session_id: SessionId,
        _cancellation: CancellationToken,
    ) -> AppResult<SessionInfo> {
        Err(AppError::unsupported("unit test"))
    }
    async fn close(&self, _session_id: SessionId) -> AppResult<()> {
        Err(AppError::unsupported("unit test"))
    }
    async fn close_until(
        &self,
        _session_id: SessionId,
        _deadline: tokio::time::Instant,
    ) -> AppResult<()> {
        Err(AppError::unsupported("unit test"))
    }
    async fn close_all(&self) -> AppResult<()> {
        Ok(())
    }
    async fn subscribe(&self, _session_id: SessionId) -> AppResult<SessionSubscription> {
        Err(AppError::unsupported("unit test"))
    }
    async fn execute_shell_command(
        &self,
        _request: ShellCommandRequest,
        _cancellation: CancellationToken,
    ) -> AppResult<ShellCommandOutcome> {
        Err(AppError::unsupported("unit test"))
    }
}

/// 内存主机仓储支持列表、读取与 CAS 保存，足以覆盖 MCP 更新既有 NoAuth 主机。
struct MemoryHosts {
    hosts: Mutex<HashMap<String, ManagedHost>>,
    next_revision: AtomicUsize,
}

impl MemoryHosts {
    fn new(host: ManagedHost) -> Arc<Self> {
        Arc::new(Self {
            hosts: Mutex::new(HashMap::from([(host.id.as_str().to_owned(), host)])),
            next_revision: AtomicUsize::new(2),
        })
    }

    fn host(&self, id: &str) -> Option<ManagedHost> {
        self.hosts
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(id)
            .cloned()
    }
}

#[async_trait]
impl HostManagementRepository for MemoryHosts {
    async fn ensure_host_writable(&self) -> AppResult<()> {
        Ok(())
    }

    async fn list_hosts(&self) -> AppResult<Arc<[ManagedHost]>> {
        Ok(self
            .hosts
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .values()
            .cloned()
            .collect::<Vec<_>>()
            .into())
    }

    async fn load_host(&self, host_id: &HostId) -> AppResult<Option<ManagedHost>> {
        Ok(self.host(host_id.as_str()))
    }

    async fn save_host(
        &self,
        host_id: HostId,
        draft: HostDraft,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<ManagedHost> {
        let mut hosts = self
            .hosts
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        match (expected_revision.as_ref(), hosts.get(host_id.as_str())) {
            (Some(expected), Some(current)) if expected == &current.revision => {}
            (None, None) => {}
            _ => return Err(AppError::conflict("测试 CAS 冲突")),
        }
        let revision = ConfigRevision::from_sha256(format!(
            "revision-{}",
            self.next_revision.fetch_add(1, Ordering::SeqCst)
        ));
        let host = ManagedHost {
            id: host_id,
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
            created_at: "1".to_owned(),
            updated_at: "2".to_owned(),
            revision,
        };
        hosts.insert(host.id.as_str().to_owned(), host.clone());
        Ok(host)
    }

    async fn delete_host(
        &self,
        _host_id: &HostId,
        _expected_revision: &ConfigRevision,
    ) -> AppResult<ManagedHost> {
        Err(AppError::unsupported("测试不删除主机"))
    }

    async fn load_groups(&self) -> AppResult<HostGroupSnapshot> {
        Ok(HostGroupSnapshot::default())
    }

    async fn save_group(
        &self,
        _draft: HostGroupDraft,
        _expected_revision: Option<ConfigRevision>,
    ) -> AppResult<HostGroupSnapshot> {
        Err(AppError::unsupported("测试不保存分组"))
    }

    async fn delete_group_and_reassign(
        &self,
        _group_id: String,
        _destination_group_id: Option<String>,
        _expected_group_revision: ConfigRevision,
        _expected_hosts: Vec<HostDocumentRevision>,
    ) -> AppResult<HostGroupDeletionReceipt> {
        Err(AppError::unsupported("测试不删除分组"))
    }
}

/// Vault fake 只在需要保存新密码时提供密封回执，测试不接触真实密钥文件。
#[derive(Default)]
struct MemoryVault {
    entries: Mutex<HashMap<String, Zeroizing<String>>>,
}

#[async_trait]
impl CredentialVaultRepository for MemoryVault {
    async fn save(
        &self,
        reference: CredentialReference,
        secret: Zeroizing<String>,
    ) -> AppResult<CredentialVaultSaveMetadata> {
        let reference_text = reference.reference().as_str().to_owned();
        let kind = reference.kind().as_str().to_owned();
        self.entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(reference_text.clone(), secret);
        Ok(CredentialVaultSaveMetadata {
            entry_id: reference_text,
            kind,
            key_id: "test-key".to_owned(),
            updated_at: "2026-10-16T00:00:00Z".to_owned(),
        })
    }

    async fn contains(&self, reference: &CredentialRef) -> AppResult<bool> {
        Ok(self
            .entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .contains_key(reference.as_str()))
    }

    async fn remove(&self, reference: &CredentialRef) -> AppResult<bool> {
        Ok(self
            .entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(reference.as_str())
            .is_some())
    }
}

impl MemoryVault {
    /// 复制当前 Vault 内容快照，供拒绝测试确认没有任何隐含写入或覆盖。
    fn snapshot(&self) -> HashMap<String, String> {
        self.entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .iter()
            .map(|(reference, secret)| (reference.clone(), secret.as_str().to_owned()))
            .collect()
    }
}

/// 将指定主机与隔离 Vault 包装为内存仓储与服务，供断言 Vault 零变更的场景复用。
fn fixture_for_host_with_vault(
    host: ManagedHost,
    vault: Arc<MemoryVault>,
) -> (Arc<MemoryHosts>, McpServices, HostId) {
    let id = host.id.clone();
    let repository = MemoryHosts::new(host);
    let credentials = CredentialService::new(vault);
    let host_service = HostManagementService::with_credentials(repository.clone(), credentials);
    let mut services = McpServices::new(Arc::new(DummySessionService));
    services.host_management = Some(host_service);
    (repository, services, id)
}

/// 将指定主机包装为内存仓储与带凭据服务的 McpServices，供各来源更新场景复用。
fn fixture_for_host(host: ManagedHost) -> (Arc<MemoryHosts>, McpServices, HostId) {
    fixture_for_host_with_vault(host, Arc::new(MemoryVault::default()))
}

/// 预置带 RDP 密码引用的主机与已加密 Vault 条目，覆盖认证边界拒绝后的零写入断言。
fn rdp_fixture() -> (Arc<MemoryHosts>, McpServices, HostId, Arc<MemoryVault>) {
    let reference = "credential:kerminal:rdp-host:rdp-existing:target:password:v1";
    let vault = Arc::new(MemoryVault::default());
    vault
        .entries
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .insert(
            reference.to_owned(),
            Zeroizing::new("seed-rdp-secret".to_owned()),
        );
    let host = ManagedHost {
        id: HostId::parse("rdp-existing").expect("valid host id"),
        group_id: None,
        name: "Existing RDP".to_owned(),
        note: None,
        protocol: RemoteProtocol::Rdp,
        endpoint: HostEndpoint {
            host: "rdp.example.invalid".to_owned(),
            port: 3389,
            username: "user".to_owned(),
        },
        authentication: None,
        authentication_mode: HostAuthenticationMode::Password,
        rdp_password: Some(CredentialRef::new(reference).expect("valid RDP reference")),
        route: HostRouteSettings::default(),
        serial: None,
        tags: vec!["seed".to_owned()],
        sort_order: 0,
        connect_timeout_ms: 30_000,
        keepalive_interval_ms: Some(60_000),
        terminal_options: Default::default(),
        sftp_options: Default::default(),
        rdp_display: Default::default(),
        created_at: "1".to_owned(),
        updated_at: "1".to_owned(),
        revision: ConfigRevision::from_sha256("seed-rdp-revision".to_owned()),
    };
    let (repository, services, id) = fixture_for_host_with_vault(host, vault.clone());
    (repository, services, id, vault)
}

/// 构造指定认证模式与材料的 SSH 夹具主机，供 MCP 更新路径测试复用。
fn ssh_fixture_host(
    id: &str,
    authentication_mode: HostAuthenticationMode,
    authentication: Option<SshAuthentication>,
) -> ManagedHost {
    ManagedHost {
        id: HostId::parse(id).expect("valid host id"),
        group_id: None,
        name: "Existing Host".to_owned(),
        note: None,
        protocol: RemoteProtocol::Ssh,
        endpoint: HostEndpoint {
            host: "existing.example.invalid".to_owned(),
            port: 22,
            username: "user".to_owned(),
        },
        authentication,
        authentication_mode,
        rdp_password: None,
        route: HostRouteSettings::default(),
        serial: None,
        tags: vec!["seed".to_owned()],
        sort_order: 0,
        connect_timeout_ms: 30_000,
        keepalive_interval_ms: Some(60_000),
        terminal_options: Default::default(),
        sftp_options: Default::default(),
        rdp_display: Default::default(),
        created_at: "1".to_owned(),
        updated_at: "1".to_owned(),
        revision: ConfigRevision::from_sha256(format!("seed-revision-{id}")),
    }
}

/// 通过生产 MCP 分派入口提交 upsert 参数，统一断言真实结果。
async fn upsert(services: &McpServices, arguments: Value) -> rmcp::model::CallToolResult {
    let arguments: Map<String, Value> =
        serde_json::from_value(arguments).expect("valid argument object");
    crate::credentials_tools::dispatch(
        tool_names::KERMINAL_HOST_UPSERT_WITH_CREDENTIAL,
        services,
        arguments,
        CancellationToken::new(),
    )
    .await
}

/// 预置显式无认证主机，返回仓储引用和带凭据服务的 McpServices。
fn no_auth_fixture() -> (Arc<MemoryHosts>, McpServices, HostId) {
    let host = ManagedHost {
        id: HostId::parse("no-auth-existing").expect("valid host id"),
        group_id: None,
        name: "Existing No Auth".to_owned(),
        note: None,
        protocol: RemoteProtocol::Ssh,
        endpoint: HostEndpoint {
            host: "noauth.example.invalid".to_owned(),
            port: 22,
            username: "anonymous".to_owned(),
        },
        authentication: Some(SshAuthentication::NoAuth),
        authentication_mode: HostAuthenticationMode::NoAuth,
        rdp_password: None,
        route: HostRouteSettings::default(),
        serial: None,
        tags: vec!["seed".to_owned()],
        sort_order: 0,
        connect_timeout_ms: 30_000,
        keepalive_interval_ms: Some(60_000),
        terminal_options: Default::default(),
        sftp_options: Default::default(),
        rdp_display: Default::default(),
        created_at: "1".to_owned(),
        updated_at: "1".to_owned(),
        revision: ConfigRevision::from_sha256("seed-revision".to_owned()),
    };
    fixture_for_host(host)
}

/// 目录投影为无认证主机输出 authMode: "none"，且不暴露任何凭据引用或私钥路径。
#[tokio::test]
async fn host_list_reports_no_auth_as_none() {
    let (_repository, services, id) = no_auth_fixture();
    let result = crate::host_tools::dispatch(
        tool_names::HOST_LIST,
        &services,
        Map::new(),
        CancellationToken::new(),
    )
    .await;
    assert_ne!(result.is_error, Some(true));
    let data = &result.structured_content.as_ref().expect("structured data")["data"];
    let hosts = data["hosts"].as_array().expect("host list");
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0]["hostId"], id.as_str());
    assert_eq!(hosts[0]["authMode"], "none");
    for field in [
        "secretRef",
        "credentialRef",
        "privateKeyPath",
        "passphraseRef",
    ] {
        assert!(
            hosts[0].get(field).is_none(),
            "host list must not expose {field}"
        );
    }
}

/// 省略 authType 更新既有 NoAuth 主机时保留无认证模式，并输出正确摘要与凭据状态。
#[tokio::test]
async fn host_upsert_without_auth_type_preserves_existing_no_auth() {
    let (repository, services, id) = no_auth_fixture();
    let arguments: Map<String, Value> = serde_json::from_value(json!({
        "id": id.as_str(),
        "name": "Updated No Auth",
        "host": "noauth.example.invalid",
        "port": 22,
        "username": "anonymous",
        "note": "kept no-auth"
    }))
    .expect("valid argument object");
    let result = crate::credentials_tools::dispatch(
        tool_names::KERMINAL_HOST_UPSERT_WITH_CREDENTIAL,
        &services,
        arguments,
        CancellationToken::new(),
    )
    .await;
    assert_ne!(
        result.is_error,
        Some(true),
        "updating no-auth host must not fail after writing: {:?}",
        result.structured_content
    );
    let body = result
        .structured_content
        .as_ref()
        .expect("structured result");
    let data = &body["data"];
    assert_eq!(data["hostId"], id.as_str());
    assert_eq!(data["authType"], "none");
    assert_eq!(data["credentialStatus"], "none");
    assert!(data["secretRef"].is_null());
    assert!(
        body["summary"]
            .as_str()
            .expect("summary")
            .contains("无认证")
    );
    let saved = repository.host(id.as_str()).expect("host persisted");
    assert_eq!(saved.name, "Updated No Auth");
    assert_eq!(saved.authentication_mode, HostAuthenticationMode::NoAuth);
    assert_eq!(saved.authentication, Some(SshAuthentication::NoAuth));
}

/// 密码主机省略 authType 时沿用既有 Vault 密码；显式传入新密码时更新为新的 Vault 引用。
/// @author kongweiguang
#[tokio::test]
async fn host_upsert_reuses_and_replaces_password_vault_source() {
    let old_ref =
        CredentialRef::new("credential:kerminal:ssh:password-existing:target:password:v1")
            .expect("valid password reference");
    let host = ssh_fixture_host(
        "password-existing",
        HostAuthenticationMode::Password,
        Some(SshAuthentication::Password {
            secret: old_ref.clone(),
        }),
    );
    let (repository, services, id) = fixture_for_host(host);
    let result = upsert(
        &services,
        json!({
            "id": id.as_str(),
            "name": "Reused Password",
            "host": "existing.example.invalid",
            "port": 22,
            "username": "user"
        }),
    )
    .await;
    assert_ne!(result.is_error, Some(true));
    let body = result
        .structured_content
        .as_ref()
        .expect("structured result");
    assert_eq!(body["data"]["authType"], "password");
    assert_eq!(body["data"]["credentialStatus"], "vault");
    assert_eq!(body["data"]["secretRef"], old_ref.as_str());
    assert!(
        body["summary"]
            .as_str()
            .expect("summary")
            .contains("encrypted vault")
    );
    let saved = repository
        .host(id.as_str())
        .expect("persisted password host");
    assert_eq!(
        saved.authentication,
        Some(SshAuthentication::Password {
            secret: old_ref.clone()
        })
    );

    let result = upsert(
        &services,
        json!({
            "id": id.as_str(),
            "name": "Replaced Password",
            "host": "existing.example.invalid",
            "port": 22,
            "username": "user",
            "authType": "password",
            "password": "replacement-password"
        }),
    )
    .await;
    assert_ne!(
        result.is_error,
        Some(true),
        "new password must save through vault"
    );
    let body = result
        .structured_content
        .as_ref()
        .expect("structured result");
    assert_eq!(body["data"]["authType"], "password");
    assert_eq!(body["data"]["credentialStatus"], "vault");
    let saved = repository
        .host(id.as_str())
        .expect("persisted replacement host");
    let Some(SshAuthentication::Password { secret }) = saved.authentication.as_ref() else {
        panic!("saved password host must retain password variant");
    };
    assert_ne!(secret, &old_ref);
    assert_eq!(body["data"]["secretRef"], secret.as_str());
}

/// 文件私钥主机省略 authType 时按真实文件来源回执，更新口令后仍不伪报 Vault。
/// @author kongweiguang
#[tokio::test]
async fn host_upsert_preserves_file_private_key_source() {
    let key_path = PathBuf::from("/home/tester/.ssh/id_ed25519");
    let host = ssh_fixture_host(
        "file-key-existing",
        HostAuthenticationMode::PrivateKey,
        Some(SshAuthentication::PrivateKey {
            path: Some(key_path.clone()),
            secret: None,
            passphrase: None,
        }),
    );
    let (repository, services, id) = fixture_for_host(host);
    let result = upsert(
        &services,
        json!({
            "id": id.as_str(),
            "name": "File Key Host",
            "host": "existing.example.invalid",
            "port": 22,
            "username": "user",
            "note": "kept file key"
        }),
    )
    .await;
    assert_ne!(result.is_error, Some(true));
    let body = result
        .structured_content
        .as_ref()
        .expect("structured result");
    assert_eq!(body["data"]["authType"], "privateKey");
    assert_eq!(body["data"]["credentialStatus"], "file");
    assert!(body["data"]["secretRef"].is_null());
    assert!(
        body["summary"]
            .as_str()
            .expect("summary")
            .contains("文件私钥")
    );
    let saved = repository
        .host(id.as_str())
        .expect("persisted file key host");
    assert!(matches!(
        saved.authentication.as_ref(),
        Some(SshAuthentication::PrivateKey {
            path: Some(path),
            secret: None,
            ..
        }) if path == &key_path
    ));

    let result = upsert(
        &services,
        json!({
            "id": id.as_str(),
            "name": "File Key With Passphrase",
            "host": "existing.example.invalid",
            "port": 22,
            "username": "user",
            "authType": "privateKey",
            "passphrase": "file-key-passphrase"
        }),
    )
    .await;
    assert_ne!(result.is_error, Some(true));
    let body = result
        .structured_content
        .as_ref()
        .expect("structured result");
    assert_eq!(body["data"]["credentialStatus"], "file");
    assert!(body["data"]["secretRef"].is_null());
    let saved = repository
        .host(id.as_str())
        .expect("persisted passphrase host");
    assert!(matches!(
        saved.authentication.as_ref(),
        Some(SshAuthentication::PrivateKey {
            path: Some(path),
            secret: None,
            passphrase: Some(_),
        }) if path == &key_path
    ));
}

/// Vault 私钥主机既可省略 authType 沿用旧引用，也可从无认证主机接收新私钥写入 Vault。
/// @author kongweiguang
#[tokio::test]
async fn host_upsert_reuses_and_writes_vault_private_key_source() {
    let old_ref =
        CredentialRef::new("credential:kerminal:ssh:vault-key-existing:target:private-key:v1")
            .expect("valid vault key reference");
    let host = ssh_fixture_host(
        "vault-key-existing",
        HostAuthenticationMode::PrivateKey,
        Some(SshAuthentication::PrivateKey {
            path: None,
            secret: Some(old_ref.clone()),
            passphrase: None,
        }),
    );
    let (repository, services, id) = fixture_for_host(host);
    let result = upsert(
        &services,
        json!({
            "id": id.as_str(),
            "name": "Vault Key Host",
            "host": "existing.example.invalid",
            "port": 22,
            "username": "user"
        }),
    )
    .await;
    assert_ne!(result.is_error, Some(true));
    let body = result
        .structured_content
        .as_ref()
        .expect("structured result");
    assert_eq!(body["data"]["authType"], "privateKey");
    assert_eq!(body["data"]["credentialStatus"], "vault");
    assert_eq!(body["data"]["secretRef"], old_ref.as_str());
    let saved = repository
        .host(id.as_str())
        .expect("persisted vault key host");
    assert_eq!(
        saved.authentication,
        Some(SshAuthentication::PrivateKey {
            path: None,
            secret: Some(old_ref),
            passphrase: None,
        })
    );

    let (_repository, services, id) = no_auth_fixture();
    let result = upsert(
        &services,
        json!({
            "id": id.as_str(),
            "name": "New Vault Key",
            "host": "noauth.example.invalid",
            "port": 22,
            "username": "anonymous",
            "authType": "privateKey",
            "privateKey": "-----BEGIN OPENSSH PRIVATE KEY-----\nfixture\n-----END OPENSSH PRIVATE KEY-----",
            "passphrase": "vault-key-passphrase"
        }),
    )
    .await;
    assert_ne!(
        result.is_error,
        Some(true),
        "new private key must save through vault"
    );
    let body = result
        .structured_content
        .as_ref()
        .expect("structured result");
    assert_eq!(body["data"]["authType"], "privateKey");
    assert_eq!(body["data"]["credentialStatus"], "vault");
    assert!(body["data"]["secretRef"].is_string());
    assert!(
        body["summary"]
            .as_str()
            .expect("summary")
            .contains("encrypted vault")
    );
}

/// Agent 主机省略 authType 时保留 Agent 模式，并回执无主机认证材料。
/// @author kongweiguang
#[tokio::test]
async fn host_upsert_preserves_agent_source() {
    let host = ssh_fixture_host(
        "agent-existing",
        HostAuthenticationMode::Agent,
        Some(SshAuthentication::Agent),
    );
    let (_repository, services, id) = fixture_for_host(host);
    let result = upsert(
        &services,
        json!({
            "id": id.as_str(),
            "name": "Agent Host",
            "host": "existing.example.invalid",
            "port": 22,
            "username": "user"
        }),
    )
    .await;
    assert_ne!(result.is_error, Some(true));
    let body = result
        .structured_content
        .as_ref()
        .expect("structured result");
    assert_eq!(body["data"]["authType"], "agent");
    assert_eq!(body["data"]["credentialStatus"], "agent");
    assert!(body["data"]["secretRef"].is_null());
    assert!(
        body["summary"]
            .as_str()
            .expect("summary")
            .contains("SSH Agent")
    );
}

/// 既有私钥模式缺少路径与 Vault 凭据时必须在保存前拒绝，不得产生伪成功回执或改写主机。
/// @author kongweiguang
#[tokio::test]
async fn host_upsert_rejects_incomplete_private_key_before_save() {
    let host = ssh_fixture_host(
        "incomplete-key-existing",
        HostAuthenticationMode::PrivateKey,
        Some(SshAuthentication::PrivateKey {
            path: None,
            secret: None,
            passphrase: None,
        }),
    );
    let (repository, services, id) = fixture_for_host(host);
    let before = repository.host(id.as_str()).expect("seed host");
    let result = upsert(
        &services,
        json!({
            "id": id.as_str(),
            "name": "Should Not Persist",
            "host": "existing.example.invalid",
            "port": 22,
            "username": "user"
        }),
    )
    .await;
    assert_eq!(result.is_error, Some(true));
    let body = result
        .structured_content
        .as_ref()
        .expect("structured error");
    assert_eq!(body["errorKind"], "invalid");
    let after = repository.host(id.as_str()).expect("host remains readable");
    assert_eq!(after.name, before.name);
    assert_eq!(after.revision, before.revision);
    assert_eq!(after.authentication, before.authentication);
}

/// 冻结输入契约仍拒绝显式 authType=none，且失败不会修改既有主机。
#[tokio::test]
async fn host_upsert_rejects_explicit_no_auth_auth_type_contract() {
    let (repository, services, id) = no_auth_fixture();
    let before = repository.host(id.as_str()).expect("seed host");
    let arguments: Map<String, Value> = serde_json::from_value(json!({
        "id": id.as_str(),
        "name": "Should Not Save",
        "host": "noauth.example.invalid",
        "port": 22,
        "username": "anonymous",
        "authType": "none"
    }))
    .expect("valid argument object");
    let result = crate::credentials_tools::dispatch(
        tool_names::KERMINAL_HOST_UPSERT_WITH_CREDENTIAL,
        &services,
        arguments,
        CancellationToken::new(),
    )
    .await;
    assert_eq!(result.is_error, Some(true));
    let body = result
        .structured_content
        .as_ref()
        .expect("structured error");
    assert_eq!(body["errorKind"], "invalid");
    assert_eq!(
        repository.host(id.as_str()).expect("host remains").name,
        before.name
    );
}

/// 断言 RDP 主机拒绝指定 authType 时，主机 revision、名称与 Vault 内容均保持原状。
async fn assert_rdp_rejects_auth_type(auth_type: &str) {
    let (repository, services, id, vault) = rdp_fixture();
    let before = repository.host(id.as_str()).expect("seed RDP host");
    let vault_before = vault.snapshot();
    let result = upsert(
        &services,
        json!({
            "id": id.as_str(),
            "name": "Should Not Persist",
            "host": "rdp.example.invalid",
            "port": 3389,
            "username": "user",
            "authType": auth_type,
            "password": "replacement-secret-must-not-write"
        }),
    )
    .await;
    assert_eq!(
        result.is_error,
        Some(true),
        "RDP authType {auth_type:?} must be rejected"
    );
    let body = result
        .structured_content
        .as_ref()
        .expect("structured error");
    assert_eq!(body["errorKind"], "invalid", "authType {auth_type:?}");
    let after = repository.host(id.as_str()).expect("host remains readable");
    assert_eq!(after.revision, before.revision, "authType {auth_type:?}");
    assert_eq!(after.name, before.name, "authType {auth_type:?}");
    assert_eq!(
        after.authentication_mode, before.authentication_mode,
        "authType {auth_type:?}"
    );
    assert_eq!(after.rdp_password, before.rdp_password);
    assert_eq!(vault.snapshot(), vault_before, "authType {auth_type:?}");
}

/// 既有 RDP 主机省略 protocol 并显式传入 authType=none 时必须在保存前拒绝，不能当作密码写入。
#[tokio::test]
async fn host_upsert_rejects_explicit_none_auth_type_for_existing_rdp_without_writes() {
    assert_rdp_rejects_auth_type("none").await;
}

/// 既有 RDP 主机对未知、带前后空格或混合大小写的 authType 同样拒绝且零写入。
#[tokio::test]
async fn host_upsert_rejects_unknown_or_padded_auth_type_for_existing_rdp_without_writes() {
    for auth_type in ["kerberos", " password ", " none ", "Password"] {
        assert_rdp_rejects_auth_type(auth_type).await;
    }
}

/// 既有私钥主机的路径为空白或含控制字符时，MCP 更新必须在保存前拒绝且不改写主机。
#[tokio::test]
async fn host_upsert_rejects_invalid_private_key_path_before_save() {
    for invalid_path in [
        "   ",
        "/home/tester/.ssh/id_\nkey",
        "/home/tester/.ssh/id_\u{0007}key",
    ] {
        let host = ssh_fixture_host(
            "invalid-path-existing",
            HostAuthenticationMode::PrivateKey,
            Some(SshAuthentication::PrivateKey {
                path: Some(PathBuf::from(invalid_path)),
                secret: None,
                passphrase: None,
            }),
        );
        let (repository, services, id) = fixture_for_host(host);
        let before = repository.host(id.as_str()).expect("seed host");
        let result = upsert(
            &services,
            json!({
                "id": id.as_str(),
                "name": "Should Not Persist",
                "host": "existing.example.invalid",
                "port": 22,
                "username": "user"
            }),
        )
        .await;
        assert_eq!(
            result.is_error,
            Some(true),
            "invalid private key path {invalid_path:?} must be rejected"
        );
        let body = result
            .structured_content
            .as_ref()
            .expect("structured error");
        assert_eq!(body["errorKind"], "invalid");
        let after = repository.host(id.as_str()).expect("host remains readable");
        assert_eq!(after.revision, before.revision);
        assert_eq!(after.name, before.name);
        assert_eq!(after.authentication, before.authentication);
    }
}
