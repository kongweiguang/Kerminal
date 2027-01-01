//! Application use-case boundary injected into the MCP adapter.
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

/// Dynamically mounted external plugin runtime and locale, so `McpServices` can reuse the same
/// shared slot after desktop async wiring or headless construction.
///
/// @author kongweiguang
#[derive(Clone, Default)]
pub(crate) struct PluginRuntimeSlot {
    pub(crate) runtime: Option<Arc<PluginRuntimeService>>,
    pub(crate) locale: Option<String>,
}

/// Identifies the current MCP transport mode so discovery and snapshot tools report capability
/// truthfully and headless mode does not falsely report missing desktop Agents.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum McpTransportMode {
    #[default]
    DesktopHttp,
    HeadlessStdio,
}

impl McpTransportMode {
    /// Return a stable protocol label shared by `kerminal_runtime_snapshot` and `kerminal_help`.
    ///
    /// @author kongweiguang
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DesktopHttp => "http",
            Self::HeadlessStdio => "stdio",
        }
    }
}

/// MCP depends only on application service ports and directly holds no infrastructure objects or
/// GPUI state.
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
    /// The MCP catalog and request gating must reuse the same plugin enable view frozen by the
    /// composition root.
    pub(crate) plugins: Option<Arc<PluginRegistry>>,
    /// The external plugin runtime service can be injected through the shared slot after desktop
    /// async wiring, making it immediately visible to existing MCP controllers and request handles.
    pub(crate) plugin_runtime: Arc<StdRwLock<PluginRuntimeSlot>>,
    pub(crate) task_executor: Option<ApplicationTaskExecutor>,
    pub(crate) agent_scope: Option<AgentSessionId>,
    /// Agent terminal command routing reads committed settings per request, staying immediately
    /// consistent with the settings page.
    pub(crate) preferences: Option<PreferencesService>,
    pub(crate) transport_mode: McpTransportMode,
}

impl McpServices {
    /// Explicitly inject the single terminal session service, avoiding MCP building a second
    /// PTY/session registry.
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

    /// Explicitly declare the transport mode the service runs in; the headless stdio entry uses
    /// this to skip the desktop Agent degradation warning.
    ///
    /// @author kongweiguang
    pub fn with_transport_mode(mut self, transport_mode: McpTransportMode) -> Self {
        self.transport_mode = transport_mode;
        self
    }

    /// Reuse the composition root's single tracker so MCP requests and application exit share
    /// cancellation and join lifecycles.
    pub fn with_task_executor(mut self, executor: ApplicationTaskExecutor) -> Self {
        self.task_executor = Some(executor);
        self
    }

    /// Inject the Agent lifecycle use cases; MCP only dispatches to application ports and does
    /// not read session files.
    pub fn with_agents(mut self, agents: Arc<dyn AgentService>) -> Self {
        self.agents = Some(agents);
        self
    }

    /// Inject SSH/host-management/credential use cases, keeping the protocol adapter from
    /// directly accessing connection infrastructure.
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

    /// Inject the shared file access service so read-only `sftp_list` reuses the existing remote
    /// SFTP provider.
    ///
    /// @author kongweiguang
    pub fn with_files(mut self, files: FileService) -> Self {
        self.files = Some(files);
        self
    }

    /// Inject only the shared transfer queue, avoiding MCP holding an independent file service
    /// for server-side file operations.
    pub fn with_transfers(mut self, transfers: TransferService) -> Self {
        self.transfers = Some(transfers);
        self
    }

    /// Inject the application's operations use case set so port forwarding reuses the single runtime.
    pub fn with_operations(mut self, operations: OperationsService) -> Self {
        self.operations = Some(operations);
        self
    }

    /// Inject command history query and suggestion use cases; MCP is not exposed history writes
    /// or workflow CRUD.
    pub fn with_commands(mut self, commands: CommandsService) -> Self {
        self.commands = Some(commands);
        self
    }

    /// Reuse the composition root's default profile and platform shell resolution, avoiding MCP
    /// probing environment variables or guessing the launch program.
    pub fn with_profiles(mut self, profiles: ProfileService) -> Self {
        self.profiles = Some(profiles);
        self
    }

    /// Inject the read-only configuration validator; MCP does not parse TOML or read config paths.
    pub fn with_configuration_validation(
        mut self,
        validation: ConfigurationValidationService,
    ) -> Self {
        self.configuration_validation = Some(validation);
        self
    }

