//! Windowless core service assembly and unified exit reclamation for the `kerminal-mcp` stdio entry.
//!
//! Does not depend on GPUI, windows, tray, notifications, RDP, updater, or external plugin desktop views; transfer recovery repository explicitly uses
//! an in-process memory implementation, completely avoiding shared `recovery.json` with desktop that would misjudge active tasks as crash orphans across processes.
//!
//! @author kongweiguang

use std::{error::Error, fmt, future::Future, path::Path, pin::Pin, sync::Arc, time::Duration};

use crate::session_log_runtime::SessionLogRuntime;
use kerminal_application::{
    AppError, AppResult, SessionService,
    commands::{
        CommandHistoryRepository, CommandSuggestionFeedbackRepository, CommandSuggestionProvider,
        CommandsService, CompositeCommandSuggestionProvider, HistoryCommandSuggestionProvider,
        SnippetPreferenceRepository, SnippetRepository, WorkflowRepository,
    },
    configuration_changes::ConfigurationChangeService,
    connections::{
        CredentialResolver, HostConnectionRepository, KnownHostsRepository,
        RemoteConnectionService,
        credentials::{CredentialService, CredentialVaultRepository},
        host_types::HostConfigurationCatalog,
        management::{HostManagementRepository, HostManagementService},
    },
    executor::ApplicationTaskExecutor,
    external_contributions::PreparedPlugin,
    files::{FileAccessProvider, FileBookmarkRepository, FileService},
    operations::{
        OperationsCommandExecutor, OperationsService, PortForwardRuntime, ServerInfoCollector,
    },
    plugin_host_api::{PluginEventSubscriptions, PluginHostApiService, PluginUiPort},
    plugin_ports::{PluginHostError, PluginProcessPort, PluginViewIdentity},
    plugin_runtime::{PluginRuntimeDescriptor, PluginRuntimeService},
    plugin_settings::PluginSettingsService,
    plugins::{HOST_API_VERSION, PluginRegistry},
    preferences::{
        ConfigurationRepository, ConfigurationValidationService, PreferencesService,
        ProfileRepository, ProfileService,
        settings::{SftpPerformanceSettings, ThemeMode},
    },
    sessions::SessionTransportFactory,
    transfers::{
        InMemoryTransferRecoveryRepository, SftpTransferPolicyStore, TransferBackend,
        TransferQueueOptions, TransferService,
    },
};
use kerminal_domain::{plugins::PluginId, preferences::ConfigurationMode};
use kerminal_files::{
    JsonFileBookmarkRepository, LocalFileProvider, SftpFileProvider, SftpTransferBackend,
};
use kerminal_mcp::{McpServices, McpTransportMode};
use kerminal_ops::{
    command_history::SqliteCommandHistoryRepository,
    commands::{FileCommandCatalogRepository, StaticSpecSuggestionProvider},
    operations::{
        ContainerSessionTransportFactory, ContainerTransferBackend, PortForwardDefinitionStore,
        SshPortForwardRuntime, StructuredOperationsCommandExecutor, SystemServerInfoCollector,
    },
};
use kerminal_plugin_host::{
    browser::SystemExternalBrowserAdapter,
    process::{OneshotProcessSpec, PluginProcessSpec},
    supervisor::ProcessSupervisor,
};
use kerminal_plugin_protocol::{
    DEFAULT_ONESHOT_TIMEOUT_MS, Platform, PluginRuntime as RuntimeKind, error_code,
};
use kerminal_session::{
    connections::{
        KnownHostsStore, PooledRemoteConnectionService, RusshRemoteConnectionDependencies,
        RusshRemoteConnectionService, SshSessionTransportFactory,
        management::{AtomicHostCredentialCleanup, HostConfigurationRepository},
        serial::{SerialRuntimeConfig, SerialSessionTransportFactory},
        telnet::{TelnetRuntimeConfig, TelnetSessionTransportFactory},
    },
    local_pty::LocalPtySessionTransportFactory,
    sessions::{
        CompositeSessionTransportFactory, SessionManager, SessionRuntimeConfig, SessionTargetKind,
    },
};
use kerminal_storage::{
    configuration::ConfigurationStore,
    ensure_rustls_ring_provider,
    os_env::{
        default_shell::SystemDefaultLocalShellProvider, local_shells::SystemLocalShellDiscovery,
    },
    storage::StorageCoordinator,
    vault::VaultStore,
};
use serde_json::Value;
use tokio::{runtime::Handle, time::Instant};
use tokio_util::sync::CancellationToken;

