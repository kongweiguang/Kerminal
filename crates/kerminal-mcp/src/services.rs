//! MCP adapter 注入的应用用例边界。
//!
//! @author kongweiguang

use std::{
    future::Future,
    sync::{Arc, RwLock as StdRwLock},
};

use kerminal_application::{
    AppError, AppResult,
    agents::AgentService,
    commands::CommandsService,
    connections::{
        RemoteConnectionService, credentials::CredentialService, management::HostManagementService,
    },
    executor::ApplicationTaskExecutor,
    files::FileService,
    operations::OperationsService,
    plugin_runtime::PluginRuntimeService,
    plugins::PluginRegistry,
    preferences::{ConfigurationValidationService, PreferencesService, ProfileService},
    sessions::SessionService,
    transfers::TransferService,
};
use kerminal_domain::identity::AgentSessionId;
use tokio_util::sync::CancellationToken;

/// 动态挂载的外部插件运行时与语言环境，供 `McpServices` 在桌面异步装配或无头构造后复用同一共享槽位。
///
/// @author kongweiguang
#[derive(Clone, Default)]
pub(crate) struct PluginRuntimeSlot {
    pub(crate) runtime: Option<Arc<PluginRuntimeService>>,
    pub(crate) locale: Option<String>,
}

/// 标识 MCP 当前运行传输模式，供发现与快照工具如实报告能力，避免无头模式误报桌面 Agent 缺失。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum McpTransportMode {
    #[default]
    DesktopHttp,
    HeadlessStdio,
}

impl McpTransportMode {
    /// 返回稳定协议标签，供 `kerminal_runtime_snapshot` 与 `kerminal_help` 复用。
    ///
    /// @author kongweiguang
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DesktopHttp => "http",
            Self::HeadlessStdio => "stdio",
        }
    }
}

/// MCP 只依赖应用服务端口，不直接持有基础设施对象或 GPUI 状态。
#[derive(Clone)]
pub struct McpServices {
    pub(crate) sessions: Arc<dyn SessionService>,
    pub(crate) agents: Option<Arc<dyn AgentService>>,
    pub(crate) remote_connections: Option<Arc<dyn RemoteConnectionService>>,
    pub(crate) host_management: Option<HostManagementService>,
    pub(crate) credentials: Option<CredentialService>,
    pub(crate) files: Option<FileService>,
    pub(crate) transfers: Option<TransferService>,
    pub(crate) operations: Option<OperationsService>,
    pub(crate) commands: Option<CommandsService>,
    pub(crate) profiles: Option<ProfileService>,
    pub(crate) configuration_validation: Option<ConfigurationValidationService>,
    /// MCP 目录和请求门禁必须复用组合根冻结的同一份插件启用视图。
    pub(crate) plugins: Option<Arc<PluginRegistry>>,
    /// 外部插件运行服务可通过共享槽位在桌面异步装配后注入，保证既有 MCP 控制器与请求句柄立即可见。
    pub(crate) plugin_runtime: Arc<StdRwLock<PluginRuntimeSlot>>,
    pub(crate) task_executor: Option<ApplicationTaskExecutor>,
    pub(crate) agent_scope: Option<AgentSessionId>,
    /// Agent 终端命令路由在每次请求时读取已提交设置，保持与设置页即时一致。
    pub(crate) preferences: Option<PreferencesService>,
    pub(crate) transport_mode: McpTransportMode,
}

impl McpServices {
    /// 显式注入唯一终端会话服务，避免 MCP 自建第二套 PTY/session registry。
    pub fn new(sessions: Arc<dyn SessionService>) -> Self {
        Self {
            sessions,
            agents: None,
            remote_connections: None,
            host_management: None,
            credentials: None,
            files: None,
            transfers: None,
            operations: None,
            commands: None,
            profiles: None,
            configuration_validation: None,
            plugins: None,
            plugin_runtime: Arc::new(StdRwLock::new(PluginRuntimeSlot::default())),
            task_executor: None,
            agent_scope: None,
            preferences: None,
            transport_mode: McpTransportMode::DesktopHttp,
        }
    }

    /// 显式声明当前服务运行的传输模式，无头 stdio 入口借此跳过桌面 Agent 降级告警。
    ///
    /// @author kongweiguang
    pub fn with_transport_mode(mut self, transport_mode: McpTransportMode) -> Self {
        self.transport_mode = transport_mode;
        self
    }

    /// 复用 composition root 的唯一 tracker，令 MCP 请求与应用退出共享取消和 join 生命周期。
    pub fn with_task_executor(mut self, executor: ApplicationTaskExecutor) -> Self {
        self.task_executor = Some(executor);
        self
    }

