//! The sole composition root of the desktop app; assembles shared services before the GPUI window starts.
//!
//! @author kongweiguang

#[cfg(any(test, feature = "right-rail-acceptance"))]
use std::path::Path;
use std::{sync::Arc, time::Duration};

use crate::session_log_runtime::SessionLogRuntime;
use kerminal_application::{
    AppError, AppResult, SessionService,
    agents::{AgentService, AgentSessionService, AgentWorkspaceRepository},
    commands::{
        CommandHistoryRepository, CommandSuggestionFeedbackRepository, CommandSuggestionProvider,
        CommandsService, CompositeCommandSuggestionProvider, HistoryCommandSuggestionProvider,
        SnippetPreferenceRepository, SnippetRepository, SnippetTransferFileService,
        WorkflowRepository,
    },
    configuration_changes::ConfigurationChangeService,
    configuration_directory::ConfigurationDirectoryService,
    configuration_sync::{
        AutoSyncCoordinator, ConfigurationSyncRepository, ConfigurationSyncService,
    },
    connections::{
        CredentialResolver, HostConnectionRepository, KnownHostsRepository, RdpLaunchService,
        RdpPlatformLauncher, RemoteConnectionService,
        credentials::{
            CredentialService, CredentialVaultRepository, VaultKeyManagementService,
            VaultKeyRepository,
        },
        host_types::{BuiltinHostProvider, HostConfigurationCatalog, PluginHostService},
        management::{CredentialCleanupStatus, HostManagementRepository, HostManagementService},
        probe::{ConnectionProbeBackend, ConnectionProbeService},
        rdp_session::RdpSessionService,
    },
    executor::ApplicationTaskExecutor,
    files::{
        FileAccessProvider, FileBookmarkRepository, FileService,
        clipboard_download::{FileClipboardDownloadService, FileClipboardPort},
    },
    mcp_runtime::{McpRuntimeControl, McpRuntimeSnapshot, McpTokenStore},
    operations::{
        OperationsCommandExecutor, OperationsService, PortForwardRuntime, ServerInfoCollector,
    },
    platform::external_launch::{
        ExternalLaunchService, ExternalTemporaryTargetRegistry, SavedExternalTargetLookup,
    },
    platform::{DesktopNotificationService, ExternalProtocolService, NotificationPort},
    plugins::PluginRegistry,
    preferences::{
        ConfigurationRepository, ConfigurationValidationService, PreferencesService,
        ProfileRepository, ProfileService,
    },
    sessions::{SessionTransportFactory, logging::SessionLogService},
    transfers::{SftpTransferPolicyStore, TransferBackend, TransferQueueOptions, TransferService},
    updates::UpdateService,
    workspace::{WorkspaceService, WorkspaceSessionRepository, WorkspaceSessionService},
};
use kerminal_domain::{files::FileEndpoint, preferences::ConfigurationMode};
use kerminal_infrastructure::{
    agents::FileAgentWorkspaceRepository,
    command_history::SqliteCommandHistoryRepository,
    commands::{
        FileCommandCatalogRepository, LocalCommandSuggestionProvider,
        RemoteCommandSuggestionProvider, RemoteSuggestionPolicy, StaticSpecSuggestionProvider,
        SystemSnippetTransferFileAdapter,
    },
    configuration::ConfigurationStore,
    configuration_changes::ConfigurationChangeWatcher,
    configuration_sync::EntitySyncRepository,
    connections::{
        ExternalRuntimeRegistry, FileSshConfigImportService, KnownHostsStore,
        PooledRemoteConnectionService, RusshRemoteConnectionDependencies,
        RusshRemoteConnectionService, SshSessionTransportFactory, SystemRdpPlatformLauncher,
        management::{AtomicHostCredentialCleanup, HostConfigurationRepository},
        probe::SystemConnectionProbe,
        rdp_embedded::IronRdpSessionFactory,
        serial::{SerialRuntimeConfig, SerialSessionTransportFactory},
        telnet::{TelnetRuntimeConfig, TelnetSessionTransportFactory},
    },
    files::{
        JsonFileBookmarkRepository, JsonTransferRecoveryRepository, LocalFileProvider,
        SftpFileProvider, SftpTransferBackend,
    },
    local_pty::LocalPtySessionTransportFactory,
    operations::{
        ContainerFileProvider, ContainerSessionTransportFactory, ContainerTransferBackend,
        PortForwardDefinitionStore, SshPortForwardRuntime, StructuredOperationsCommandExecutor,
        SystemServerInfoCollector,
    },
    platform::{
        configuration_directory::SystemConfigurationDirectoryOpener,
        default_shell::SystemDefaultLocalShellProvider,
        external_launch::SystemExternalProtocolAdapter, file_clipboard::SystemFileClipboard,
        local_shells::SystemLocalShellDiscovery, notification::NotifyRustAdapter,
        rdp_clipboard::SystemRdpClipboard,
    },
    sessions::{
        CompositeSessionTransportFactory, SessionManager, SessionRuntimeConfig, SessionTargetKind,
    },
    storage::StorageCoordinator,
    vault::VaultStore,
    workspace::WorkspaceSessionStore,
};
use kerminal_mcp::{McpRuntimeController, McpServices};
use kerminal_ui::{
    AppServices,
    plugins::{
        content::ContentFactory,
        host_forms::{HostFormFactories, HostFormFactory},
        tools::ToolFactory,
    },
};
use tokio::{runtime::Handle, task::JoinHandle};
use tokio_util::sync::CancellationToken;

