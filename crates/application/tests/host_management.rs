//! The CAS, unknown results, and concurrent regression tests are stored in a combination of hosts and vaults.
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::{
        credentials::{
            CredentialService, CredentialVaultRepository, CredentialVaultSaveMetadata, SecretValue,
        },
        host_types::{HostConfigurationCatalog, PluginHost, PluginHostService},
        management::{
            CredentialCleanupStatus, HostAuthenticationMode, HostCredentialChange,
            HostCredentialSlot, HostDocumentRevision, HostDraft, HostGroup,
            HostGroupDeletionReceipt, HostGroupDraft, HostGroupSnapshot, HostManagementRepository,
            HostManagementService, HostRouteSettings, HostSftpOptions, ManagedHost,
            ManagedJumpHost, RdpDisplayOptions, RecoverableHostSaveOutcome,
        },
    },
    plugins::PluginRegistry,
};
use kerminal_domain::{
    connections::{
        CredentialRef, HostEndpoint, ProxyProfile, ProxyProtocol, RemoteProtocol,
        SshAuthentication,
        credentials::{CredentialKind, CredentialMaterial, CredentialReference, CredentialScope},
    },
    identity::HostId,
    preferences::ConfigRevision,
};
use tokio::sync::{Barrier, Mutex};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

#[derive(Clone, Copy)]
enum SaveDisposition {
    Commit,
    KnownFailure,
    UnknownFailure,
    UnknownWithoutCommit,
    InitiallyReadOnly,
    ReadOnlyAfterPreflight,
}

struct HostState {
    hosts: HashMap<String, ManagedHost>,
    groups: Vec<HostGroup>,
    group_revision: Option<ConfigRevision>,
    disposition: SaveDisposition,
    next_revision: u64,
    read_only: bool,
    bump_host_before_group_delete: bool,
}

#[derive(Clone)]
struct MemoryHosts {
    state: Arc<Mutex<HostState>>,
    save_barrier: Option<Arc<Barrier>>,
}

impl MemoryHosts {
    /// Use a controllable memory storage for CAS results to avoid these use cases relying on file systems or actual configuration directories.
    fn new(host: ManagedHost, disposition: SaveDisposition) -> Self {
        Self {
            state: Arc::new(Mutex::new(HostState {
                hosts: HashMap::from([(host.id.as_str().to_owned(), host)]),
                groups: Vec::new(),
                group_revision: None,
                disposition,
                next_revision: 2,
                read_only: matches!(disposition, SaveDisposition::InitiallyReadOnly),
                bump_host_before_group_delete: false,
            })),
            save_barrier: None,
        }
    }

    /// Initialize the isolated testing repository using the complete directory structure. The revision constructor processes the summary text that indicates ownership of the resource.
    fn with_directory(hosts: Vec<ManagedHost>, groups: Vec<HostGroup>) -> Self {
        let hosts = hosts
            .into_iter()
            .map(|host| (host.id.as_str().to_owned(), host))
            .collect();
        Self {
            state: Arc::new(Mutex::new(HostState {
                hosts,
                group_revision: (!groups.is_empty())
                    .then(|| ConfigRevision::from_sha256("groups-revision-1".to_owned())),
                groups,
                disposition: SaveDisposition::Commit,
                next_revision: 2,
                read_only: false,
                bump_host_before_group_delete: false,
            })),
            save_barrier: None,
        }
    }
}

#[async_trait]
impl HostManagementRepository for MemoryHosts {
    /// The current read/write permissions for storage sharing are simulated. Ultimately, the final write operations will still be independently reviewed by save_host.
    async fn ensure_host_writable(&self) -> AppResult<()> {
        if self.state.lock().await.read_only {
            return Err(AppError::configuration_corrupt("主机配置需要先恢复"));
        }
        Ok(())
    }

    /// Return to the full test directory, where all host references can be verified before cleaning up at the application layer.
    async fn list_hosts(&self) -> AppResult<Arc<[ManagedHost]>> {
        Ok(self
            .state
            .lock()
            .await
            .hosts
            .values()
            .cloned()
            .collect::<Vec<_>>()
            .into())
    }

    /// Return an editable snapshot based on the stable ID. Do not generate default values for non-existent entries.
    async fn load_host(&self, host_id: &HostId) -> AppResult<Option<ManagedHost>> {
        Ok(self.state.lock().await.hosts.get(host_id.as_str()).cloned())
    }

    /// Simulate CAS, secondary recovery states of the gate, as well as unknown results before and after submission in the memory storage.
    ///
    /// @author kongweiguang
    async fn save_host(
        &self,
        host_id: HostId,
        draft: HostDraft,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<ManagedHost> {
        if let Some(barrier) = &self.save_barrier {
            barrier.wait().await;
        }
        let mut state = self.state.lock().await;
        if matches!(state.disposition, SaveDisposition::ReadOnlyAfterPreflight) {
            state.read_only = true;
        }
        if state.read_only {
            return Err(AppError::configuration_corrupt("主机配置需要先恢复"));
        }
        if matches!(state.disposition, SaveDisposition::KnownFailure) {
            return Err(AppError::conflict("测试中模拟的确定 CAS 冲突"));
        }
        let existing = state.hosts.get(host_id.as_str());
        match (expected_revision.as_ref(), existing) {
            (Some(expected), Some(current)) if expected == &current.revision => {}
            (None, None) => {}
            _ => return Err(AppError::conflict("测试中模拟的过期 CAS")),
        }
        if matches!(state.disposition, SaveDisposition::UnknownWithoutCommit) {
            return Err(AppError::outcome_unknown("测试中模拟的未提交未知结果"));
        }
        let revision = ConfigRevision::from_sha256(format!("revision-{}", state.next_revision));
        state.next_revision += 1;
        let host = host_from_draft(draft, host_id, revision);
        state
            .hosts
            .insert(host.id.as_str().to_owned(), host.clone());
        if matches!(state.disposition, SaveDisposition::UnknownFailure) {
            return Err(AppError::outcome_unknown("测试中模拟的未知提交结果"));
        }
        Ok(host)
    }

    /// The memory host was deleted after comparison using the “revision” method. Unknown results indicate that the submission was attempted, but any confirmation emails were lost.
    async fn delete_host(
        &self,
        host_id: &HostId,
        expected_revision: &ConfigRevision,
    ) -> AppResult<ManagedHost> {
        let mut state = self.state.lock().await;
        if state.read_only {
            return Err(AppError::configuration_corrupt("主机配置需要先恢复"));
        }
        let existing = state
            .hosts
            .get(host_id.as_str())
            .ok_or_else(|| AppError::not_found("主机不存在"))?;
        if &existing.revision != expected_revision {
            return Err(AppError::conflict("主机已变化，请刷新后再删除"));
        }
        if matches!(state.disposition, SaveDisposition::KnownFailure) {
            return Err(AppError::conflict("模拟的确定删除失败"));
        }
        let deleted = state
            .hosts
            .remove(host_id.as_str())
            .ok_or_else(|| AppError::not_found("主机不存在"))?;
        if matches!(state.disposition, SaveDisposition::UnknownFailure) {
            return Err(AppError::outcome_unknown("模拟的未知删除结果"));
        }
        Ok(deleted)
    }

    /// Return the entire grouped snapshot and revisions from the fixture.
    async fn load_groups(&self) -> AppResult<HostGroupSnapshot> {
        let state = self.state.lock().await;
        Ok(HostGroupSnapshot {
            groups: state.groups.clone(),
            revision: state.group_revision.clone(),
        })
    }

    /// The current use case does not create any groups. Any accidental calls will result in an explicit failure, to prevent the test fixture from masking incorrect behaviors.
    async fn save_group(
        &self,
        _draft: HostGroupDraft,
        _expected_revision: Option<ConfigRevision>,
    ) -> AppResult<HostGroupSnapshot> {
        Err(AppError::unsupported("当前测试用例不覆盖分组编辑"))
    }

    /// After checking all host revisions under the same memory lock, the members of the group are migrated, and the group is then deleted.
    /// @author kongweiguang
    async fn delete_group_and_reassign(
        &self,
        group_id: String,
        destination_group_id: Option<String>,
        expected_group_revision: ConfigRevision,
        mut expected_hosts: Vec<HostDocumentRevision>,
    ) -> AppResult<HostGroupDeletionReceipt> {
        let mut state = self.state.lock().await;
        if state.read_only {
            return Err(AppError::configuration_corrupt("主机配置需要先恢复"));
        }
        if state.group_revision.as_ref() != Some(&expected_group_revision) {
            return Err(AppError::conflict("主机分组已变化，请刷新后再删除"));
        }
        if !state.groups.iter().any(|group| group.id == group_id) {
            return Err(AppError::not_found("主机分组不存在"));
        }
        if destination_group_id
            .as_ref()
            .is_some_and(|destination| !state.groups.iter().any(|group| &group.id == destination))
        {
            return Err(AppError::not_found("目标分组不存在"));
        }
        expected_hosts.sort_by(|left, right| left.host_id.as_str().cmp(right.host_id.as_str()));
        if state.bump_host_before_group_delete
            && let Some(host) = state.hosts.values_mut().next()
        {
            host.revision = ConfigRevision::from_sha256("raced-host-revision".to_owned());
        }
        let mut actual_hosts = state
            .hosts
            .values()
            .map(|host| HostDocumentRevision {
                host_id: host.id.clone(),
                revision: host.revision.clone(),
            })
            .collect::<Vec<_>>();
        actual_hosts.sort_by(|left, right| left.host_id.as_str().cmp(right.host_id.as_str()));
        if expected_hosts != actual_hosts {
            return Err(AppError::conflict("主机目录已变化，请刷新后再删除分组"));
        }
        let mut reassigned_hosts = 0;
        for host in state.hosts.values_mut() {
            if host.group_id.as_deref() == Some(group_id.as_str()) {
                host.group_id = destination_group_id.clone();
                reassigned_hosts += 1;
            }
        }
        state.groups.retain(|group| group.id != group_id);
        let revision_number = state.next_revision;
        state.next_revision += 1;
        let revision = ConfigRevision::from_sha256(format!("groups-revision-{revision_number}"));
        state.group_revision = Some(revision.clone());
        Ok(HostGroupDeletionReceipt {
            groups: HostGroupSnapshot {
                groups: state.groups.clone(),
                revision: Some(revision),
            },
            reassigned_hosts,
        })
    }
}

#[derive(Default)]
struct MemoryVault(
    Mutex<HashMap<String, Zeroizing<String>>>,
    AtomicUsize,
    AtomicUsize,
    AtomicUsize,
);

#[async_trait]
impl CredentialVaultRepository for MemoryVault {
    /// Simulates persistent storage of sealed entries. After writing, an `OutcomeUnknown` value can be injected into the entry; only the zeroized secrets are saved.
    ///
    /// @author kongweiguang
    async fn save(
        &self,
        reference: CredentialReference,
        secret: Zeroizing<String>,
    ) -> AppResult<CredentialVaultSaveMetadata> {
        self.1.fetch_add(1, Ordering::SeqCst);
        let reference_text = reference.reference().as_str().to_owned();
        let kind = reference.kind().as_str().to_owned();
        self.0.lock().await.insert(reference_text.clone(), secret);
        let unknown_countdown = self.3.load(Ordering::SeqCst);
        if unknown_countdown > 0 && self.3.fetch_sub(1, Ordering::SeqCst) == 1 {
            return Err(AppError::outcome_unknown("测试中模拟的 Vault 保存结果未知"));
        }
        Ok(CredentialVaultSaveMetadata {
            entry_id: reference_text,
            kind,
            key_id: "test-key".to_owned(),
            updated_at: "2026-10-16T00:00:00Z".to_owned(),
        })
    }

