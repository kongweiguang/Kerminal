//! The infrastructure adapter for the schema v3 host and group configuration files has been frozen.
//!
//! @author kongweiguang

use std::{
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::{
        HostConnectionRepository,
        management::{
            DeletedHostGroupSnapshot, HostAuthenticationMode, HostCatalog,
            HostCredentialReferenceCoverage, HostDocumentRevision, HostDraft, HostGroup,
            HostGroupDeletionReceipt, HostGroupDraft, HostGroupSnapshot, HostManagementRepository,
            HostSftpOptions, HostTerminalOptions, ManagedHost, ManagedJumpHost, RdpClientMode,
            RdpDisplayOptions, RdpSharedFolder, collect_managed_host_credential_references,
            host_note_is_valid, is_reserved_serial_host_tag, normalize_host_note,
        },
        rdp_session::RdpHostSnapshot,
    },
    platform::external_launch::{ExternalTargetIdentity, SavedExternalTargetLookup},
    preferences::ConfigurationRepository,
};
use kerminal_domain::{
    connections::{
        CredentialRef, HostConnectionProfile, HostEndpoint, ProxyProfile, ProxyProtocol,
        RemoteProtocol, RemoteShellDialect, SshAuthentication, SshHostKeyPolicy, SshRoute,
        credentials::{CredentialMaterial, CredentialReference},
        is_valid_private_key_path, is_valid_private_key_path_str,
    },
    identity::HostId,
    preferences::{ConfigDocument, ConfigDocumentPath, ConfigRevision, ConfigurationMode},
    sessions::{
        SerialDataBits, SerialFlowControl, SerialParity, SerialSessionTarget, SerialStopBits,
    },
};
use serde::Deserialize;
use tokio::task;
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, Value};

use crate::configuration::ConfigurationStore;

mod local_hosts;
mod plugin_hosts;

pub use crate::configuration::HostCatalogSnapshot;
pub use plugin_hosts::AtomicHostCredentialCleanup;

const HOST_SCHEMA_VERSION: u32 = 3;
const GROUP_SCHEMA_VERSION: u32 = 1;

/// The HostConnectionRepository for list CRUD operations and SSH runtime functionality is also provided through the same ConfigurationStore.
#[derive(Clone)]
pub struct HostConfigurationRepository {
    configuration: Arc<dyn ConfigurationRepository>,
    store: ConfigurationStore,
    root: PathBuf,
}

#[derive(Debug, Deserialize)]
struct HostFile {
    schema_version: u32,
    protocol: String,
    id: String,
    group_id: Option<String>,
    name: String,
    #[serde(default)]
    note: Option<String>,
    host: Option<String>,
    port: Option<u16>,
    username: Option<String>,
    serial: Option<SerialOptionsFile>,
    auth_type: String,
    credential_ref: Option<String>,
    secret_ref: Option<String>,
    key_passphrase_ref: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    ssh_options: SshOptionsFile,
    #[serde(default)]
    rdp_options: RdpOptionsFile,
    sort_order: i64,
    created_at: String,
    updated_at: String,
}

/// The serial port is only persisted in the dedicated table, thereby preventing the device path from being disguised as a network endpoint.
#[derive(Debug, Deserialize)]
struct SerialOptionsFile {
    device: String,
    baud_rate: u32,
    data_bits: u8,
    stop_bits: u8,
    parity: String,
    flow_control: String,
}

#[derive(Debug, Default, Deserialize)]
struct SshOptionsFile {
    #[serde(default)]
    proxy: ProxyFile,
    #[serde(default)]
    jump_hosts: Vec<JumpHostFile>,
    #[serde(default)]
    terminal: TerminalOptionsFile,
    #[serde(default)]
    sftp: SftpOptionsFile,
}

#[derive(Debug, Deserialize)]
struct ProxyFile {
    #[serde(default = "default_proxy_protocol")]
    protocol: String,
    host: Option<String>,
    port: Option<u16>,
    username: Option<String>,
    credential_ref: Option<String>,
}

impl Default for ProxyFile {
    /// When the entire proxy table is not available, the same proxy-free semantics used for explicit `protocol = "none"` are also applied.
    fn default() -> Self {
        Self {
            protocol: default_proxy_protocol(),
            host: None,
            port: None,
            username: None,
            credential_ref: None,
        }
    }
}