#[path = "notification_bridge.rs"]
mod notification_bridge;
use notification_bridge::NotificationBridge;

#[path = "builtin_plugins.rs"]
pub(crate) mod builtin_plugins;

mod helpers;
mod plugins_install;
mod runtime_settings;
mod shutdown;

use helpers::{
    available_file_clipboard, build_notification_service, build_rdp_platform,
    configuration_validator_command, create_serial_port_service, default_update_service,
    mcp_stdio_launch_info,
};
use runtime_settings::{
    InitialPluginSettings, RuntimeSettingsRefreshContext, load_initial_runtime_settings,
    refresh_runtime_settings_on_changes,
};

#[cfg(test)]
use helpers::{mcp_config_root_override, normalized_absolute_path};
#[cfg(test)]
use runtime_settings::reload_runtime_settings;
#[cfg(test)]
use shutdown::{
    ShutdownFailures, join_session_dependent_shutdowns, shutdown_mcp_before_agent_shutdown,
    shutdown_mcp_then_plugins_then_core, shutdown_rdp,
};

/// When external plugin candidate construction fails, temporary processes and subscription tasks use an independent short cleanup budget.
const EXTERNAL_PLUGIN_CLEANUP_BUDGET: Duration = Duration::from_secs(12);

/// Pass the static extension window factories in one place; catalogs and actual instances still keep independent lifecycles.
#[derive(Default)]
pub struct PluginFactories {
    pub content: Vec<Arc<dyn ContentFactory>>,
    pub tools: Vec<Arc<dyn ToolFactory>>,
    pub host_forms: Vec<Arc<dyn HostFormFactory>>,
}

/// Sole desktop service composition root; the same config, session, Vault, connections, and Tokio executor are shared across entries.
pub struct DesktopComposition {
    external_plugins: Option<crate::plugins::assembly::DesktopPlugins>,
    runtime: Handle,
    app_services: AppServices,
    configuration: ConfigurationStore,
    storage: kerminal_infrastructure::storage::StorageCoordinator,
    preferences: PreferencesService,
    startup_plugin_settings: Option<InitialPluginSettings>,
    notifications: Arc<DesktopNotificationService>,
    notification_bridge: Option<NotificationBridge>,
    configuration_changes: ConfigurationChangeService,
    watcher: Option<ConfigurationChangeWatcher>,
    settings_refresh_cancellation: CancellationToken,
    settings_refresh_task: Option<JoinHandle<AppResult<()>>>,
    task_executor: ApplicationTaskExecutor,
    sessions: Arc<SessionManager>,
    connection_probe_backend: Arc<SystemConnectionProbe>,
    /// Keep the SSH adapter's sole owner so intake can be closed in parallel with consumers and true reclamation awaited.
    remote_connection_backend: Arc<RusshRemoteConnectionService>,
    /// Per-host reusable connection pool shared by auxiliary SSH operations (command suggestions, interactive SFTP browsing, monitoring, short commands).
    pooled_remote_connections: Arc<PooledRemoteConnectionService>,
    operations: Arc<OperationsService>,
    transfers: TransferService,
    session_logs: SessionLogRuntime,
    rdp_platform: Option<Arc<SystemRdpPlatformLauncher>>,
    /// Shares the owner with the RDP application service; after a timeout, the original session is kept for another wait.
    rdp_embedded_factory: Arc<IronRdpSessionFactory>,
    agent_manager: Arc<AgentSessionService>,
    commands: Arc<CommandsService>,
    // Keep the same vault owner so the composition root does not destroy its credential/key management instance.
    _vault: Arc<VaultStore>,
    configuration_sync: ConfigurationSyncService,
    auto_sync: Option<AutoSyncCoordinator>,
    // The temporary external connection registry and external launch service share the same instance.
    _external_runtime_registry: Arc<ExternalRuntimeRegistry>,
    external_launch: ExternalLaunchService,
    remote_command_suggestions: Arc<RemoteCommandSuggestionProvider>,
    remote_suggestion_policy: RemoteSuggestionPolicy,
    sftp_transfer_policy: SftpTransferPolicyStore,
    update_service: Option<UpdateService>,
    mcp_controller: Arc<McpRuntimeController>,
    mcp_runtime: Arc<dyn McpRuntimeControl>,
}

impl DesktopComposition {
    /// Tests and acceptance assemble independently from the built-in catalog; normal startup passes the same frozen catalog from the migration phase.
    ///
    /// @author kongweiguang
    #[cfg(any(test, feature = "right-rail-acceptance"))]
    pub async fn build(runtime: Handle, config_root: impl AsRef<Path>) -> AppResult<Self> {
        Self::build_with_update_service(runtime, config_root, None).await
    }

    /// Freeze built-in contributions and codecs before scanning config; then reuse the same application services and storage coordinator.
    ///
    /// @author kongweiguang
    #[cfg(any(test, feature = "right-rail-acceptance"))]
    pub async fn build_with_update_service(
        runtime: Handle,
        config_root: impl AsRef<Path>,
        update_service: Option<UpdateService>,
    ) -> AppResult<Self> {
        let (plugins, host_types) = crate::plugin_catalogs::builtin_catalogs()?;
        Self::build_with_plugin_catalogs(runtime, config_root, update_service, plugins, host_types)
            .await
    }

