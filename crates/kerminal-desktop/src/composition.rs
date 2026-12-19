//! 桌面应用的唯一 composition root；在 GPUI 窗口启动前完成共享服务装配。
//!
//! @author kongweiguang

use std::{
    error::Error,
    fmt,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};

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
    configuration_changes::{ConfigurationChangeMessage, ConfigurationChangeService},
    configuration_directory::ConfigurationDirectoryService,
    configuration_sync::{
        AutoSyncCoordinator, ConfigurationSyncRepository, ConfigurationSyncService,
    },
    connections::{
        CredentialResolver, HostConnectionRepository, KnownHostsRepository, RdpLaunchService,
        RdpPlatformLauncher, RemoteConnectionService, SerialPortRepository, SerialPortService,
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
    extensions::ExtensionsService,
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
        settings::{
            DesktopNotificationSettings, ExternalLaunchSettings, SftpPerformanceSettings,
            TerminalSettings,
        },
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
        serial::{SerialRuntimeConfig, SerialSessionTransportFactory, TokioSerialPortRepository},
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
    platform::updater::CargoPackagerUpdater,
    platform::{
        configuration_directory::SystemConfigurationDirectoryOpener,
        default_shell::SystemDefaultLocalShellProvider,
        external_launch::SystemExternalProtocolAdapter, file_clipboard::SystemFileClipboard,
        local_shells::SystemLocalShellDiscovery, notification::NotifyRustAdapter,
        rdp_clipboard::SystemRdpClipboard,
    },
    plugins::{catalog::CatalogClient, installer::PackageInstaller},
    sessions::{
        CompositeSessionTransportFactory, SessionManager, SessionRuntimeConfig, SessionTargetKind,
    },
    storage::StorageCoordinator,
    vault::VaultStore,
    workspace::WorkspaceSessionStore,
};
use kerminal_mcp::{McpRuntimeController, McpServices};
use kerminal_ui::{
    AppServices, McpStdioLaunchInfo,
    plugins::{
        content::ContentFactory,
        host_forms::{HostFormFactories, HostFormFactory},
        tools::ToolFactory,
    },
};
use tokio::{
    runtime::Handle,
    task::JoinHandle,
    time::{Instant, timeout_at},
};
use tokio_util::sync::CancellationToken;

#[path = "notification_bridge.rs"]
mod notification_bridge;
use notification_bridge::NotificationBridge;

#[path = "builtin_plugins.rs"]
pub(crate) mod builtin_plugins;

/// 外部插件候选构造失败时，临时进程与订阅任务使用独立的短清理预算。
const EXTERNAL_PLUGIN_CLEANUP_BUDGET: Duration = Duration::from_secs(12);

/// PowerShell 单引号字面量以重复单引号转义，路径中的空格和元字符不会改变命令结构。
///
/// @author kongweiguang
fn powershell_literal_argument(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// 组合根无法解析当前可执行文件时隐藏 validator 复制入口，不生成可能运行错误程序的命令。
///
/// @author kongweiguang
fn configuration_validator_command(executable: &Path, configuration_root: &Path) -> Option<String> {
    let executable = executable.to_str()?;
    let configuration_root = configuration_root.to_str()?;
    Some(format!(
        "& {} --validate-config {}",
        powershell_literal_argument(executable),
        powershell_literal_argument(configuration_root),
    ))
}

/// 将词法路径转为绝对路径，避免外部 MCP 子进程因工作目录不同而回落到原配置根。
///
/// @author kongweiguang
fn normalized_absolute_path(path: &Path) -> Option<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    Some(crate::config_root::normalize_path(&absolute))
}

/// 默认根且没有显式环境覆盖时省略环境变量；独立根或显式覆盖一律携带当前实际根。
///
/// @author kongweiguang
fn mcp_config_root_override(
    configuration_root: &Path,
    default_root: Option<&Path>,
    environment_override: bool,
) -> Option<String> {
    let is_default = default_root.is_some_and(|default_root| {
        crate::config_root::paths_match(configuration_root, default_root)
    });
    if !environment_override && is_default {
        return None;
    }
    normalized_absolute_path(configuration_root)?
        .to_str()
        .map(str::to_owned)
}

/// 由主程序同目录推导随包分发的 `kerminal-mcp` 绝对路径，并闭环传递当前实际配置根。
///
/// 统一移除 Windows `\\?\` verbatim 前缀，避免外部 AI 客户端把 verbatim 路径直接传给子进程失败。
///
/// @author kongweiguang
fn mcp_stdio_launch_info(configuration_root: &Path) -> Option<McpStdioLaunchInfo> {
    let executable = std::env::current_exe().ok()?;
    let sibling =
        crate::config_root::normalize_path(&executable.parent()?.join(if cfg!(windows) {
            "kerminal-mcp.exe"
        } else {
            "kerminal-mcp"
        }));
    let executable_exists = sibling.is_file();
    let command = sibling.to_str()?.to_owned();
    let environment_override = std::env::var_os(crate::config_root::CONFIG_ROOT_ENV)
        .is_some_and(|value| !value.is_empty());
    let default_root = crate::config_root::ConfigRoot::default_root().ok();
    let config_root_override = mcp_config_root_override(
        configuration_root,
        default_root.as_deref(),
        environment_override,
    );
    Some(McpStdioLaunchInfo {
        command,
        config_root_override,
        executable_exists,
    })
}

/// 将静态扩展的窗口工厂集中传入，目录和实际实例仍各自保持独立生命周期。
#[derive(Default)]
pub struct PluginFactories {
    pub content: Vec<Arc<dyn ContentFactory>>,
    pub tools: Vec<Arc<dyn ToolFactory>>,
    pub host_forms: Vec<Arc<dyn HostFormFactory>>,
}