#[derive(Debug, Deserialize)]
struct JumpHostFile {
    #[serde(default)]
    name: String,
    host: String,
    #[serde(default = "default_ssh_port")]
    port: u16,
    #[serde(default)]
    username: String,
    #[serde(default = "default_auth_type")]
    auth_type: String,
    credential_ref: Option<String>,
    secret_ref: Option<String>,
    key_passphrase_ref: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TerminalOptionsFile {
    #[serde(default = "default_connect_timeout_seconds")]
    connect_timeout_seconds: u16,
    #[serde(default = "default_keepalive_seconds")]
    keepalive_seconds: u16,
    term: Option<String>,
    working_directory: Option<String>,
    #[serde(default)]
    forward_agent: bool,
    #[serde(default)]
    host_key_policy: SshHostKeyPolicy,
}

impl Default for TerminalOptionsFile {
    /// Allow the current host to use a stable connection timeout value when no optional terminal table is configured.
    fn default() -> Self {
        Self {
            connect_timeout_seconds: default_connect_timeout_seconds(),
            keepalive_seconds: default_keepalive_seconds(),
            term: None,
            working_directory: None,
            forward_agent: false,
            host_key_policy: SshHostKeyPolicy::default(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct SftpOptionsFile {
    #[serde(default = "default_sftp_enabled")]
    enabled: bool,
    local_start_directory: Option<String>,
    remote_start_directory: Option<String>,
    #[serde(default = "default_preserve_mtime")]
    preserve_mtime: bool,
    #[serde(default)]
    follow_source_symlinks: bool,
    concurrency: Option<u16>,
}

impl Default for SftpOptionsFile {
    /// When the SFTP subtable is missing, the current capabilities and modification timestamps will be retained, thereby avoiding the accidental disactivation of historical hosts.
    fn default() -> Self {
        Self {
            enabled: default_sftp_enabled(),
            local_start_directory: None,
            remote_start_directory: None,
            preserve_mtime: default_preserve_mtime(),
            follow_source_symlinks: false,
            concurrency: None,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum RdpClientModeFile {
    Embedded,
    #[default]
    External,
}

#[derive(Debug, Deserialize)]
struct RdpSharedFolderFile {
    name: String,
    path: PathBuf,
    #[serde(default)]
    read_only: bool,
}

#[derive(Debug, Deserialize)]
struct RdpOptionsFile {
    #[serde(default)]
    client_mode: RdpClientModeFile,
    #[serde(default)]
    shared_folders: Vec<RdpSharedFolderFile>,
    #[serde(default = "default_rdp_fullscreen")]
    fullscreen: bool,
    width: Option<u16>,
    height: Option<u16>,
}

impl Default for RdpOptionsFile {
    /// When the RDP sub-table is missing, the full-screen behavior used by existing clients will continue to be applied. The specific size will depend on the settings of the client itself.
    fn default() -> Self {
        Self {
            client_mode: RdpClientModeFile::External,
            shared_folders: Vec::new(),
            fullscreen: default_rdp_fullscreen(),
            width: None,
            height: None,
        }
    }
}

#[derive(Debug, Deserialize)]
struct GroupsFile {
    schema_version: u32,
    #[serde(default)]
    groups: Vec<GroupFile>,
}

#[derive(Debug, Deserialize)]
struct GroupFile {
    id: String,
    name: String,
    sort_order: i64,
    created_at: String,
    updated_at: String,
}

impl HostConfigurationRepository {
    /// The reuse application is implemented using the already configured data root, recovery gateways, locks, and CAS, thereby avoiding the need to establish a second write path.
    pub fn new(store: ConfigurationStore) -> Self {
        let configuration: Arc<dyn ConfigurationRepository> = Arc::new(store.clone());
        let root = store.root().to_path_buf();
        Self {
            configuration,
            store,
            root,
        }
    }

    /// The shared schema is decoded by the host, in accordance with the old RDP default settings. The original TOML version is used to prevent concurrent edits.
    ///
    /// @author kongweiguang
    fn decode_host(document: ConfigDocument, requested_id: &HostId) -> AppResult<ManagedHost> {
        let file = parse_host_file(&document.source)?;
        if file.id != requested_id.as_str() {
            return Err(corrupt_host(HostDocumentError::PathMismatch));
        }
        let protocol = parse_protocol(&file.protocol)?;
        let host_id = HostId::parse(&file.id).map_err(corrupt_host)?;
        let (authentication_mode, authentication) = decode_authentication(
            protocol,
            &file.auth_type,
            file.credential_ref.as_deref(),
            file.secret_ref.as_deref(),
            file.key_passphrase_ref.as_deref(),
            CredentialReferenceContext {
                host_id: &host_id,
                kind: "ssh-host",
                scope: "target",
            },
        )?;
        let rdp_password = if protocol == RemoteProtocol::Rdp {
            file.secret_ref
                .as_deref()
                .map(|reference| {
                    decode_credential(
                        reference,
                        &host_id,
                        "rdp-host",
                        "target",
                        CredentialMaterial::Password,
                    )
                })
                .transpose()?
        } else {
            None
        };
        let route = decode_route(&file.ssh_options, &host_id)?;
        if file.tags.iter().any(|tag| is_reserved_serial_host_tag(tag)) {
            return Err(corrupt_host(HostDocumentError::InvalidSerialSettings));
        }
        let (endpoint, serial) = decode_endpoint(protocol, &file)?;
        Ok(ManagedHost {
            id: host_id,
            group_id: file.group_id,
            name: file.name,
            note: normalize_host_note(file.note),
            protocol,
            endpoint,
            authentication,
            authentication_mode,
            rdp_password,
            route,
            serial,
            tags: file.tags,
            sort_order: file.sort_order,
            connect_timeout_ms: u64::from(file.ssh_options.terminal.connect_timeout_seconds) * 1000,
            keepalive_interval_ms: (file.ssh_options.terminal.keepalive_seconds != 0)
                .then_some(u64::from(file.ssh_options.terminal.keepalive_seconds) * 1000),
            terminal_options: HostTerminalOptions {
                term: file.ssh_options.terminal.term.clone(),
                initial_working_directory: file.ssh_options.terminal.working_directory.clone(),
                forward_agent: file.ssh_options.terminal.forward_agent,
                host_key_policy: file.ssh_options.terminal.host_key_policy,
            },
            sftp_options: HostSftpOptions {
                enabled: HostSftpOptions::enabled_for(protocol, file.ssh_options.sftp.enabled),
                local_start_directory: file
                    .ssh_options
                    .sftp
                    .local_start_directory
                    .as_deref()
                    .map(PathBuf::from),
                remote_start_directory: file.ssh_options.sftp.remote_start_directory.clone(),
                preserve_mtime: file.ssh_options.sftp.preserve_mtime,
                follow_source_symlinks: file.ssh_options.sftp.follow_source_symlinks,
                concurrency: file.ssh_options.sftp.concurrency,
            },
            rdp_display: RdpDisplayOptions {
                client_mode: match file.rdp_options.client_mode {
                    RdpClientModeFile::Embedded => RdpClientMode::Embedded,
                    RdpClientModeFile::External => RdpClientMode::External,
                },
                shared_folders: file
                    .rdp_options
                    .shared_folders
                    .into_iter()
                    .map(|folder| RdpSharedFolder {
                        name: folder.name,
                        path: folder.path,
                        read_only: folder.read_only,
                    })
                    .collect(),
                fullscreen: file.rdp_options.fullscreen,
                width: file.rdp_options.width,
                height: file.rdp_options.height,
            },
            created_at: file.created_at,
            updated_at: file.updated_at,
            revision: document.revision,
        })
    }

    /// Read the mtime of the `hosts/` directory, afin to perform inexpensive checks for external additions, deletions, or renamings in cases where there are no active watchers.
    fn hosts_dir_modified_at(root: &Path) -> Option<std::time::SystemTime> {
        fs::symlink_metadata(root.join("hosts"))
            .ok()
            .and_then(|meta| meta.modified().ok())
    }

    /// Read or construct the cache of the host directory in write-through memory. During retrieval, cross-process locks, directory traversal, and TOML parsing are skipped.
    ///
    /// - During the active watcher period, incremental failures driven by events can be handled directly without any additional trust requirements.
    /// - When there is no watcher, perform a lightweight check on `.storage-transactions` and `hosts/` mtimes. This approach also takes into account any changes that occur outside of the normal testing process.
    /// - Any documents that are damaged or incomplete will not be written into the cache. Make sure that once the issues are resolved, the data will be available for future queries immediately.
    ///
    /// @author kongweiguang
    pub(super) async fn cached_host_catalog(
        &self,
    ) -> AppResult<Arc<crate::configuration::CachedHostCatalog>> {
        self.store.ensure_transactions_absent_fast()?;
        let has_watcher = self.store.has_active_watcher();
        if let Some(cached) = self.store.cached_hosts() {
            let fresh = if has_watcher && cached.cached_with_watcher {
                true
            } else {
                let current_mtime = Self::hosts_dir_modified_at(&self.root);
                current_mtime == cached.directory_modified
            };
            if fresh {
                return Ok(cached);
            }
        }

        let repository = self.clone();
        task::spawn_blocking(move || repository.rebuild_host_catalog_index(has_watcher))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("主机目录扫描任务意外终止", source)
            })?
    }

    /// Enumerate all host documents within a single shared lock, and perform one-round decoding of them. After successful completion, perform an atomic replacement operation to update the cache.
    fn rebuild_host_catalog_index(
        &self,
        has_watcher: bool,
    ) -> AppResult<Arc<crate::configuration::CachedHostCatalog>> {
        let storage = self.store.storage_coordinator();
        let lock = storage.lock().map_err(|source| {
            AppError::infrastructure_with_source("无法锁定主机配置目录", source)
        })?;
        self.store.ensure_host_documents_readable_locked(&lock)?;
        let hosts_dir = self.root.join("hosts");
        let directory_modified = Self::hosts_dir_modified_at(&self.root);
        let ids = enumerate_host_ids(&hosts_dir)?;
        let mut documents = Vec::with_capacity(ids.len());
        for id in ids {
            let document = self
                .store
                .read_host_document_in_snapshot_locked(&lock, id.as_str())?
                .ok_or_else(|| AppError::conflict("主机目录在读取期间发生变化，请刷新后重试"))?;
            documents.push((id, document));
        }
        drop(lock);

        let mut hosts = Vec::new();
        let mut plugin_hosts = Vec::new();
        let mut local_hosts = Vec::new();
        for (id, document) in documents {
            self.store
                .validate_host_document(id.as_str(), &document.source)?;
            // The protocol fields are parsed only once to determine the appropriate type of distribution. This prevents the need for repeated parsing of the same file, which could result in unnecessary 3-5 times of processing using TOML format.
            let value = toml::from_str::<toml::Value>(&document.source).map_err(corrupt_host)?;
            let protocol = value
                .get("protocol")
                .and_then(toml::Value::as_str)
                .ok_or_else(|| AppError::configuration_corrupt("主机配置"))?;
            if protocol == "local" {
                local_hosts.push(Self::decode_local_host(document, &id)?);
            } else if !matches!(protocol, "ssh" | "sftp" | "rdp" | "telnet" | "serial") {
                plugin_hosts.push(self.decode_plugin_host(document, &id)?);
            } else {
                hosts.push(Self::decode_host(document, &id)?);
            }
        }
        let cached = Arc::new(crate::configuration::CachedHostCatalog::from_snapshot(
            HostCatalog::from_parts(hosts, plugin_hosts, local_hosts),
            directory_modified,
            has_watcher,
        ));
        self.store.set_cached_hosts(Arc::clone(&cached));
        Ok(cached)
    }

    /// Before editing the TOML file, it is necessary to read the existing document and verify the exact CAS revision submitted by the caller.
    ///
    /// @author kongweiguang
    async fn editable_document(
        &self,
        id: &HostId,
        expected_revision: Option<&ConfigRevision>,
    ) -> AppResult<(DocumentMut, Option<ConfigDocument>)> {
        let path = ConfigDocumentPath::Host(id.as_str().to_owned());
        let existing = self.configuration.read(path).await?;
        match (expected_revision, existing.as_ref()) {
            (None, None) => Ok((DocumentMut::new(), None)),
            (Some(expected), Some(document)) if expected == &document.revision => {
                let parsed = document
                    .source
                    .parse::<DocumentMut>()
                    .map_err(corrupt_host)?;
                Ok((parsed, existing))
            }
            (None, Some(_)) | (Some(_), None) | (Some(_), Some(_)) => Err(AppError::conflict(
                "主机配置已被其它操作修改，请重新读取后保存",
            )),
        }
    }
}

#[async_trait]
impl HostManagementRepository for HostConfigurationRepository {
    /// The reuse-sharing configuration storage is currently in a recovery state. Any changes to hosts during the read-only recovery phase will be rejected before they can be written to the vault.
    async fn ensure_host_writable(&self) -> AppResult<()> {
        if self.configuration.recovery_state().mode == ConfigurationMode::ReadOnlyRecovery {
            return Err(AppError::configuration_corrupt("主机配置需要先恢复"));
        }
        Ok(())
    }

    /// The single-rail zero-clone operation returns a pre-sorted remote schema v3 host slice. If any entry is damaged, the entire process will fail.
    ///
    /// @author kongweiguang
    async fn list_hosts(&self) -> AppResult<Arc<[ManagedHost]>> {
        let cached = self.cached_host_catalog().await?;
        Ok(Arc::clone(&cached.snapshot.hosts))
    }

    /// The single-rail zero-clone method returns snapshots of three types of host directories that are pre-sorted; the hot path is used only once `ArcSwapOption::load_full`.
    ///
    /// @author kongweiguang
    async fn list_catalog(&self) -> AppResult<Arc<HostCatalogSnapshot>> {
        let cached = self.cached_host_catalog().await?;
        Ok(Arc::clone(&cached.snapshot))
    }

    /// Read the host by its stable ID. The file path is kept within the infrastructure boundaries.
    async fn load_host(&self, host_id: &HostId) -> AppResult<Option<ManagedHost>> {
        let document = self
            .configuration
            .read(ConfigDocumentPath::Host(host_id.as_str().to_owned()))
            .await?;
        match document {
            Some(document) if Self::document_is_local(&document)? => {
                Self::decode_local_host(document, host_id)?;
                Ok(None)
            }
            Some(document) => {
                self.store
                    .validate_host_document(host_id.as_str(), &document.source)?;
                if Self::document_is_plugin(&document)? {
                    self.decode_plugin_host(document, host_id)?;
                    Ok(None)
                } else {
                    Self::decode_host(document, host_id).map(Some)
                }
            }
            None => Ok(None),
        }
    }

    /// Extended hosts can share directories with built-in hosts. Single-track zero-cloning ensures that each host returns its own pre-sorted projections.
    async fn list_plugin_hosts(
        &self,
    ) -> AppResult<Arc<[kerminal_application::connections::host_types::PluginHost]>> {
        self.list_plugin_host_records().await
    }

    /// Scanned and identified each host individually, and reviewed the directory revisions. Rejects any plugins that are unknown or cannot be extracted from the directory.
    ///
    /// @author kongweiguang
    async fn credential_reference_coverage(&self) -> AppResult<HostCredentialReferenceCoverage> {
        self.scan_credential_reference_coverage().await
    }

    /// If there is a missing field in a single read operation, or if the plugin type is incorrect or not available, it may lead to incorrect protocol handling. Such situations should be avoided.
    async fn load_plugin_host(
        &self,
        host_id: &HostId,
    ) -> AppResult<Option<kerminal_application::connections::host_types::PluginHost>> {
        self.load_plugin_host_record(host_id).await
    }

    /// The extended encoded configuration still goes through the host's transactions, keys, and revision gatekeeping process.
    async fn save_plugin_host(
        &self,
        host_id: HostId,
        draft: kerminal_application::connections::host_types::PluginHostDraft,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<kerminal_application::connections::host_types::PluginHost> {
        self.save_plugin_host_record(host_id, draft, expected_revision)
            .await
    }

    /// The local and remote files are located in the same directory. The single-track zero-cloning method returns pre-sorted local projections.
    ///
    /// @author kongweiguang
    async fn list_local_hosts(
        &self,
    ) -> AppResult<Arc<[kerminal_application::connections::management::ManagedLocalHost]>> {
        self.list_local_host_records().await
    }

    /// Local reading does not convert the network address of remote hosts into shell parameters.
    ///
    /// @author kongweiguang
    async fn load_local_host(
        &self,
        host_id: &HostId,
    ) -> AppResult<Option<kerminal_application::connections::management::ManagedLocalHost>> {
        self.load_local_host_record(host_id).await
    }

    /// Ciphertext references and host drafts are submitted together with the configured CAS through the configuration repository.
    ///
    /// @author kongweiguang
    async fn save_local_host(
        &self,
        host_id: HostId,
        draft: kerminal_application::connections::management::LocalHostDraft,
        environment_ref: Option<CredentialRef>,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<kerminal_application::connections::management::ManagedLocalHost> {
        self.save_local_host_record(host_id, draft, environment_ref, expected_revision)
            .await
    }

    /// Delete the shared lock using the host file, along with the revision and result, which are unknown for the gate.
    ///
    /// @author kongweiguang
    async fn delete_local_host(
        &self,
        host_id: &HostId,
        expected_revision: &ConfigRevision,
    ) -> AppResult<kerminal_application::connections::management::ManagedLocalHost> {
        self.delete_local_host_record(host_id, expected_revision)
            .await
    }

    /// The lease file is separated from the shared storage lock, and only holds an OS handle that can be safely released across await operations.
    ///
    /// @author kongweiguang
    async fn acquire_local_host_operation(&self) -> AppResult<Box<dyn Send>> {
        let store = self.store.clone();
        let file = task::spawn_blocking(move || store.acquire_local_host_operation())
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("获取本地主机操作锁失败", source)
            })??;
        Ok(Box::new(file))
    }

    /// The recovery logs use the same storage mechanism as the host, thereby avoiding concurrent local writes that could affect the sharing of shared references.
    ///
    /// @author kongweiguang
    async fn begin_local_host_recovery(
        &self,
        token: &kerminal_application::connections::management::LocalHostSaveRecoveryToken,
    ) -> AppResult<()> {
        let store = self.store.clone();
        let token = token.clone();
        task::spawn_blocking(move || store.begin_local_host_recovery(&token))
            .await
            .map_err(|source| {
                AppError::outcome_unknown_with_source("本地主机恢复记录登记结果未知", source)
            })?
    }

    /// Both startup and UI retry processes read from the same masking journal. There is no reliance on the token used in the previous process.
    ///
    /// @author kongweiguang
    async fn pending_local_host_recovery(
        &self,
    ) -> AppResult<Option<kerminal_application::connections::management::LocalHostSaveRecoveryToken>>
    {
        let store = self.store.clone();
        task::spawn_blocking(move || store.pending_local_host_recovery())
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("读取本地主机恢复记录失败", source)
            })?
    }

    /// Only the recovery logs related to this operation are cleaned up, to prevent the removal of subsequent operations due to the old UI interface.
    ///
    /// @author kongweiguang
    async fn finish_local_host_recovery(
        &self,
        token: &kerminal_application::connections::management::LocalHostSaveRecoveryToken,
    ) -> AppResult<()> {
        let store = self.store.clone();
        let token = token.clone();
        task::spawn_blocking(move || store.finish_local_host_recovery(&token))
            .await
            .map_err(|source| {
                AppError::outcome_unknown_with_source("本地主机恢复记录清理结果未知", source)
            })?
    }

    /// Only the remote host fields are updated, while the extensions remain unchanged. Local hosts with the same ID cannot be overwritten across different types.
    ///
    /// @author kongweiguang
    async fn save_host(
        &self,
        host_id: HostId,
        draft: HostDraft,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<ManagedHost> {
        let (mut document, existing) = self
            .editable_document(&host_id, expected_revision.as_ref())
            .await?;
        if let Some(current) = existing.as_ref()
            && (Self::document_is_local(current)? || Self::document_is_plugin(current)?)
        {
            return Err(AppError::conflict("主机标识已被本地主机使用"));
        }
        let now = timestamp_now();
        if existing.is_none() {
            set_integer(
                document.as_table_mut(),
                "schema_version",
                i64::from(HOST_SCHEMA_VERSION),
            );
            set_string(document.as_table_mut(), "created_at", &now);
            let ssh_options = ensure_table(document.as_table_mut(), "ssh_options")?;
            let terminal = ensure_table(ssh_options, "terminal")?;
            set_value(terminal, "connect_timeout_seconds", Value::from(30));
            set_value(
                terminal,
                "keepalive_seconds",
                Value::from(i64::from(
                    kerminal_domain::connections::DEFAULT_SSH_KEEPALIVE_SECONDS,
                )),
            );
        }
        apply_host_draft(&mut document, &host_id, draft, &now)?;

        let path = ConfigDocumentPath::Host(host_id.as_str().to_owned());
        let revision = self
            .configuration
            .write(path.clone(), document.to_string(), expected_revision)
            .await?;
        let saved = self
            .configuration
            .read(path)
            .await?
            .ok_or_else(|| AppError::infrastructure("保存后的主机配置无法重新读取"))?;
        if saved.revision != revision {
            return Err(AppError::conflict("主机配置在保存后再次变化，请重新读取"));
        }
        Self::decode_host(saved, &host_id)
    }

    /// Only the group and timestamp fields need to be edited; all other fields, extensions, and decorations remain unchanged. The target group and final CAS values are verified during the write lock process.
    ///
    /// @author kongweiguang
    async fn move_host_to_group(
        &self,
        host_id: HostId,
        group_id: Option<String>,
        expected_revision: ConfigRevision,
    ) -> AppResult<()> {
        let (mut document, _) = self
            .editable_document(&host_id, Some(&expected_revision))
            .await?;
        let root = document.as_table_mut();
        set_optional_string(root, "group_id", group_id.as_deref());
        set_string(root, "updated_at", &timestamp_now());
        self.configuration
            .write(
                ConfigDocumentPath::Host(host_id.as_str().to_owned()),
                document.to_string(),
                Some(expected_revision),
            )
            .await?;
        Ok(())
    }

    /// Delete the host according to the exact revision in the configuration storage synchronization transaction thread, and return the domain snapshot that was verified before deletion.
    async fn delete_host(
        &self,
        host_id: &HostId,
        expected_revision: &ConfigRevision,
    ) -> AppResult<ManagedHost> {
        self.ensure_host_writable().await?;
        let host = self
            .load_host(host_id)
            .await?
            .ok_or_else(|| AppError::not_found("连接主机不存在"))?;
        if &host.revision != expected_revision {
            return Err(AppError::conflict("主机配置已被其它操作修改，请刷新后删除"));
        }

        let store = self.store.clone();
        let id = host_id.clone();
        let revision = expected_revision.clone();
        let removed = task::spawn_blocking(move || store.delete_host_document(&id, &revision))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("主机删除事务任务意外终止", source)
            })??;
        if !removed {
            return Err(AppError::not_found("连接主机已被其它操作删除"));
        }
        Ok(host)
    }

    /// Read the entire group of documents. Priority is given to accessing the write-through memory index. If the file is missing, it indicates that the directory is empty.
    async fn load_groups(&self) -> AppResult<HostGroupSnapshot> {
        self.store.ensure_transactions_absent_fast()?;
        if let Some(cached) = self.store.cached_groups() {
            return Ok((*cached).clone());
        }
        let Some(document) = self
            .configuration
            .read(ConfigDocumentPath::HostGroups)
            .await?
        else {
            let empty = HostGroupSnapshot::default();
            self.store.set_cached_groups(Arc::new(empty.clone()));
            return Ok(empty);
        };
        let groups = parse_groups(&document.source)?;
        let snapshot = HostGroupSnapshot {
            groups,
            revision: Some(document.revision),
        };
        self.store.set_cached_groups(Arc::new(snapshot.clone()));
        Ok(snapshot)
    }

    /// Create or rename a group using the entire file’s CAS information, while keeping all other group entries intact.
    ///
    /// @author kongweiguang
    async fn save_group(
        &self,
        draft: HostGroupDraft,
        expected_revision: Option<ConfigRevision>,
    ) -> AppResult<HostGroupSnapshot> {
        let existing = self
            .configuration
            .read(ConfigDocumentPath::HostGroups)
            .await?;
        let mut document = match (expected_revision.as_ref(), existing.as_ref()) {
            (None, None) => DocumentMut::new(),
            (Some(expected), Some(current)) if expected == &current.revision => current
                .source
                .parse::<DocumentMut>()
                .map_err(corrupt_groups)?,
            _ => return Err(AppError::conflict("主机分组已被其它操作修改，请刷新后保存")),
        };
        let id = draft
            .id
            .ok_or_else(|| AppError::invalid("缺少主机分组标识"))?;
        let name = draft.name.trim();
        if name.is_empty() || name.chars().any(char::is_control) || name.chars().count() > 64 {
            return Err(AppError::invalid("分组名称必须为 1 到 64 个可见字符"));
        }
        if existing.is_none() {
            set_integer(
                document.as_table_mut(),
                "schema_version",
                i64::from(GROUP_SCHEMA_VERSION),
            );
        }
        let groups_item = document
            .as_table_mut()
            .entry("groups")
            .or_insert(Item::ArrayOfTables(ArrayOfTables::new()));
        if groups_item.as_array_of_tables().is_none() {
            return Err(corrupt_groups(HostDocumentError::InvalidGroups));
        }
        let groups = groups_item
            .as_array_of_tables_mut()
            .ok_or_else(|| corrupt_groups(HostDocumentError::InvalidGroups))?;
        let duplicate_name = groups.iter().any(|group| {
            group.get("id").and_then(Item::as_str) != Some(id.as_str())
                && group
                    .get("name")
                    .and_then(Item::as_str)
                    .is_some_and(|candidate| candidate.eq_ignore_ascii_case(name))
        });
        if duplicate_name {
            return Err(AppError::conflict("主机分组名称已存在"));
        }
        let index = groups
            .iter()
            .position(|group| group.get("id").and_then(Item::as_str) == Some(id.as_str()));
        let is_new = index.is_none();
        if is_new {
            groups.push(Table::new());
        }
        let index = index.unwrap_or(groups.len() - 1);
        let group = groups
            .get_mut(index)
            .ok_or_else(|| corrupt_groups(HostDocumentError::InvalidGroups))?;
        let created_at = group
            .get("created_at")
            .and_then(Item::as_str)
            .map(str::to_owned)
            .unwrap_or_else(timestamp_now);
        set_string(group, "id", &id);
        set_string(group, "name", name);
        set_integer(group, "sort_order", draft.sort_order);
        set_string(group, "created_at", &created_at);
        set_string(group, "updated_at", &timestamp_now());
        let revision = self
            .configuration
            .write(
                ConfigDocumentPath::HostGroups,
                document.to_string(),
                expected_revision,
            )
            .await?;
        self.load_groups().await.map(|mut snapshot| {
            snapshot.revision = Some(revision);
            snapshot
        })
    }

    /// The group files and all hosts with the same _host.group_id are submitted to the same storage journal. This ensures that there are no empty references during the migration of multiple files.
    async fn delete_group_and_reassign(
        &self,
        group_id: String,
        destination_group_id: Option<String>,
        expected_group_revision: ConfigRevision,
        expected_hosts: Vec<HostDocumentRevision>,
    ) -> AppResult<HostGroupDeletionReceipt> {
        self.ensure_host_writable().await?;
        let store = self.store.clone();
        let result = task::spawn_blocking(move || {
            store.delete_host_group_and_reassign(
                group_id,
                destination_group_id,
                expected_group_revision,
                expected_hosts,
            )
        })
        .await
        .map_err(|source| {
            AppError::infrastructure_with_source("分组迁移事务任务意外终止", source)
        })??;
        let snapshot = HostGroupSnapshot {
            groups: parse_groups(&result.groups.source)?,
            revision: Some(result.groups.revision),
        };
        Ok(HostGroupDeletionReceipt {
            groups: snapshot,
            reassigned_hosts: result.reassigned_hosts,
        })
    }

    /// The deletion of all hosts within a group and the update of groups are submitted to the same
    /// storage journal. After the transaction is confirmed, the credentials from the snapshot
    /// before deletion are used to reference remote/local/plugin credentials. This allows the
    /// application layer to clean up the ciphertext without references after security coverage
    /// scanning.
    ///
    /// @author kongweiguang
    async fn delete_group_and_hosts(
        &self,
        group_id: String,
        expected_group_revision: ConfigRevision,
        expected_hosts: Vec<HostDocumentRevision>,
    ) -> AppResult<DeletedHostGroupSnapshot> {
        self.ensure_host_writable().await?;
        let store = self.store.clone();
        let result = task::spawn_blocking(move || {
            store.delete_host_group_and_hosts(group_id, expected_group_revision, expected_hosts)
        })
        .await
        .map_err(|source| {
            AppError::infrastructure_with_source("分组级联删除事务任务意外终止", source)
        })??;
        let snapshot = HostGroupSnapshot {
            groups: parse_groups(&result.groups.source)?,
            revision: Some(result.groups.revision),
        };
        let deleted_hosts = result.deleted_hosts.len();
        let mut deleted_credential_references = Vec::new();
        let mut has_unproven_plugin_credentials = false;
        for deleted in result.deleted_hosts {
            let Ok(host_id) = HostId::parse(&deleted.host_id) else {
                has_unproven_plugin_credentials = true;
                continue;
            };
            let document = ConfigDocument {
                path: ConfigDocumentPath::Host(deleted.host_id),
                revision: deleted.revision,
                source: deleted.source,
            };
            match Self::document_is_local(&document) {
                Ok(true) => match Self::decode_local_host(document, &host_id) {
                    Ok(local) => deleted_credential_references.extend(local.environment_ref),
                    Err(_) => has_unproven_plugin_credentials = true,
                },
                Ok(false) => match Self::document_is_plugin(&document) {
                    Ok(true) => match self.decode_plugin_host(document, &host_id) {
                        Ok(host) => {
                            let resolved = self
                                .store
                                .host_types()
                                .get(&host.provider_id, &host.type_id)
                                .zip(host.configuration.as_ref())
                                .and_then(|(host_type, configuration)| {
                                    host_type
                                        .codec
                                        .credential_references(
                                            host.configuration_version,
                                            configuration,
                                        )
                                        .ok()
                                        .flatten()
                                });
                            if let Some(references) = resolved {
                                deleted_credential_references.extend(references);
                            } else {
                                has_unproven_plugin_credentials = true;
                            }
                        }
                        Err(_) => has_unproven_plugin_credentials = true,
                    },
                    Ok(false) => match Self::decode_host(document, &host_id) {
                        Ok(managed) => deleted_credential_references
                            .extend(collect_managed_host_credential_references(&managed)),
                        Err(_) => has_unproven_plugin_credentials = true,
                    },
                    Err(_) => has_unproven_plugin_credentials = true,
                },
                Err(_) => has_unproven_plugin_credentials = true,
            }
        }
        Ok(DeletedHostGroupSnapshot {
            groups: snapshot,
            deleted_hosts,
            deleted_credential_references,
            has_unproven_plugin_credentials,
        })
    }
}

#[async_trait]
impl HostConnectionRepository for HostConfigurationRepository {
    /// SSH and RDP runtime readers leverage the same UI schema parsing mechanisms and vault reference mappings.
    async fn load(&self, host_id: &HostId) -> AppResult<HostConnectionProfile> {
        let managed = self
            .load_host(host_id)
            .await?
            .ok_or_else(|| AppError::not_found("连接主机不存在"))?;
        Ok(HostConnectionProfile {
            host_id: managed.id,
            protocol: managed.protocol,
            endpoint: managed.endpoint,
            authentication: managed.authentication,
            rdp_password: managed.rdp_password,
            route: SshRoute {
                proxy: managed.route.proxy,
                jump_hosts: managed
                    .route
                    .jump_hosts
                    .into_iter()
                    .map(|jump| {
                        let authentication = jump.authentication.ok_or_else(|| {
                            AppError::invalid("跳板认证配置不完整，请编辑主机并补齐凭据")
                        })?;
                        Ok(kerminal_domain::connections::SshJumpHost {
                            endpoint: jump.endpoint,
                            authentication,
                        })
                    })
                    .collect::<AppResult<Vec<_>>>()?,
            },
            shell_dialect: RemoteShellDialect::Unknown,
            connect_timeout_ms: managed.connect_timeout_ms,
            keepalive_interval_ms: managed.keepalive_interval_ms,
            forward_agent: managed.terminal_options.forward_agent,
            host_key_policy: managed.terminal_options.host_key_policy,
        })
    }

    /// Extract the RDP fields from the data retrieved during the schema v3 operation. This helps to avoid issues related to credentials references and shared directories that may come from different versions of the schema.
    async fn load_rdp_host(&self, host_id: &HostId) -> AppResult<RdpHostSnapshot> {
        let managed = self
            .load_host(host_id)
            .await?
            .ok_or_else(|| AppError::not_found("连接主机不存在"))?;
        Ok(RdpHostSnapshot {
            host_id: managed.id,
            host_name: managed.name,
            protocol: managed.protocol,
            endpoint: managed.endpoint,
            password_ref: managed.rdp_password,
            shared_folders: managed.rdp_display.shared_folders,
        })
    }
}

#[async_trait]
impl SavedExternalTargetLookup for HostConfigurationRepository {
    /// Only external targets that meet the criteria of standardized endpoints and complete, ordered proxy chains are considered. Credentials of the host itself are not retrieved.
    async fn find_exact(&self, target: &ExternalTargetIdentity) -> AppResult<Option<HostId>> {
        let hosts = <Self as HostManagementRepository>::list_hosts(self).await?;
        Ok(hosts.iter().find_map(|host| {
            let endpoint_matches = same_endpoint(&host.endpoint, &target.endpoint);
            let jump_chain_matches = host.route.jump_hosts.len() == target.jump_hosts.len()
                && host
                    .route
                    .jump_hosts
                    .iter()
                    .zip(&target.jump_hosts)
                    .all(|(saved, requested)| same_endpoint(&saved.endpoint, requested));
            (host.protocol == target.protocol && endpoint_matches && jump_chain_matches)
                .then(|| host.id.clone())
        }))
    }
}

/// Compare the fully qualified endpoint after normalization according to the old external routing rules. User names remain case-sensitive.
fn same_endpoint(saved: &HostEndpoint, requested: &HostEndpoint) -> bool {
    canonical_host(&saved.host) == canonical_host(&requested.host)
        && saved.port == requested.port
        && saved.username.trim() == requested.username.trim()
}

/// Only the outer IPv6 brackets are removed, along with any trailing DNS dots. Case sensitivity of ASCII characters is also adjusted accordingly. No DNS resolution or IP rewriting is performed.
fn canonical_host(host: &str) -> String {
    let trimmed = host.trim();
    let unwrapped = trimmed
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(trimmed);
    unwrapped.trim_end_matches('.').to_ascii_lowercase()
}

/// Enumerate all valid ordinary host files, excluding group files, symbolic links, and insecure file names.
fn enumerate_host_ids(directory: &Path) -> AppResult<Vec<HostId>> {
    let metadata = match fs::symlink_metadata(directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(AppError::infrastructure_with_source(
                "读取主机目录失败",
                source,
            ));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(AppError::conflict("主机目录不是安全的普通目录"));
    }
    let entries = fs::read_dir(directory)
        .map_err(|source| AppError::infrastructure_with_source("读取主机文件列表失败", source))?;
    let mut ids = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| {
            AppError::infrastructure_with_source("读取主机文件列表失败", source)
        })?;
        let file_type = entry
            .file_type()
            .map_err(|source| AppError::infrastructure_with_source("检查主机文件失败", source))?;
        if !file_type.is_file() || entry.path().extension() != Some(OsStr::new("toml")) {
            continue;
        }
        let path = entry.path();
        let Some(id) = path.file_stem().and_then(OsStr::to_str) else {
            continue;
        };
        if ConfigDocumentPath::Host(id.to_owned())
            .relative_path()
            .is_err()
        {
            continue;
        }
        ids.push(HostId::parse(id).map_err(corrupt_host)?);
    }
    ids.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    Ok(ids)
}

/// Before decoding the type, any secret materials embedded at any level are recursively rejected.
fn parse_host_file(source: &str) -> AppResult<HostFile> {
    let value = toml::from_str::<toml::Value>(source).map_err(corrupt_host)?;
    if contains_inline_secret(&value) {
        return Err(corrupt_host(HostDocumentError::InlineSecret));
    }
    let file = toml::from_str::<HostFile>(source).map_err(corrupt_host)?;
    if file.schema_version != HOST_SCHEMA_VERSION {
        return Err(corrupt_host(HostDocumentError::UnsupportedSchema));
    }
    if file.protocol.trim().is_empty() {
        return Err(corrupt_host(HostDocumentError::MissingProtocol));
    }
    Ok(file)
}

/// Decodes the entire schema v1 document. No silent deletion or repair of corrupted entries is performed.
fn parse_groups(source: &str) -> AppResult<Vec<HostGroup>> {
    let file = toml::from_str::<GroupsFile>(source).map_err(corrupt_groups)?;
    if file.schema_version != GROUP_SCHEMA_VERSION {
        return Err(corrupt_groups(HostDocumentError::UnsupportedSchema));
    }
    let mut ids = std::collections::BTreeSet::new();
    let mut groups = Vec::with_capacity(file.groups.len());
    for group in file.groups {
        if group.id.is_empty() || !is_safe_group_id(&group.id) || !ids.insert(group.id.clone()) {
            return Err(corrupt_groups(HostDocumentError::InvalidGroups));
        }
        groups.push(HostGroup {
            id: group.id,
            name: group.name,
            sort_order: group.sort_order,
            created_at: group.created_at,
            updated_at: group.updated_at,
        });
    }
    groups.sort_by(|left, right| {
        left.sort_order
            .cmp(&right.sort_order)
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
    });
    Ok(groups)
}

/// Convert the uniquely identified schema model into a runtime profile. No additional host loader is required for this process.
///
/// @author kongweiguang
fn decode_route(
    options: &SshOptionsFile,
    host_id: &HostId,
) -> AppResult<kerminal_application::connections::management::HostRouteSettings> {
    let proxy = match options.proxy.protocol.as_str() {
        "none" => None,
        "http" => Some(ProxyProtocol::HttpConnect),
        "socks5" => Some(ProxyProtocol::Socks5),
        _ => return Err(corrupt_host(HostDocumentError::InvalidProxy)),
    };
    let proxy = proxy
        .map(|protocol| {
            let host = options.proxy.host.as_deref().unwrap_or_default();
            let port = options.proxy.port.unwrap_or_default();
            if host.trim().is_empty() || port == 0 {
                return Err(corrupt_host(HostDocumentError::InvalidProxy));
            }
            Ok(ProxyProfile {
                protocol,
                endpoint: HostEndpoint {
                    host: host.to_owned(),
                    port,
                    username: options.proxy.username.clone().unwrap_or_default(),
                },
                password: options
                    .proxy
                    .credential_ref
                    .as_deref()
                    .map(CredentialRef::new)
                    .transpose()
                    .map_err(|_| corrupt_host(HostDocumentError::InvalidCredentialReference))?,
            })
        })
        .transpose()?;
    let jump_hosts = options
        .jump_hosts
        .iter()
        .enumerate()
        .map(|(index, jump)| {
            let scope = format!("jump-{index}");
            let (authentication_mode, authentication) = decode_authentication(
                RemoteProtocol::Ssh,
                &jump.auth_type,
                jump.credential_ref.as_deref(),
                jump.secret_ref.as_deref(),
                jump.key_passphrase_ref.as_deref(),
                CredentialReferenceContext {
                    host_id,
                    kind: "jump-host",
                    scope: &scope,
                },
            )?;
            Ok(ManagedJumpHost {
                name: if jump.name.is_empty() {
                    format!("Jump {}", index + 1)
                } else {
                    jump.name.clone()
                },
                endpoint: HostEndpoint {
                    host: jump.host.clone(),
                    port: jump.port,
                    username: jump.username.clone(),
                },
                authentication,
                authentication_mode,
            })
        })
        .collect::<AppResult<Vec<_>>>()?;
    Ok(kerminal_application::connections::management::HostRouteSettings { proxy, jump_hosts })
}

/// The credentials context considers “host”, “kind”, and “scope” as indivisible decoding conditions.
///
/// @author kongweiguang
struct CredentialReferenceContext<'a> {
    host_id: &'a HostId,
    kind: &'a str,
    scope: &'a str,
}

