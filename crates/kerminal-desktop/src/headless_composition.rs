//! 无窗口核心服务装配与统一退出回收，供 `kerminal-mcp` stdio 入口使用。
//!
//! 不依赖 GPUI、窗口、托盘、通知、RDP、更新器或外部插件桌面视图；传输恢复仓储显式使用
//! 进程内内存实现，彻底避免与桌面共享 `recovery.json` 导致跨进程误判活跃任务为崩溃孤儿。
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
use kerminal_infrastructure::{
    command_history::SqliteCommandHistoryRepository,
    commands::{FileCommandCatalogRepository, StaticSpecSuggestionProvider},
    configuration::ConfigurationStore,
    connections::{
        KnownHostsStore, PooledRemoteConnectionService, RusshRemoteConnectionDependencies,
        RusshRemoteConnectionService, SshSessionTransportFactory,
        management::{AtomicHostCredentialCleanup, HostConfigurationRepository},
        serial::{SerialRuntimeConfig, SerialSessionTransportFactory},
        telnet::{TelnetRuntimeConfig, TelnetSessionTransportFactory},
    },
    files::{JsonFileBookmarkRepository, LocalFileProvider, SftpFileProvider, SftpTransferBackend},
    local_pty::LocalPtySessionTransportFactory,
    operations::{
        ContainerSessionTransportFactory, ContainerTransferBackend, PortForwardDefinitionStore,
        SshPortForwardRuntime, StructuredOperationsCommandExecutor, SystemServerInfoCollector,
    },
    platform::{
        default_shell::SystemDefaultLocalShellProvider, local_shells::SystemLocalShellDiscovery,
    },
    plugins::{
        browser::SystemExternalBrowserAdapter,
        process::{OneshotProcessSpec, PluginProcessSpec},
        supervisor::ProcessSupervisor,
    },
    sessions::{
        CompositeSessionTransportFactory, SessionManager, SessionRuntimeConfig, SessionTargetKind,
    },
    storage::StorageCoordinator,
    vault::VaultStore,
};
use kerminal_mcp::{McpServices, McpTransportMode};
use kerminal_plugin_protocol::{
    DEFAULT_ONESHOT_TIMEOUT_MS, Platform, PluginRuntime as RuntimeKind, error_code,
};
use serde_json::Value;
use tokio::{runtime::Handle, time::Instant};
use tokio_util::sync::CancellationToken;

/// 单次无头构造的失败分类；只有外部插件阶段才允许外层切换到全新内置目录。
enum HeadlessBuildFailure {
    Core(AppError),
    External(AppError),
}

impl From<AppError> for HeadlessBuildFailure {
    /// 核心服务错误不伪装成可选插件故障，避免外层吞掉真正的启动失败。
    fn from(error: AppError) -> Self {
        Self::Core(error)
    }
}

/// 已完整构造的无头外部插件 owner；只有全部阶段成功后才进入组合根。
struct HeadlessExternalPlugins {
    process: Arc<dyn PluginProcessPort>,
    host_api: Arc<PluginHostApiService>,
    _runtime: Arc<PluginRuntimeService>,
}

/// 无窗口 MCP 进程的服务组合根；进程内保持唯一执行器、会话注册表、连接池与无头插件运行时，并在退出时按同一截止时间回收。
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
    // 保留 Vault 所有权，确保凭据解析与写入生命周期覆盖整个进程运行期。
    _vault: Arc<VaultStore>,
}

impl HeadlessCoreComposition {
    /// 在无 GPUI / 无窗口上下文下装配完整核心服务与外部插件运行时（支持 Oneshot 与无界面 Sidecar）。
    ///
    /// 所有进程规格、宿主持久化能力与 `HeadlessPluginUiPort` 均从同一 `StorageCoordinator` 与冻结
    /// `enabled_plugins` 派生；依赖桌面弹窗的 `ui.*` 请求会立即返回受控不可用错误而不挂起。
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
        // 内层返回后局部 owner 已释放，外层才能安全地用同一根创建全新内置组合。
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

    /// 外部失败后使用全新内置目录构造；内置自身失败仍直接返回，不形成重试循环。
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