/// 桌面唯一服务组合根；同一配置、会话、Vault、连接和 Tokio 执行器在各入口间共享。
pub struct DesktopComposition {
    external_plugins: Option<crate::plugins::assembly::DesktopPlugins>,
    runtime: Handle,
    app_services: AppServices,
    configuration: ConfigurationStore,
    storage: kerminal_infrastructure::storage::StorageCoordinator,
    preferences: PreferencesService,
    notifications: Arc<DesktopNotificationService>,
    notification_bridge: Option<NotificationBridge>,
    configuration_changes: ConfigurationChangeService,
    watcher: Option<ConfigurationChangeWatcher>,
    settings_refresh_cancellation: CancellationToken,
    settings_refresh_task: Option<JoinHandle<AppResult<()>>>,
    task_executor: ApplicationTaskExecutor,
    sessions: Arc<SessionManager>,
    connection_probe_backend: Arc<SystemConnectionProbe>,
    /// 保留 SSH adapter 的唯一 owner，以便与消费者并行关闭 intake 并等待真实回收。
    remote_connection_backend: Arc<RusshRemoteConnectionService>,
    /// 辅助 SSH 操作（命令建议、SFTP 交互浏览、监控、短命令）共享的按主机复用连接池。
    pooled_remote_connections: Arc<PooledRemoteConnectionService>,
    operations: Arc<OperationsService>,
    transfers: TransferService,
    session_logs: SessionLogRuntime,
    rdp_platform: Option<Arc<SystemRdpPlatformLauncher>>,
    /// 与 RDP 应用服务共享 owner；超时后保留原会话以供再次等待。
    rdp_embedded_factory: Arc<IronRdpSessionFactory>,
    agent_manager: Arc<AgentSessionService>,
    commands: Arc<CommandsService>,
    // 保留同一 vault owner，避免组合根销毁其 credential/key 管理实例。
    _vault: Arc<VaultStore>,
    configuration_sync: ConfigurationSyncService,
    auto_sync: Option<AutoSyncCoordinator>,
    // 临时外部连接注册表与外部启动 service 使用同一共享实例。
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
    /// 测试和验收从内置目录独立装配，普通启动由迁移阶段传入同一冻结目录。
    ///
    /// @author kongweiguang
    #[cfg(any(test, feature = "right-rail-acceptance"))]
    pub async fn build(runtime: Handle, config_root: impl AsRef<Path>) -> AppResult<Self> {
        Self::build_with_update_service(runtime, config_root, None).await
    }

    /// 在扫描配置前冻结内置贡献与 codec；随后复用同一应用服务和存储协调器。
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

    /// 测试或静态扩展可注入完整冻结目录；两者先双向核对，再允许首次配置扫描。
    /// 配置、会话和 UI 继续共享原来的运行服务，目录本身不拥有后台资源。
    /// 恢复仓储与主机信任共用 coordinator；连接测试复用正式认证与 transport。
    /// 命令历史、建议反馈和片段偏好共享 SQLite，本地建议缓存不创建第二套执行器。
    /// 该入口只为测试与验收从路径创建隔离协调器；正式启动使用共享协调器版本。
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

    /// 正式启动由主入口先创建唯一存储协调器，使插件启动事务与配置仓储共享同一把
    /// 进程内根锁；否则同进程两个协调器只能依靠有等待上限的跨进程锁重试衔接，
    /// 后台首帧写入可能被误报为锁定失败。根目录直接取自协调器，避免路径与锁根漂移。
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

    /// 工厂只在所有应用服务准备后注入 UI；扫描前先核对工厂的声明与唯一身份。
    /// 该入口只服务右栏验收进程，普通测试构建不会引用，避免验收专用代码进入默认链路。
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