/// It only processes historical authentication metadata. When a vault entry is missing, the status of unconfigured credentials remains visible.
///
/// @author kongweiguang
fn decode_authentication(
    protocol: RemoteProtocol,
    auth_type: &str,
    key_path: Option<&str>,
    secret_ref: Option<&str>,
    passphrase_ref: Option<&str>,
    reference_context: CredentialReferenceContext<'_>,
) -> AppResult<(HostAuthenticationMode, Option<SshAuthentication>)> {
    let CredentialReferenceContext {
        host_id,
        kind: credential_kind,
        scope,
    } = reference_context;
    // All declared paths must be verified through the sharing mechanism. Any missing paths can be left for later editing purposes, and should not be considered as corrupted configurations.
    if key_path.is_some_and(|path| !is_valid_private_key_path_str(path)) {
        return Err(corrupt_host(HostDocumentError::InvalidAuthentication));
    }
    let fields = AuthenticationFieldPresence::new(
        secret_ref.is_some(),
        key_path.is_some(),
        passphrase_ref.is_some(),
    );
    let mode = validate_authentication_fields(protocol, auth_type, fields)
        .map_err(|_| corrupt_host(HostDocumentError::InvalidAuthentication))?;
    if !matches!(protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp) {
        return Ok((mode, None));
    }
    let authentication = match mode {
        HostAuthenticationMode::Agent => Some(SshAuthentication::Agent),
        HostAuthenticationMode::NoAuth => Some(SshAuthentication::NoAuth),
        HostAuthenticationMode::Password => secret_ref
            .map(|reference| {
                decode_credential(
                    reference,
                    host_id,
                    credential_kind,
                    scope,
                    CredentialMaterial::Password,
                )
            })
            .transpose()?
            .map(|secret| SshAuthentication::Password { secret }),
        HostAuthenticationMode::PrivateKey => {
            if key_path.is_some_and(|path| path.starts_with("credential:")) {
                return Err(corrupt_host(HostDocumentError::InvalidCredentialReference));
            }
            let secret = secret_ref
                .map(|reference| {
                    decode_credential(
                        reference,
                        host_id,
                        credential_kind,
                        scope,
                        CredentialMaterial::PrivateKey,
                    )
                })
                .transpose()?;
            let passphrase = passphrase_ref
                .map(|reference| {
                    decode_credential(
                        reference,
                        host_id,
                        credential_kind,
                        scope,
                        CredentialMaterial::KeyPassphrase,
                    )
                })
                .transpose()?;
            Some(SshAuthentication::PrivateKey {
                path: key_path.map(PathBuf::from),
                secret,
                passphrase,
            })
        }
    };
    Ok((mode, authentication))
}