    /// 单次构造核心服务和可选外部 Runtime；外部失败会清理候选及临时核心 owner。
    async fn build_with_plugins_inner(
        runtime: Handle,
        plugins: Arc<PluginRegistry>,
        host_types: Arc<HostConfigurationCatalog>,
        mut enabled_plugins: Vec<Arc<PreparedPlugin>>,
        locale: String,
        storage: StorageCoordinator,
    ) -> Result<Self, HeadlessBuildFailure> {
        kerminal_infrastructure::ensure_rustls_ring_provider();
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
        // 无头 MCP 进程同样复用按主机辅助连接池，防止连续 ssh_command / SFTP 调用打爆目标防爆破限制。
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
            // 设置不可读或仓储处于只读恢复态时，只保留内置能力，不启动外置进程。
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

        // 容器批量传输长时占用高吞吐 tar 流，使用独占 SSH 执行器与 SFTP 传输保持一致的旁路隔离。
        let transfer_command_executor: Arc<dyn OperationsCommandExecutor> = Arc::new(
            StructuredOperationsCommandExecutor::new(raw_remote_connections.clone()),
        );
        let transfer_backends: Vec<Arc<dyn TransferBackend>> = vec![
            Arc::new(SftpTransferBackend::new(raw_remote_connections)),
            Arc::new(ContainerTransferBackend::new(transfer_command_executor)),
        ];
        // 无窗口子进程的传输任务随子进程存活，使用内存恢复仓储避免污染桌面共享 recovery.json。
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
        // 核心 MCP 先不持有外部 Runtime；候选失败时可以整组销毁并换全新内置目录。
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
                // 没有后续可失败步骤，Runtime 与 owner 在同一提交点发布。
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

    /// 返回绑定当前无头运行时的 MCP 服务句柄。
    ///
    /// @author kongweiguang
    pub fn mcp_services(&self) -> McpServices {
        self.mcp_services.clone()
    }

    /// 返回外部 Runtime 是否已完整提交；内置兜底实例始终为 false。
    ///
    /// @author kongweiguang
    #[allow(dead_code)] // 供共享 headless 模块的组合测试及其他 bin 调用。
    pub fn has_external_plugins(&self) -> bool {
        self.external_plugins.is_some()
    }

    /// 先停掉后台插件清理监听，再停止无头插件运行时并回收全部插件会话/转发，随后用同一绝对截止时间并行回收其余资源。
    /// 任意子系统失败或超时均保留原始原因并继续回收其余资源，不静默伪造退出成功。
    ///
    /// @author kongweiguang
    pub async fn shutdown_until(&mut self, deadline: Instant) -> AppResult<()> {
        let mut failures = Vec::new();
        if let Some(external) = self.external_plugins.as_mut() {
            // 先停掉后台进程状态清理监听，避免进程监督器广播触发独立的清理竞态。
            external.host_api.cancel_process_cleanup_monitor();
            // 插件子进程及在途 Oneshot 依赖共享任务执行器清理回调，必须先于 task_executor 关闭。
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

/// 回收尚未提交的无头插件候选；失败仍返回类型化错误，不能把超时冒充为已回收。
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

/// 无窗口宿主界面端口：对需要弹窗或剪切板交互的 `ui.*` / `clipboard.*` / `terminal.paste`
/// 请求立即返回受控 `METHOD_NOT_FOUND`（或在已取消时返回 `CANCELLED`），绝不阻塞或挂起插件。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default)]
struct HeadlessPluginUiPort;

impl PluginUiPort for HeadlessPluginUiPort {
    /// 无头 stdio 运行时没有 GPUI 窗口上下文，显式拒绝窗口交互能力以便插件按协议降级。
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

/// 从已验证并启用的外部插件快照构造无头进程监督规格，分别覆盖 Sidecar 与 Oneshot 运行形态。
///
/// 当无启用插件时跳过平台探测；声明式 `RuntimeKind::None` 不生成进程规格。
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

/// 一次读取与后台执行相关的设置快照；只读恢复模式下保守关闭自动重连并使用默认 SFTP 预算。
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
            // 无头入口同样不能因局部设置损坏而拒绝启动；默认关闭自动重连，
            // 且不把默认快照写回原文件，仓储仍保留原有的只读与 CAS 保护。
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

/// 统一记录固定资源名的脱敏退出诊断，避免把路径或底层错误正文写入日志。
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

/// 聚合无头收尾失败，对外仅呈现失败计数，完整原因保留在错误链中。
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