    /// 注入 Agent 生命周期用例；MCP 只调度 application port，不读取会话文件。
    pub fn with_agents(mut self, agents: Arc<dyn AgentService>) -> Self {
        self.agents = Some(agents);
        self
    }

    /// 注入 SSH/主机管理/凭据用例，保持协议 adapter 不直接访问连接基础设施。
    pub fn with_connections(
        mut self,
        remote: Arc<dyn RemoteConnectionService>,
        hosts: HostManagementService,
        credentials: CredentialService,
    ) -> Self {
        self.remote_connections = Some(remote);
        self.host_management = Some(hosts);
        self.credentials = Some(credentials);
        self
    }

    /// 注入共享文件访问服务，供只读 `sftp_list` 复用既有远端 SFTP provider。
    ///
    /// @author kongweiguang
    pub fn with_files(mut self, files: FileService) -> Self {
        self.files = Some(files);
        self
    }

    /// 只注入共享的传输队列，避免 MCP 为服务器文件操作再持有独立文件服务。
    pub fn with_transfers(mut self, transfers: TransferService) -> Self {
        self.transfers = Some(transfers);
        self
    }

    /// 注入应用的运维用例集合，以供端口转发复用唯一运行时。
    pub fn with_operations(mut self, operations: OperationsService) -> Self {
        self.operations = Some(operations);
        self
    }

    /// 注入命令历史查询与建议用例，不向 MCP 暴露历史写入或工作流 CRUD。
    pub fn with_commands(mut self, commands: CommandsService) -> Self {
        self.commands = Some(commands);
        self
    }

    /// 复用 composition root 的默认 profile 与平台 shell 解析，避免 MCP 探测环境变量或猜启动程序。
    pub fn with_profiles(mut self, profiles: ProfileService) -> Self {
        self.profiles = Some(profiles);
        self
    }

    /// 注入配置只读 validator；MCP 不解析 TOML 或读取配置文件路径。
    pub fn with_configuration_validation(
        mut self,
        validation: ConfigurationValidationService,
    ) -> Self {
        self.configuration_validation = Some(validation);
        self
    }

    /// 复用组合根的设置仓储读取 Agent 命令路由，不复制设置或建立第二份缓存。
    ///
    /// 请求时读取已提交值，使设置页切换无需重启 MCP；未注入时，右栏会话仍能写入
    /// 显式指定的后台终端，但不能依赖未知路由写入可见终端。
    ///
    /// @author kongweiguang
    pub fn with_preferences(mut self, preferences: PreferencesService) -> Self {
        self.preferences = Some(preferences);
        self
    }

    /// 注入组合根冻结的插件启用视图，MCP 目录和请求门禁据此隐藏或拒绝禁用能力。
    ///
    /// MCP 不重新读取插件状态或自行推导主机映射，避免与桌面 UI 出现不同的启用答案。
    ///
    /// @author kongweiguang
    pub fn with_plugins(mut self, plugins: Arc<PluginRegistry>) -> Self {
        self.plugins = Some(plugins);
        self
    }

    /// 注入外部插件运行时，使 MCP 能动态列举并调用已启用插件的 `contributes.mcp_tools`。
    ///
    /// 使用共享写锁槽位写入，保证构造阶段先克隆给 `McpRuntimeController` 的服务副本也能同步感知。
    ///
    /// @author kongweiguang
    pub fn with_plugin_runtime(self, runtime: Arc<PluginRuntimeService>) -> Self {
        if let Ok(mut slot) = self.plugin_runtime.write() {
            slot.runtime = Some(runtime);
        }
        self
    }

    /// 指定外部插件工具描述本地化所使用的语言区域标识（默认 `"en"`）。
    ///
    /// @author kongweiguang
    pub fn with_plugin_locale(self, locale: impl Into<String>) -> Self {
        if let Ok(mut slot) = self.plugin_runtime.write() {
            slot.locale = Some(locale.into());
        }
        self
    }

    /// 在运行时装配完成后更新外部插件运行时与语言区域，供桌面组合根延迟安装外部插件后注入。
    ///
    /// @author kongweiguang
    pub fn set_plugin_runtime(
        &self,
        runtime: Arc<PluginRuntimeService>,
        locale: impl Into<String>,
    ) {
        if let Ok(mut slot) = self.plugin_runtime.write() {
            slot.runtime = Some(runtime);
            slot.locale = Some(locale.into());
        }
    }