/// Failure classification for a single headless construction; only the external plugin phase may switch the outer layer to a fresh built-in catalog.
enum HeadlessBuildFailure {
    Core(AppError),
    External(AppError),
}

impl From<AppError> for HeadlessBuildFailure {
    /// Core service errors are not disguised as optional plugin failures, preventing the outer layer from swallowing a real startup failure.
    fn from(error: AppError) -> Self {
        Self::Core(error)
    }
}

/// Fully constructed headless external plugin owner; enters the composition root only after all phases succeed.
struct HeadlessExternalPlugins {
    process: Arc<dyn PluginProcessPort>,
    host_api: Arc<PluginHostApiService>,
    _runtime: Arc<PluginRuntimeService>,
}

/// Service composition root of the windowless MCP process; keeps a single executor, session registry, connection pool, and headless plugin runtime in-process, reclaimed against the same deadline on exit.
///
/// @author kongweiguang
pub struct HeadlessCoreComposition {
    task_executor: ApplicationTaskExecutor,
    external_plugins: Option<HeadlessExternalPlugins>,
    sessions: Arc<SessionManager>,
    remote_connection_backend: Arc<RusshRemoteConnectionService>,
    pooled_remote_connections: Arc<PooledRemoteConnectionService>,
    operations: Arc<OperationsService>,
    transfers: TransferService,
    session_logs: SessionLogRuntime,
    mcp_services: McpServices,
    // Retain Vault ownership so credential resolution and write lifecycle cover the entire process runtime.
    _vault: Arc<VaultStore>,
}

impl HeadlessCoreComposition {
    /// Assemble full core services and external plugin runtime without GPUI / window context (supports Oneshot and headless Sidecar).
    ///
    /// All process specs, host persistence capabilities, and `HeadlessPluginUiPort` derive from the same `StorageCoordinator` and frozen
    /// `enabled_plugins`; `ui.*` requests that depend on desktop popups immediately return a controlled unavailable error without hanging.
    ///
    /// @author kongweiguang
    pub async fn build_with_plugins(
        runtime: Handle,
        plugins: Arc<PluginRegistry>,
        host_types: Arc<HostConfigurationCatalog>,
        enabled_plugins: Vec<Arc<PreparedPlugin>>,
        locale: String,
        storage: StorageCoordinator,
    ) -> AppResult<Self> {
        // After the inner scope returns, local owners are released so the outer layer can safely build a fresh built-in composition with the same root.
        let fallback_runtime = runtime.clone();
        let fallback_locale = locale.clone();
        let fallback_storage = storage.clone();
        if let Err(error) = crate::plugin_catalogs::validate_host_catalog(&plugins, &host_types) {
            if enabled_plugins.is_empty() {
                return Err(error);
            }
            tracing::warn!(
                event = "HEADLESS_PLUGIN_BUILTIN_FALLBACK",
                code = error.public_code().as_str(),
            );
            return Self::build_builtin_fallback(
                fallback_runtime,
                fallback_locale,
                fallback_storage,
            )
            .await;
        }
        match Self::build_with_plugins_inner(
            runtime,
            plugins,
            host_types,
            enabled_plugins,
            locale,
            storage,
        )
        .await
        {
            Ok(composition) => Ok(composition),
            Err(HeadlessBuildFailure::Core(error)) => Err(error),
            Err(HeadlessBuildFailure::External(error)) => {
                tracing::warn!(
                    event = "HEADLESS_PLUGIN_BUILTIN_FALLBACK",
                    code = error.public_code().as_str(),
                );
                Self::build_builtin_fallback(fallback_runtime, fallback_locale, fallback_storage)
                    .await
            }
        }
    }