    /// Check whether there are any opaque references in the vault. Do not return or copy the plaintext secrets.
    async fn contains(&self, reference: &CredentialRef) -> AppResult<bool> {
        Ok(self.0.lock().await.contains_key(reference.as_str()))
    }

    /// Delete the specified vault entry; return false if it does not exist, while maintaining idempotence. It can be used to inject a verification mechanism for failed deletions, thereby allowing recovery of the gate.
    ///
    /// @author kongweiguang
    async fn remove(&self, reference: &CredentialRef) -> AppResult<bool> {
        if self.2.load(Ordering::SeqCst) > 0 {
            self.2.fetch_sub(1, Ordering::SeqCst);
            return Err(AppError::infrastructure("测试中模拟的凭据删除失败"));
        }
        Ok(self.0.lock().await.remove(reference.as_str()).is_some())
    }
}

/// Create a snapshot of the password-protected host using the stable target reference of the older host schema.
///
/// @author kongweiguang
fn password_host() -> ManagedHost {
    let id = HostId::new();
    ManagedHost {
        id: id.clone(),
        group_id: None,
        name: "test host".to_owned(),
        note: None,
        protocol: RemoteProtocol::Ssh,
        endpoint: HostEndpoint {
            host: "127.0.0.1".to_owned(),
            port: 22,
            username: "tester".to_owned(),
        },
        authentication: Some(SshAuthentication::Password {
            secret: old_password_reference(&id),
        }),
        authentication_mode: HostAuthenticationMode::Password,
        rdp_password: None,
        route: HostRouteSettings::default(),
        serial: None,
        tags: Vec::new(),
        sort_order: 0,
        connect_timeout_ms: 30_000,
        keepalive_interval_ms: Some(60_000),
        terminal_options: Default::default(),
        sftp_options: Default::default(),
        rdp_display: Default::default(),
        created_at: "1".to_owned(),
        updated_at: "1".to_owned(),
        revision: ConfigRevision::from_sha256("revision-1".to_owned()),
    }
}

/// Establish explicit revision-based grouping fixtures to ensure that members of migration use cases are properly identified during deletion processes.
fn host_group(id: &str, name: &str, sort_order: i64) -> HostGroup {
    HostGroup {
        id: id.to_owned(),
        name: name.to_owned(),
        sort_order,
        created_at: "1".to_owned(),
        updated_at: "1".to_owned(),
    }
}

/// Created a reference to the existing schema-v2 target password. This ensures that the new password will not overwrite any existing entries.
fn old_password_reference(host_id: &HostId) -> CredentialRef {
    let reference = CredentialReference::new(
        CredentialKind::parse("ssh-host").expect("valid kind"),
        host_id.clone(),
        CredentialScope::target(),
        CredentialMaterial::Password,
    )
    .expect("valid reference");
    reference.reference().clone()
}

/// The existing typed reference used to generate the proxy password ensures that the encrypted proxy password does not share the same kind/scope as the target SSH password.
fn old_proxy_password_reference(host_id: &HostId) -> CredentialRef {
    CredentialReference::new(
        CredentialKind::parse("proxy-host").expect("valid proxy kind"),
        host_id.clone(),
        CredentialScope::parse("proxy-legacy").expect("valid proxy scope"),
        CredentialMaterial::Password,
    )
    .expect("valid proxy reference")
    .reference()
    .clone()
}

/// An SSH host with the saved proxy password has been created. The target authentication credentials remain independent of the host.
fn proxy_password_host() -> (ManagedHost, CredentialRef) {
    let mut host = password_host();
    let proxy_reference = old_proxy_password_reference(&host.id);
    host.route.proxy = Some(ProxyProfile {
        protocol: ProxyProtocol::Socks5,
        endpoint: HostEndpoint {
            host: "127.0.0.2".to_owned(),
            port: 1080,
            username: "proxy-user".to_owned(),
        },
        password: Some(proxy_reference.clone()),
    });
    (host, proxy_reference)
}

/// Convert the application draft into a snapshot, keeping the time field stable so that testing can focus only on business-related fields.
///
/// @author kongweiguang
fn host_from_draft(draft: HostDraft, id: HostId, revision: ConfigRevision) -> ManagedHost {
    ManagedHost {
        id,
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
    }
}

/// It’s possible to create a draft from the test baseline. Keep using the old credentials until the replacement is successfully submitted via CAS.
///
/// @author kongweiguang
fn draft_for(host: &ManagedHost, name: &str) -> HostDraft {
    HostDraft {
        id: Some(host.id.clone()),
        group_id: host.group_id.clone(),
        name: name.to_owned(),
        note: host.note.clone(),
        protocol: host.protocol,
        endpoint: host.endpoint.clone(),
        authentication: host.authentication.clone(),
        authentication_mode: host.authentication_mode,
        rdp_password: host.rdp_password.clone(),
        route: host.route.clone(),
        serial: host.serial.clone(),
        tags: host.tags.clone(),
        sort_order: host.sort_order,
        connect_timeout_ms: host.connect_timeout_ms,
        keepalive_interval_ms: host.keepalive_interval_ms,
        terminal_options: host.terminal_options.clone(),
        sftp_options: host.sftp_options.clone(),
        rdp_display: host.rdp_display.clone(),
    }
}

/// Create and save the service along with the vault fake; reset the count after pre-setting the old entry, only counting the side effects of this use case.
async fn fixture(
    disposition: SaveDisposition,
    barrier: Option<Arc<Barrier>>,
) -> (HostManagementService, ManagedHost, Arc<MemoryVault>) {
    let host = password_host();
    let mut repository = MemoryHosts::new(host.clone(), disposition);
    repository.save_barrier = barrier;
    let vault = Arc::new(MemoryVault::default());
    let old_reference =
        CredentialReference::parse(old_password_reference(&host.id)).expect("valid ref");
    vault
        .save(old_reference, Zeroizing::new("old secret".to_owned()))
        .await
        .expect("seed legacy credential");
    vault.1.store(0, Ordering::SeqCst);
    let credentials = CredentialService::new(vault.clone());
    (
        HostManagementService::with_credentials(Arc::new(repository), credentials),
        host,
        vault,
    )
}

/// When the ability to close the SSH file is disabled, any invalid hidden values will be discarded. This ensures that irrelevant fields cannot prevent the host from saving data.
/// @author kongweiguang
#[tokio::test]
async fn disabled_ssh_sftp_settings_do_not_block_save_and_normalize() {
    let host = password_host();
    let service = HostManagementService::new(Arc::new(MemoryHosts::new(
        host.clone(),
        SaveDisposition::Commit,
    )));
    let mut draft = draft_for(&host, "ssh without sftp");
    draft.sftp_options = HostSftpOptions {
        enabled: false,
        local_start_directory: Some(PathBuf::from("relative/path")),
        remote_start_directory: Some("relative/path".to_owned()),
        concurrency: Some(99),
        ..host.sftp_options.clone()
    };

    let saved = service
        .save_host(draft, Some(host.revision.clone()))
        .await
        .expect("disabled SFTP draft fields are not validated");

    assert!(!saved.sftp_options.enabled);
    assert!(saved.sftp_options.local_start_directory.is_none());
    assert!(saved.sftp_options.remote_start_directory.is_none());
    assert!(saved.sftp_options.concurrency.is_none());
}

/// Full-screen mode ignores any temporary size settings and clears them completely, preventing the saving of window sizes that cannot be redone or that may change unexpectedly in the future.
/// @author kongweiguang
#[tokio::test]
async fn fullscreen_rdp_ignores_and_clears_invalid_window_dimensions() {
    let host = password_host();
    let service = HostManagementService::new(Arc::new(MemoryHosts::new(
        host.clone(),
        SaveDisposition::Commit,
    )));
    let mut draft = draft_for(&host, "fullscreen rdp");
    draft.protocol = RemoteProtocol::Rdp;
    draft.endpoint.port = 3389;
    draft.authentication = None;
    draft.rdp_display = RdpDisplayOptions {
        fullscreen: true,
        width: Some(1),
        height: Some(1),
        ..RdpDisplayOptions::default()
    };

    let saved = service
        .save_host(draft, Some(host.revision.clone()))
        .await
        .expect("fullscreen ignores inactive custom dimensions");

    assert!(saved.rdp_display.fullscreen);
    assert!(saved.rdp_display.width.is_none());
    assert!(saved.rdp_display.height.is_none());
}

/// Non-RDP hosts can ignore those illegal draft files located in hidden shared directories. After normalization, such files can be stored securely and permanently.
/// @author kongweiguang
#[tokio::test]
async fn rdp_invalid_hidden_options_do_not_block_other_protocols() {
    let host = password_host();
    let service = HostManagementService::new(Arc::new(MemoryHosts::new(
        host.clone(),
        SaveDisposition::Commit,
    )));
    let mut draft = draft_for(&host, "SSH with stale RDP draft");
    draft.rdp_display.shared_folders.push(
        kerminal_application::connections::management::RdpSharedFolder {
            name: "invalid/name".into(),
            path: "relative".into(),
            read_only: false,
        },
    );
    let saved = service
        .save_host(draft, Some(host.revision.clone()))
        .await
        .expect("inactive RDP options are cleared");
    assert_eq!(saved.rdp_display, RdpDisplayOptions::default());
}

/// The RDP full screen mode also requires that invalid shared directories be rejected. It’s important to avoid misclassifying errors related to directories as errors related to hidden files.
/// @author kongweiguang
#[tokio::test]
async fn rdp_fullscreen_still_validates_shared_folders() {
    let host = password_host();
    let service = HostManagementService::new(Arc::new(MemoryHosts::new(
        host.clone(),
        SaveDisposition::Commit,
    )));
    let mut draft = draft_for(&host, "RDP shared folder");
    draft.protocol = RemoteProtocol::Rdp;
    draft.endpoint.port = 3389;
    draft.authentication = None;
    draft.rdp_display.shared_folders.push(
        kerminal_application::connections::management::RdpSharedFolder {
            name: "invalid/name".into(),
            path: "relative".into(),
            read_only: false,
        },
    );
    assert!(
        service
            .save_host(draft, Some(host.revision.clone()))
            .await
            .is_err()
    );
}

/// Even if the independent SFTP configuration comes from an outdated or incorrect setting, explicit saving still ensures that necessary files are restored.
/// @author kongweiguang
#[tokio::test]
async fn sftp_only_host_is_enabled_after_explicit_save() {
    let host = password_host();
    let service = HostManagementService::new(Arc::new(MemoryHosts::new(
        host.clone(),
        SaveDisposition::Commit,
    )));
    let mut draft = draft_for(&host, "standalone sftp");
    draft.protocol = RemoteProtocol::Sftp;
    draft.endpoint.port = 22;
    draft.sftp_options.enabled = false;

    let saved = service
        .save_host(draft, Some(host.revision.clone()))
        .await
        .expect("SFTP-only host remains valid when normalizing legacy state");

    assert!(saved.sftp_options.enabled);
}

/// Create an isolated vault that contains both the target password and the proxy password. This ensures that the cleanup only affects those references that have been replaced.
async fn proxy_fixture(
    disposition: SaveDisposition,
) -> (
    HostManagementService,
    ManagedHost,
    CredentialRef,
    Arc<MemoryVault>,
) {
    let (host, proxy_reference) = proxy_password_host();
    let repository = MemoryHosts::new(host.clone(), disposition);
    let vault = Arc::new(MemoryVault::default());
    for reference in [old_password_reference(&host.id), proxy_reference.clone()] {
        vault
            .save(
                CredentialReference::parse(reference).expect("valid seeded reference"),
                Zeroizing::new("old secret".to_owned()),
            )
            .await
            .expect("seed existing credential");
    }
    vault.1.store(0, Ordering::SeqCst);
    let credentials = CredentialService::new(vault.clone());
    (
        HostManagementService::with_credentials(Arc::new(repository), credentials),
        host,
        proxy_reference,
        vault,
    )
}

/// Successfully replaced the existing scope with the new one. The old reference will be deleted only after the host CAS has been updated.
#[tokio::test]
async fn successful_update_publishes_unique_reference_then_cleans_old_entry() {
    let (service, host, vault) = fixture(SaveDisposition::Commit, None).await;
    let old = old_password_reference(&host.id);
    let receipt = service
        .save_host_with_credentials(
            draft_for(&host, "updated host"),
            Some(host.revision.clone()),
            vec![HostCredentialChange::Replace {
                slot: HostCredentialSlot::TargetPassword,
                secret: SecretValue::new("new secret".to_owned()),
            }],
            CancellationToken::new(),
        )
        .await
        .expect("host CAS succeeds");
    let new = receipt.credentials[0].reference.clone();
    let parsed = CredentialReference::parse(new.clone()).expect("new ref parses");

    assert_ne!(new, old);
    assert!(parsed.scope().as_str().starts_with("target-"));
    assert_eq!(receipt.cleanup, CredentialCleanupStatus::Complete);
    assert!(!vault.contains(&old).await.expect("check old ref"));
    assert!(vault.contains(&new).await.expect("check new ref"));
}

/// The read-only recovery state prevents the saving of any new credentials until they are properly sealed. The original host and old vault entries remain intact.
#[tokio::test]
async fn read_only_recovery_blocks_before_vault_write() {
    let (service, host, vault) = fixture(SaveDisposition::InitiallyReadOnly, None).await;
    let old = old_password_reference(&host.id);
    let result = service
        .save_host_with_credentials(
            draft_for(&host, "blocked host"),
            Some(host.revision.clone()),
            vec![HostCredentialChange::Replace {
                slot: HostCredentialSlot::TargetPassword,
                secret: SecretValue::new("must not be saved".to_owned()),
            }],
            CancellationToken::new(),
        )
        .await;

    assert!(matches!(result, Err(AppError::ConfigurationCorrupt { .. })));
    assert_eq!(vault.1.load(Ordering::SeqCst), 0);
    assert_eq!(vault.0.lock().await.len(), 1);
    assert!(vault.contains(&old).await.expect("old entry remains"));
}

/// Even if the state changes after the preflight operation, the CAS write lock will still be applied to block the host file, and any unique new references will be cleared.
#[tokio::test]
async fn recovery_mode_change_after_preflight_cleans_only_new_credential() {
    let (service, host, vault) = fixture(SaveDisposition::ReadOnlyAfterPreflight, None).await;
    let old = old_password_reference(&host.id);
    let result = service
        .save_host_with_credentials(
            draft_for(&host, "raced read-only host"),
            Some(host.revision.clone()),
            vec![HostCredentialChange::Replace {
                slot: HostCredentialSlot::TargetPassword,
                secret: SecretValue::new("race secret".to_owned()),
            }],
            CancellationToken::new(),
        )
        .await;

    assert!(matches!(result, Err(AppError::ConfigurationCorrupt { .. })));
    assert_eq!(vault.1.load(Ordering::SeqCst), 1);
    assert_eq!(vault.0.lock().await.len(), 1);
    assert!(vault.contains(&old).await.expect("old entry remains"));
}

/// Confirm that if the CAS fails, only the newly created and unpublished entries will be reclaimed, while the original host credentials remain unchanged.
#[tokio::test]
async fn known_cas_failure_cleans_only_the_unpublished_replacement() {
    let (service, host, vault) = fixture(SaveDisposition::KnownFailure, None).await;
    let old = old_password_reference(&host.id);
    let result = service
        .save_host_with_credentials(
            draft_for(&host, "uncommitted host"),
            Some(host.revision.clone()),
            vec![HostCredentialChange::Replace {
                slot: HostCredentialSlot::TargetPassword,
                secret: SecretValue::new("uncommitted secret".to_owned()),
            }],
            CancellationToken::new(),
        )
        .await;

    assert!(matches!(result, Err(AppError::Conflict { .. })));
    assert!(vault.contains(&old).await.expect("old entry remains"));
    assert_eq!(vault.0.lock().await.len(), 1);
}

/// For unknown submission results, it is necessary to retain both the old and new entries. It is prohibited for the application layer to make assumptions about whether a rollback is needed based on a single failure.
#[tokio::test]
async fn unknown_commit_retains_both_old_and_new_entries() {
    let (service, host, vault) = fixture(SaveDisposition::UnknownFailure, None).await;
    let old = old_password_reference(&host.id);
    let result = service
        .save_host_with_credentials(
            draft_for(&host, "uncertain host"),
            Some(host.revision.clone()),
            vec![HostCredentialChange::Replace {
                slot: HostCredentialSlot::TargetPassword,
                secret: SecretValue::new("uncertain secret".to_owned()),
            }],
            CancellationToken::new(),
        )
        .await;

    assert!(matches!(result, Err(AppError::OutcomeUnknown { .. })));
    assert!(vault.contains(&old).await.expect("old entry remains"));
    assert_eq!(vault.0.lock().await.len(), 2);
    let reloaded = service
        .load_host(&host.id)
        .await
        .expect("host can be reread after unknown commit")
        .expect("host still exists");
    let new = match reloaded.authentication {
        Some(SshAuthentication::Password { secret }) => secret,
        _ => panic!("unknown update rereads the committed password reference"),
    };
    assert_ne!(new, old);
    assert!(
        vault
            .contains(&new)
            .await
            .expect("reloaded new entry remains")
    );
}

/// When an entry is unknown but has actually been submitted, an explicit read-back operation will be performed to clean up those old entries that are no longer referenced. Meanwhile, the entries still referenced by the new host will remain intact.
///
/// @author kongweiguang
#[tokio::test]
async fn recovery_after_unknown_commit_cleans_old_and_preserves_published_new_reference() {
    let (service, host, vault) = fixture(SaveDisposition::UnknownFailure, None).await;
    let old = old_password_reference(&host.id);
    let recovery = match service
        .save_host_with_credentials_recoverable(
            draft_for(&host, "unknown committed host"),
            Some(host.revision.clone()),
            vec![HostCredentialChange::Replace {
                slot: HostCredentialSlot::TargetPassword,
                secret: SecretValue::new("replacement secret".to_owned()),
            }],
            CancellationToken::new(),
        )
        .await
        .expect("recoverable save preserves the unknown result")
    {
        RecoverableHostSaveOutcome::OutcomeUnknown { error, recovery } => {
            assert_eq!(
                error.public_code(),
                kerminal_application::PublicErrorCode::OutcomeUnknown
            );
            recovery
        }
        RecoverableHostSaveOutcome::Saved(_) => panic!("fixture must return an unknown commit"),
    };

    assert_eq!(recovery.host_id(), &host.id);
    assert_eq!(recovery.baseline_revision(), Some(&host.revision));
    let reloaded = service
        .load_host(recovery.host_id())
        .await
        .expect("host readback succeeds")
        .expect("committed host exists");
    let new = match reloaded.authentication {
        Some(SshAuthentication::Password { secret }) => secret,
        _ => panic!("unknown commit publishes the replacement reference"),
    };
    assert!(!format!("{recovery:?}").contains(new.as_str()));

    let cleanup = service
        .recover_unknown_host_save(&recovery)
        .await
        .expect("explicit readback permits candidate cleanup");
    assert_eq!(cleanup, CredentialCleanupStatus::Complete);
    assert!(!vault.contains(&old).await.expect("check old reference"));
    assert!(
        vault
            .contains(&new)
            .await
            .expect("published ref is retained")
    );
    assert_eq!(vault.0.lock().await.len(), 1);
}

/// When the response to the second save operation fails to be returned, the recovery token includes two new references: those that have been returned and those that are estimated to be valid. The old host reference is also retained.
///
/// @author kongweiguang
#[tokio::test]
async fn recovery_after_unknown_vault_save_removes_only_new_unreferenced_candidates() {
    let (service, host, old_proxy, vault) = proxy_fixture(SaveDisposition::Commit).await;
    let old_target = old_password_reference(&host.id);
    vault.3.store(2, Ordering::SeqCst);

    let recovery = match service
        .save_host_with_credentials_recoverable(
            draft_for(&host, "unknown vault save"),
            Some(host.revision.clone()),
            vec![
                HostCredentialChange::Replace {
                    slot: HostCredentialSlot::TargetPassword,
                    secret: SecretValue::new("target replacement".to_owned()),
                },
                HostCredentialChange::Replace {
                    slot: HostCredentialSlot::ProxyPassword,
                    secret: SecretValue::new("proxy replacement".to_owned()),
                },
            ],
            CancellationToken::new(),
        )
        .await
        .expect("Vault unknown result is represented by a recovery token")
    {
        RecoverableHostSaveOutcome::OutcomeUnknown { error, recovery } => {
            assert_eq!(
                error.public_code(),
                kerminal_application::PublicErrorCode::OutcomeUnknown
            );
            recovery
        }
        RecoverableHostSaveOutcome::Saved(_) => panic!("fixture injects an unknown Vault result"),
    };

    let reloaded = service
        .load_host(recovery.host_id())
        .await
        .expect("host readback succeeds")
        .expect("baseline host remains because host CAS was not reached");
    assert_eq!(reloaded.revision, host.revision);
    let new_references = vault
        .0
        .lock()
        .await
        .keys()
        .filter(|reference| {
            reference.as_str() != old_target.as_str() && reference.as_str() != old_proxy.as_str()
        })
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(new_references.len(), 2);
    let debug = format!("{recovery:?}");
    assert!(
        new_references
            .iter()
            .all(|reference| !debug.contains(reference))
    );

    let cleanup = service
        .recover_unknown_host_save(&recovery)
        .await
        .expect("explicit readback permits idempotent Vault cleanup");
    assert_eq!(cleanup, CredentialCleanupStatus::Complete);
    assert!(
        vault
            .contains(&old_target)
            .await
            .expect("old target remains referenced")
    );
    assert!(
        vault
            .contains(&old_proxy)
            .await
            .expect("old proxy remains referenced")
    );
    for reference in new_references {
        let reference = CredentialRef::new(reference).expect("candidate ref is valid");
        assert!(
            !vault
                .contains(&reference)
                .await
                .expect("check removed candidate")
        );
    }
    assert_eq!(vault.0.lock().await.len(), 2);
}

/// When it is unknown but not yet submitted, only the new references are reclaimed. If the deletion fails once, it will be set to “Deferred”. Retrying after retaining the token can complete the process without affecting the old references.
///
/// @author kongweiguang
#[tokio::test]
async fn recovery_after_unknown_uncommitted_save_is_deferred_and_retryable() {
    let (service, host, vault) = fixture(SaveDisposition::UnknownWithoutCommit, None).await;
    let old = old_password_reference(&host.id);
    let recovery = match service
        .save_host_with_credentials_recoverable(
            draft_for(&host, "unknown uncommitted host"),
            Some(host.revision.clone()),
            vec![HostCredentialChange::Replace {
                slot: HostCredentialSlot::TargetPassword,
                secret: SecretValue::new("unpublished secret".to_owned()),
            }],
            CancellationToken::new(),
        )
        .await
        .expect("recoverable save preserves the unknown result")
    {
        RecoverableHostSaveOutcome::OutcomeUnknown { error, recovery } => {
            assert_eq!(
                error.public_code(),
                kerminal_application::PublicErrorCode::OutcomeUnknown
            );
            recovery
        }
        RecoverableHostSaveOutcome::Saved(_) => panic!("fixture must return an unknown result"),
    };

    let reloaded = service
        .load_host(recovery.host_id())
        .await
        .expect("host readback succeeds")
        .expect("baseline host remains");
    assert_eq!(reloaded.revision, host.revision);
    let new = vault
        .0
        .lock()
        .await
        .keys()
        .find(|reference| reference.as_str() != old.as_str())
        .cloned()
        .expect("new unique reference was retained until readback");
    let new = CredentialRef::new(new).expect("new reference is valid");
    vault.2.store(1, Ordering::SeqCst);

    let deferred = service
        .recover_unknown_host_save(&recovery)
        .await
        .expect("cleanup failure is reported as retryable state");
    assert_eq!(deferred, CredentialCleanupStatus::Deferred { remaining: 1 });
    assert!(
        vault
            .contains(&old)
            .await
            .expect("baseline reference is retained")
    );
    assert!(vault.contains(&new).await.expect("deferred entry remains"));
    assert_eq!(vault.0.lock().await.len(), 2);

    let retried = service
        .recover_unknown_host_save(&recovery)
        .await
        .expect("same token can safely retry cleanup after explicit readback");
    assert_eq!(retried, CredentialCleanupStatus::Complete);
    assert!(
        vault
            .contains(&old)
            .await
            .expect("baseline reference is still used")
    );
    assert!(
        !vault
            .contains(&new)
            .await
            .expect("check removed unpublished entry")
    );
    assert_eq!(vault.0.lock().await.len(), 1);
}

/// In two older revisions, only one CAS operation can succeed at a time. The failed operation will simply delete its own new entry.
#[tokio::test]
async fn concurrent_updates_never_remove_the_winning_credential() {
    let barrier = Arc::new(Barrier::new(2));
    let (service, host, vault) = fixture(SaveDisposition::Commit, Some(barrier)).await;
    let request = |name: &'static str, secret: &'static str| {
        service.save_host_with_credentials(
            draft_for(&host, name),
            Some(host.revision.clone()),
            vec![HostCredentialChange::Replace {
                slot: HostCredentialSlot::TargetPassword,
                secret: SecretValue::new(secret.to_owned()),
            }],
            CancellationToken::new(),
        )
    };
    let (left, right) = tokio::join!(
        request("left update", "left secret"),
        request("right update", "right secret"),
    );
    let winner = match (left, right) {
        (Ok(receipt), Err(AppError::Conflict { .. }))
        | (Err(AppError::Conflict { .. }), Ok(receipt)) => receipt,
        _ => panic!("预期并发保存产生一个 CAS 成功和一个冲突"),
    };
    let winner_ref = winner.credentials[0].reference.clone();

    assert!(
        vault
            .contains(&winner_ref)
            .await
            .expect("winning entry remains")
    );
    assert_eq!(vault.0.lock().await.len(), 1);
}

/// When the proxy password is empty, no credential changes will be generated. Other fields will still retain their original values, including the proxy reference and ciphertext.
#[tokio::test]
async fn empty_proxy_password_keeps_existing_reference() {
    let (service, host, old_proxy, vault) = proxy_fixture(SaveDisposition::Commit).await;
    let receipt = service
        .save_host_with_credentials(
            draft_for(&host, "proxy unchanged"),
            Some(host.revision.clone()),
            Vec::new(),
            CancellationToken::new(),
        )
        .await
        .expect("empty password leaves existing ref untouched");

    assert_eq!(
        receipt.host.route.proxy.unwrap().password,
        Some(old_proxy.clone())
    );
    assert!(vault.contains(&old_proxy).await.expect("old proxy remains"));
    assert_eq!(vault.0.lock().await.len(), 2);
}

/// Successfully replaced the proxy password using the unique proxy scope bound to the host, and deleted the old entry after the read-back submission.
#[tokio::test]
async fn successful_proxy_password_replacement_publishes_before_cleanup() {
    let (service, host, old_proxy, vault) = proxy_fixture(SaveDisposition::Commit).await;
    let receipt = service
        .save_host_with_credentials(
            draft_for(&host, "proxy replacement"),
            Some(host.revision.clone()),
            vec![HostCredentialChange::Replace {
                slot: HostCredentialSlot::ProxyPassword,
                secret: SecretValue::new("new proxy secret".to_owned()),
            }],
            CancellationToken::new(),
        )
        .await
        .expect("proxy ref is saved by host CAS");
    let new_proxy = receipt
        .host
        .route
        .proxy
        .expect("proxy route persists")
        .password
        .expect("new ref is published");
    let parsed = CredentialReference::parse(new_proxy.clone()).expect("new ref parses");

    assert_eq!(parsed.kind().as_str(), "proxy-host");
    assert_eq!(parsed.host_id(), &host.id);
    let unique_suffix = parsed
        .scope()
        .as_str()
        .strip_prefix("proxy-")
        .expect("proxy transaction scope has its typed prefix");
    assert_eq!(unique_suffix.len(), 32);
    assert!(
        unique_suffix
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );
    assert_eq!(parsed.material(), CredentialMaterial::Password);
    assert!(!vault.contains(&old_proxy).await.expect("old ref removed"));
    assert!(vault.contains(&new_proxy).await.expect("new ref exists"));
    assert!(
        vault
            .contains(&old_password_reference(&host.id))
            .await
            .expect("target secret remains")
    );
    assert_eq!(receipt.cleanup, CredentialCleanupStatus::Complete);
    assert_eq!(vault.0.lock().await.len(), 2);
}

/// Clearing the proxy password effectively removes those old vault entries that are no longer referenced by the CAS system.
#[tokio::test]
async fn clearing_proxy_password_removes_only_the_old_proxy_entry() {
    let (service, host, old_proxy, vault) = proxy_fixture(SaveDisposition::Commit).await;
    let mut draft = draft_for(&host, "proxy cleared");
    draft
        .route
        .proxy
        .as_mut()
        .expect("proxy exists")
        .endpoint
        .username
        .clear();
    let receipt = service
        .save_host_with_credentials(
            draft,
            Some(host.revision.clone()),
            vec![HostCredentialChange::Clear {
                slot: HostCredentialSlot::ProxyPassword,
            }],
            CancellationToken::new(),
        )
        .await
        .expect("clear commits before obsolete proxy secret is removed");

    assert_eq!(receipt.host.route.proxy.unwrap().password, None);
    assert_eq!(receipt.cleanup, CredentialCleanupStatus::Complete);
    assert!(!vault.contains(&old_proxy).await.expect("old proxy removed"));
    assert!(
        vault
            .contains(&old_password_reference(&host.id))
            .await
            .expect("target credential remains")
    );
    assert_eq!(vault.0.lock().await.len(), 1);
}

/// The new proxy password fails when the username is missing, but the existing proxy entry remains intact.
#[tokio::test]
async fn proxy_password_requires_username_before_vault_write() {
    let (service, host, old_proxy, vault) = proxy_fixture(SaveDisposition::Commit).await;
    let mut draft = draft_for(&host, "proxy username missing");
    draft
        .route
        .proxy
        .as_mut()
        .expect("proxy exists")
        .endpoint
        .username
        .clear();
    let result = service
        .save_host_with_credentials(
            draft,
            Some(host.revision.clone()),
            vec![HostCredentialChange::Replace {
                slot: HostCredentialSlot::ProxyPassword,
                secret: SecretValue::new("must not be saved".to_owned()),
            }],
            CancellationToken::new(),
        )
        .await;

    assert!(matches!(result, Err(AppError::Invalid { .. })));
    assert_eq!(vault.1.load(Ordering::SeqCst), 0);
    assert!(vault.contains(&old_proxy).await.expect("old proxy remains"));
    assert_eq!(vault.0.lock().await.len(), 2);
}

/// It is confirmed that when the CAS fails, only the newly created proxy ciphertext will be reclaimed. The old proxy and target credentials remain available.
#[tokio::test]
async fn known_proxy_cas_failure_keeps_old_secret_and_removes_new_secret() {
    let (service, host, old_proxy, vault) = proxy_fixture(SaveDisposition::KnownFailure).await;
    let result = service
        .save_host_with_credentials(
            draft_for(&host, "proxy CAS failure"),
            Some(host.revision.clone()),
            vec![HostCredentialChange::Replace {
                slot: HostCredentialSlot::ProxyPassword,
                secret: SecretValue::new("replacement proxy secret".to_owned()),
            }],
            CancellationToken::new(),
        )
        .await;

    assert!(matches!(result, Err(AppError::Conflict { .. })));
    assert!(vault.contains(&old_proxy).await.expect("old proxy remains"));
    assert!(
        vault
            .contains(&old_password_reference(&host.id))
            .await
            .expect("target credential remains")
    );
    assert_eq!(vault.0.lock().await.len(), 2);
}

/// The unknown CAS result must retain the old and new proxy references. The read-back configuration can confirm which one was actually published in this submission.
#[tokio::test]
async fn unknown_proxy_commit_retains_both_secrets_and_published_reference() {
    let (service, host, old_proxy, vault) = proxy_fixture(SaveDisposition::UnknownFailure).await;
    let result = service
        .save_host_with_credentials(
            draft_for(&host, "proxy uncertain commit"),
            Some(host.revision.clone()),
            vec![HostCredentialChange::Replace {
                slot: HostCredentialSlot::ProxyPassword,
                secret: SecretValue::new("uncertain proxy secret".to_owned()),
            }],
            CancellationToken::new(),
        )
        .await;

    assert!(matches!(result, Err(AppError::OutcomeUnknown { .. })));
    assert!(
        vault
            .contains(&old_proxy)
            .await
            .expect("old proxy retained")
    );
    let reloaded = service
        .load_host(&host.id)
        .await
        .expect("host can be read after uncertain commit")
        .expect("host exists");
    let new_proxy = reloaded
        .route
        .proxy
        .expect("proxy route remains")
        .password
        .expect("new proxy ref is published");
    let parsed = CredentialReference::parse(new_proxy.clone()).expect("new ref parses");
    assert_eq!(parsed.kind().as_str(), "proxy-host");
    assert!(parsed.scope().as_str().starts_with("proxy-"));
    assert!(
        vault
            .contains(&new_proxy)
            .await
            .expect("new proxy retained")
    );
    assert_eq!(vault.0.lock().await.len(), 3);
}

/// The replica only inherits the settings related to non-secret connections. The key path can be reused, but the vault references for target, proxies, and jumpers must be cleared.
///
/// @author kongweiguang
#[tokio::test]
async fn copy_draft_preserves_connection_settings_without_credential_references() {
    use std::path::PathBuf;

    let mut host = password_host();
    host.note = Some("生产构建节点\n维护前联系发布团队。".to_owned());
    let target_key = CredentialReference::new(
        CredentialKind::parse("ssh-host").expect("valid kind"),
        host.id.clone(),
        CredentialScope::target(),
        CredentialMaterial::PrivateKey,
    )
    .expect("valid key reference")
    .reference()
    .clone();
    let target_passphrase = CredentialReference::new(
        CredentialKind::parse("ssh-host").expect("valid kind"),
        host.id.clone(),
        CredentialScope::target(),
        CredentialMaterial::KeyPassphrase,
    )
    .expect("valid passphrase reference")
    .reference()
    .clone();
    let jump_password = CredentialReference::new(
        CredentialKind::parse("jump-host").expect("valid kind"),
        host.id.clone(),
        CredentialScope::jump(0),
        CredentialMaterial::Password,
    )
    .expect("valid jump reference")
    .reference()
    .clone();
    host.group_id = Some("development".to_owned());
    host.authentication_mode = HostAuthenticationMode::PrivateKey;
    host.authentication = Some(SshAuthentication::PrivateKey {
        path: Some(PathBuf::from("C:/keys/id_ed25519")),
        secret: Some(target_key),
        passphrase: Some(target_passphrase),
    });
    host.route.proxy = Some(ProxyProfile {
        protocol: ProxyProtocol::Socks5,
        endpoint: HostEndpoint {
            host: "127.0.0.2".to_owned(),
            port: 1080,
            username: "proxy".to_owned(),
        },
        password: Some(old_proxy_password_reference(&host.id)),
    });
    host.route.jump_hosts.push(
        kerminal_application::connections::management::ManagedJumpHost {
            name: "bastion".to_owned(),
            endpoint: HostEndpoint {
                host: "bastion.example.test".to_owned(),
                port: 22,
                username: "tester".to_owned(),
            },
            authentication: Some(SshAuthentication::Password {
                secret: jump_password,
            }),
            authentication_mode: HostAuthenticationMode::Password,
        },
    );
    let repository = MemoryHosts::new(host.clone(), SaveDisposition::Commit);
    let service = HostManagementService::new(Arc::new(repository.clone()));

    let draft = service
        .draft_for_copy(&host.id, "copy".to_owned())
        .await
        .expect("source host is available");

    assert!(draft.id.is_none());
    assert_eq!(draft.group_id.as_deref(), Some("development"));
    assert_eq!(draft.name, "copy");
    assert_eq!(
        draft.note.as_deref(),
        Some("生产构建节点\n维护前联系发布团队。")
    );
    assert_eq!(
        draft.authentication_mode,
        HostAuthenticationMode::PrivateKey
    );
    assert_eq!(
        draft.authentication,
        Some(SshAuthentication::PrivateKey {
            path: Some(PathBuf::from("C:/keys/id_ed25519")),
            secret: None,
            passphrase: None,
        })
    );
    assert_eq!(
        draft
            .route
            .proxy
            .as_ref()
            .and_then(|proxy| proxy.password.as_ref()),
        None
    );
    assert!(draft.route.jump_hosts[0].authentication.is_none());
    assert!(
        repository
            .load_host(&host.id)
            .await
            .expect("source remains readable")
            .is_some_and(|source| source == host)
    );
}

/// The draft version allows for the use of NoAuth without any authentication requirements. However, it does not support the inclusion of password/private key fields or other forms of authentication mechanisms.
/// @author kongweiguang
#[tokio::test]
async fn no_auth_draft_validation_distinguishes_missing_credentials() {
    let original = password_host();
    let repository = MemoryHosts::new(original.clone(), SaveDisposition::Commit);
    let service = HostManagementService::new(Arc::new(repository.clone()));

    let mut unconfigured = draft_for(&original, "no-auth-unconfigured");
    unconfigured.authentication_mode = HostAuthenticationMode::NoAuth;
    unconfigured.authentication = None;
    let saved_unconfigured = service
        .save_host(unconfigured, Some(original.revision.clone()))
        .await
        .expect("NoAuth with None is a valid unconfigured credential state");
    assert_eq!(
        saved_unconfigured.authentication_mode,
        HostAuthenticationMode::NoAuth
    );
    assert_eq!(saved_unconfigured.authentication, None);

    let mut explicit = draft_for(&saved_unconfigured, "no-auth-explicit");
    explicit.authentication_mode = HostAuthenticationMode::NoAuth;
    explicit.authentication = Some(SshAuthentication::NoAuth);
    let saved_explicit = service
        .save_host(explicit, Some(saved_unconfigured.revision.clone()))
        .await
        .expect("NoAuth with Some(NoAuth) is explicit no-authentication");
    assert_eq!(
        saved_explicit.authentication_mode,
        HostAuthenticationMode::NoAuth
    );
    assert_eq!(
        saved_explicit.authentication,
        Some(SshAuthentication::NoAuth)
    );

    let password_ref = CredentialRef::new("credential:kerminal:ssh:test:target:password:v1")
        .expect("valid credential reference");
    let private_key = Some(SshAuthentication::PrivateKey {
        path: Some(PathBuf::from("C:/keys/id_ed25519")),
        secret: None,
        passphrase: None,
    });
    for (mode, authentication) in [
        (
            HostAuthenticationMode::NoAuth,
            Some(SshAuthentication::Password {
                secret: password_ref.clone(),
            }),
        ),
        (HostAuthenticationMode::NoAuth, private_key.clone()),
        (
            HostAuthenticationMode::Password,
            Some(SshAuthentication::NoAuth),
        ),
        (
            HostAuthenticationMode::Agent,
            Some(SshAuthentication::NoAuth),
        ),
    ] {
        let mut invalid = draft_for(&saved_explicit, "invalid");
        invalid.authentication_mode = mode;
        invalid.authentication = authentication;
        assert!(
            service
                .save_host(invalid, Some(saved_explicit.revision.clone()))
                .await
                .is_err(),
            "mode {mode:?} must reject mismatched NoAuth credentials"
        );
    }
}

/// For protocols other than SSH/SFTP, rejection of NoAuth requests during the draft verification phase is necessary (even if authentication is not configured). This helps prevent unnecessary data being sent back to the Agent.
/// @author kongweiguang
#[tokio::test]
async fn no_auth_draft_rejects_non_ssh_protocols_without_authentication_material() {
    for protocol in [
        RemoteProtocol::Rdp,
        RemoteProtocol::Telnet,
        RemoteProtocol::Serial,
    ] {
        let original = password_host();
        let repository = MemoryHosts::new(original.clone(), SaveDisposition::Commit);
        let service = HostManagementService::new(Arc::new(repository.clone()));
        let mut draft = draft_for(&original, "invalid no-auth protocol");
        draft.protocol = protocol;
        draft.authentication = None;
        draft.authentication_mode = HostAuthenticationMode::NoAuth;
        draft.rdp_password = None;
        match protocol {
            RemoteProtocol::Rdp => {
                draft.endpoint.port = 3389;
            }
            RemoteProtocol::Telnet => {
                draft.endpoint.port = 23;
            }
            RemoteProtocol::Serial => {
                draft.endpoint = HostEndpoint {
                    host: "/dev/ttyUSB0".to_owned(),
                    port: 0,
                    username: String::new(),
                };
                draft.serial = Some(kerminal_domain::sessions::SerialSessionTarget::new(
                    PathBuf::from("/dev/ttyUSB0"),
                ));
            }
            _ => unreachable!("test only constructs non-SSH/SFTP protocols"),
        }
        let error = service
            .save_host(draft, Some(original.revision.clone()))
            .await
            .expect_err("NoAuth must be rejected for non-SSH/SFTP protocols");
        assert_eq!(error.public_message(), "只有 SSH 与 SFTP 支持无认证登录");
        assert_eq!(
            repository
                .load_host(&original.id)
                .await
                .expect("original host remains readable")
                .expect("original host remains")
                .protocol,
            RemoteProtocol::Ssh
        );
    }
}

/// After the transition to unauthenticated mode, any old passwords that are still referenced will be successfully cleared. If there are any failures in saving these passwords, the old references will be retained for retrying.
/// @author kongweiguang
#[tokio::test]
async fn no_auth_save_cleans_old_references_only_after_commit() {
    let (service, host, vault) = fixture(SaveDisposition::Commit, None).await;
    let old = old_password_reference(&host.id);
    let mut draft = draft_for(&host, "no-auth");
    draft.authentication_mode = HostAuthenticationMode::NoAuth;
    draft.authentication = Some(SshAuthentication::NoAuth);
    let receipt = service
        .save_host_with_credentials(
            draft,
            Some(host.revision.clone()),
            Vec::new(),
            CancellationToken::new(),
        )
        .await
        .expect("switching to no-auth succeeds");
    assert_eq!(
        receipt.host.authentication_mode,
        HostAuthenticationMode::NoAuth
    );
    assert_eq!(receipt.host.authentication, Some(SshAuthentication::NoAuth));
    assert_eq!(receipt.cleanup, CredentialCleanupStatus::Complete);
    assert!(!vault.contains(&old).await.expect("vault lookup"));

    let (service, host, vault) = fixture(SaveDisposition::KnownFailure, None).await;
    let old = old_password_reference(&host.id);
    let mut draft = draft_for(&host, "no-auth");
    draft.authentication_mode = HostAuthenticationMode::NoAuth;
    draft.authentication = Some(SshAuthentication::NoAuth);
    assert!(
        service
            .save_host_with_credentials(
                draft,
                Some(host.revision.clone()),
                Vec::new(),
                CancellationToken::new(),
            )
            .await
            .is_err()
    );
    assert!(vault.contains(&old).await.expect("vault lookup"));
}

/// Without authentication, actions related to storing target or jump server credentials cannot be performed. This prevents the need to write secret references back during transaction processing.
/// @author kongweiguang
#[tokio::test]
async fn no_auth_rejects_credential_slots_and_copy_preserves_mode() {
    let (service, host, vault) = fixture(SaveDisposition::Commit, None).await;
    let old = old_password_reference(&host.id);
    let mut draft = draft_for(&host, "no-auth");
    draft.authentication_mode = HostAuthenticationMode::NoAuth;
    draft.authentication = Some(SshAuthentication::NoAuth);
    let result = service
        .save_host_with_credentials(
            draft,
            Some(host.revision.clone()),
            vec![HostCredentialChange::Replace {
                slot: HostCredentialSlot::TargetPassword,
                secret: kerminal_application::connections::credentials::SecretValue::new(
                    "should-not-save".to_owned(),
                ),
            }],
            CancellationToken::new(),
        )
        .await;
    assert!(result.is_err());
    assert_eq!(vault.0.lock().await.len(), 1);
    assert!(vault.contains(&old).await.expect("old credential kept"));

    let mut no_auth_host = host.clone();
    no_auth_host.authentication_mode = HostAuthenticationMode::NoAuth;
    no_auth_host.authentication = Some(SshAuthentication::NoAuth);
    no_auth_host.route.jump_hosts = vec![ManagedJumpHost {
        name: "no-auth-jump".to_owned(),
        endpoint: HostEndpoint {
            host: "jump.example.test".to_owned(),
            port: 22,
            username: "jumper".to_owned(),
        },
        authentication: Some(SshAuthentication::NoAuth),
        authentication_mode: HostAuthenticationMode::NoAuth,
    }];
    let repository = MemoryHosts::new(no_auth_host.clone(), SaveDisposition::Commit);
    let copy_service = HostManagementService::new(Arc::new(repository));
    let copy = copy_service
        .draft_for_copy(&no_auth_host.id, "copy".to_owned())
        .await
        .expect("copy source exists");
    assert_eq!(copy.authentication_mode, HostAuthenticationMode::NoAuth);
    assert_eq!(copy.authentication, Some(SshAuthentication::NoAuth));
    assert_eq!(
        copy.route.jump_hosts[0].authentication,
        Some(SshAuthentication::NoAuth)
    );
}

/// When saving host notes, any valid line breaks and folded sections are retained. Additionally, any overly long or unusual characters are rejected before the document is submitted.
///
/// @author kongweiguang
#[tokio::test]
async fn host_notes_preserve_multiline_text_and_normalize_empty_values() {
    let original = password_host();
    let repository = MemoryHosts::new(original.clone(), SaveDisposition::Commit);
    let service = HostManagementService::new(Arc::new(repository.clone()));
    let mut draft = draft_for(&original, "updated host");
    let expected_note = "第一行\n第二行\t负责人：运维";
    draft.note = Some(expected_note.to_owned());

    let saved = service
        .save_host(draft, Some(original.revision.clone()))
        .await
        .expect("保存多行备注");
    assert_eq!(saved.note.as_deref(), Some(expected_note));

    let mut blank = draft_for(&saved, "updated host");
    blank.note = Some(" \n\t ".to_owned());
    let saved_without_note = service
        .save_host(blank, Some(saved.revision.clone()))
        .await
        .expect("空白备注归一化后可保存");
    assert_eq!(saved_without_note.note, None);

    for invalid_note in [
        Some("中".repeat(kerminal_application::connections::management::HOST_NOTE_MAX_CHARS + 1)),
        Some("不允许的\0控制字符".to_owned()),
    ] {
        let mut invalid = draft_for(&saved_without_note, "updated host");
        invalid.note = invalid_note;
        assert!(
            service
                .save_host(invalid, Some(saved_without_note.revision.clone()))
                .await
                .is_err()
        );
    }
    assert_eq!(
        repository
            .load_host(&original.id)
            .await
            .expect("确认拒绝无效备注后仍可读")
            .expect("原主机仍存在")
            .note,
        None
    );
}

/// For unknown deletion receipts, it’s not possible to determine the file’s status or clean up outdated credentials. After confirmation of deletion, only those entries that are no longer referenced by any hosts will be cleared.
#[tokio::test]
async fn delete_host_cleans_credentials_only_after_confirmed_commit() {
    let (service, host, vault) = fixture(SaveDisposition::Commit, None).await;
    let old = old_password_reference(&host.id);
    let receipt = service
        .delete_host(&host.id, &host.revision)
        .await
        .expect("host deletion is confirmed");
    assert_eq!(
        receipt.credential_cleanup,
        CredentialCleanupStatus::Complete
    );
    assert!(!vault.contains(&old).await.expect("old reference removed"));
    assert!(
        service
            .load_host(&host.id)
            .await
            .expect("deleted host lookup succeeds")
            .is_none()
    );

    let (uncertain, host, vault) = fixture(SaveDisposition::UnknownFailure, None).await;
    let old = old_password_reference(&host.id);
    let result = uncertain.delete_host(&host.id, &host.revision).await;
    assert!(matches!(result, Err(AppError::OutcomeUnknown { .. })));
    assert!(
        vault
            .contains(&old)
            .await
            .expect("unknown result keeps vault ref")
    );
}

/// Deleting a group allows for migration to a valid target or ungrouped state, while retaining transaction snapshots for other groups and hosts.
#[tokio::test]
async fn delete_group_reassigns_hosts_or_ungroups_atomically() {
    let first = host_group("dev", "Development", 0);
    let second = host_group("ops", "Operations", 1);
    let mut dev_host = password_host();
    dev_host.group_id = Some(first.id.clone());
    let mut second_host = password_host();
    second_host.group_id = Some(first.id.clone());
    let repository = MemoryHosts::with_directory(
        vec![dev_host.clone(), second_host.clone()],
        vec![first.clone(), second.clone()],
    );
    let service = HostManagementService::new(Arc::new(repository.clone()));
    let groups = service.load_groups().await.expect("groups load");

    let receipt = service
        .delete_group(
            first.id.clone(),
            Some(second.id.clone()),
            groups.revision.clone().expect("group revision"),
        )
        .await
        .expect("group and memberships commit together");

    assert_eq!(receipt.reassigned_hosts, 2);
    assert_eq!(receipt.groups.groups, vec![second.clone()]);
    assert!(
        repository
            .list_hosts()
            .await
            .expect("host list after transaction")
            .iter()
            .all(|host| host.group_id.as_deref() == Some("ops"))
    );

    let mut ungrouped_host = password_host();
    ungrouped_host.group_id = Some(second.id.clone());
    let repository = MemoryHosts::with_directory(vec![ungrouped_host], vec![second.clone()]);
    let service = HostManagementService::new(Arc::new(repository.clone()));
    let groups = service.load_groups().await.expect("groups load");
    let receipt = service
        .delete_group(
            second.id.clone(),
            None,
            groups.revision.clone().expect("group revision"),
        )
        .await
        .expect("ungrouped is explicit valid destination");
    assert_eq!(receipt.reassigned_hosts, 1);
    assert!(receipt.groups.groups.is_empty());
    assert!(
        repository
            .list_hosts()
            .await
            .expect("host list after ungroup")
            .iter()
            .all(|host| host.group_id.is_none())
    );
}

/// If the group target is invalid, or when deleting the snapshot of the host or other hosts occurs
/// simultaneously, the entire operation will be rejected without any hosts being migrated. The call
/// will consume the group ID, so a copy of the fixture ID should be retained for subsequent status
/// assertion purposes.
#[tokio::test]
async fn delete_group_rejects_invalid_target_and_host_revision_race() {
    let source = host_group("dev", "Development", 0);
    let destination = host_group("ops", "Operations", 1);
    let mut host = password_host();
    host.group_id = Some(source.id.clone());
    let repository = MemoryHosts::with_directory(
        vec![host.clone()],
        vec![source.clone(), destination.clone()],
    );
    let service = HostManagementService::new(Arc::new(repository.clone()));
    let revision = service
        .load_groups()
        .await
        .expect("group read")
        .revision
        .expect("group revision");
    assert!(matches!(
        service
            .delete_group(source.id.clone(), Some(source.id.clone()), revision.clone())
            .await,
        Err(AppError::Invalid { .. })
    ));
    assert!(matches!(
        service
            .delete_group(
                source.id.clone(),
                Some("missing".to_owned()),
                revision.clone()
            )
            .await,
        Err(AppError::NotFound { .. })
    ));

    repository.state.lock().await.bump_host_before_group_delete = true;
    let result = service
        .delete_group(source.id.clone(), Some(destination.id.clone()), revision)
        .await;
    assert!(matches!(result, Err(AppError::Conflict { .. })));
    assert_eq!(
        repository
            .load_host(&host.id)
            .await
            .expect("host remains")
            .expect("host is not deleted")
            .group_id,
        Some(source.id.clone())
    );
    assert_eq!(
        service
            .load_groups()
            .await
            .expect("groups remain readable")
            .groups,
        vec![source, destination]
    );
}

/// Create a snapshot of the smallest plugin host that matches the disk format, which is only used for identity matching assertions in the gate system.
///
/// @author kongweiguang
fn plugin_host(provider_id: &str, type_id: &str) -> PluginHost {
    PluginHost {
        id: HostId::new(),
        provider_id: provider_id.to_owned(),
        type_id: type_id.to_owned(),
        name: "plugin host".to_owned(),
        group_id: None,
        sort_order: 0,
        configuration_version: 1,
        configuration: None,
        runtime_available: false,
        revision: ConfigRevision::from_sha256("plugin-host-revision".to_owned()),
    }
}

/// The plugin host gate also checks the provider and type, and the PluginHostService uses the same criteria without creating additional mappings.
///
/// @author kongweiguang
#[test]
fn plugin_gating_matches_provider_and_type_through_host_service() {
    let builtin = Arc::new(PluginRegistry::builtin().expect("内置目录应有效"));
    let repository = MemoryHosts::new(password_host(), SaveDisposition::Commit);
    let service = HostManagementService::new(Arc::new(repository)).with_plugins(builtin.clone());

    assert!(service.protocol_enabled(RemoteProtocol::Sftp));
    assert!(service.plugin_host_enabled(&plugin_host("kerminal", "sftp")));
    assert!(service.plugin_host_enabled(&plugin_host("kerminal", "ssh")));
    // Both the provider and the type must match the directory declarations. Any mismatch will result in the combination being considered unavailable, rather than being allowed through.
    assert!(!service.plugin_host_enabled(&plugin_host("example", "sftp")));

    let plugin_service = PluginHostService::new(
        HostManagementService::new(Arc::new(MemoryHosts::new(
            password_host(),
            SaveDisposition::Commit,
        ))),
        Arc::new(HostConfigurationCatalog::new(std::iter::empty()).expect("空目录应有效")),
    )
    .with_plugins(builtin);
    assert!(plugin_service.host_enabled(&plugin_host("kerminal", "sftp")));
    assert!(plugin_service.host_enabled(&plugin_host("kerminal", "ssh")));
    assert!(!plugin_service.host_enabled(&plugin_host("example", "sftp")));
}

/// When the frozen snapshot is not injected, all resources remain available, ensuring that testing and offline tools do not require any plugin systems.
///
/// @author kongweiguang
#[test]
fn plugin_gating_defaults_to_all_available_without_registry() {
    let service = HostManagementService::new(Arc::new(MemoryHosts::new(
        password_host(),
        SaveDisposition::Commit,
    )));

    for protocol in [
        RemoteProtocol::Ssh,
        RemoteProtocol::Sftp,
        RemoteProtocol::Telnet,
        RemoteProtocol::Serial,
        RemoteProtocol::Rdp,
    ] {
        assert!(service.protocol_enabled(protocol));
    }
    assert!(service.plugin_host_enabled(&plugin_host("kerminal", "host.sftp")));
}

/// The default implementation of the new directory interface retains the old three-level listing structure. There is no need to modify any code related to memory storage or third-party adapters.
///
/// @author kongweiguang
#[tokio::test]
async fn default_catalog_falls_back_to_existing_lists() {
    let service = HostManagementService::new(Arc::new(MemoryHosts::new(
        password_host(),
        SaveDisposition::Commit,
    )));

    let catalog = service.list_catalog().await.expect("默认目录回退");
    assert_eq!(
        catalog.hosts,
        service.list_hosts().await.expect("远程列表"),
        "默认目录必须返回同一远程投影"
    );
    assert!(catalog.plugin_hosts.is_empty(), "未实现的扩展列表保持为空");
    assert!(catalog.local_hosts.is_empty(), "未实现的本地列表保持为空");
}

/// When editing hosts, all passwords, private key texts, and passwords can be decrypted from the installed parsers. At the same time, the “Debug” option remains enabled to ensure proper masking of sensitive information.
///
/// @author kongweiguang
#[tokio::test]
async fn load_editable_credentials_resolves_all_host_secrets_and_redacts_debug() {
    use kerminal_application::connections::{
        CredentialResolver, ResolvedCredential, management::ManagedJumpHost,
    };
    use zeroize::Zeroizing;

    struct StaticResolver(HashMap<String, ResolvedCredential>);

    #[async_trait]
    impl CredentialResolver for StaticResolver {
        async fn resolve(
            &self,
            reference: &CredentialRef,
            _cancel: &CancellationToken,
        ) -> AppResult<ResolvedCredential> {
            match self.0.get(reference.as_str()) {
                Some(ResolvedCredential::Password(value)) => {
                    Ok(ResolvedCredential::Password(value.clone()))
                }
                Some(ResolvedCredential::KeyPassphrase(value)) => {
                    Ok(ResolvedCredential::KeyPassphrase(value.clone()))
                }
                Some(ResolvedCredential::PrivateKey(value)) => {
                    Ok(ResolvedCredential::PrivateKey(value.clone()))
                }
                None => Err(AppError::not_found("缺失测试凭据")),
            }
        }
    }

    let rdp_ref = CredentialRef::new("credential:kerminal:rdp:h1:target:password:v1").unwrap();
    let key_ref = CredentialRef::new("credential:kerminal:ssh:h2:target:private-key:v1").unwrap();
    let phrase_ref =
        CredentialRef::new("credential:kerminal:ssh:h2:target:key-passphrase:v1").unwrap();
    let proxy_ref = CredentialRef::new("credential:kerminal:ssh:h2:proxy:password:v1").unwrap();
    let jump_ref = CredentialRef::new("credential:kerminal:ssh:h2:jump-0:password:v1").unwrap();

    let resolver = Arc::new(StaticResolver(HashMap::from([
        (
            rdp_ref.as_str().to_owned(),
            ResolvedCredential::Password(Zeroizing::new("rdp-pass".to_owned())),
        ),
        (
            key_ref.as_str().to_owned(),
            ResolvedCredential::PrivateKey(Zeroizing::new(b"PEM-BODY".to_vec())),
        ),
        (
            phrase_ref.as_str().to_owned(),
            ResolvedCredential::KeyPassphrase(Zeroizing::new("key-phrase".to_owned())),
        ),
        (
            proxy_ref.as_str().to_owned(),
            ResolvedCredential::Password(Zeroizing::new("proxy-pass".to_owned())),
        ),
        (
            jump_ref.as_str().to_owned(),
            ResolvedCredential::Password(Zeroizing::new("jump-pass".to_owned())),
        ),
    ])));

    let service = HostManagementService::new(Arc::new(MemoryHosts::new(
        password_host(),
        SaveDisposition::Commit,
    )))
    .with_local_environment_resolver(resolver);
    assert!(service.can_resolve_credentials());

    let mut rdp_host = password_host();
    rdp_host.protocol = RemoteProtocol::Rdp;
    rdp_host.authentication = None;
    rdp_host.rdp_password = Some(rdp_ref);
    let rdp_loaded = service
        .load_editable_credentials(&rdp_host, &CancellationToken::new())
        .await
        .expect("RDP 凭据应成功解密");
    assert_eq!(
        rdp_loaded.rdp_password.as_deref().map(String::as_str),
        Some("rdp-pass")
    );
    assert!(!format!("{rdp_loaded:?}").contains("rdp-pass"));

    let mut ssh_host = password_host();
    ssh_host.authentication_mode = HostAuthenticationMode::PrivateKey;
    ssh_host.authentication = Some(SshAuthentication::PrivateKey {
        path: None,
        secret: Some(key_ref),
        passphrase: Some(phrase_ref),
    });
    ssh_host.route.proxy = Some(ProxyProfile {
        protocol: ProxyProtocol::Socks5,
        endpoint: HostEndpoint {
            host: "proxy.example".to_owned(),
            port: 1080,
            username: "u".to_owned(),
        },
        password: Some(proxy_ref),
    });
    ssh_host.route.jump_hosts = vec![ManagedJumpHost {
        name: "Jump".to_owned(),
        endpoint: HostEndpoint {
            host: "jump.example".to_owned(),
            port: 22,
            username: "u".to_owned(),
        },
        authentication_mode: HostAuthenticationMode::Password,
        authentication: Some(SshAuthentication::Password { secret: jump_ref }),
    }];
    let ssh_loaded = service
        .load_editable_credentials(&ssh_host, &CancellationToken::new())
        .await
        .expect("SSH 凭据应全部成功解密");
    assert_eq!(
        ssh_loaded.target_private_key.as_deref().map(String::as_str),
        Some("PEM-BODY")
    );
    assert_eq!(
        ssh_loaded.target_passphrase.as_deref().map(String::as_str),
        Some("key-phrase")
    );
    assert_eq!(
        ssh_loaded.proxy_password.as_deref().map(String::as_str),
        Some("proxy-pass")
    );
    assert_eq!(
        ssh_loaded
            .jump_passwords
            .get(&0)
            .map(|value| value.as_str()),
        Some("jump-pass")
    );
    let debug = format!("{ssh_loaded:?}");
    for secret in ["PEM-BODY", "key-phrase", "proxy-pass", "jump-pass"] {
        assert!(!debug.contains(secret));
    }
}