/// During runtime, the adapter verifies the ownership and type of materials referenced in the vault before accepting the credentials.
fn decode_credential(
    value: &str,
    host_id: &HostId,
    kind: &str,
    scope: &str,
    material: CredentialMaterial,
) -> AppResult<CredentialRef> {
    let reference = CredentialRef::new(value)
        .map_err(|_| corrupt_host(HostDocumentError::InvalidCredentialReference))?;
    let parsed = CredentialReference::parse(reference.clone()).map_err(corrupt_host)?;
    if parsed.host_id() != host_id
        || parsed.kind().as_str() != kind
        || !scope_matches(scope, parsed.scope().as_str())
        || parsed.material() != material
    {
        return Err(corrupt_host(HostDocumentError::InvalidCredentialReference));
    }
    Ok(reference)
}

/// Projections of private fields from the current schema are used as endpoints. Serial devices are stored only once and are derived from serial_device.
fn decode_endpoint(
    protocol: RemoteProtocol,
    file: &HostFile,
) -> AppResult<(HostEndpoint, Option<SerialSessionTarget>)> {
    if protocol == RemoteProtocol::Serial {
        if file.host.is_some() || file.port.is_some() || file.username.is_some() {
            return Err(corrupt_host(HostDocumentError::InvalidSerialSettings));
        }
        let serial = file
            .serial
            .as_ref()
            .ok_or_else(|| corrupt_host(HostDocumentError::InvalidSerialSettings))?;
        let target = decode_serial(serial)?;
        let host = target
            .device
            .to_str()
            .ok_or_else(|| corrupt_host(HostDocumentError::InvalidSerialSettings))?
            .to_owned();
        return Ok((
            HostEndpoint {
                host,
                port: 0,
                username: String::new(),
            },
            Some(target),
        ));
    }

    if file.serial.is_some() {
        return Err(corrupt_host(HostDocumentError::InvalidSerialSettings));
    }
    let endpoint = HostEndpoint {
        host: file
            .host
            .clone()
            .ok_or_else(|| corrupt_host(HostDocumentError::InvalidEndpoint))?,
        port: file
            .port
            .ok_or_else(|| corrupt_host(HostDocumentError::InvalidEndpoint))?,
        username: file
            .username
            .clone()
            .ok_or_else(|| corrupt_host(HostDocumentError::InvalidEndpoint))?,
    };
    Ok((endpoint, None))
}