    /// After an external failure, construct with a fresh built-in catalog; a built-in failure itself returns directly, forming no retry loop.
    ///
    /// @author kongweiguang
    async fn build_builtin_fallback(
        runtime: Handle,
        locale: String,
        storage: StorageCoordinator,
    ) -> AppResult<Self> {
        let (plugins, host_types) = crate::plugin_catalogs::builtin_catalogs()?;
        crate::plugin_catalogs::validate_host_catalog(&plugins, &host_types)?;
        match Self::build_with_plugins_inner(
            runtime,
            plugins,
            host_types,
            Vec::new(),
            locale,
            storage,
        )
        .await
        {
            Ok(composition) => Ok(composition),
            Err(HeadlessBuildFailure::Core(error) | HeadlessBuildFailure::External(error)) => {
                Err(error)
            }
        }
    }

    /// Construct core services and the optional external Runtime once; an external failure cleans up candidates and temporary core owners.
    async fn build_with_plugins_inner(
        runtime: Handle,
        plugins: Arc<PluginRegistry>,
        host_types: Arc<HostConfigurationCatalog>,
        mut enabled_plugins: Vec<Arc<PreparedPlugin>>,
        locale: String,
        storage: StorageCoordinator,
    ) -> Result<Self, HeadlessBuildFailure> {
        ensure_rustls_ring_provider();
        let config_root = storage.root().to_path_buf();
        let configuration = ConfigurationStore::initialize_with_host_types_and_storage(
            &config_root,
            host_types,
            storage,
        )
        .map_err(|source| {
            AppError::infrastructure_with_source("初始化 Kerminal 配置根失败", source)
        })?;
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
        let known_hosts: Arc<dyn KnownHostsRepository> =
            Arc::new(KnownHostsStore::new(storage.clone(), writable));
        let remote_connection_backend = Arc::new(RusshRemoteConnectionService::new(
            RusshRemoteConnectionDependencies {
                hosts: saved_hosts.clone(),
                credentials: vault_credential_resolver.clone(),
                known_hosts,
            },
        ));
        let raw_remote_connections: Arc<dyn RemoteConnectionService> =
            remote_connection_backend.clone();
        // The headless MCP process also reuses the per-host auxiliary connection pool, preventing consecutive ssh_command / SFTP calls from tripping target brute-force limits.
        let pooled_remote_connections = Arc::new(PooledRemoteConnectionService::new(
            raw_remote_connections.clone(),
            saved_hosts,
        ));
        let remote_connections: Arc<dyn RemoteConnectionService> =
            pooled_remote_connections.clone();

        let credential_vault: Arc<dyn CredentialVaultRepository> = vault.clone();
        let credential_service = CredentialService::new(credential_vault);
        let host_management_repository: Arc<dyn HostManagementRepository> =
            saved_host_repository.clone();
        let host_management = HostManagementService::with_credentials(
            host_management_repository,
            credential_service.clone(),
        )
        .with_plugins(plugins.clone())
        .with_credential_cleanup(Arc::new(AtomicHostCredentialCleanup::new(
            configuration.clone(),
        )))
        .with_local_environment_resolver(vault_credential_resolver);

        let (sftp_settings, auto_reconnect_enabled, theme_name, settings_available) =
            initial_headless_settings(&preferences, writable).await?;
        if !settings_available {
            // When settings are unreadable or the repository is in read-only recovery, keep only built-in capabilities and do not start external processes.
            enabled_plugins.clear();
        }
        let sftp_transfer_policy = SftpTransferPolicyStore::new(sftp_settings)?;

        let session_logs = SessionLogRuntime::open(storage.clone());
        let session_recorder = session_logs.recorder();
        let local_transport: Arc<dyn SessionTransportFactory> =
            Arc::new(LocalPtySessionTransportFactory::new());
        let ssh_transport: Arc<dyn SessionTransportFactory> = Arc::new(
            SshSessionTransportFactory::new(raw_remote_connections.clone())
                .with_host_management(host_management.clone()),
        );
        let telnet_transport: Arc<dyn SessionTransportFactory> = Arc::new(
            TelnetSessionTransportFactory::new(TelnetRuntimeConfig::default())?,
        );
        let serial_transport: Arc<dyn SessionTransportFactory> = Arc::new(
            SerialSessionTransportFactory::new(SerialRuntimeConfig::default())?,
        );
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
        let history_suggestions: Arc<dyn CommandSuggestionProvider> = Arc::new(
            HistoryCommandSuggestionProvider::new(
                history_repository.clone(),
                snippet_repository.clone(),
            )
            .with_plugins(plugins.clone()),
        );
        let spec_suggestions: Arc<dyn CommandSuggestionProvider> =
            Arc::new(StaticSpecSuggestionProvider::new()?);
        let suggestions: Arc<dyn CommandSuggestionProvider> = Arc::new(
            CompositeCommandSuggestionProvider::new(vec![history_suggestions, spec_suggestions])?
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
            .with_configuration_changes(configuration_changes)
            .with_suggestion_feedback_repository(suggestion_feedback_repository)
            .with_snippet_preference_repository(snippet_preference_repository),
        );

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
                storage,
            )))
            .with_terminal_proxy(commands.clone()),
        );

        let bookmark_repository: Arc<dyn FileBookmarkRepository> =
            Arc::new(JsonFileBookmarkRepository::new(config_root));
        let local_files: Arc<dyn FileAccessProvider> = Arc::new(LocalFileProvider);
        let sftp_files: Arc<dyn FileAccessProvider> = Arc::new(
            SftpFileProvider::new(remote_connections.clone())
                .with_host_management(host_management.clone()),
        );
        let files = FileService::new(vec![local_files, sftp_files], bookmark_repository)?;

        // Container bulk transfer holds high-throughput tar streams for long periods; use the exclusive SSH executor and SFTP transfer to keep consistent side-channel isolation.
        let transfer_command_executor: Arc<dyn OperationsCommandExecutor> = Arc::new(
            StructuredOperationsCommandExecutor::new(raw_remote_connections.clone()),
        );
        let transfer_backends: Vec<Arc<dyn TransferBackend>> = vec![
            Arc::new(SftpTransferBackend::new(raw_remote_connections)),
            Arc::new(ContainerTransferBackend::new(transfer_command_executor)),
        ];
        // Windowless subprocess transfer tasks live with the subprocess and use an in-memory recovery repository to avoid polluting the desktop-shared recovery.json.
        let transfers = TransferService::new_with_recovery_repository(
            transfer_backends,
            runtime.clone(),
            TransferQueueOptions::default(),
            sftp_transfer_policy,
            Arc::new(InMemoryTransferRecoveryRepository::default()),
            Some(Arc::new(host_management.clone())),
        )?;

        let task_executor = ApplicationTaskExecutor::new(runtime);
        let configuration_validation =
            ConfigurationValidationService::new(Arc::new(configuration.clone()));
        // Core MCP does not hold the external Runtime initially; on candidate failure the whole group can be destroyed and replaced with a fresh built-in catalog.
        let mcp_services = McpServices::new(session_service.clone())
            .with_transport_mode(McpTransportMode::HeadlessStdio)
            .with_task_executor(task_executor.clone())
            .with_connections(
                remote_connections.clone(),
                host_management.clone(),
                credential_service,
            )
            .with_files(files.clone())
            .with_transfers(transfers.clone())
            .with_operations(operations.as_ref().clone())
            .with_commands(commands.as_ref().clone())
            .with_profiles(profiles.clone())
            .with_configuration_validation(configuration_validation)
            .with_preferences(preferences)
            .with_plugins(plugins);
        mcp_services.validate_headless().map_err(|source| {
            AppError::infrastructure_with_source("无头 MCP 服务装配不完整", source)
        })?;

        let mut composition = Self {
            task_executor: task_executor.clone(),
            external_plugins: None,
            sessions,
            remote_connection_backend,
            pooled_remote_connections,
            operations: operations.clone(),
            transfers,
            session_logs,
            mcp_services,
            _vault: vault.clone(),
        };
        if enabled_plugins.is_empty() {
            return Ok(composition);
        }

        let mut candidate_process: Option<Arc<dyn PluginProcessPort>> = None;
        let mut candidate_host_api: Option<Arc<PluginHostApiService>> = None;
        let external_result: AppResult<HeadlessExternalPlugins> = async {
            let raw_plugin_root = configuration.root().to_path_buf();
            let plugin_root = if raw_plugin_root.is_absolute() {
                raw_plugin_root
            } else {
                std::env::current_dir()
                    .map_err(|source| {
                        AppError::infrastructure_with_source(
                            "无法读取当前工作目录以解析插件配置根",
                            source,
                        )
                    })?
                    .join(raw_plugin_root)
            };
            let (sidecar_specs, oneshot_specs) =
                build_headless_process_specs(&enabled_plugins, &plugin_root, &locale, theme_name)?;
            let process: Arc<dyn PluginProcessPort> =
                Arc::new(ProcessSupervisor::new_with_oneshot(
                    sidecar_specs,
                    oneshot_specs,
                    task_executor.clone(),
                )?);
            candidate_process = Some(process.clone());
            let plugin_settings = PluginSettingsService::new(
                Arc::new(configuration.clone()),
                Arc::new(configuration.clone()),
                vault.clone(),
            );
            let plugin_events = Arc::new(PluginEventSubscriptions::new(process.clone()));
            let host_api = Arc::new(
                PluginHostApiService::new(
                    enabled_plugins.clone(),
                    plugin_settings,
                    Arc::new(host_management.clone()),
                    Arc::new(HeadlessPluginUiPort),
                    plugin_events,
                )?
                .with_sessions(session_service.clone())
                .with_profiles(profiles.clone())
                .with_remote_connections(remote_connections.clone())
                .with_files(files.clone())
                .with_port_forwards(operations.port_forwards.clone())
                .with_external_browser(Arc::new(SystemExternalBrowserAdapter::new()))
                .with_process_port(process.clone())
                .with_executor(task_executor.clone()),
            );
            candidate_host_api = Some(host_api.clone());
            host_api.start_process_cleanup_monitor();
            let runtime = PluginRuntimeService::new(
                enabled_plugins
                    .iter()
                    .cloned()
                    .map(PluginRuntimeDescriptor::from_prepared)
                    .collect(),
                process.clone(),
                host_api.clone(),
                task_executor.clone(),
            )?;
            Ok(HeadlessExternalPlugins {
                process,
                host_api,
                _runtime: runtime,
            })
        }
        .await;

        match external_result {
            Ok(external) => {
                // No later fallible steps remain; the Runtime and owner are published at the same commit point.
                composition
                    .mcp_services
                    .set_plugin_runtime(external._runtime.clone(), locale);
                composition.external_plugins = Some(external);
                Ok(composition)
            }
            Err(error) => {
                let deadline = Instant::now() + Duration::from_secs(12);
                if let Err(cleanup) = cleanup_headless_candidate(
                    &mut candidate_process,
                    &mut candidate_host_api,
                    deadline,
                )
                .await
                {
                    tracing::warn!(
                        event = "HEADLESS_PLUGIN_CLEANUP_FAILED",
                        code = cleanup.public_code().as_str(),
                    );
                }
                if let Err(cleanup) = composition.shutdown_until(deadline).await {
                    tracing::warn!(
                        event = "HEADLESS_PLUGIN_CLEANUP_FAILED",
                        code = cleanup.public_code().as_str(),
                    );
                }
                Err(HeadlessBuildFailure::External(error))
            }
        }
    }

    /// Return the MCP service handle bound to the current headless runtime.
    ///
    /// @author kongweiguang
    pub fn mcp_services(&self) -> McpServices {
        self.mcp_services.clone()
    }

    /// Return whether the external Runtime was fully committed; the built-in fallback instance is always false.
    ///
    /// @author kongweiguang
    #[allow(dead_code)] // For composition tests of the shared headless module and other bin calls.
    pub fn has_external_plugins(&self) -> bool {
        self.external_plugins.is_some()
    }

    /// First stop the background plugin cleanup listener, then stop the headless plugin runtime and reclaim all plugin sessions/forwarding, then reclaim remaining resources in parallel against the same absolute deadline.
    /// Any subsystem failure or timeout keeps the original cause and continues reclaiming other resources, never silently faking a successful exit.
    ///
    /// @author kongweiguang
    pub async fn shutdown_until(&mut self, deadline: Instant) -> AppResult<()> {
        let mut failures = Vec::new();
        if let Some(external) = self.external_plugins.as_mut() {
            // Stop the background process state cleanup listener first to avoid the process supervisor broadcast triggering an independent cleanup race.
            external.host_api.cancel_process_cleanup_monitor();
            // Plugin subprocesses and in-flight Oneshot depend on shared task executor cleanup callbacks and must be stopped before task_executor closes.
            record_shutdown_result(
                &mut failures,
                "plugins",
                external.process.shutdown_until(deadline.into_std()).await,
            );
            record_shutdown_result(
                &mut failures,
                "plugin_sessions",
                external
                    .host_api
                    .cleanup_all_plugin_sessions_until(deadline)
                    .await
                    .map(|_| ()),
            );
        }
        record_shutdown_result(
            &mut failures,
            "task_executor",
            self.task_executor.begin_shutdown(),
        );
        self.operations.begin_shutdown(deadline);

        let (
            operations_result,
            transfer_result,
            (ssh_pool_result, ssh_result),
            task_executor_result,
            session_result,
        ) = tokio::join!(
            self.operations.shutdown_until(deadline),
            self.transfers.shutdown_until(deadline),
            async {
                let pool_result = self
                    .pooled_remote_connections
                    .shutdown_until(deadline)
                    .await;
                let backend_result = self
                    .remote_connection_backend
                    .shutdown_until(deadline)
                    .await;
                (pool_result, backend_result)
            },
            self.task_executor.shutdown_until(deadline),
            self.sessions.close_all_until(deadline),
        );
        let session_logs_result = self.session_logs.shutdown_until(deadline.into_std()).await;
        for (resource, result) in [
            ("operations", operations_result),
            ("transfer", transfer_result),
            ("ssh_pool", ssh_pool_result),
            ("ssh", ssh_result),
            ("task_executor", task_executor_result),
            ("terminal_sessions", session_result),
            ("session_logs", session_logs_result),
        ] {
            record_shutdown_result(&mut failures, resource, result);
        }

        if failures.is_empty() {
            Ok(())
        } else {
            Err(AppError::infrastructure_with_source(
                "无窗口 MCP 退出时有后台资源未能完成回收",
                HeadlessShutdownFailures(failures),
            ))
        }
    }
}