    /// Reuse the composition root's settings repository to read Agent command routing, without
    /// copying settings or building a second cache.
    ///
    /// Read committed values at request time, so switching in the settings page needs no MCP
    /// restart; when not injected, the right-side session can still write to an explicitly given
    /// background terminal but cannot rely on unknown routing to write to a visible terminal.
    ///
    /// @author kongweiguang
    pub fn with_preferences(mut self, preferences: PreferencesService) -> Self {
        self.preferences = Some(preferences);
        self
    }

    /// Inject the plugin enable view frozen by the composition root; the MCP catalog and request
    /// gating hide or reject disabled capabilities accordingly.
    ///
    /// MCP does not re-read plugin state or derive host mappings itself, avoiding a different
    /// enable answer than the desktop UI.
    ///
    /// @author kongweiguang
    pub fn with_plugins(mut self, plugins: Arc<PluginRegistry>) -> Self {
        self.plugins = Some(plugins);
        self
    }

    /// Inject the external plugin runtime so MCP can dynamically list and call enabled plugins'
    /// `contributes.mcp_tools`.
    ///
    /// Written through the shared write-lock slot so service copies cloned to
    /// `McpRuntimeController` during construction also observe it.
    ///
    /// @author kongweiguang
    pub fn with_plugin_runtime(self, runtime: Arc<PluginRuntimeService>) -> Self {
        if let Ok(mut slot) = self.plugin_runtime.write() {
            slot.runtime = Some(runtime);
        }
        self
    }

    /// Specify the locale identifier used to localize external plugin tool descriptions (default `"en"`).
    ///
    /// @author kongweiguang
    pub fn with_plugin_locale(self, locale: impl Into<String>) -> Self {
        if let Ok(mut slot) = self.plugin_runtime.write() {
            slot.locale = Some(locale.into());
        }
        self
    }

    /// Update the external plugin runtime and locale after runtime wiring, for the desktop
    /// composition root to inject after late external plugin installation.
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

    /// Read the currently effective external plugin runtime and locale snapshot; on lock
    /// poisoning, explicitly degrade to not-ready to avoid panicking.
    ///
    /// @author kongweiguang
    pub(crate) fn plugin_runtime(&self) -> Option<(Arc<PluginRuntimeService>, String)> {
        let slot = self.plugin_runtime.read().ok()?;
        let runtime = slot.runtime.clone()?;
        let locale = slot.locale.clone().unwrap_or_else(|| "en".to_owned());
        Some((runtime, locale))
    }

    /// Establish an immutable call context for a managed Agent's session-scoped endpoint.
    pub fn for_agent_session(mut self, agent_session_id: AgentSessionId) -> Self {
        self.agent_scope = Some(agent_session_id);
        self
    }

    /// Require Agent capability to be wired by the desktop composition root, avoiding silently
    /// degrading into an Agent-less runtime.
    pub(crate) fn agent_service(&self) -> kerminal_application::AppResult<&dyn AgentService> {
        self.agents
            .as_deref()
            .ok_or_else(|| kerminal_application::AppError::unsupported("Agent runtime unavailable"))
    }

    /// Require the SSH connection use case to be wired by the composition root; tools are
    /// forbidden from constructing protocol connections themselves.
    pub(crate) fn require_remote_connections(&self) -> AppResult<&dyn RemoteConnectionService> {
        self.remote_connections
            .as_deref()
            .ok_or_else(|| AppError::unsupported("SSH connection capability unavailable"))
    }

    /// Require the file-backed host catalog management use case; MCP does not directly rewrite
    /// hosts/*.toml.
    pub(crate) fn require_host_management(&self) -> AppResult<&HostManagementService> {
        self.host_management
            .as_ref()
            .ok_or_else(|| AppError::unsupported("Host management capability unavailable"))
    }

    /// Require the credential vault use case; secret plaintext appears only briefly at this
    /// application boundary.
    pub(crate) fn require_credentials(&self) -> AppResult<&CredentialService> {
        self.credentials
            .as_ref()
            .ok_or_else(|| AppError::unsupported("Credential vault capability unavailable"))
    }

    /// Require the unified file service for read-only `sftp_list` remote directory browsing.
    ///
    /// @author kongweiguang
    pub(crate) fn require_files(&self) -> AppResult<&FileService> {
        self.files
            .as_ref()
            .ok_or_else(|| AppError::unsupported("File listing capability unavailable"))
    }

    /// Require the unified transfer queue use case; SFTP and container transfers must not each
    /// maintain task state separately.
    pub(crate) fn require_transfers(&self) -> AppResult<&TransferService> {
        self.transfers
            .as_ref()
            .ok_or_else(|| AppError::unsupported("Transfer capability unavailable"))
    }