/// Decodes the serial port fields in the v3 schema. Does not attempt to guess aliases or fill in missing fields during normal reading processes.
fn decode_serial(file: &SerialOptionsFile) -> AppResult<SerialSessionTarget> {
    let device = file.device.trim();
    if device.is_empty()
        || device != file.device
        || device.chars().any(char::is_control)
        || !(300..=4_000_000).contains(&file.baud_rate)
    {
        return Err(corrupt_host(HostDocumentError::InvalidSerialSettings));
    }
    let data_bits = match file.data_bits {
        5 => SerialDataBits::Five,
        6 => SerialDataBits::Six,
        7 => SerialDataBits::Seven,
        8 => SerialDataBits::Eight,
        _ => return Err(corrupt_host(HostDocumentError::InvalidSerialSettings)),
    };
    let stop_bits = match file.stop_bits {
        1 => SerialStopBits::One,
        2 => SerialStopBits::Two,
        _ => return Err(corrupt_host(HostDocumentError::InvalidSerialSettings)),
    };
    let parity = match file.parity.as_str() {
        "none" => SerialParity::None,
        "odd" => SerialParity::Odd,
        "even" => SerialParity::Even,
        _ => return Err(corrupt_host(HostDocumentError::InvalidSerialSettings)),
    };
    let flow_control = match file.flow_control.as_str() {
        "none" => SerialFlowControl::None,
        "xonxoff" => SerialFlowControl::Software,
        "rtscts" => SerialFlowControl::Hardware,
        _ => return Err(corrupt_host(HostDocumentError::InvalidSerialSettings)),
    };
    Ok(SerialSessionTarget {
        device: PathBuf::from(device),
        baud_rate: file.baud_rate,
        data_bits,
        stop_bits,
        parity,
        flow_control,
    })
}

/// Write the typed draft back into the current schema, keeping all normal tags intact. Blank remarks will not result in any redundant fields.
///
/// @author kongweiguang
fn apply_host_draft(
    document: &mut DocumentMut,
    host_id: &HostId,
    draft: HostDraft,
    now: &str,
) -> AppResult<()> {
    if draft
        .note
        .as_deref()
        .is_some_and(|note| !host_note_is_valid(note))
    {
        return Err(AppError::invalid(
            "主机备注不能超过 4096 个字符或包含不支持的控制字符",
        ));
    }
    let root = document.as_table_mut();
    set_string(root, "protocol", protocol_name(draft.protocol));
    set_string(root, "id", host_id.as_str());
    set_optional_string(root, "group_id", draft.group_id.as_deref());
    set_string(root, "name", draft.name.trim());
    set_optional_string(
        root,
        "note",
        draft.note.as_deref().filter(|note| !note.trim().is_empty()),
    );
    if draft.protocol == RemoteProtocol::Serial {
        let serial = draft
            .serial
            .as_ref()
            .ok_or_else(|| AppError::invalid("串口连接缺少串口参数"))?;
        validate_serial_target(serial)?;
        root.remove("host");
        root.remove("port");
        root.remove("username");
        write_serial_options(root, serial)?;
    } else {
        if draft.serial.is_some() {
            return Err(AppError::invalid("非串口连接不能包含串口参数"));
        }
        root.remove("serial");
        set_string(root, "host", draft.endpoint.host.trim());
        set_integer(root, "port", i64::from(draft.endpoint.port));
        set_string(root, "username", draft.endpoint.username.trim());
    }
    set_integer(root, "sort_order", draft.sort_order);
    set_string(root, "updated_at", now);
    if !root.contains_key("created_at") {
        set_string(root, "created_at", now);
    }
    write_host_options(root, &draft)?;
    if draft
        .tags
        .iter()
        .any(|tag| is_reserved_serial_host_tag(tag))
    {
        return Err(AppError::invalid(
            "串口参数必须保存到 serial 表，不能写入 tags",
        ));
    }
    set_string_array(root, "tags", &draft.tags);
    apply_authentication(
        root,
        host_id,
        draft.protocol,
        draft.authentication_mode,
        &draft.authentication,
        draft.rdp_password.as_ref(),
    )?;
    apply_route(document, &draft.route, host_id)?;
    Ok(())
}