/// Reclaim uncommitted headless plugin candidates; failures still return typed errors, and timeouts are never passed off as reclaimed.
///
/// @author kongweiguang
async fn cleanup_headless_candidate(
    process: &mut Option<Arc<dyn PluginProcessPort>>,
    host_api: &mut Option<Arc<PluginHostApiService>>,
    deadline: Instant,
) -> AppResult<()> {
    let mut first_error = None;
    if let Some(host_api) = host_api.as_ref() {
        host_api.cancel_process_cleanup_monitor();
    }
    if let Some(process) = process.as_ref()
        && let Err(error) = process.shutdown_until(deadline.into_std()).await
    {
        first_error.get_or_insert(error);
    }
    if let Some(host_api) = host_api.as_ref()
        && let Err(error) = host_api.cleanup_all_plugin_sessions_until(deadline).await
    {
        first_error.get_or_insert(error);
    }
    match first_error {
        Some(error) => Err(error),
        None => {
            *process = None;
            *host_api = None;
            Ok(())
        }
    }
}

/// Windowless host UI port: immediately returns a controlled `METHOD_NOT_FOUND` (or `CANCELLED` when cancelled) for `ui.*` / `clipboard.*` / `terminal.paste`
/// requests that need popups or clipboard interaction, never blocking or hanging plugins.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default)]
struct HeadlessPluginUiPort;