    /// Tests or static extensions may inject a complete frozen catalog; both sides cross-check first before the initial config scan is allowed.
    ///
    /// @author kongweiguang
    #[cfg(any(test, feature = "right-rail-acceptance"))]
    pub async fn build_with_plugin_catalogs(
        runtime: Handle,
        config_root: impl AsRef<Path>,
        update_service: Option<UpdateService>,
        plugins: Arc<PluginRegistry>,
        host_types: Arc<HostConfigurationCatalog>,
    ) -> AppResult<Self> {
        let storage = StorageCoordinator::new(config_root.as_ref());
        Self::build_with_plugin_catalogs_and_storage(
            runtime,
            update_service,
            plugins,
            host_types,
            storage,
        )
        .await
    }

    /// Formal startup has the main entry create the sole storage coordinator first, so plugin startup transactions and the config repository share one in-process root lock.
    ///
    /// @author kongweiguang
    pub async fn build_with_plugin_catalogs_and_storage(
        runtime: Handle,
        update_service: Option<UpdateService>,
        plugins: Arc<PluginRegistry>,
        host_types: Arc<HostConfigurationCatalog>,
        storage: StorageCoordinator,
    ) -> AppResult<Self> {
        Self::build_with_plugin_factories_and_storage(
            runtime,
            update_service,
            plugins,
            host_types,
            PluginFactories::default(),
            storage,
        )
        .await
    }

    /// Factories are injected into the UI only after all application services are ready; verify factory declarations and unique identities before scanning.
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    pub async fn build_with_plugin_factories(
        runtime: Handle,
        config_root: impl AsRef<Path>,
        update_service: Option<UpdateService>,
        plugins: Arc<PluginRegistry>,
        host_types: Arc<HostConfigurationCatalog>,
        factories: PluginFactories,
    ) -> AppResult<Self> {
        let storage = StorageCoordinator::new(config_root.as_ref());
        Self::build_with_plugin_factories_and_storage(
            runtime,
            update_service,
            plugins,
            host_types,
            factories,
            storage,
        )
        .await
    }