/// Only the option keys that the editor can access are updated. The RDP directory remains unchanged, and the duration must be represented without any loss of information.
///
/// @author kongweiguang
fn write_host_options(root: &mut Table, draft: &HostDraft) -> AppResult<()> {
    if !draft.connect_timeout_ms.is_multiple_of(1000)
        || draft
            .keepalive_interval_ms
            .is_some_and(|value| !value.is_multiple_of(1000))
    {
        return Err(AppError::invalid("主机连接超时与心跳必须使用整秒"));
    }
    if draft
        .sftp_options
        .local_start_directory
        .as_ref()
        .is_some_and(|value| value.to_str().is_none())
    {
        return Err(AppError::invalid("SFTP 本地起始目录必须能编码为 UTF-8"));
    }
    let ssh = ensure_table(root, "ssh_options")?;
    let terminal = ensure_table(ssh, "terminal")?;
    set_integer(
        terminal,
        "connect_timeout_seconds",
        (draft.connect_timeout_ms / 1000) as i64,
    );
    set_integer(
        terminal,
        "keepalive_seconds",
        (draft.keepalive_interval_ms.unwrap_or(0) / 1000) as i64,
    );
    set_value(
        terminal,
        "forward_agent",
        Value::from(draft.terminal_options.forward_agent),
    );
    set_string(
        terminal,
        "host_key_policy",
        match draft.terminal_options.host_key_policy {
            SshHostKeyPolicy::AutoTrust => "autoTrust",
            SshHostKeyPolicy::Strict => "strict",
        },
    );
    set_optional_string(terminal, "term", draft.terminal_options.term.as_deref());
    set_optional_string(
        terminal,
        "working_directory",
        draft.terminal_options.initial_working_directory.as_deref(),
    );
    let sftp = ensure_table(ssh, "sftp")?;
    set_value(sftp, "enabled", Value::from(draft.sftp_options.enabled));
    set_optional_string(
        sftp,
        "local_start_directory",
        draft
            .sftp_options
            .local_start_directory
            .as_ref()
            .and_then(|value| value.to_str()),
    );
    set_optional_string(
        sftp,
        "remote_start_directory",
        draft.sftp_options.remote_start_directory.as_deref(),
    );
    set_value(
        sftp,
        "preserve_mtime",
        Value::from(draft.sftp_options.preserve_mtime),
    );
    set_value(
        sftp,
        "follow_source_symlinks",
        Value::from(draft.sftp_options.follow_source_symlinks),
    );
    if let Some(concurrency) = draft.sftp_options.concurrency {
        set_integer(sftp, "concurrency", i64::from(concurrency));
    } else {
        sftp.remove("concurrency");
    }
    let rdp = ensure_table(root, "rdp_options")?;
    set_string(
        rdp,
        "client_mode",
        match draft.rdp_display.client_mode {
            RdpClientMode::Embedded => "embedded",
            RdpClientMode::External => "external",
        },
    );
    write_rdp_shared_folders(rdp, &draft.rdp_display.shared_folders)?;
    set_value(rdp, "fullscreen", Value::from(draft.rdp_display.fullscreen));
    for (key, value) in [
        ("width", draft.rdp_display.width),
        ("height", draft.rdp_display.height),
    ] {
        if let Some(value) = value {
            set_integer(rdp, key, i64::from(value));
        } else {
            rdp.remove(key);
        }
    }
    Ok(())
}

/// By using the same names for shared tables, the comments and extended fields of the original table are retained. When a directory is deleted, only the table associated with that directory is removed.
/// @author kongweiguang
fn write_rdp_shared_folders(rdp: &mut Table, folders: &[RdpSharedFolder]) -> AppResult<()> {
    if let Some(array) = rdp.get_mut("shared_folders").and_then(Item::as_array_mut) {
        let previous = array.iter().cloned().collect::<Vec<_>>();
        let mut rows = Vec::with_capacity(folders.len());
        for folder in folders {
            let path = folder
                .path
                .to_str()
                .ok_or_else(|| AppError::invalid("RDP 共享目录路径必须能编码为 UTF-8"))?;
            let mut row = previous
                .iter()
                .find(|value| {
                    value
                        .as_inline_table()
                        .and_then(|table| table.get("name"))
                        .and_then(Value::as_str)
                        == Some(folder.name.as_str())
                })
                .cloned()
                .unwrap_or_else(|| Value::InlineTable(toml_edit::InlineTable::new()));
            let table = row
                .as_inline_table_mut()
                .ok_or_else(|| AppError::invalid("RDP 共享目录表格式无效"))?;
            for (key, mut value) in [
                ("name", Value::from(folder.name.as_str())),
                ("path", Value::from(path)),
                ("read_only", Value::from(folder.read_only)),
            ] {
                if let Some(existing) = table.get_mut(key) {
                    *value.decor_mut() = existing.decor().clone();
                    *existing = value;
                } else {
                    table.insert(key, value);
                }
            }
            rows.push(row);
        }
        array.clear();
        array.extend(rows);
        return Ok(());
    }
    let previous = rdp.get("shared_folders").and_then(Item::as_array_of_tables);
    let mut tables = ArrayOfTables::new();
    for folder in folders {
        let path = folder
            .path
            .to_str()
            .ok_or_else(|| AppError::invalid("RDP 共享目录路径必须能编码为 UTF-8"))?;
        let mut table = previous
            .and_then(|items| {
                items.iter().find(|item| {
                    item.get("name").and_then(Item::as_str) == Some(folder.name.as_str())
                })
            })
            .cloned()
            .unwrap_or_default();
        set_string(&mut table, "name", &folder.name);
        set_string(&mut table, "path", path);
        set_value(&mut table, "read_only", Value::from(folder.read_only));
        tables.push(table);
    }
    if folders.is_empty() {
        rdp.remove("shared_folders");
    } else {
        rdp.insert("shared_folders", Item::ArrayOfTables(tables));
    }
    Ok(())
}

/// Write the verified field settings for serial communication to a unique, persistent storage location. Also, keep any unknown extended fields present in that table.
fn write_serial_options(root: &mut Table, serial: &SerialSessionTarget) -> AppResult<()> {
    let device = serial
        .device
        .to_str()
        .ok_or_else(|| AppError::invalid("串口设备路径必须能编码为 UTF-8"))?;
    let table = ensure_table(root, "serial")?;
    set_string(table, "device", device);
    set_integer(table, "baud_rate", i64::from(serial.baud_rate));
    set_integer(
        table,
        "data_bits",
        i64::from(serial_data_bits(serial.data_bits)),
    );
    set_integer(
        table,
        "stop_bits",
        i64::from(serial_stop_bits(serial.stop_bits)),
    );
    set_string(table, "parity", serial_parity(serial.parity));
    set_string(
        table,
        "flow_control",
        serial_flow_control(serial.flow_control),
    );
    Ok(())
}

/// Reject paths or baud rates that cannot be represented without loss in the current format. This prevents the need to read-back data and reconfigure it for another serial port after writing it.
fn validate_serial_target(serial: &SerialSessionTarget) -> AppResult<()> {
    let device = serial
        .device
        .to_str()
        .ok_or_else(|| AppError::invalid("串口设备路径必须能编码为 UTF-8"))?;
    if device.trim().is_empty()
        || device.trim() != device
        || device.chars().any(char::is_control)
        || !(300..=4_000_000).contains(&serial.baud_rate)
    {
        return Err(AppError::invalid("串口设备路径或波特率无效"));
    }
    Ok(())
}

/// Map the domain data bit enumeration to integer values used in the configuration documents.
fn serial_data_bits(value: SerialDataBits) -> u8 {
    match value {
        SerialDataBits::Five => 5,
        SerialDataBits::Six => 6,
        SerialDataBits::Seven => 7,
        SerialDataBits::Eight => 8,
    }
}

/// Map the field stop bit enumeration to integer values used in the configuration document.
fn serial_stop_bits(value: SerialStopBits) -> u8 {
    match value {
        SerialStopBits::One => 1,
        SerialStopBits::Two => 2,
    }
}

/// Encode the domain validation enumeration as a unique value for the current document.
fn serial_parity(value: SerialParity) -> &'static str {
    match value {
        SerialParity::None => "none",
        SerialParity::Even => "even",
        SerialParity::Odd => "odd",
    }
}

/// Encode the domain flow control enumeration as a unique value for the current document.
fn serial_flow_control(value: SerialFlowControl) -> &'static str {
    match value {
        SerialFlowControl::None => "none",
        SerialFlowControl::Software => "xonxoff",
        SerialFlowControl::Hardware => "rtscts",
    }
}

/// When modifying proxy and jump server configuration fields, the subtables not managed by the editor in the SSH options should also be retained.
fn apply_route(
    document: &mut DocumentMut,
    route: &kerminal_application::connections::management::HostRouteSettings,
    host_id: &HostId,
) -> AppResult<()> {
    let ssh_options = ensure_table(document.as_table_mut(), "ssh_options")?;
    let proxy = ensure_table(ssh_options, "proxy")?;
    match route.proxy.as_ref() {
        None => {
            set_string(proxy, "protocol", "none");
            for field in ["host", "port", "username", "credential_ref"] {
                proxy.remove(field);
            }
        }
        Some(profile) => {
            set_string(
                proxy,
                "protocol",
                match profile.protocol {
                    ProxyProtocol::HttpConnect => "http",
                    ProxyProtocol::Socks5 => "socks5",
                },
            );
            set_string(proxy, "host", &profile.endpoint.host);
            set_integer(proxy, "port", i64::from(profile.endpoint.port));
            set_optional_string(proxy, "username", nonempty(&profile.endpoint.username));
            set_optional_string(
                proxy,
                "credential_ref",
                profile.password.as_ref().map(CredentialRef::as_str),
            );
        }
    }

    let jumps_item = ssh_options
        .entry("jump_hosts")
        .or_insert(Item::ArrayOfTables(ArrayOfTables::new()));
    if jumps_item.as_array_of_tables().is_none() {
        *jumps_item = Item::ArrayOfTables(ArrayOfTables::new());
    }
    let jumps = jumps_item
        .as_array_of_tables_mut()
        .ok_or_else(|| corrupt_host(HostDocumentError::InvalidJumpHosts))?;
    for (index, jump) in route.jump_hosts.iter().enumerate() {
        if index >= jumps.len() {
            jumps.push(Table::new());
        }
        let table = jumps
            .get_mut(index)
            .ok_or_else(|| corrupt_host(HostDocumentError::InvalidJumpHosts))?;
        set_string(table, "name", &jump.name);
        set_string(table, "host", &jump.endpoint.host);
        set_integer(table, "port", i64::from(jump.endpoint.port));
        set_string(table, "username", &jump.endpoint.username);
        if let Some(authentication) = &jump.authentication {
            validate_auth_reference(
                authentication,
                host_id,
                "jump-host",
                &format!("jump-{index}"),
            )?;
        }
        write_auth_fields(
            table,
            jump.authentication_mode,
            jump.authentication.as_ref(),
        )?;
    }
    while jumps.len() > route.jump_hosts.len() {
        jumps.remove(jumps.len() - 1);
    }
    Ok(())
}