    /// 读取当前生效的外部插件运行时与语言区域快照，锁中毒时显式降级为未就绪，避免 panic。
    ///
    /// @author kongweiguang
    pub(crate) fn plugin_runtime(&self) -> Option<(Arc<PluginRuntimeService>, String)> {
        let slot = self.plugin_runtime.read().ok()?;
        let runtime = slot.runtime.clone()?;
        let locale = slot.locale.clone().unwrap_or_else(|| "en".to_owned());
        Some((runtime, locale))
    }

    /// 为受管 Agent 的 session-scoped endpoint 建立不可变调用上下文。
    pub fn for_agent_session(mut self, agent_session_id: AgentSessionId) -> Self {
        self.agent_scope = Some(agent_session_id);
        self
    }

    /// 要求 Agent 能力已由桌面 composition root 装配，避免静默退化为无 Agent 的运行态。
    pub(crate) fn agent_service(&self) -> kerminal_application::AppResult<&dyn AgentService> {
        self.agents
            .as_deref()
            .ok_or_else(|| kerminal_application::AppError::unsupported("Agent runtime unavailable"))
    }

    /// 要求 SSH 连接用例已由 composition root 装配，禁止工具自行构造协议连接。
    pub(crate) fn require_remote_connections(&self) -> AppResult<&dyn RemoteConnectionService> {
        self.remote_connections
            .as_deref()
            .ok_or_else(|| AppError::unsupported("SSH connection capability unavailable"))
    }

    /// 要求文件型主机目录管理用例存在；MCP 不直接改写 hosts/*.toml。
    pub(crate) fn require_host_management(&self) -> AppResult<&HostManagementService> {
        self.host_management
            .as_ref()
            .ok_or_else(|| AppError::unsupported("Host management capability unavailable"))
    }

    /// 要求凭据 vault 用例存在，秘密正文只在该应用边界短暂出现。
    pub(crate) fn require_credentials(&self) -> AppResult<&CredentialService> {
        self.credentials
            .as_ref()
            .ok_or_else(|| AppError::unsupported("Credential vault capability unavailable"))
    }

    /// 要求统一文件服务存在，供只读 `sftp_list` 浏览远端目录。
    ///
    /// @author kongweiguang
    pub(crate) fn require_files(&self) -> AppResult<&FileService> {
        self.files
            .as_ref()
            .ok_or_else(|| AppError::unsupported("File listing capability unavailable"))
    }

    /// 要求统一传输队列用例存在，SFTP 和容器传输不可各自维护任务状态。
    pub(crate) fn require_transfers(&self) -> AppResult<&TransferService> {
        self.transfers
            .as_ref()
            .ok_or_else(|| AppError::unsupported("Transfer capability unavailable"))
    }

    /// 要求运维用例集合存在；工具族从中调用目标明确的 application service。
    pub(crate) fn require_operations(&self) -> AppResult<&OperationsService> {
        self.operations
            .as_ref()
            .ok_or_else(|| AppError::unsupported("Operations capability unavailable"))
    }

    /// 要求命令服务存在；MCP 外部 adapter 只允许调用实际暴露的历史读取能力。
    pub(crate) fn require_commands(&self) -> AppResult<&CommandsService> {
        self.commands
            .as_ref()
            .ok_or_else(|| AppError::unsupported("Command capability unavailable"))
    }

    /// 要求本地 profile/shell 解析用例已装配，`terminal_create` 不自行读取主机环境。
    pub(crate) fn require_profiles(&self) -> AppResult<&ProfileService> {
        self.profiles
            .as_ref()
            .ok_or_else(|| AppError::unsupported("Local profile capability unavailable"))
    }

    /// 要求只读配置 validator 已装配，避免工具在 MCP 层复刻运行时加载规则。
    pub(crate) fn require_configuration_validation(
        &self,
    ) -> AppResult<&ConfigurationValidationService> {
        self.configuration_validation
            .as_ref()
            .ok_or_else(|| AppError::unsupported("Configuration validation capability unavailable"))
    }

    /// 要求冻结插件启用视图已装配；目录工具不能在没有启停依据时暴露协议能力。
    ///
    /// 当前先作为 P3 后续请求门禁的注入点保留；在此集中错误文本，避免各工具
    /// 自行解释缺失原因或静默放行。
    ///
    /// @author kongweiguang
    #[allow(dead_code)]
    pub(crate) fn require_plugins(&self) -> AppResult<&PluginRegistry> {
        self.plugins
            .as_deref()
            .ok_or_else(|| AppError::unsupported("Plugin capability unavailable"))
    }

    /// 在桌面启动 MCP 前一次检查所有目录工具的运行态依赖，阻止部分装配却发布完整目录。
    pub fn validate_complete(&self) -> Result<(), McpServicesValidationError> {
        self.validate_dependencies(true)
    }