    /// Inject the storage coordinator together with the factories so input validation, config recovery, and later repositories use the same root lock.
    /// Independent local host recovery and the initial `settings.toml` read run in parallel; suggestion data expiry cleanup runs as an executor-tracked background task.
    ///
    /// @author kongweiguang
    pub async fn build_with_plugin_factories_and_storage(
        runtime: Handle,
        update_service: Option<UpdateService>,
        plugins: Arc<PluginRegistry>,
        host_types: Arc<HostConfigurationCatalog>,
        factories: PluginFactories,
        storage: StorageCoordinator,
    ) -> AppResult<Self> {
        kerminal_infrastructure::ensure_rustls_ring_provider();
        crate::plugin_catalogs::validate_host_catalog(&plugins, &host_types)?;
        builtin_plugins::validate_content_factories(&plugins, &factories.content)?;
        builtin_plugins::validate_tool_factories(&plugins, &factories.tools)?;
        let host_forms = Arc::new(HostFormFactories::new(&host_types, factories.host_forms)?);
        let config_root = storage.root().to_path_buf();
        let configuration = ConfigurationStore::initialize_with_host_types_and_storage(
            &config_root,
            host_types,
            storage,
        )
        .map_err(|source| {
            AppError::infrastructure_with_source("初始化 Kerminal 配置根失败", source)
        })?;
        let update_service = match update_service {
            Some(service) => Some(service),
            None => default_update_service(&config_root),
        };
        let storage = configuration.storage_coordinator();
        let writable = configuration.recovery_state().mode == ConfigurationMode::ReadWrite;

        let configuration_repository: Arc<dyn ConfigurationRepository> =
            Arc::new(configuration.clone());
        let preferences = PreferencesService::new(configuration_repository);
        let profile_repository: Arc<dyn ProfileRepository> = Arc::new(configuration.clone());
        let profiles = ProfileService::new(
            profile_repository.clone(),
            Arc::new(SystemDefaultLocalShellProvider::new()),
        )
        .with_shell_discovery(Arc::new(SystemLocalShellDiscovery::new()));
        let configuration_changes =
            ConfigurationChangeService::new(Arc::new(configuration.clone()));

        let vault = Arc::new(VaultStore::open(storage.clone()));
        let vault_credential_resolver: Arc<dyn CredentialResolver> = vault.clone();
        let saved_host_repository =
            Arc::new(HostConfigurationRepository::new(configuration.clone()));
        let saved_hosts: Arc<dyn HostConnectionRepository> = saved_host_repository.clone();
        let external_runtime_registry = Arc::new(ExternalRuntimeRegistry::new(
            saved_hosts.clone(),
            vault_credential_resolver.clone(),
        ));
        let runtime_hosts: Arc<dyn HostConnectionRepository> = external_runtime_registry.clone();
        let runtime_credentials: Arc<dyn CredentialResolver> = external_runtime_registry.clone();
        let known_hosts: Arc<dyn KnownHostsRepository> =
            Arc::new(KnownHostsStore::new(storage.clone(), writable));
        let remote_connection_backend = Arc::new(RusshRemoteConnectionService::new(
            RusshRemoteConnectionDependencies {
                hosts: runtime_hosts.clone(),
                credentials: runtime_credentials,
                known_hosts: known_hosts.clone(),
            },
        ));
        let raw_remote_connections: Arc<dyn RemoteConnectionService> =
            remote_connection_backend.clone();
        // Interactive PTY, port forwarding, and bulk transfer keep exclusive connections; other auxiliary Exec/SFTP reuse pooled per-host connections,
        // avoiding high-frequency new TCP+SSH handshakes from frequent directory switches or panel follow.
        let pooled_remote_connections = Arc::new(PooledRemoteConnectionService::new(
            raw_remote_connections.clone(),
            runtime_hosts,
        ));
        let remote_connections: Arc<dyn RemoteConnectionService> =
            pooled_remote_connections.clone();

        let credential_vault: Arc<dyn CredentialVaultRepository> = vault.clone();
        let credential_service = CredentialService::new(credential_vault);
        let vault_key_repository: Arc<dyn VaultKeyRepository> = vault.clone();
        let vault_keys = VaultKeyManagementService::new(vault_key_repository);
        let host_management_repository: Arc<dyn HostManagementRepository> =
            saved_host_repository.clone();
        let host_management = HostManagementService::with_credentials(
            host_management_repository,
            credential_service.clone(),
        )
        // Host creation/probing must use the same frozen enablement view as UI and MCP; if each service freezes its own,
        // a disabled plugin could still pass at some entry, so only the single instance already validated by the composition root is injected here.
        .with_plugins(plugins.clone())
        .with_credential_cleanup(Arc::new(AtomicHostCredentialCleanup::new(
            configuration.clone(),
        )))
        .with_local_environment_resolver(vault_credential_resolver.clone());
        let plugin_hosts =
            PluginHostService::new(host_management.clone(), configuration.host_types().clone())
                .with_plugins(plugins.clone());

        let saved_target_lookup: Arc<dyn SavedExternalTargetLookup> = saved_host_repository.clone();
        let temporary_target_registry: Arc<dyn ExternalTemporaryTargetRegistry> =
            external_runtime_registry.clone();
        // Local host recovery logs and settings.toml reads are independent and run in parallel to shorten the cold-start critical path.
        let (
            recovery_result,
            (
                (
                    external_launch_settings,
                    notification_settings,
                    terminal_notification_settings,
                    remote_suggestion_policy,
                    sftp_settings,
                    auto_reconnect_enabled,
                ),
                startup_plugin_settings,
            ),
        ) = tokio::join!(
            async {
                if writable {
                    Some(host_management.recover_pending_local_host_save().await)
                } else {
                    None
                }
            },
            load_initial_runtime_settings(&preferences, writable),
        );
        if let Some(result) = recovery_result {
            match result {
                Ok(CredentialCleanupStatus::Complete) => {}
                Ok(CredentialCleanupStatus::Deferred { remaining }) => {
                    tracing::warn!(event = "LOCAL_HOST_RECOVERY_DEFERRED", remaining);
                }
                Err(error) => {
                    tracing::warn!(
                        event = "LOCAL_HOST_RECOVERY_UNAVAILABLE",
                        code = error.public_code().as_str(),
                    );
                }
            }
        }
        let sftp_transfer_policy = SftpTransferPolicyStore::new(sftp_settings)?;
        let external_launch = ExternalLaunchService::new(
            saved_target_lookup,
            temporary_target_registry,
            external_launch_settings,
        );
        let notification_port: Arc<dyn NotificationPort> = Arc::new(NotifyRustAdapter);
        let notifications = Arc::new(build_notification_service(
            notification_port,
            notification_settings,
            terminal_notification_settings.as_ref(),
        )?);

        // The RDP external launcher is only an optional platform capability; if the cache directory or process supervisor is unavailable, keep the built-in session and main workbench.
        let rdp_platform = build_rdp_platform(
            dirs::cache_dir()
                .map(|cache_root| cache_root.join("Kerminal").join("runtime").join("rdp")),
        );
        // Built-in and external modes share the saved hosts, Vault, and frozen plugin gate, avoiding state divergence across entries.
        let rdp_embedded_factory = Arc::new(IronRdpSessionFactory::new());
        let rdp_sessions = Arc::new(
            RdpSessionService::new(
                saved_hosts.clone(),
                vault_credential_resolver.clone(),
                rdp_embedded_factory.clone(),
            )
            .with_plugins(plugins.clone()),
        );
        let rdp_launch = rdp_platform.as_ref().map(|platform| {
            let rdp_platform_port: Arc<dyn RdpPlatformLauncher> = platform.clone();
            Arc::new(
                RdpLaunchService::new(
                    saved_hosts.clone(),
                    vault_credential_resolver.clone(),
                    rdp_platform_port,
                )
                .with_host_management(host_management.clone()),
            )
        });

        let session_logs = SessionLogRuntime::open(storage.clone());
        let session_recorder = session_logs.recorder();
        let serial_ports = create_serial_port_service();
        let local_transport: Arc<dyn SessionTransportFactory> =
            Arc::new(LocalPtySessionTransportFactory::new());
        let ssh_transport: Arc<dyn SessionTransportFactory> = Arc::new(
            SshSessionTransportFactory::new(raw_remote_connections.clone())
                .with_host_management(host_management.clone()),
        );
        let telnet_transport: Arc<dyn SessionTransportFactory> = Arc::new(
            TelnetSessionTransportFactory::new(TelnetRuntimeConfig::default())?,
        );
        let serial_factory = SerialSessionTransportFactory::new(SerialRuntimeConfig::default())?;
        let serial_debug: Arc<dyn kerminal_application::sessions::SerialDebugRegistry> =
            Arc::new(serial_factory.registry());
        let serial_transport: Arc<dyn SessionTransportFactory> = Arc::new(serial_factory);
        let container_transport: Arc<dyn SessionTransportFactory> = Arc::new(
            ContainerSessionTransportFactory::new(raw_remote_connections.clone()),
        );
        let session_factory = Arc::new(
            CompositeSessionTransportFactory::new(local_transport)
                .with_provider(SessionTargetKind::Ssh, ssh_transport)
                .with_provider(SessionTargetKind::Telnet, telnet_transport)
                .with_provider(SessionTargetKind::Serial, serial_transport)
                .with_provider(SessionTargetKind::Container, container_transport),
        );
        let probe_transport_factory: Arc<dyn SessionTransportFactory> = session_factory.clone();
        let connection_probe_backend = Arc::new(SystemConnectionProbe::new(
            vault_credential_resolver,
            known_hosts.clone(),
            probe_transport_factory,
        ));
        let connection_probe_port: Arc<dyn ConnectionProbeBackend> =
            connection_probe_backend.clone();
        // The provider holds a probe entry that is no longer dispatched; the UI looks up the matching implementation through the same frozen catalog.
        let builtin_probe = Arc::new(ConnectionProbeService::new(connection_probe_port.clone()));
        let builtin_provider = Arc::new(BuiltinHostProvider::new(builtin_probe));
        for type_id in ["ssh", "sftp", "rdp", "telnet", "serial", "local"] {
            configuration.host_types().bind_runtime_provider(
                "kerminal",
                type_id,
                builtin_provider.clone(),
            )?;
        }
        let connection_probe_service = Arc::new(
            ConnectionProbeService::new(connection_probe_port)
                .with_host_types(configuration.host_types().clone()),
        );
        let sessions = Arc::new(
            SessionManager::new(
                session_factory,
                runtime.clone(),
                SessionRuntimeConfig::default(),
            )
            .with_output_recorder(session_recorder),
        );
        let session_service: Arc<dyn SessionService> = sessions.clone();
        session_service
            .set_auto_reconnect_enabled(auto_reconnect_enabled)
            .await?;

        let command_history = Arc::new(SqliteCommandHistoryRepository::open_or_unavailable(
            storage.clone(),
        ));
        let history_repository: Arc<dyn CommandHistoryRepository> = command_history.clone();
        let suggestion_feedback_repository: Arc<dyn CommandSuggestionFeedbackRepository> =
            command_history.clone();
        let snippet_preference_repository: Arc<dyn SnippetPreferenceRepository> =
            command_history.clone();
        let command_catalog =
            Arc::new(FileCommandCatalogRepository::new(storage.clone(), writable));
        let snippet_repository: Arc<dyn SnippetRepository> = command_catalog.clone();
        let workflow_repository: Arc<dyn WorkflowRepository> = command_catalog;
        let operations_command_executor: Arc<dyn OperationsCommandExecutor> = Arc::new(
            StructuredOperationsCommandExecutor::new(remote_connections.clone()),
        );
        let server_info_collector: Arc<dyn ServerInfoCollector> =
            Arc::new(SystemServerInfoCollector::without_local_lease_pool(
                operations_command_executor.clone(),
                remote_connections.clone(),
            ));
        let port_forward_runtime: Arc<dyn PortForwardRuntime> =
            Arc::new(SshPortForwardRuntime::new(raw_remote_connections.clone()));
        let bookmark_repository: Arc<dyn FileBookmarkRepository> =
            Arc::new(JsonFileBookmarkRepository::new(config_root.clone()));
        let local_files: Arc<dyn FileAccessProvider> = Arc::new(LocalFileProvider);
        let sftp_files: Arc<dyn FileAccessProvider> = Arc::new(
            SftpFileProvider::new(remote_connections.clone())
                .with_host_management(host_management.clone()),
        );
        let container_files: Arc<dyn FileAccessProvider> = Arc::new(ContainerFileProvider::new(
            operations_command_executor.clone(),
        ));
        let files = FileService::new(
            vec![local_files, sftp_files, container_files],
            bookmark_repository,
        )?;
        let remote_command_suggestions = Arc::new(
            RemoteCommandSuggestionProvider::new(
                files.clone(),
                remote_connections.clone(),
                remote_suggestion_policy.clone(),
            )
            .with_host_management(host_management.clone()),
        );
        let history_suggestions: Arc<dyn CommandSuggestionProvider> = Arc::new(
            HistoryCommandSuggestionProvider::new(
                history_repository.clone(),
                snippet_repository.clone(),
            )
            // The snippet suggestion entry shares the same frozen enablement view with the snippet panel and MCP; if each service
            // judged the commands unit itself, disabled candidates and panel gates would give opposite answers.
            .with_plugins(plugins.clone()),
        );
        let spec_suggestions: Arc<dyn CommandSuggestionProvider> =
            Arc::new(StaticSpecSuggestionProvider::new()?);
        let local_suggestions: Arc<dyn CommandSuggestionProvider> =
            Arc::new(LocalCommandSuggestionProvider::new());
        let remote_suggestions: Arc<dyn CommandSuggestionProvider> =
            remote_command_suggestions.clone();
        let suggestions: Arc<dyn CommandSuggestionProvider> = Arc::new(
            CompositeCommandSuggestionProvider::new(vec![
                history_suggestions,
                spec_suggestions,
                local_suggestions,
                remote_suggestions,
            ])?
            .with_feedback(suggestion_feedback_repository.clone()),
        );
        let commands = Arc::new(
            CommandsService::new(
                history_repository,
                snippet_repository,
                workflow_repository,
                suggestions,
                session_service.clone(),
            )
            .with_preferences(preferences.clone())
            .with_configuration_changes(configuration_changes.clone())
            .with_suggestion_feedback_repository(suggestion_feedback_repository)
            .with_snippet_preference_repository(snippet_preference_repository),
        );
        let operations = Arc::new(
            OperationsService::new(
                operations_command_executor.clone(),
                session_service.clone(),
                remote_connections.clone(),
                profile_repository,
                server_info_collector,
                port_forward_runtime,
            )
            .with_local_host_service(host_management.clone())
            .with_port_forward_definition_repository(Arc::new(PortForwardDefinitionStore::new(
                storage.clone(),
            )))
            .with_terminal_proxy(commands.clone()),
        );
        // Container bulk transfer holds high-throughput tar streams for long periods; use the exclusive SSH executor and SFTP transfer to keep consistent side-channel isolation.
        let transfer_command_executor: Arc<dyn OperationsCommandExecutor> = Arc::new(
            StructuredOperationsCommandExecutor::new(raw_remote_connections.clone()),
        );
        let transfer_backends: Vec<Arc<dyn TransferBackend>> = vec![
            Arc::new(SftpTransferBackend::new(raw_remote_connections)),
            Arc::new(ContainerTransferBackend::new(transfer_command_executor)),
        ];
        let transfers = TransferService::new_with_recovery_repository(
            transfer_backends,
            runtime.clone(),
            TransferQueueOptions::default(),
            sftp_transfer_policy.clone(),
            Arc::new(JsonTransferRecoveryRepository::with_storage_coordinator(
                storage.clone(),
            )),
            Some(Arc::new(host_management.clone())),
        )?;
        // An unavailable download directory only disables file clipboard downloads, leaving regular files and transfer services unaffected.
        let file_clipboard_download =
            available_file_clipboard(SystemFileClipboard::new()).map(|clipboard| {
                let file_clipboard_port: Arc<dyn FileClipboardPort> = Arc::new(clipboard);
                FileClipboardDownloadService::new(
                    files.clone(),
                    transfers.clone(),
                    file_clipboard_port,
                )
            });

        let workspace_storage = WorkspaceSessionStore::new(storage.clone(), writable);
        let workspace_repository: Arc<dyn WorkspaceSessionRepository> = Arc::new(workspace_storage);
        let workspace_sessions = WorkspaceSessionService::new(workspace_repository);
        let configuration_validation =
            ConfigurationValidationService::new(Arc::new(configuration.clone()));
        let configuration_directory = ConfigurationDirectoryService::new(Arc::new(
            SystemConfigurationDirectoryOpener::new(config_root.clone()),
        ));
        let snippet_transfer_files =
            SnippetTransferFileService::new(Arc::new(SystemSnippetTransferFileAdapter));
        // The sync directory picker is invoked from the UI main thread via GPUI `prompt_for_paths` to avoid AppKit crashes on macOS background threads.
        let sync_repository: Arc<dyn ConfigurationSyncRepository> = Arc::new(
            EntitySyncRepository::new(configuration.clone(), vault.as_ref().clone()),
        );
        let configuration_sync = ConfigurationSyncService::new(sync_repository);

        let session_log_repository = session_logs.repository();
        let session_log_service = SessionLogService::new(session_log_repository);
        let agent_workspace_repository: Arc<dyn AgentWorkspaceRepository> =
            Arc::new(FileAgentWorkspaceRepository::with_storage_coordinator(
                config_root.clone(),
                storage.clone(),
            ));
        let agent_manager = Arc::new(
            AgentSessionService::new(
                session_service.clone(),
                agent_workspace_repository,
                Arc::new(preferences.clone()),
            )
            // Agent templates and host gates use the same frozen view; re-freezing inside session services is forbidden because it creates
            // another start/stop answer; injection order does not affect existing profile/launcher config.
            .with_plugins(plugins.clone())
            .with_profile_service(Arc::new(profiles.clone()))
            .with_launcher_installation_probe(Arc::new(
                kerminal_infrastructure::agents::PathAgentLauncherInstallationProbe,
            )),
        );
        let agent_service: Arc<dyn AgentService> = agent_manager.clone();

        let task_executor = ApplicationTaskExecutor::new(runtime.clone());
        let mcp_services = McpServices::new(session_service.clone())
            .with_task_executor(task_executor.clone())
            .with_agents(agent_service.clone())
            .with_connections(
                remote_connections.clone(),
                host_management.clone(),
                credential_service.clone(),
            )
            .with_files(files.clone())
            .with_transfers(transfers.clone())
            .with_operations(operations.as_ref().clone())
            .with_commands(commands.as_ref().clone())
            .with_profiles(profiles.clone())
            .with_configuration_validation(configuration_validation.clone())
            // The MCP catalog and request gate must use the same frozen instance as the desktop UI; omitting it makes
            // McpServices treat the runtime gate as unavailable and reject execution in reconfiguration conflict tests.
            .with_plugins(plugins.clone());
        let mcp_controller = Arc::new(McpRuntimeController::with_preferences(
            runtime.clone(),
            mcp_services,
            preferences.clone(),
            vault.clone() as Arc<dyn McpTokenStore>,
            notifications.as_ref().clone(),
        ));
        let mcp_runtime: Arc<dyn McpRuntimeControl> = mcp_controller.clone();
        agent_manager.set_mcp_runtime(Arc::downgrade(&mcp_runtime))?;
        let external_protocol =
            ExternalProtocolService::new(Arc::new(SystemExternalProtocolAdapter));

        let initial_file_path = dirs::home_dir()
            .or_else(|| std::env::current_dir().ok())
            .ok_or_else(|| AppError::unsupported("无法确定文件浏览器的本机起始目录"))?;
        let mut app_services = AppServices::new(
            WorkspaceService::new(),
            session_service.clone(),
            task_executor.clone(),
            preferences.clone(),
            profiles.clone(),
        )
        .with_plugins(plugins)
        .with_content_factories(factories.content)
        .with_tool_factories(factories.tools)
        .with_host_form_factories(host_forms)
        .with_plugin_hosts(plugin_hosts)
        .with_vault_keys(vault_keys)
        .with_screen_color_sampler(Arc::new(
            kerminal_infrastructure::platform::color_sampler::PlatformScreenColorSampler,
        ))
        .with_workspace_sessions(workspace_sessions)
        .with_files(
            files.clone(),
            transfers.clone(),
            FileEndpoint::Local {
                path: initial_file_path,
            },
        )
        .with_commands(commands.clone())
        .with_commands_configuration_actions(
            Some(config_root.join("snippets").to_string_lossy().into_owned()),
            std::env::current_exe()
                .ok()
                .and_then(|executable| configuration_validator_command(&executable, &config_root)),
        )
        .with_configuration_directory(configuration_directory)
        .with_snippet_transfer_files(snippet_transfer_files)
        .with_configuration_validation(configuration_validation.clone())
        .with_connections(
            host_management.clone(),
            remote_connections.clone(),
            rdp_launch,
        )
        .with_connection_probe_service(connection_probe_service)
        .with_ssh_config_import(Arc::new(FileSshConfigImportService))
        .with_serial_ports(serial_ports)
        .with_serial_debug(serial_debug)
        .with_known_hosts(known_hosts)
        .with_theme_import_loader(Arc::new(
            kerminal_infrastructure::configuration::theme_import_fs::LocalThemeImportFileLoader,
        ))
        .with_notifications(notifications.clone())
        .with_external_protocol(external_protocol)
        .with_mcp_runtime(mcp_runtime.clone())
        .with_mcp_stdio_launch(mcp_stdio_launch_info(&config_root))
        .with_external_launch(external_launch.clone())
        .with_update_service(update_service.clone())
        .with_rdp_sessions(rdp_sessions)
        .with_rdp_clipboard(Arc::new(SystemRdpClipboard))
        .with_operations(operations.clone())
        .with_agents(agent_service.clone())
        .with_session_logs(session_log_service.clone())
        .with_configuration_sync(configuration_sync.clone())
        .with_configuration_changes(configuration_changes.clone());
        if let Some(file_clipboard_download) = file_clipboard_download {
            app_services = app_services.with_file_clipboard_download(file_clipboard_download);
        }
        if let Some(platform) = rdp_platform.as_ref() {
            app_services = app_services.with_rdp_launch_status(platform.status_service());
        }
        if let Some(locale) = sys_locale::get_locale() {
            app_services = app_services.with_system_locale(locale);
        }

        let notification_bridge = NotificationBridge::start(
            runtime.clone(),
            transfers.clone(),
            host_management.clone(),
            sessions.clone(),
            agent_service.clone(),
            notifications.clone(),
        )
        .await;
        let mut composition = Self {
            external_plugins: None,
            runtime,
            app_services,
            configuration,
            storage,
            preferences,
            startup_plugin_settings,
            notifications,
            notification_bridge: Some(notification_bridge),
            configuration_changes,
            watcher: None,
            settings_refresh_cancellation: CancellationToken::new(),
            settings_refresh_task: None,
            task_executor,
            sessions,
            connection_probe_backend,
            remote_connection_backend,
            pooled_remote_connections,
            operations,
            transfers,
            session_logs,
            rdp_platform,
            rdp_embedded_factory,
            agent_manager,
            commands,
            _vault: vault,
            configuration_sync,
            auto_sync: None,
            _external_runtime_registry: external_runtime_registry,
            external_launch,
            remote_command_suggestions,
            remote_suggestion_policy,
            sftp_transfer_policy,
            update_service,
            mcp_controller,
            mcp_runtime,
        };

        // Register the broadcast receiver before starting the OS watcher so the first file change does not fall into a subscription gap.
        composition.start_settings_refresh_worker();
        match ConfigurationChangeWatcher::start(composition.configuration.clone()) {
            Ok(watcher) => composition.watcher = Some(watcher),
            Err(error) => {
                // The file watcher is only a hot-refresh aid; if it fails, manual reads and the full workbench remain available.
                tracing::warn!(
                    event = "CONFIGURATION_WATCHER_UNAVAILABLE",
                    code = error.public_code().as_str(),
                );
            }
        }
        composition.auto_sync = Some(AutoSyncCoordinator::start(
            composition.configuration_sync.clone(),
            composition.configuration_changes.clone(),
            &composition.runtime,
        ));
        composition.spawn_suggestion_data_prune();
        Ok(composition)
    }