/// Only opaque references and key paths are serialized. Secret materials remain within the vault of CredentialService at all times.
fn apply_authentication(
    root: &mut Table,
    host_id: &HostId,
    protocol: RemoteProtocol,
    authentication_mode: HostAuthenticationMode,
    authentication: &Option<SshAuthentication>,
    rdp_password: Option<&CredentialRef>,
) -> AppResult<()> {
    if protocol == RemoteProtocol::Rdp {
        if !matches!(
            authentication_mode,
            HostAuthenticationMode::Agent | HostAuthenticationMode::Password
        ) {
            return Err(AppError::invalid("RDP 不支持该认证模式"));
        }
        set_string(
            root,
            "auth_type",
            if authentication_mode == HostAuthenticationMode::Agent {
                "agent"
            } else {
                "password"
            },
        );
        if let Some(reference) = rdp_password {
            validate_credential_reference(
                reference,
                host_id,
                "rdp-host",
                "target",
                CredentialMaterial::Password,
            )?;
        }
        set_optional_string(root, "secret_ref", rdp_password.map(CredentialRef::as_str));
        root.remove("credential_ref");
        root.remove("key_passphrase_ref");
        return Ok(());
    }
    if !matches!(protocol, RemoteProtocol::Ssh | RemoteProtocol::Sftp) {
        if protocol == RemoteProtocol::Rdp {
            return Err(AppError::invalid("RDP 认证字段无效"));
        }
        set_string(root, "auth_type", "agent");
        for field in ["credential_ref", "secret_ref", "key_passphrase_ref"] {
            root.remove(field);
        }
        return Ok(());
    }
    if let Some(authentication) = authentication.as_ref() {
        validate_auth_reference(authentication, host_id, "ssh-host", "target")?;
        if !authentication_matches_mode(authentication_mode, authentication) {
            return Err(AppError::invalid("SSH 认证模式与凭据字段不匹配"));
        }
    }
    write_auth_fields(root, authentication_mode, authentication.as_ref())?;
    Ok(())
}

/// Map the current SSH authentication mode to a path or reference field. No secret text will be written down.
fn write_auth_fields(
    table: &mut Table,
    mode: HostAuthenticationMode,
    authentication: Option<&SshAuthentication>,
) -> AppResult<()> {
    match (mode, authentication) {
        (HostAuthenticationMode::Agent, None | Some(SshAuthentication::Agent)) => {
            set_string(table, "auth_type", "agent");
            for field in ["credential_ref", "secret_ref", "key_passphrase_ref"] {
                table.remove(field);
            }
        }
        (HostAuthenticationMode::NoAuth, None | Some(SshAuthentication::NoAuth)) => {
            set_string(table, "auth_type", "none");
            for field in ["credential_ref", "secret_ref", "key_passphrase_ref"] {
                table.remove(field);
            }
        }
        (HostAuthenticationMode::Password, None) => {
            set_string(table, "auth_type", "password");
            table.remove("credential_ref");
            table.remove("secret_ref");
            table.remove("key_passphrase_ref");
        }
        (HostAuthenticationMode::Password, Some(SshAuthentication::Password { secret })) => {
            set_string(table, "auth_type", "password");
            table.remove("credential_ref");
            set_string(table, "secret_ref", secret.as_str());
            table.remove("key_passphrase_ref");
        }
        (HostAuthenticationMode::PrivateKey, None) => {
            set_string(table, "auth_type", "key");
            for field in ["credential_ref", "secret_ref", "key_passphrase_ref"] {
                table.remove(field);
            }
        }
        (
            HostAuthenticationMode::PrivateKey,
            Some(SshAuthentication::PrivateKey {
                path,
                secret,
                passphrase,
            }),
        ) => {
            set_string(table, "auth_type", "key");
            let path = path
                .as_deref()
                .map(|path| {
                    if !is_valid_private_key_path(path) {
                        return Err(AppError::invalid(
                            "私钥路径必须非空、非纯空白且不含控制字符",
                        ));
                    }
                    path.to_str()
                        .ok_or_else(|| AppError::invalid("私钥路径必须能以 UTF-8 保存"))
                })
                .transpose()?;
            set_optional_string(table, "credential_ref", path);
            set_optional_string(
                table,
                "secret_ref",
                secret.as_ref().map(CredentialRef::as_str),
            );
            set_optional_string(
                table,
                "key_passphrase_ref",
                passphrase.as_ref().map(CredentialRef::as_str),
            );
        }
        _ => return Err(AppError::invalid("认证模式与凭据字段不匹配")),
    }
    Ok(())
}

/// Rejects vault references from other hosts, scopes, or credential types before saving.
fn validate_auth_reference(
    authentication: &SshAuthentication,
    host_id: &HostId,
    kind: &str,
    scope: &str,
) -> AppResult<()> {
    match authentication {
        SshAuthentication::Agent | SshAuthentication::NoAuth => Ok(()),
        SshAuthentication::Password { secret } => validate_credential_reference(
            secret,
            host_id,
            kind,
            scope,
            CredentialMaterial::Password,
        ),
        SshAuthentication::PrivateKey {
            secret, passphrase, ..
        } => {
            if let Some(secret) = secret {
                validate_credential_reference(
                    secret,
                    host_id,
                    kind,
                    scope,
                    CredentialMaterial::PrivateKey,
                )?;
            }
            if let Some(passphrase) = passphrase {
                validate_credential_reference(
                    passphrase,
                    host_id,
                    kind,
                    scope,
                    CredentialMaterial::KeyPassphrase,
                )?;
            }
            Ok(())
        }
    }
}

/// For persistent, opaque tokens, it is necessary to verify all components of the vault reference identity.
fn validate_credential_reference(
    reference: &CredentialRef,
    host_id: &HostId,
    kind: &str,
    scope: &str,
    material: CredentialMaterial,
) -> AppResult<()> {
    let parsed = CredentialReference::parse(reference.clone()).map_err(corrupt_host)?;
    if parsed.host_id() != host_id
        || parsed.kind().as_str() != kind
        || !scope_matches(scope, parsed.scope().as_str())
        || parsed.material() != material
    {
        return Err(corrupt_host(HostDocumentError::InvalidCredentialReference));
    }
    Ok(())
}

/// The reconfiguration of jumpboards ensures that entities retain references to their previous
/// locations. It still verifies that these references belong to the same host’s “jump scope”,
/// rather than relying on the current location. Other credentials remain in their original scopes,
/// or in new scopes with unique suffixes, thereby preventing any issues related to target/proxy
/// credential strings.
/// @author kongweiguang
fn scope_matches(expected: &str, actual: &str) -> bool {
    if expected
        .strip_prefix("jump-")
        .is_some_and(|index| index.parse::<u32>().is_ok())
    {
        return jump_scope_matches(actual);
    }
    actual == expected
        || actual
            .strip_prefix(expected)
            .is_some_and(|suffix| suffix.starts_with('-') && suffix.len() > 1)
}

/// Accept formatted legacy bootstrap indexes along with their unique suffixes. The reference is still bound to the host, kind, and material by means of peripheral verification mechanisms.
/// @author kongweiguang
fn jump_scope_matches(actual: &str) -> bool {
    let Some(value) = actual.strip_prefix("jump-") else {
        return false;
    };
    let (index_text, suffix) = match value.split_once('-') {
        Some((index, suffix)) => (index, Some(suffix)),
        None => (value, None),
    };
    let Ok(index) = index_text.parse::<u32>() else {
        return false;
    };
    index.to_string() == index_text && suffix.is_none_or(|suffix| !suffix.is_empty())
}

/// Ensure that the auth_type field in the current host configuration matches the value used during runtime authentication enumeration, to prevent any potential silent downgrades.
fn authentication_matches_mode(
    mode: HostAuthenticationMode,
    authentication: &SshAuthentication,
) -> bool {
    matches!(
        (mode, authentication),
        (HostAuthenticationMode::Agent, SshAuthentication::Agent)
            | (HostAuthenticationMode::NoAuth, SshAuthentication::NoAuth)
            | (
                HostAuthenticationMode::Password,
                SshAuthentication::Password { .. }
            )
            | (
                HostAuthenticationMode::PrivateKey,
                SshAuthentication::PrivateKey { .. }
            )
    )
}

/// Recursively discard credentials that are prohibited from being used, preventing them from being retained as extended fields.
fn contains_inline_secret(value: &toml::Value) -> bool {
    match value {
        toml::Value::Table(table) => table.iter().any(|(key, value)| {
            let normalized = key
                .chars()
                .filter(|character| character.is_ascii_alphanumeric())
                .flat_map(char::to_lowercase)
                .collect::<String>();
            matches!(
                normalized.as_str(),
                "password"
                    | "credentialsecret"
                    | "inlineprivatekey"
                    | "keypassphrase"
                    | "keypassphrasesecret"
            ) || contains_inline_secret(value)
        }),
        toml::Value::Array(values) => values.iter().any(contains_inline_secret),
        _ => false,
    }
}

/// Set the scalar value and retain the original TOML formatting, including comments attached to the field values.
fn set_value(table: &mut Table, key: &str, mut replacement: Value) {
    if let Some(existing) = table.get_mut(key).and_then(Item::as_value_mut) {
        *replacement.decor_mut() = existing.decor().clone();
        *existing = replacement;
    } else {
        table.insert(key, Item::Value(replacement));
    }
}

/// Strings are written into the compatible schema without destroying any annotations present on the original values.
fn set_string(table: &mut Table, key: &str, value: &str) {
    set_value(table, key, Value::from(value));
}

/// Write an integer using the same path, with the TOML format being preserved for decoration purposes.
fn set_integer(table: &mut Table, key: &str, value: i64) {
    set_value(table, key, Value::from(value));
}

