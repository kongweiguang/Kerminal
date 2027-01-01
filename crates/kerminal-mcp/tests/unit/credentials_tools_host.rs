//! Regression for the MCP no-auth host catalog projection and updates omitting authType.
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

/// The MCP host catalog test needs only one usable session placeholder and never calls terminal
/// capabilities.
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

/// In-memory host repository supporting list, load, and CAS save, sufficient to cover the MCP
/// update of an existing NoAuth host.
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

/// The vault fake provides a sealed receipt only when saving a new password; the test never
/// touches real key files.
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
    /// Copy the current vault content snapshot, for rejection tests to confirm no implicit write or
    /// overwrite occurred.
    fn snapshot(&self) -> HashMap<String, String> {
        self.entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .iter()
            .map(|(reference, secret)| (reference.clone(), secret.as_str().to_owned()))
            .collect()
    }
}

/// Wrap the specified host and isolated vault into an in-memory repository and services, reused
/// by scenarios asserting zero vault changes.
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

/// Wrap the specified host into an in-memory repository and credential-bearing McpServices,
/// reused by each source-update scenario.
fn fixture_for_host(host: ManagedHost) -> (Arc<MemoryHosts>, McpServices, HostId) {
    fixture_for_host_with_vault(host, Arc::new(MemoryVault::default()))
}

/// Seed a host with an RDP password reference and an encrypted vault entry, covering the
/// zero-write assertion after auth-boundary rejection.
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

/// Build an SSH fixture host with the specified auth mode and material, reused by MCP update-path
/// tests.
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

/// Submit upsert arguments through the production MCP dispatch entry and assert the real result
/// uniformly.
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

/// Seed an explicit no-auth host and return the repository reference and credential-bearing
/// McpServices.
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

/// The catalog projects a no-auth host with authMode: "none" and exposes no credential reference
/// or private-key path.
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

/// Updating an existing NoAuth host while omitting authType keeps no-auth mode and outputs the
/// correct summary and credential status.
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

/// A password host omitting authType reuses the existing vault password; an explicit new password
/// updates to a new vault reference.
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

/// A file-key host omitting authType reports the real file source and still does not falsely claim
/// vault after updating the passphrase.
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

/// A vault-key host can either omit authType to reuse the old reference, or receive a new key from
/// a no-auth host to write into the vault.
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

/// An Agent host omitting authType keeps Agent mode and reports no host credential material.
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

/// When an existing private-key mode lacks both a path and a vault credential, it must be rejected
/// before saving, with no false-success receipt and no host rewrite.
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

/// The frozen input contract still rejects explicit authType=none, and a failure does not modify
/// the existing host.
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

/// Assert that when an RDP host rejects the specified authType, host revision, name, and vault
/// contents all remain unchanged.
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

/// An existing RDP host omitting protocol and explicitly passing authType=none must be rejected
/// before saving, not written as a password.
#[tokio::test]
async fn host_upsert_rejects_explicit_none_auth_type_for_existing_rdp_without_writes() {
    assert_rdp_rejects_auth_type("none").await;
}

/// An existing RDP host likewise rejects unknown, padded, or mixed-case authType with zero writes.
#[tokio::test]
async fn host_upsert_rejects_unknown_or_padded_auth_type_for_existing_rdp_without_writes() {
    for auth_type in ["kerberos", " password ", " none ", "Password"] {
        assert_rdp_rejects_auth_type(auth_type).await;
    }
}

/// When an existing private-key host path is blank or contains control characters, the MCP update
/// must reject before saving without rewriting the host.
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