    /// Return a cloned UI dependency handle; all clones still point to the same set of application services.
    pub fn app_services(&self) -> AppServices {
        self.app_services.clone()
    }

    /// Return whether external plugins are fully assembled; when settings loading fails, the main entry uses this to suppress the first-frame marker and external runtime.
    ///
    /// @author kongweiguang
    pub fn has_external_plugins(&self) -> bool {
        self.external_plugins.is_some()
    }

    /// Return the same update service; without a feed, recovery-record capability is kept, and an unavailable recovery directory explicitly returns None.
    pub fn update_service(&self) -> Option<&UpdateService> {
        self.update_service.as_ref()
    }

    /// Return the published snapshot of the shared MCP runtime; when auto-start is not enabled, desktop startup remains Stopped.
    pub fn mcp_runtime_snapshot(&self) -> McpRuntimeSnapshot {
        self.mcp_runtime.snapshot()
    }

    /// Hand it to the desktop shared executor to resume listening so the first frame does not wait for Agent workspace I/O, while the task stays trackable on exit.
    ///
    /// @author kongweiguang
    pub fn restore_mcp_runtime(
        &self,
    ) -> impl std::future::Future<Output = AppResult<McpRuntimeSnapshot>> + use<> {
        let runtime = self.mcp_runtime.clone();
        let executor = self.task_executor.clone();
        async move {
            executor
                .run(move |cancellation| async move { runtime.restore_on_startup(cancellation).await })
                .await
        }
    }