/// A optional string can be written here. If the value is missing, only this field will be removed.
fn set_optional_string(table: &mut Table, key: &str, value: Option<&str>) {
    if let Some(value) = value {
        set_string(table, key, value);
    } else {
        table.remove(key);
    }
}

/// Replace an existing array of strings, while retaining the metadata of adjacent hosts.
fn set_string_array(table: &mut Table, key: &str, values: &[String]) {
    let mut array = toml_edit::Array::new();
    for item in values {
        array.push(item.as_str());
    }
    set_value(table, key, Value::Array(array));
}

/// Ensure that the TOML subtable exists; if there are any shape conflicts, an explicit failure will be reported, and the original scalar value will not be overwritten.
fn ensure_table<'a>(table: &'a mut Table, key: &str) -> AppResult<&'a mut Table> {
    let item = table
        .entry(key)
        .or_insert_with(|| Item::Table(Table::new()));
    item.as_table_mut()
        .ok_or_else(|| corrupt_host(HostDocumentError::InvalidNestedTable))
}

/// The frozen protocol tokens are parsed into a format suitable for decoding and sharing authentication credentials.
fn protocol_from_token(value: &str) -> Option<RemoteProtocol> {
    match value {
        "ssh" => Some(RemoteProtocol::Ssh),
        "sftp" => Some(RemoteProtocol::Sftp),
        "telnet" => Some(RemoteProtocol::Telnet),
        "serial" => Some(RemoteProtocol::Serial),
        "rdp" => Some(RemoteProtocol::Rdp),
        _ => None,
    }
}

/// Use an explicit protocol allowlist for decoding, to avoid misinterpreting unknown future values as SSH.
fn parse_protocol(value: &str) -> AppResult<RemoteProtocol> {
    protocol_from_token(value).ok_or_else(|| corrupt_host(HostDocumentError::InvalidProtocol))
}

/// It indicates the status of the three persistent credentials fields related to host and jump server authentication configurations.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct AuthenticationFieldPresence {
    has_secret_ref: bool,
    has_private_key_path: bool,
    has_key_passphrase_ref: bool,
}

impl AuthenticationFieldPresence {
    /// Use the existence of fields to construct combined validation inputs, thereby avoiding the need for the caller to manually map field names.
    pub(crate) const fn new(
        has_secret_ref: bool,
        has_private_key_path: bool,
        has_key_passphrase_ref: bool,
    ) -> Self {
        Self {
            has_secret_ref,
            has_private_key_path,
            has_key_passphrase_ref,
        }
    }

    /// Returns true if either of the reference/path fields exists. This mode is used for authentication without any credentials.
    const fn any(self) -> bool {
        self.has_secret_ref || self.has_private_key_path || self.has_key_passphrase_ref
    }
}

/// Failed to perform shared authentication verification. This category is used to configure how to handle errors during startup verification, such as discrepancies in error messages or unified failures at the parsing level.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AuthenticationFieldError {
    UnsupportedMode,
    InvalidFieldCombination,
}

/// Unify the parsing of host authentication mode tokens, so that both reading and configuration validation can use the same allowlist.
/// @author kongweiguang
fn parse_auth_type(value: &str) -> Option<HostAuthenticationMode> {
    match value {
        "agent" => Some(HostAuthenticationMode::Agent),
        "password" => Some(HostAuthenticationMode::Password),
        "key" => Some(HostAuthenticationMode::PrivateKey),
        "none" => Some(HostAuthenticationMode::NoAuth),
        _ => None,
    }
}

/// Unified determination of the persistent authentication modes allowed by various protocols, to avoid discrepancies in read checks and file verification processes.
/// @author kongweiguang
fn authentication_mode_supported(protocol: RemoteProtocol, mode: HostAuthenticationMode) -> bool {
    match protocol {
        RemoteProtocol::Ssh | RemoteProtocol::Sftp => true,
        RemoteProtocol::Rdp => {
            matches!(
                mode,
                HostAuthenticationMode::Agent | HostAuthenticationMode::Password
            )
        }
        RemoteProtocol::Telnet | RemoteProtocol::Serial => {
            matches!(mode, HostAuthenticationMode::Agent)
        }
    }
}

/// It defines the unique rules for combining the verification protocol, auth_type, and credentials fields. This entry must be shared by both the parsing layer and the startup verification process.
///
/// For SSH/SFTP, the "Agent" and "none" options reject any credential fields. The password can only
/// be set to "secret_ref"; the private key allows setting of both path and two references. For RDP,
/// only the "Agent" and "password" options are allowed, with "secret_ref" still being possible. For
/// Telnet/serial connections, only agents without references are allowed.
/// @author kongweiguang
pub(crate) fn validate_authentication_fields(
    protocol: RemoteProtocol,
    auth_type: &str,
    fields: AuthenticationFieldPresence,
) -> Result<HostAuthenticationMode, AuthenticationFieldError> {
    let mode = parse_auth_type(auth_type).ok_or(AuthenticationFieldError::UnsupportedMode)?;
    if !authentication_mode_supported(protocol, mode) {
        return Err(AuthenticationFieldError::UnsupportedMode);
    }
    let valid = match (protocol, mode) {
        (
            RemoteProtocol::Ssh | RemoteProtocol::Sftp,
            HostAuthenticationMode::Agent | HostAuthenticationMode::NoAuth,
        ) => !fields.any(),
        (RemoteProtocol::Ssh | RemoteProtocol::Sftp, HostAuthenticationMode::Password) => {
            !fields.has_private_key_path && !fields.has_key_passphrase_ref
        }
        (RemoteProtocol::Ssh | RemoteProtocol::Sftp, HostAuthenticationMode::PrivateKey) => true,
        (RemoteProtocol::Rdp, HostAuthenticationMode::Agent | HostAuthenticationMode::Password) => {
            !fields.has_private_key_path && !fields.has_key_passphrase_ref
        }
        (RemoteProtocol::Telnet | RemoteProtocol::Serial, HostAuthenticationMode::Agent) => {
            !fields.any()
        }
        _ => false,
    };
    if valid {
        Ok(mode)
    } else {
        Err(AuthenticationFieldError::InvalidFieldCombination)
    }
}

/// Use the same authentication rules for different protocol names in the configuration text. This avoids the need to create separate branches for initialization checks.
/// @author kongweiguang
pub(crate) fn validate_authentication_fields_for_protocol_name(
    protocol: &str,
    auth_type: &str,
    fields: AuthenticationFieldPresence,
) -> Result<HostAuthenticationMode, AuthenticationFieldError> {
    let protocol =
        protocol_from_token(protocol).ok_or(AuthenticationFieldError::UnsupportedMode)?;
    validate_authentication_fields(protocol, auth_type, fields)
}

/// Returns the standard protocol token required for accessing the current host’s documentation.
fn protocol_name(protocol: RemoteProtocol) -> &'static str {
    match protocol {
        RemoteProtocol::Ssh => "ssh",
        RemoteProtocol::Sftp => "sftp",
        RemoteProtocol::Telnet => "telnet",
        RemoteProtocol::Serial => "serial",
        RemoteProtocol::Rdp => "rdp",
    }
}

/// Do not persistently use empty optional proxy credentials or usernames as valid configuration values. This can lead to misleading information.
fn nonempty(value: &str) -> Option<&str> {
    (!value.trim().is_empty()).then_some(value)
}

/// Generate stable millisecond timestamp strings that are compatible with existing file metadata.
fn timestamp_now() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis())
        .to_string()
}

/// Verify the syntax of the security file names used by the host group documents.
fn is_safe_group_id(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
}

/// In schema v3, if the proxy metadata is missing, it indicates that the host is not configured with a proxy server.
fn default_proxy_protocol() -> String {
    "none".to_owned()
}

/// If the required port is not available, the default port used by the existing SSH gateway will be adopted.
fn default_ssh_port() -> u16 {
    22
}

/// When optional jumpstart authentication is not available, the current SSH agent default settings will be used.
fn default_auth_type() -> String {
    "agent".to_owned()
}

/// For schema v3 files that lack terminal options, the current SSH timeout will be applied.
fn default_connect_timeout_seconds() -> u16 {
    30
}

/// The default keepalive interval refers to the default value in the framework (30 seconds). Setting it to zero indicates an explicit shutdown of the feature.
///
/// @author kongweiguang
fn default_keepalive_seconds() -> u16 {
    kerminal_domain::connections::DEFAULT_SSH_KEEPALIVE_SECONDS
}

/// Let the omitted SFTP enabled field follow the current default setting for the application type. This avoids any conflicts with the product’s semantic definitions caused by incorrect configuration of the adapter.
fn default_sftp_enabled() -> bool {
    HostSftpOptions::default().enabled
}

/// Let the omitted SFTP timestamp field remain, following the default setting of the new host. This ensures that the behavior of the read and edit forms remains consistent.
fn default_preserve_mtime() -> bool {
    HostSftpOptions::default().preserve_mtime
}

/// Let the omitted RDP fullscreen field reuse the default settings of the current launcher. This prevents any inconsistencies in configuration settings.
fn default_rdp_fullscreen() -> bool {
    RdpDisplayOptions::default().fullscreen
}

/// The error context is kept fixed and masked, while a typed configuration corruption error is returned.
#[derive(Debug, thiserror::Error)]
enum HostDocumentError {
    #[error("host document ID does not match its file name")]
    PathMismatch,
    #[error("unsupported host or group schema version")]
    UnsupportedSchema,
    #[error("host schema requires an explicit protocol")]
    MissingProtocol,
    #[error("host protocol is not supported")]
    InvalidProtocol,
    #[error("host authentication metadata is invalid")]
    InvalidAuthentication,
    #[error("vault credential reference is invalid or belongs to another host")]
    InvalidCredentialReference,
    #[error("inline credentials are forbidden in host configuration")]
    InlineSecret,
    #[error("serial settings are invalid")]
    InvalidSerialSettings,
    #[error("network endpoint fields are incomplete")]
    InvalidEndpoint,
    #[error("proxy settings are invalid")]
    InvalidProxy,
    #[error("jump host settings are invalid")]
    InvalidJumpHosts,
    #[error("host TOML nested table has an invalid shape")]
    InvalidNestedTable,
    #[error("host group document has invalid entries")]
    InvalidGroups,
}

/// Attach the typed source information of the masking process to the configuration file, along with details about any recovery errors that may occur.
fn corrupt_host<E>(source: E) -> AppError
where
    E: std::error::Error + Send + Sync + 'static,
{
    AppError::configuration_corrupt("主机配置").with_source(source)
}

/// Attach the typed source information of the masking process to the host group, thereby categorizing recovery errors accordingly.
fn corrupt_groups<E>(source: E) -> AppError
where
    E: std::error::Error + Send + Sync + 'static,
{
    AppError::configuration_corrupt("主机分组").with_source(source)
}