    /// Require the operations use case set; tool families call clearly targeted application
    /// services through it.
    pub(crate) fn require_operations(&self) -> AppResult<&OperationsService> {
        self.operations
            .as_ref()
            .ok_or_else(|| AppError::unsupported("Operations capability unavailable"))
    }

    /// Require the command service; the MCP external adapter may only call the actually exposed
    /// history read capability.
    pub(crate) fn require_commands(&self) -> AppResult<&CommandsService> {
        self.commands
            .as_ref()
            .ok_or_else(|| AppError::unsupported("Command capability unavailable"))
    }

    /// Require the local profile/shell resolution use case to be wired; `terminal_create` does not
    /// read the host environment itself.
    pub(crate) fn require_profiles(&self) -> AppResult<&ProfileService> {
        self.profiles
            .as_ref()
            .ok_or_else(|| AppError::unsupported("Local profile capability unavailable"))
    }

    /// Require the read-only configuration validator to be wired, avoiding reimplementing
    /// runtime load rules in the MCP layer.
    pub(crate) fn require_configuration_validation(
        &self,
    ) -> AppResult<&ConfigurationValidationService> {
        self.configuration_validation
            .as_ref()
            .ok_or_else(|| AppError::unsupported("Configuration validation capability unavailable"))
    }

    /// Check all catalog tools' runtime dependencies once before desktop starts MCP, preventing
    /// advertising the full catalog while only partially wired.
    ///
    /// @author kongweiguang
    pub fn validate_complete(&self) -> Result<(), McpServicesValidationError> {
        self.validate_dependencies(true)
    }

    /// The headless stdio entry validates only core background use cases and does not force wiring
    /// the desktop-only built-in Agent service.
    ///
    /// @author kongweiguang
    pub fn validate_headless(&self) -> Result<(), McpServicesValidationError> {
        self.validate_dependencies(false)
    }

    /// Validate required dependencies uniformly for desktop and headless wiring, avoiding drift
    /// between the two check sets as the catalog evolves.
    ///
    /// @author kongweiguang
    fn validate_dependencies(
        &self,
        require_agents: bool,
    ) -> Result<(), McpServicesValidationError> {
        let checks = [
            ("agents", !require_agents || self.agents.is_some()),
            ("remote_connections", self.remote_connections.is_some()),
            ("host_management", self.host_management.is_some()),
            ("credentials", self.credentials.is_some()),
            ("files", self.files.is_some()),
            ("transfers", self.transfers.is_some()),
            ("operations", self.operations.is_some()),
            ("commands", self.commands.is_some()),
            ("profiles", self.profiles.is_some()),
            (
                "configuration_validation",
                self.configuration_validation.is_some(),
            ),
            ("plugins", self.plugins.is_some()),
            ("task_executor", self.task_executor.is_some()),
        ];
        let missing: Vec<&'static str> = checks
            .into_iter()
            .filter_map(|(name, present)| (!present).then_some(name))
            .collect();

        if missing.is_empty() {
            Ok(())
        } else {
            Err(McpServicesValidationError { missing })
        }
    }

    /// Execute a request inside the application tracker, notifying the handler on request
    /// cancellation, MCP service shutdown, or application shutdown and waiting for its
    /// cooperative cleanup to complete.
    ///
    /// RMCP `StreamableHttpService` does not pass the outer cancellation token into the internal
    /// session's `context.ct`, so `server_cancellation` must be linked explicitly to ensure
    /// `McpServerHandle::shutdown` wakes in-flight tool calls immediately.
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

/// Summarize the names of use-case services missing from desktop MCP production wiring; the
/// error text contains no configuration or credential information.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct McpServicesValidationError {
    missing: Vec<&'static str>,
}

impl McpServicesValidationError {
    /// Return the missing service names, for startup logs or UI to explain wiring issues structurally.
    pub fn missing_services(&self) -> &[&'static str] {
        &self.missing
    }
}

impl std::fmt::Display for McpServicesValidationError {
    /// Describe incomplete production wiring with stable service identifiers, avoiding writing
    /// internal implementation errors or secrets to logs.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "MCP 服务装配不完整，缺少：{}",
            self.missing.join(", ")
        )
    }
}

impl std::error::Error for McpServicesValidationError {}

/// Merge request cancellation, MCP service shutdown, and application shutdown into the handler
/// child token, and wait for the handler to finish its own resource cleanup.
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