    /// 存储协调器与工厂一起注入，保证输入校验、配置恢复与后续仓储使用同一根锁。
    /// 内置 RDP 服务与系统启动器共用保存的主机和凭据，服务另持同一冻结插件门禁。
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
        // 交互 PTY、端口转发与批量传输保留独占连接，其余辅助 Exec/SFTP 经连接池按主机复用，
        // 避免频繁切目录或面板跟随触发高频新建 TCP+SSH 握手。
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
        // 主机新建/探测必须使用与 UI、MCP 相同的冻结启用视图；各服务自行冻结会
        // 让禁用插件在某个入口仍被放行，因此这里只注入组合根已校验的同一实例。
        .with_plugins(plugins.clone())
        .with_credential_cleanup(Arc::new(AtomicHostCredentialCleanup::new(
            configuration.clone(),
        )))
        .with_local_environment_resolver(vault_credential_resolver.clone());
        let plugin_hosts =
            PluginHostService::new(host_management.clone(), configuration.host_types().clone())
                .with_plugins(plugins.clone());
        if writable {
            // 恢复失败保留本地主机写门禁；整个工作台仍可启动，并由主机面板展示重试入口。
            match host_management.recover_pending_local_host_save().await {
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

        let saved_target_lookup: Arc<dyn SavedExternalTargetLookup> = saved_host_repository.clone();
        let temporary_target_registry: Arc<dyn ExternalTemporaryTargetRegistry> =
            external_runtime_registry.clone();
        let (
            external_launch_settings,
            notification_settings,
            terminal_notification_settings,
            remote_suggestion_policy,
            sftp_settings,
            auto_reconnect_enabled,
        ) = initial_runtime_settings(&preferences, writable).await?;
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

        // RDP 外部启动器只是可选平台能力；缓存目录或进程监督器不可用时保留内置会话和主工作台。
        let rdp_platform = build_rdp_platform(
            dirs::cache_dir()
                .map(|cache_root| cache_root.join("Kerminal").join("runtime").join("rdp")),
        );
        // 内置与外部模式共用保存的主机、Vault 和冻结插件门禁，避免入口间状态分叉。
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
        // 提供方持有不再分派的探测入口，UI 则通过同一冻结目录查找对应实现。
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
            // 片段建议入口与片段面板、MCP 共用同一冻结启用视图；各服务自行
            // 判断 commands 单元会让禁用后的候选与面板门禁给出相反答案。
            .with_plugins(plugins.clone()),
        );
        let spec_suggestions: Arc<dyn CommandSuggestionProvider> =
            Arc::new(StaticSpecSuggestionProvider::new()?);
        let local_suggestions: Arc<dyn CommandSuggestionProvider> =
            Arc::new(LocalCommandSuggestionProvider::new());
        let remote_suggestions: Arc<dyn CommandSuggestionProvider> =
            remote_command_suggestions.clone();
        let suggestions: Arc<dyn CommandSuggestionProvider> =
            Arc::new(CompositeCommandSuggestionProvider::new(vec![
                history_suggestions,
                spec_suggestions,
                local_suggestions,
                remote_suggestions,
            ])?);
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
        // 容器批量传输长时占用高吞吐 tar 流，使用独占 SSH 执行器与 SFTP 传输保持一致的旁路隔离。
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
        // 下载目录不可用只关闭文件剪贴板下载，不影响普通文件与传输服务。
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
        // 同步目录选择器改由 UI 主线程通过 GPUI `prompt_for_paths` 拉起，避免在 macOS 后台线程触发 AppKit 崩溃。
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
            // Agent 模板与主机门禁沿用同一冻结视图，禁止在会话服务内二次冻结出
            // 另一份启停答案；注入顺序不影响既有 profile/launcher 配置。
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
            // MCP 目录与请求门禁必须和桌面 UI 使用同一个冻结实例；未注入会让
            // McpServices 认定运行门禁不可用，并在重配置冲突测试中拒绝执行。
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

        // 先注册广播接收器，再启动操作系统 watcher，避免第一次文件变更落入订阅空窗。
        composition.start_settings_refresh_worker();
        match ConfigurationChangeWatcher::start(composition.configuration.clone()) {
            Ok(watcher) => composition.watcher = Some(watcher),
            Err(error) => {
                // 文件监听只是热刷新辅助能力；失效时保留手动读取与完整工作台。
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
        composition.prune_old_suggestion_data().await;
        Ok(composition)
    }

    /// 返回克隆的界面依赖句柄；所有克隆仍指向同一组 application services。
    pub fn app_services(&self) -> AppServices {
        self.app_services.clone()
    }

    /// 基础服务就绪后装配插件与扩展市场，二者共享状态仓储、设置事务和信任目录；
    /// 可失败的目录准备先于后台任务，任务启动后立即保留 owner，后续失败仍可统一收尾。
    pub async fn install_external_plugins(
        &mut self,
        startup: Arc<crate::plugins::startup::StartupPlugins>,
    ) -> AppResult<()> {
        if self.external_plugins.is_some() {
            return Err(AppError::conflict("外部插件服务已装配"));
        }
        let hosts = self
            .app_services
            .hosts
            .clone()
            .ok_or_else(|| AppError::not_found("主机服务"))?;
        let locale = self
            .app_services
            .system_locale
            .clone()
            .unwrap_or_else(|| "en".into());
        // 一次读取同时供主题和插件目录来源使用，避免两次加载之间设置被改写后
        // 组合根拿到不一致的配置。
        let settings = match self.preferences.load_settings().await {
            Ok(loaded) => loaded.settings,
            Err(error) => {
                // 设置读取失败不能让已经打开的主工作台回退到恢复窗口；不装配外部插件，
                // 比用默认目录地址误启动外置代码更安全，原文件仍由仓储 CAS/恢复门禁保护。
                tracing::warn!(
                    event = "DESKTOP_SETTINGS_LOAD_FALLBACK",
                    code = error.public_code().as_str(),
                );
                return Ok(());
            }
        };
        let theme = match settings.theme_mode {
            kerminal_application::preferences::settings::ThemeMode::Dark => "dark",
            kerminal_application::preferences::settings::ThemeMode::Light => "light",
            kerminal_application::preferences::settings::ThemeMode::System => "system",
        };
        let catalog = Arc::new(CatalogClient::for_runtime(
            self.storage.clone(),
            &settings.plugin_catalog_url,
        )?);
        let platform = crate::plugins::startup::current_platform()?;
        let session_service: Arc<dyn SessionService> = self.sessions.clone();
        let profiles = self.app_services.profiles.clone();
        let remote_connections: Arc<dyn RemoteConnectionService> =
            self.pooled_remote_connections.clone();
        let files = self.app_services.files.clone();
        let port_forwards = self.operations.port_forwards.clone();
        let mcp_runtime = self.mcp_runtime.clone();
        let mcp_listen_port = mcp_runtime
            .snapshot()
            .endpoint
            .as_deref()
            .and_then(kerminal_application::plugin_host_api::parse_endpoint_port);
        let external_browser = Arc::new(
            kerminal_infrastructure::plugins::browser::SystemExternalBrowserAdapter::new()
                .with_blocked_mcp_port(mcp_listen_port)
                .with_mcp_runtime(mcp_runtime.clone()),
        );
        let workspace_context = Arc::new(DesktopWorkspaceContextAdapter {
            workspace_sessions: self.app_services.workspace_sessions.clone(),
            sessions: session_service.clone(),
        });
        let mut plugins = crate::plugins::assembly::DesktopPlugins::new_with(
            startup.clone(),
            self.configuration.clone(),
            self._vault.clone(),
            hosts,
            self.task_executor.clone(),
            locale.clone(),
            theme.into(),
            move |mut api| {
                api = api
                    .with_workspace_context(workspace_context)
                    .with_sessions(session_service)
                    .with_profiles(profiles)
                    .with_remote_connections(remote_connections)
                    .with_port_forwards(port_forwards)
                    .with_external_browser(external_browser)
                    .with_mcp_runtime(mcp_runtime);
                if let Some(files) = files {
                    api = api.with_files(files);
                }
                api
            },
        )
        .await?;
        let installer = Arc::new(
            PackageInstaller::new(
                startup.store.clone(),
                catalog.clone(),
                Arc::new(plugins.settings.clone()),
                crate::plugins::startup::HOST_API.into(),
                platform,
            )
            // 显式绑定受监督进程端口，确保删除插件数据前可核查 Sidecar/Oneshot 活跃进程状态。
            .with_process_port(plugins.process_port()),
        );
        use kerminal_application::extensions::ExternalPluginStartupMode;
        // 安装偏好不会随安全模式改变，界面需要本次冻结的实际加载状态。
        let startup_mode = match (
            startup.snapshot.safe_mode,
            startup.restart_options().safe_mode,
        ) {
            (false, _) => ExternalPluginStartupMode::Normal,
            (true, false) => ExternalPluginStartupMode::AutomaticSafeMode,
            (true, true) => ExternalPluginStartupMode::ExplicitSafeMode,
        };
        // 候选服务只在局部克隆上累积外部字段；任何失败都不会污染正在运行的内置组合根。
        let mut candidate_services = self.app_services.clone();
        candidate_services.extensions = Some(Arc::new(
            ExtensionsService::new(catalog, installer).with_startup_mode(startup_mode),
        ));
        candidate_services.plugin_ui = Some(plugins.ui.clone());
        candidate_services.external_plugin_runtime = Some(plugins.runtime.clone());
        candidate_services.external_plugin_settings = Some(plugins.settings.clone());
        candidate_services.external_plugins = startup.enabled.clone();
        candidate_services.plugin_events = Some(plugins.events.clone());
        let installation = async {
            crate::plugins::native_ui::install(&mut candidate_services, &plugins, &locale)?;
            plugins.activate_startup().await?;
            plugins.bind_host_providers()
        }
        .await;
        if let Err(error) = installation {
            let deadline = Instant::now() + EXTERNAL_PLUGIN_CLEANUP_BUDGET;
            if let Err(cleanup) = plugins.shutdown_until(deadline.into_std()).await {
                tracing::warn!(
                    event = "PLUGIN_STARTUP_CLEANUP_FAILED",
                    code = cleanup.public_code().as_str(),
                );
            }
            return Err(error);
        }
        // 所有可失败步骤均已完成，最后才发布共享 runtime 和候选服务，形成单一提交点。
        self.mcp_controller
            .set_plugin_runtime(plugins.runtime.clone(), locale.clone());
        self.app_services = candidate_services;
        self.external_plugins = Some(plugins);
        Ok(())
    }

    /// 返回外部插件是否已完整装配；设置读取失败时主入口据此抑制首帧标记和外置运行态。
    ///
    /// @author kongweiguang
    pub fn has_external_plugins(&self) -> bool {
        self.external_plugins.is_some()
    }

    /// 返回与所有持久化适配器共用的配置根协调器，供桌面侧安全装配后续能力。
    pub fn storage_coordinator(&self) -> kerminal_infrastructure::storage::StorageCoordinator {
        self.storage.clone()
    }

    /// 返回同一更新服务；无 feed 仍保留恢复记录能力，恢复目录不可用时显式返回 None。
    pub fn update_service(&self) -> Option<&UpdateService> {
        self.update_service.as_ref()
    }

    /// 返回共享 MCP runtime 的已发布快照；未启用自动启动时，桌面启动保持 Stopped。
    pub fn mcp_runtime_snapshot(&self) -> McpRuntimeSnapshot {
        self.mcp_runtime.snapshot()
    }

    /// 交给桌面共享执行器恢复监听，使首帧不等待 Agent 工作区 I/O，退出时仍能追踪此任务。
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

    /// 按「1. MCP -> 2. Plugins -> 3. Core Services」顺序使用同一绝对 `deadline` 优雅关闭全部桌面服务。
    ///
    /// - 第 1 阶段先停止 MCP listener 与在途请求并随后关闭 Agent intake，确保不再有新外部插件调用进入；
    /// - 第 2 阶段再停止外部插件运行时（Sidecar 与在途 Oneshot 进程及插件后台任务），保证其仍可使用共享执行器清理；
    /// - 第 3 阶段最后回收 Core Services（执行器、会话、SSH、传输、RDP 与日志），任何子系统超时或失败均如实返回。
    ///
    /// @author kongweiguang
    pub async fn shutdown_until(&mut self, deadline: Instant) -> AppResult<()> {
        let mcp_runtime = &self.mcp_runtime;
        let agent_manager = &self.agent_manager;
        let external_plugins = &mut self.external_plugins;
        let settings_refresh_cancellation = &self.settings_refresh_cancellation;
        let notification_bridge = &mut self.notification_bridge;
        let task_executor = &self.task_executor;
        let operations = &self.operations;
        let transfers = &self.transfers;
        let watcher = &mut self.watcher;
        let settings_refresh_task = &mut self.settings_refresh_task;
        let remote_command_suggestions = &self.remote_command_suggestions;
        let auto_sync = &mut self.auto_sync;
        let remote_connection_backend = &self.remote_connection_backend;
        let pooled_remote_connections = &self.pooled_remote_connections;
        let connection_probe_backend = &self.connection_probe_backend;
        let sessions = &self.sessions;
        let rdp_platform = self.rdp_platform.as_deref();
        let rdp_embedded_factory = &self.rdp_embedded_factory;
        let session_logs = &self.session_logs;

        shutdown_mcp_then_plugins_then_core(
            async move {
                mcp_runtime.begin_shutdown();
                shutdown_mcp_before_agent_shutdown(mcp_runtime.shutdown_until(deadline), || {
                    agent_manager.begin_shutdown()
                })
                .await
            },
            async move {
                match external_plugins.as_mut() {
                    Some(plugins) => plugins.shutdown_until(deadline.into_std()).await,
                    None => Ok(()),
                }
            },
            async move {
                settings_refresh_cancellation.cancel();
                if let Some(bridge) = notification_bridge.as_ref() {
                    bridge.begin_shutdown();
                }
                let mut core_failures = Vec::new();
                record_shutdown_result(
                    &mut core_failures,
                    "task_executor",
                    task_executor.begin_shutdown(),
                );
                operations.begin_shutdown(deadline);

                let (
                    agent_result,
                    operations_result,
                    notification_result,
                    transfer_result,
                    watcher_result,
                    suggestion_result,
                    auto_sync_result,
                    (ssh_pool_result, ssh_result),
                    connection_probe_result,
                    (task_executor_result, session_result, rdp_result, embedded_rdp_result),
                ) = tokio::join!(
                    agent_manager.wait_for_shutdown_operations_until(deadline),
                    operations.shutdown_until(deadline),
                    stop_notification_bridge(notification_bridge, deadline),
                    transfers.shutdown_until(deadline),
                    stop_configuration_watcher(watcher, settings_refresh_task, deadline),
                    remote_command_suggestions.shutdown_until(deadline),
                    async {
                        match auto_sync.as_mut() {
                            Some(coordinator) => {
                                coordinator.shutdown_until(deadline.into_std()).await
                            }
                            None => Ok(()),
                        }
                    },
                    // 先完成连接池收尾（取消在途 single-flight 并关闭池化连接），再由底层 SSH 统一排空清理队列。
                    async {
                        let pool_result = pooled_remote_connections.shutdown_until(deadline).await;
                        let backend_result =
                            remote_connection_backend.shutdown_until(deadline).await;
                        (pool_result, backend_result)
                    },
                    connection_probe_backend.shutdown_until(deadline),
                    join_session_dependent_shutdowns(
                        task_executor.shutdown_until(deadline),
                        sessions.close_all_until(deadline),
                        shutdown_rdp(rdp_platform, deadline),
                        async {
                            rdp_embedded_factory
                                .shutdown_until(deadline)
                                .await
                                .map(|_| ())
                        },
                    ),
                );
                for (resource, result) in [
                    ("agent", agent_result),
                    ("operations", operations_result),
                    ("notifications", notification_result),
                    ("transfer", transfer_result),
                    ("configuration_watcher", watcher_result),
                    ("command_suggestions", suggestion_result),
                    ("auto_sync", auto_sync_result),
                    ("ssh_pool", ssh_pool_result),
                    ("ssh", ssh_result),
                    ("connection_probe", connection_probe_result),
                    ("task_executor", task_executor_result),
                    ("terminal_sessions", session_result),
                    ("rdp", rdp_result),
                    ("embedded_rdp", embedded_rdp_result),
                    (
                        "session_logs",
                        session_logs.shutdown_until(deadline.into_std()).await,
                    ),
                ] {
                    record_shutdown_result(&mut core_failures, resource, result);
                }
                core_failures
            },
        )
        .await?;

        // 只在 MCP、插件与所有核心服务都已干净退出后才清除暂存密码，失败时保留仍需重试的 owner。
        let mut final_failures = Vec::new();
        record_shutdown_result(
            &mut final_failures,
            "temporary_targets",
            self.external_launch
                .clear_temporary_targets_on_shutdown()
                .await,
        );
        if final_failures.is_empty() {
            Ok(())
        } else {
            Err(AppError::infrastructure_with_source(
                "桌面退出时有资源未能完成收尾",
                ShutdownFailures(final_failures),
            ))
        }
    }

    /// 仅在 MCP 与所有基础设施构造成功后订阅变更，避免启动失败留下脱离 owner 的任务。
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

    /// 通过统一任务执行器清理过期建议反馈；数据库不可用只影响此清理，不阻止桌面启动。
    async fn prune_old_suggestion_data(&self) {
        let commands = self.commands.clone();
        if let Err(error) = self
            .task_executor
            .run(move |_| async move { commands.prune_suggestion_data().await.map(|_| ()) })
            .await
        {
            tracing::warn!(
                event = "COMMAND_SUGGESTION_RETENTION_CLEANUP_UNAVAILABLE",
                code = error.public_code().as_str()
            );
        }
    }
}

/// RDP 外部启动器失败时返回 None，调用方保留内置 RDP 会话并跳过对应关闭资源。
///
/// @author kongweiguang
fn build_rdp_platform(
    runtime_directory: Option<PathBuf>,
) -> Option<Arc<SystemRdpPlatformLauncher>> {
    let Some(runtime_directory) = runtime_directory else {
        tracing::warn!(
            event = "RDP_PLATFORM_UNAVAILABLE",
            code = "capability_not_supported",
        );
        return None;
    };
    match SystemRdpPlatformLauncher::new(runtime_directory) {
        Ok(platform) => Some(Arc::new(platform)),
        Err(error) => {
            tracing::warn!(
                event = "RDP_PLATFORM_UNAVAILABLE",
                code = error.public_code().as_str(),
            );
            None
        }
    }
}

/// 文件剪贴板构造失败只撤销该可选适配器，错误码保留在脱敏日志中。
///
/// @author kongweiguang
fn available_file_clipboard(
    clipboard: AppResult<SystemFileClipboard>,
) -> Option<SystemFileClipboard> {
    match clipboard {
        Ok(clipboard) => Some(clipboard),
        Err(error) => {
            tracing::warn!(
                event = "FILE_CLIPBOARD_UNAVAILABLE",
                code = error.public_code().as_str(),
            );
            None
        }
    }
}

/// 更新源或恢复目录不可用时只关闭更新能力，不把可选目录故障升级为整窗恢复。
///
/// @author kongweiguang
fn default_update_service(config_root: &Path) -> Option<UpdateService> {
    let settings = match crate::update_configuration::production_updater_settings() {
        Ok(settings) => settings,
        Err(error) => {
            tracing::warn!(
                event = "UPDATER_BUILD_CONFIGURATION_UNAVAILABLE",
                code = error.public_code().as_str(),
            );
            None
        }
    };
    match CargoPackagerUpdater::new(settings, config_root.join("updates").join("recovery")) {
        Ok(updater) => Some(UpdateService::new(Arc::new(updater))),
        Err(error) => {
            tracing::warn!(
                event = "UPDATER_RECOVERY_UNAVAILABLE",
                code = error.public_code().as_str(),
            );
            None
        }
    }
}

/// 串口枚举复用唯一成熟平台 adapter，service 本身不创建 runtime 或线程池。
fn create_serial_port_service() -> Arc<SerialPortService> {
    let repository: Arc<dyn SerialPortRepository> = Arc::new(TokioSerialPortRepository);
    Arc::new(SerialPortService::new(repository))
}

/// 一次读取已验证设置；只读恢复态不向通知服务提供终端策略。
///
/// 用户来源偏好按 application 请求筛选，恢复态仍由 application、composition 和 provider 关闭远端 I/O。
///
/// @author kongweiguang
async fn initial_runtime_settings(
    preferences: &PreferencesService,
    writable: bool,
) -> AppResult<(
    ExternalLaunchSettings,
    DesktopNotificationSettings,
    Option<TerminalSettings>,
    RemoteSuggestionPolicy,
    SftpPerformanceSettings,
    bool,
)> {
    if !writable {
        return Ok((
            disabled_external_launch_settings(),
            disabled_notification_settings(),
            None,
            disabled_remote_suggestion_policy(),
            SftpPerformanceSettings::default(),
            false,
        ));
    }
    let settings = match preferences.load_settings().await {
        Ok(loaded) => loaded.settings,
        Err(error) => {
            // 只使用禁用外发、通知和自动重连的安全默认策略；不构造保存请求，
            // 因而不会把默认快照覆盖回受限或损坏的原 settings 文件。
            tracing::warn!(
                event = "DESKTOP_SETTINGS_LOAD_FALLBACK",
                code = error.public_code().as_str(),
            );
            return Ok((
                disabled_external_launch_settings(),
                disabled_notification_settings(),
                None,
                disabled_remote_suggestion_policy(),
                SftpPerformanceSettings::default(),
                false,
            ));
        }
    };
    let remote_suggestion_policy = RemoteSuggestionPolicy::new(true);
    let sftp_settings = settings.sftp;
    let auto_reconnect_enabled = settings.terminal.auto_reconnect;
    Ok((
        settings.external_launch,
        settings.desktop_notifications,
        Some(settings.terminal),
        remote_suggestion_policy,
        sftp_settings,
        auto_reconnect_enabled,
    ))
}

/// 启动时在桥接订阅前注入已验证的终端策略，避免首批事件使用缺省策略。
///
/// @author kongweiguang
fn build_notification_service(
    port: Arc<dyn NotificationPort>,
    settings: DesktopNotificationSettings,
    terminal: Option<&TerminalSettings>,
) -> AppResult<DesktopNotificationService> {
    let notifications = DesktopNotificationService::new(port, settings);
    if let Some(terminal) = terminal {
        notifications.update_terminal_settings(terminal)?;
    }
    Ok(notifications)
}

/// 使恢复态或损坏设置不能意外继续接收第三方启动参数。
fn disabled_external_launch_settings() -> ExternalLaunchSettings {
    ExternalLaunchSettings {
        enabled: false,
        accept_vendor_args: false,
        auto_open_sftp: false,
        disabled_tools: Vec::new(),
    }
}

/// 在只读恢复和解析失败时使用禁用状态，不让旧通知偏好继续触发系统弹窗。
fn disabled_notification_settings() -> DesktopNotificationSettings {
    DesktopNotificationSettings::default()
}

/// 配置恢复或校验失败时关闭远端补全，避免损坏配置继续触发 SSH/SFTP 探测。
fn disabled_remote_suggestion_policy() -> RemoteSuggestionPolicy {
    RemoteSuggestionPolicy::new(false)
}

/// 配置刷新 worker 共享同一份依赖快照，避免函数参数列表掩盖这些策略的协同关系。
/// @author kongweiguang
struct RuntimeSettingsRefreshContext {
    preferences: PreferencesService,
    sessions: Arc<dyn SessionService>,
    external_launch: ExternalLaunchService,
    notifications: Arc<DesktopNotificationService>,
    remote_suggestion_policy: RemoteSuggestionPolicy,
    sftp_transfer_policy: SftpTransferPolicyStore,
}

/// 在唯一配置订阅上刷新所有依赖 settings.toml 的桌面策略。
///
/// 每次有效变更只加载一份经过 PreferencesService 校验的快照，避免消费者对磁盘各自解析或短暂分歧。
/// @author kongweiguang
async fn refresh_runtime_settings_on_changes(
    changes: ConfigurationChangeService,
    context: RuntimeSettingsRefreshContext,
    cancellation: CancellationToken,
) {
    let RuntimeSettingsRefreshContext {
        preferences,
        sessions,
        external_launch,
        notifications,
        remote_suggestion_policy,
        sftp_transfer_policy,
    } = context;
    let mut subscription = changes.subscribe();
    let mut current_mode = changes.recovery_state().mode;
    loop {
        let message = subscription.recv(cancellation.child_token()).await;
        match message {
            ConfigurationChangeMessage::Changed(event) => {
                let mode_changed = event.recovery_state.mode != current_mode;
                current_mode = event.recovery_state.mode;
                let settings_changed = event.full_rescan_required
                    || event
                        .relative_paths
                        .iter()
                        .any(|path| path.replace('\\', "/") == "settings.toml");
                if current_mode != ConfigurationMode::ReadWrite {
                    update_auto_reconnect_safely(sessions.as_ref(), false).await;
                    update_external_launch_safely(
                        &external_launch,
                        disabled_external_launch_settings(),
                    );
                    update_notification_settings_safely(
                        &notifications,
                        disabled_notification_settings(),
                        None,
                    );
                    update_remote_suggestion_policy_safely(
                        &remote_suggestion_policy,
                        disabled_remote_suggestion_policy(),
                    );
                } else if mode_changed || settings_changed {
                    reload_runtime_settings(
                        &preferences,
                        sessions.as_ref(),
                        &external_launch,
                        &notifications,
                        &remote_suggestion_policy,
                        &sftp_transfer_policy,
                    )
                    .await;
                }
            }
            ConfigurationChangeMessage::RescanRequired => {
                current_mode = changes.recovery_state().mode;
                if current_mode == ConfigurationMode::ReadWrite {
                    reload_runtime_settings(
                        &preferences,
                        sessions.as_ref(),
                        &external_launch,
                        &notifications,
                        &remote_suggestion_policy,
                        &sftp_transfer_policy,
                    )
                    .await;
                } else {
                    update_auto_reconnect_safely(sessions.as_ref(), false).await;
                    update_external_launch_safely(
                        &external_launch,
                        disabled_external_launch_settings(),
                    );
                    update_notification_settings_safely(
                        &notifications,
                        disabled_notification_settings(),
                        None,
                    );
                    update_remote_suggestion_policy_safely(
                        &remote_suggestion_policy,
                        disabled_remote_suggestion_policy(),
                    );
                }
            }
            ConfigurationChangeMessage::Cancelled | ConfigurationChangeMessage::Closed => return,
        }
    }
}

/// 外部变更只应用当前可读的有效快照；读取失败或恢复态不继续沿用终端通知策略。
///
/// @author kongweiguang
async fn reload_runtime_settings(
    preferences: &PreferencesService,
    sessions: &dyn SessionService,
    external_launch: &ExternalLaunchService,
    notifications: &DesktopNotificationService,
    remote_suggestion_policy: &RemoteSuggestionPolicy,
    sftp_transfer_policy: &SftpTransferPolicyStore,
) {
    match preferences.load_settings().await {
        Ok(snapshot) => {
            let writable = preferences.recovery_state().mode == ConfigurationMode::ReadWrite;
            update_auto_reconnect_safely(
                sessions,
                writable && snapshot.settings.terminal.auto_reconnect,
            )
            .await;
            // 异步应用期间可能已进入恢复态；旧快照不得重新启用通知或外部入口。
            let writable =
                writable && preferences.recovery_state().mode == ConfigurationMode::ReadWrite;
            update_external_launch_safely(
                external_launch,
                if writable {
                    snapshot.settings.external_launch
                } else {
                    disabled_external_launch_settings()
                },
            );
            update_notification_settings_safely(
                notifications,
                if writable {
                    snapshot.settings.desktop_notifications
                } else {
                    disabled_notification_settings()
                },
                writable.then_some(&snapshot.settings.terminal),
            );
            update_remote_suggestion_policy_safely(
                remote_suggestion_policy,
                RemoteSuggestionPolicy::new(writable),
            );
            if writable {
                update_sftp_transfer_policy_safely(sftp_transfer_policy, snapshot.settings.sftp);
            }
        }
        Err(error) => {
            update_auto_reconnect_safely(sessions, false).await;
            tracing::warn!(
                event = "DESKTOP_SETTINGS_RELOAD_FAILED",
                code = error.public_code().as_str()
            );
            tracing::warn!(
                event = "SFTP_POLICY_REMAINS_LAST_VALID",
                code = error.public_code().as_str()
            );
            update_external_launch_safely(external_launch, disabled_external_launch_settings());
            update_notification_settings_safely(
                notifications,
                disabled_notification_settings(),
                None,
            );
            update_remote_suggestion_policy_safely(
                remote_suggestion_policy,
                disabled_remote_suggestion_policy(),
            );
        }
    }
}

/// 将完整有效的 SFTP 参数快照提交给队列共享 store，失败时保留可诊断原因。
fn update_sftp_transfer_policy_safely(
    policy: &SftpTransferPolicyStore,
    settings: SftpPerformanceSettings,
) {
    if let Err(error) = policy.update(settings) {
        tracing::error!(
            event = "SFTP_TRANSFER_POLICY_UPDATE_FAILED",
            code = error.public_code().as_str()
        );
    }
}

/// 配置不可用时异步关闭自动重连，并等待策略应用后再处理下一次配置变化。
async fn update_auto_reconnect_safely(sessions: &dyn SessionService, enabled: bool) {
    if let Err(error) = sessions.set_auto_reconnect_enabled(enabled).await {
        tracing::error!(
            event = "TERMINAL_AUTO_RECONNECT_POLICY_UPDATE_FAILED",
            code = error.public_code().as_str()
        );
    }
}

/// 将新的恢复态硬门禁复制到 provider 持有的共享原子值，不改写用户来源偏好。
fn update_remote_suggestion_policy_safely(
    policy: &RemoteSuggestionPolicy,
    updated: RemoteSuggestionPolicy,
) {
    policy.set_runtime_available(updated.runtime_available());
}

/// 同一设置快照更新全局与终端策略；终端策略无法更新时保守关闭全局通知。
///
/// @author kongweiguang
fn update_notification_settings_safely(
    notifications: &DesktopNotificationService,
    settings: DesktopNotificationSettings,
    terminal: Option<&TerminalSettings>,
) {
    let terminal_result = match terminal {
        Some(terminal) => notifications.update_terminal_settings(terminal),
        None => notifications.clear_terminal_settings(),
    };
    let settings = if let Err(error) = terminal_result {
        tracing::error!(
            event = "TERMINAL_NOTIFICATION_SETTINGS_UPDATE_FAILED",
            code = error.public_code().as_str()
        );
        disabled_notification_settings()
    } else {
        settings
    };
    if let Err(error) = notifications.update_settings(settings) {
        tracing::error!(
            event = "DESKTOP_NOTIFICATION_SETTINGS_UPDATE_FAILED",
            code = error.public_code().as_str()
        );
    }
}

/// 把策略更新失败写入安全诊断，避免 watcher 线程静默保持过期的启动行为。
fn update_external_launch_safely(
    external_launch: &ExternalLaunchService,
    settings: ExternalLaunchSettings,
) {
    if let Err(error) = external_launch.update_settings(settings) {
        tracing::error!(
            event = "EXTERNAL_LAUNCH_SETTINGS_UPDATE_FAILED",
            code = error.public_code().as_str()
        );
    }
}

/// 超时保留 notification worker handle，后续退出重试继续等待同一桥接任务。
async fn stop_notification_bridge(
    bridge: &mut Option<NotificationBridge>,
    deadline: Instant,
) -> AppResult<()> {
    match bridge.as_mut() {
        Some(bridge) => bridge.shutdown_until(deadline).await,
        None => Ok(()),
    }
}

/// 停止 watcher 并等待 settings 消费者；超时保留仍在运行的 join owner。
async fn stop_configuration_watcher(
    watcher: &mut Option<ConfigurationChangeWatcher>,
    settings_task: &mut Option<JoinHandle<AppResult<()>>>,
    deadline: Instant,
) -> AppResult<()> {
    let (watcher_result, task_result) = tokio::join!(
        stop_watcher(watcher, deadline),
        join_settings_refresh_task(settings_task, deadline),
    );
    let mut failures = Vec::new();
    append_failure(&mut failures, watcher_result);
    append_failure(&mut failures, task_result);
    if failures.is_empty() {
        Ok(())
    } else {
        Err(AppError::infrastructure_with_source(
            "配置变更监听器未能全部退出",
            ShutdownFailures(failures),
        ))
    }
}

/// 停止系统文件观察并保留超时 worker 的句柄，便于共享截止时间内的重试收尾。
async fn stop_watcher(
    watcher: &mut Option<ConfigurationChangeWatcher>,
    deadline: Instant,
) -> AppResult<()> {
    let Some(active) = watcher.as_mut() else {
        return Ok(());
    };
    active.shutdown_until(deadline.into_std()).await?;
    *watcher = None;
    Ok(())
}

/// 等待 settings refresh task 真正完成；超时时不丢弃其 JoinHandle。
async fn join_settings_refresh_task(
    task: &mut Option<JoinHandle<AppResult<()>>>,
    deadline: Instant,
) -> AppResult<()> {
    let Some(active) = task.as_mut() else {
        return Ok(());
    };
    let result = match timeout_at(deadline, active).await {
        Ok(result) => result,
        Err(_) => return Err(AppError::timeout("等待配置策略刷新任务退出")),
    };
    *task = None;
    result.map_err(|source| {
        AppError::infrastructure_with_source("配置策略刷新任务异常终止", source)
    })?
}

/// 将 RDP 正在监管的客户端进程纳入与其它服务相同的绝对退出预算；未构造时无资源可回收。
async fn shutdown_rdp(rdp: Option<&SystemRdpPlatformLauncher>, deadline: Instant) -> AppResult<()> {
    match rdp {
        Some(rdp) => rdp.shutdown_until(deadline).await.map(|_| ()),
        None => Ok(()),
    }
}

/// 并行等待依赖同一会话资源的后台任务、PTY 和两种 RDP owner，避免互相等待导致超时。
///
/// @author kongweiguang
async fn join_session_dependent_shutdowns<E, S, R, I>(
    task_executor_shutdown: E,
    session_shutdown: S,
    rdp_shutdown: R,
    embedded_rdp_shutdown: I,
) -> (AppResult<()>, AppResult<()>, AppResult<()>, AppResult<()>)
where
    E: Future<Output = AppResult<()>>,
    S: Future<Output = AppResult<()>>,
    R: Future<Output = AppResult<()>>,
    I: Future<Output = AppResult<()>>,
{
    tokio::join!(
        task_executor_shutdown,
        session_shutdown,
        rdp_shutdown,
        embedded_rdp_shutdown
    )
}

/// MCP listener 停止并清除活动 endpoint 后才关闭 Agent 写入口，失败时保留可重试顺序。
async fn shutdown_mcp_before_agent_shutdown<F, B>(
    mcp_shutdown: F,
    begin_agent_shutdown: B,
) -> AppResult<()>
where
    F: Future<Output = AppResult<()>>,
    B: FnOnce(),
{
    mcp_shutdown.await?;
    begin_agent_shutdown();
    Ok(())
}

/// 严格按「1. MCP -> 2. Plugins -> 3. Core Services」三段顺序推进优雅关闭，共享同一绝对截止时间。
///
/// 第 1 阶段 MCP 失败或超时时提前返回，保留 Agent endpoint 清理与重试能力，禁止在 MCP 未排空前关闭插件；
/// 第 2 阶段插件失败或超时时记录真实错误并继续关闭第 3 阶段核心服务，避免核心 PTY/SSH 句柄泄漏，且不伪造成功。
///
/// @author kongweiguang
async fn shutdown_mcp_then_plugins_then_core<M, P, C>(
    mcp_phase: M,
    plugins_phase: P,
    core_phase: C,
) -> AppResult<()>
where
    M: Future<Output = AppResult<()>>,
    P: Future<Output = AppResult<()>>,
    C: Future<Output = Vec<AppError>>,
{
    let mut failures = Vec::new();
    if let Err(mcp_error) = mcp_phase.await {
        record_shutdown_result(&mut failures, "mcp", Err(mcp_error));
        return Err(AppError::infrastructure_with_source(
            "MCP 运行时尚未完成退出，保留 Agent endpoint 清理能力以供重试",
            ShutdownFailures(failures),
        ));
    }
    record_shutdown_result(&mut failures, "plugins", plugins_phase.await);
    failures.extend(core_phase.await);
    if failures.is_empty() {
        Ok(())
    } else {
        Err(AppError::infrastructure_with_source(
            "桌面退出时有资源未能完成收尾",
            ShutdownFailures(failures),
        ))
    }
}

/// 收尾失败时保留原始错误，同时留下可用于定位的固定资源名。
fn record_shutdown_result(
    failures: &mut Vec<AppError>,
    resource: &'static str,
    result: AppResult<()>,
) {
    if let Err(error) = &result {
        log_shutdown_failure(resource, error);
    }
    append_failure(failures, result);
}

/// 诊断只公开产品定义的资源名和错误码，避免写入路径、会话身份或底层错误正文。
fn log_shutdown_failure(resource: &'static str, error: &AppError) {
    tracing::warn!(
        event = "HOST_RESOURCE_STOP_FAILED",
        shutdown_resource = resource,
        code = error.public_code().as_str(),
    );
}

/// 记录一个子系统错误并继续关闭其余资源，避免首个失败跳过后续清理。
fn append_failure(failures: &mut Vec<AppError>, result: AppResult<()>) {
    if let Err(error) = result {
        failures.push(error);
    }
}

/// 保留全部异步退出错误作为单一安全错误的 source，供诊断继续检查原始 cause。
#[derive(Debug)]
struct ShutdownFailures(Vec<AppError>);

impl fmt::Display for ShutdownFailures {
    /// 只展示失败数量，不把协议端点、文件路径或底层错误文本写入用户提示。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} 个桌面资源清理步骤失败", self.0.len())
    }
}

impl Error for ShutdownFailures {
    /// 将首个有类型的失败保留在标准错误链中；其余失败仍留在聚合 source 中。
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.0.first().map(|error| error as &(dyn Error + 'static))
    }
}

/// 聚合桌面持久工作区文档与共享会话计数，为插件 `workspace.context` 提供脱敏只读摘要。
///
/// @author kongweiguang
struct DesktopWorkspaceContextAdapter {
    workspace_sessions: Option<WorkspaceSessionService>,
    sessions: Arc<dyn SessionService>,
}

impl kerminal_application::plugin_host_api::PluginWorkspaceContextPort
    for DesktopWorkspaceContextAdapter
{
    /// 按需读取当前工作区与活跃会话计数；严格排除凭据、环境变量或命令行正文。
    ///
    /// @author kongweiguang
    fn snapshot<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        _plugin: &'life1 kerminal_domain::plugins::PluginId,
        _instance: Option<&'life2 kerminal_application::plugin_ports::PluginViewIdentity>,
        cancellation: CancellationToken,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = AppResult<
                        kerminal_application::plugin_host_api::PluginWorkspaceContextSummary,
                    >,
                > + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            if cancellation.is_cancelled() {
                return Err(AppError::cancelled("上下文读取已取消"));
            }
            let session_count = self
                .sessions
                .list(kerminal_application::sessions::SessionFilter {
                    owner: None,
                    target: None,
                })
                .await
                .map(|sessions| sessions.len())
                .unwrap_or(0);
            let mut summary =
                kerminal_application::plugin_host_api::PluginWorkspaceContextSummary {
                    summary: Some(format!("sessions={session_count}")),
                    ..Default::default()
                };
            let Some(workspace_sessions) = self.workspace_sessions.as_ref() else {
                return Ok(summary);
            };
            let kerminal_application::workspace::WorkspaceSessionLoad::Loaded { document, .. } =
                workspace_sessions.load(cancellation.clone()).await?
            else {
                return Ok(summary);
            };
            let Ok(snapshot) = document.workspace_snapshot() else {
                return Ok(summary);
            };
            let active_tab = snapshot
                .active_tab_id
                .as_ref()
                .and_then(|tab_id| snapshot.terminal_tabs.iter().find(|tab| tab.id() == tab_id));
            let focused_pane = snapshot
                .focused_pane_id
                .as_ref()
                .and_then(|pane_id| {
                    snapshot
                        .terminal_panes
                        .iter()
                        .find(|pane| &pane.id == pane_id)
                })
                .or_else(|| {
                    active_tab
                        .and_then(|tab| tab.terminal_layout())
                        .and_then(|layout| layout.pane_ids().into_iter().next())
                        .and_then(|pane_id| {
                            snapshot
                                .terminal_panes
                                .iter()
                                .find(|pane| pane.id == pane_id)
                        })
                });
            let target_host_id = |target: &kerminal_application::workspace::WorkspaceTargetRef| {
                match target {
                    kerminal_application::workspace::WorkspaceTargetRef::Ssh { host_id }
                    | kerminal_application::workspace::WorkspaceTargetRef::Telnet { host_id }
                    | kerminal_application::workspace::WorkspaceTargetRef::Serial { host_id }
                    | kerminal_application::workspace::WorkspaceTargetRef::DockerContainer {
                        host_id,
                        ..
                    }
                    | kerminal_application::workspace::WorkspaceTargetRef::PluginHost { host_id } => {
                        Some(host_id.as_str().to_owned())
                    }
                    kerminal_application::workspace::WorkspaceTargetRef::Local { .. }
                    | kerminal_application::workspace::WorkspaceTargetRef::Unavailable { .. } => {
                        None
                    }
                }
            };
            let active_host_id = focused_pane
                .and_then(|pane| {
                    pane.remote_host_id
                        .as_ref()
                        .map(|host_id| host_id.as_str().to_owned())
                        .or_else(|| pane.target.as_ref().and_then(target_host_id))
                })
                .or_else(|| {
                    active_tab.and_then(|tab| match tab {
                        kerminal_application::workspace::WorkspaceSessionTab::FileWorkspace {
                            target,
                            ..
                        }
                        | kerminal_application::workspace::WorkspaceSessionTab::WorkspaceFile {
                            target,
                            ..
                        } => target_host_id(target),
                        kerminal_application::workspace::WorkspaceSessionTab::SftpTransfer {
                            left_host_id,
                            right_host_id,
                            ..
                        } => left_host_id
                            .as_ref()
                            .or(right_host_id.as_ref())
                            .map(|host_id| host_id.as_str().to_owned()),
                        _ => None,
                    })
                });
            let selected_directory = focused_pane
                .and_then(|pane| pane.current_cwd.clone().or_else(|| pane.cwd.clone()))
                .or_else(|| {
                    active_tab.and_then(|tab| match tab {
                        kerminal_application::workspace::WorkspaceSessionTab::FileWorkspace {
                            state,
                            ..
                        } => state.active_path().map(str::to_owned),
                        kerminal_application::workspace::WorkspaceSessionTab::WorkspaceFile {
                            path,
                            ..
                        } => Some(path.clone()),
                        _ => None,
                    })
                });
            summary.active_tab_id = snapshot
                .active_tab_id
                .as_ref()
                .map(|id| id.as_str().to_owned());
            summary.active_tab_title = active_tab.map(|tab| tab.title().to_owned());
            summary.bound_target_id = focused_pane
                .map(|pane| pane.machine_id.clone())
                .or_else(|| snapshot.selected_machine_id.clone())
                .or_else(|| active_host_id.clone());
            summary.active_host_id = active_host_id;
            summary.selected_directory = selected_directory;
            summary.summary = Some(format!(
                "tabs={}, sessions={session_count}",
                snapshot.terminal_tabs.len()
            ));
            Ok(summary)
        })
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