    /// 无窗口 stdio 入口只校验核心后台用例，不强制装配桌面专属的内置 Agent 服务。
    ///
    /// @author kongweiguang
    pub fn validate_headless(&self) -> Result<(), McpServicesValidationError> {
        self.validate_dependencies(false)
    }

    /// 统一校验桌面与无头装配的必需依赖，避免两处检查口径随目录演进而漂移。
    ///
    /// @author kongweiguang
    fn validate_dependencies(
        &self,
        require_agents: bool,
    ) -> Result<(), McpServicesValidationError> {
        let mut missing = Vec::new();
        if require_agents && self.agents.is_none() {
            missing.push("agents");
        }
        if self.remote_connections.is_none() {
            missing.push("remote_connections");
        }
        if self.host_management.is_none() {
            missing.push("host_management");
        }
        if self.credentials.is_none() {
            missing.push("credentials");
        }
        if self.files.is_none() {
            missing.push("files");
        }
        if self.transfers.is_none() {
            missing.push("transfers");
        }
        if self.operations.is_none() {
            missing.push("operations");
        }
        if self.commands.is_none() {
            missing.push("commands");
        }
        if self.profiles.is_none() {
            missing.push("profiles");
        }
        if self.configuration_validation.is_none() {
            missing.push("configuration_validation");
        }
        if self.plugins.is_none() {
            missing.push("plugins");
        }
        if self.task_executor.is_none() {
            missing.push("task_executor");
        }

        if missing.is_empty() {
            Ok(())
        } else {
            Err(McpServicesValidationError { missing })
        }
    }

    /// 在应用 tracker 内执行请求，并在请求取消、MCP 服务关闭或应用关闭时通知 handler 并等待其协作清理完成。
    ///
    /// RMCP `StreamableHttpService` 不会把外层取消令牌传递给内部会话的 `context.ct`，
    /// 因此需显式联动 `server_cancellation`，确保 `McpServerHandle::shutdown` 能立即唤醒在途工具调用。
    ///
    /// @author kongweiguang
    pub(crate) async fn run_request<T, Build, Fut>(
        &self,
        request_cancellation: CancellationToken,
        server_cancellation: CancellationToken,
        build: Build,
    ) -> AppResult<T>
    where
        T: Send + 'static,
        Build: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = AppResult<T>> + Send + 'static,
    {
        match &self.task_executor {
            Some(executor) => {
                let request_cancellation = request_cancellation.clone();
                executor
                    .run(move |shutdown_cancellation| async move {
                        run_cancellable_request(
                            request_cancellation,
                            server_cancellation,
                            shutdown_cancellation,
                            build,
                        )
                        .await
                    })
                    .await
            }
            None => {
                run_cancellable_request(
                    request_cancellation,
                    server_cancellation,
                    CancellationToken::new(),
                    build,
                )
                .await
            }
        }
    }
}

/// 汇总桌面 MCP 生产装配中缺失的用例服务名称，错误文本不包含配置或凭据信息。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct McpServicesValidationError {
    missing: Vec<&'static str>,
}

impl McpServicesValidationError {
    /// 返回缺失服务名，供启动日志或 UI 以结构化方式说明装配问题。
    pub fn missing_services(&self) -> &[&'static str] {
        &self.missing
    }
}

impl std::fmt::Display for McpServicesValidationError {
    /// 用稳定的服务标识描述未完成的生产装配，避免把实现内部错误或秘密写入日志。
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "MCP 服务装配不完整，缺少：{}",
            self.missing.join(", ")
        )
    }
}

impl std::error::Error for McpServicesValidationError {}

/// 将请求取消、MCP 服务关闭和应用关闭合并到 handler child token，并等待 handler 完成自身资源清理。
///
/// @author kongweiguang
async fn run_cancellable_request<T, Build, Fut>(
    request_cancellation: CancellationToken,
    server_cancellation: CancellationToken,
    shutdown_cancellation: CancellationToken,
    build: Build,
) -> AppResult<T>
where
    Build: FnOnce(CancellationToken) -> Fut,
    Fut: Future<Output = AppResult<T>>,
{
    let handler_cancellation = request_cancellation.child_token();
    let mut operation = Box::pin(build(handler_cancellation.clone()));
    tokio::select! {
        biased;
        result = operation.as_mut() => result,
        _ = request_cancellation.cancelled() => {
            handler_cancellation.cancel();
            operation.as_mut().await
        }
        _ = server_cancellation.cancelled() => {
            handler_cancellation.cancel();
            operation.as_mut().await
        }
        _ = shutdown_cancellation.cancelled() => {
            handler_cancellation.cancel();
            operation.as_mut().await
        }
    }
}