impl PluginUiPort for HeadlessPluginUiPort {
    /// The headless stdio runtime has no GPUI window context and explicitly rejects window interaction capabilities so plugins degrade per protocol.
    ///
    /// @author kongweiguang
    fn invoke<'life0, 'life1, 'life2, 'life3, 'async_trait>(
        &'life0 self,
        _plugin: &'life1 PluginId,
        _instance: Option<&'life2 PluginViewIdentity>,
        _method: &'life3 str,
        _params: Value,
        cancellation: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<Value, PluginHostError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            if cancellation.is_cancelled() {
                return Err(PluginHostError {
                    code: error_code::CANCELLED,
                    message: "cancelled".into(),
                });
            }
            Err(PluginHostError {
                code: error_code::METHOD_NOT_FOUND,
                message: "UI capability is unavailable in headless mode".into(),
            })
        })
    }
}

/// Build headless process supervision specs from the validated and enabled external plugin snapshot, covering both Sidecar and Oneshot run forms.
///
/// Skip platform probing when no plugins are enabled; the declarative `RuntimeKind::None` produces no process spec.
///
/// @author kongweiguang
fn build_headless_process_specs(
    enabled_plugins: &[Arc<PreparedPlugin>],
    root: &Path,
    locale: &str,
    theme: &str,
) -> AppResult<(Vec<PluginProcessSpec>, Vec<OneshotProcessSpec>)> {
    if enabled_plugins.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let platform =
        Platform::current().ok_or_else(|| AppError::unsupported("当前平台不支持外部插件"))?;
    let mut sidecar_specs = Vec::new();
    let mut oneshot_specs = Vec::new();
    for plugin in enabled_plugins {
        let base_spec =
            |main: &std::collections::BTreeMap<Platform, String>| -> AppResult<PluginProcessSpec> {
                let relative = main
                    .get(&platform)
                    .ok_or_else(|| AppError::unsupported("插件没有当前平台程序"))?;
                Ok(PluginProcessSpec {
                    id: plugin.id.clone(),
                    version: plugin.version.clone(),
                    executable: plugin.directory.join(relative),
                    arguments: Vec::new(),
                    data_directory: root.join("plugins/data").join(plugin.id.as_str()),
                    log_directory: root.join("plugins/logs"),
                    locale: locale.to_owned(),
                    theme: theme.to_owned(),
                    host_api: HOST_API_VERSION.to_owned(),
                })
            };
        match &plugin.package.manifest.runtime {
            RuntimeKind::None { .. } => continue,
            RuntimeKind::Sidecar { main, .. } => {
                sidecar_specs.push(base_spec(main)?);
            }
            RuntimeKind::Oneshot {
                main, timeout_ms, ..
            } => {
                let process = base_spec(main)?;
                let timeout = Some(Duration::from_millis(
                    timeout_ms.unwrap_or(DEFAULT_ONESHOT_TIMEOUT_MS),
                ));
                oneshot_specs.push(OneshotProcessSpec { process, timeout });
            }
        }
    }
    Ok((sidecar_specs, oneshot_specs))
}