    /// Subscribe to changes only after MCP and all infrastructure succeed, avoiding tasks orphaned from their owner on startup failure.
    ///
    /// @author kongweiguang
    fn start_settings_refresh_worker(&mut self) {
        let changes = self.configuration_changes.clone();
        let preferences = self.preferences.clone();
        let sessions: Arc<dyn SessionService> = self.sessions.clone();
        let external_launch = self.external_launch.clone();
        let notifications = self.notifications.clone();
        let remote_suggestion_policy = self.remote_suggestion_policy.clone();
        let sftp_transfer_policy = self.sftp_transfer_policy.clone();
        let cancellation = self.settings_refresh_cancellation.clone();
        self.settings_refresh_task = Some(self.runtime.spawn(async move {
            refresh_runtime_settings_on_changes(
                changes,
                RuntimeSettingsRefreshContext {
                    preferences,
                    sessions,
                    external_launch,
                    notifications,
                    remote_suggestion_policy,
                    sftp_transfer_policy,
                },
                cancellation,
            )
            .await;
            Ok(())
        }));
    }

    /// Run expired suggestion feedback cleanup asynchronously on the unified task executor so SQLite maintenance queries do not block first-frame startup;
    /// it remains tracked and reclaimed on exit via `task_executor.shutdown_until(deadline)`.
    ///
    /// @author kongweiguang
    fn spawn_suggestion_data_prune(&self) {
        let commands = self.commands.clone();
        let executor = self.task_executor.clone();
        self.runtime.spawn(async move {
            if let Err(error) = executor
                .run(move |_| async move { commands.prune_suggestion_data().await.map(|_| ()) })
                .await
            {
                tracing::warn!(
                    event = "COMMAND_SUGGESTION_RETENTION_CLEANUP_UNAVAILABLE",
                    code = error.public_code().as_str()
                );
            }
        });
    }
}

#[cfg(test)]
#[path = "../tests/support/terminal_notification_settings.rs"]
mod terminal_notification_settings_tests;

#[cfg(test)]
#[path = "../tests/support/composition_shutdown_unit.rs"]
mod shutdown_ordering_tests;

#[cfg(test)]
#[path = "../tests/support/rdp_composition_unit.rs"]
mod rdp_composition_tests;

#[cfg(test)]
#[path = "../tests/support/serial_port_composition_unit.rs"]
mod serial_port_composition_tests;

#[cfg(test)]
#[path = "../tests/support/mcp_live/mod.rs"]
mod mcp_live_acceptance;

#[cfg(test)]
#[path = "../tests/support/mcp_configuration.rs"]
mod mcp_configuration_tests;

#[cfg(test)]
#[path = "../tests/support/composition_startup_unit.rs"]
mod composition_startup_unit;