/// Read the settings snapshot relevant to background execution once; in read-only recovery, conservatively disable auto-reconnect and use the default SFTP budget.
///
/// @author kongweiguang
async fn initial_headless_settings(
    preferences: &PreferencesService,
    writable: bool,
) -> AppResult<(SftpPerformanceSettings, bool, &'static str, bool)> {
    if !writable {
        return Ok((SftpPerformanceSettings::default(), false, "dark", false));
    }
    let settings = match preferences.load_settings().await {
        Ok(loaded) => loaded.settings,
        Err(error) => {
            // The headless entry likewise must not refuse startup due to local settings corruption; auto-reconnect is off by default,
            // and the default snapshot is never written back to the original file; the repository keeps its read-only and CAS protections.
            tracing::warn!(
                event = "DESKTOP_SETTINGS_LOAD_FALLBACK",
                code = error.public_code().as_str(),
            );
            return Ok((SftpPerformanceSettings::default(), false, "dark", false));
        }
    };
    let theme = match settings.theme_mode {
        ThemeMode::Dark => "dark",
        ThemeMode::Light => "light",
        ThemeMode::System => "system",
    };
    Ok((settings.sftp, settings.terminal.auto_reconnect, theme, true))
}

/// Uniformly log sanitized exit diagnostics with fixed resource names, avoiding paths or underlying error text in logs.
///
/// @author kongweiguang
fn record_shutdown_result(
    failures: &mut Vec<AppError>,
    resource: &'static str,
    result: AppResult<()>,
) {
    if let Err(error) = result {
        tracing::warn!(
            event = "HOST_RESOURCE_STOP_FAILED",
            shutdown_resource = resource,
            code = error.public_code().as_str(),
        );
        failures.push(error);
    }
}

/// Aggregate headless cleanup failures and expose only the failure count; full causes remain in the error chain.
#[derive(Debug)]
struct HeadlessShutdownFailures(Vec<AppError>);

impl fmt::Display for HeadlessShutdownFailures {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} 个后台资源清理步骤失败", self.0.len())
    }
}

impl Error for HeadlessShutdownFailures {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.0.first().map(|error| error as &(dyn Error + 'static))
    }
}

#[cfg(test)]
#[path = "../tests/support/headless_composition_unit.rs"]
mod tests;
