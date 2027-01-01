//! The plugin has been authorized to be called by the host application. Window capabilities, terminals, remote operations, and event publishing are all coordinated through this unified gate.
//! @author kongweiguang

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use async_trait::async_trait;
use kerminal_domain::{
    connections::RemoteProtocol,
    plugins::{PluginId, PluginRuntimeState},
    sessions::SessionInfo,
};
use kerminal_plugin_protocol::{ConfigurationSchema, PluginRuntime as RuntimeKind, error_code};
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio::time::Instant as TokioInstant;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::{
    AppError, AppResult, PublicErrorCode,
    connections::{RemoteConnectionService, management::HostManagementService},
    executor::ApplicationTaskExecutor,
    files::FileService,
    mcp_runtime::McpRuntimeControl,
    operations::PortForwardService,
    plugin_ports::{
        ExternalBrowserPort, PluginHostApi, PluginHostError, PluginProcessPort, PluginViewIdentity,
        PreparedPlugin,
    },
    plugin_settings::PluginSettingsService,
    preferences::ProfileService,
    sessions::{DEFAULT_SESSION_CLOSE_BUDGET, SessionService},
};

#[path = "plugin_host_api/events.rs"]
mod events;
#[path = "plugin_host_api/external_url.rs"]
mod external_url;
#[path = "plugin_host_api/remote.rs"]
mod remote;
#[path = "plugin_host_api/sessions.rs"]
mod sessions;
#[path = "plugin_host_api/workspace_context.rs"]
mod workspace_context;

pub use events::PluginEventSubscriptions;
pub use external_url::{
    MAX_EXTERNAL_URL_BYTES, parse_endpoint_port, validate_external_browser_url,
};
pub use sessions::{
    cleanup_all_plugin_sessions_until, cleanup_plugin_sessions_until, parse_plugin_session_owner,
    plugin_id_from_service_owner, plugin_service_owner, plugin_session_owner,
    session_lifecycle_payload, spawn_session_lifecycle_watcher,
};
pub use workspace_context::{PluginWorkspaceContextPort, PluginWorkspaceContextSummary};

/// The complete list of methods supported by the host API; each method is strictly corresponding to the `PluginHostApiService::invoke` route.
pub const SUPPORTED_HOST_METHODS: &[&str] = &[
    "settings.get",
    "state.get",
    "state.set",
    "secrets.get",
    "secrets.set",
    "secrets.delete",
    "hosts.list",
    "workspace.context",
    "terminal.create",
    "terminal.write",
    "terminal.snapshot",
    "terminal.resize",
    "terminal.close",
    "terminal.paste",
    "ssh.exec",
    "sftp.list",
    "sftp.read",
    "sftp.write",
    "port_forward.list",
    "port_forward.start",
    "port_forward.stop",
    "events.subscribe",
    "log",
    "ui.notify",
    "ui.confirm",
    "ui.prompt",
    "ui.pickFile",
    "clipboard.read",
    "clipboard.write",
    "shell.openExternal",
];

/// Determine whether the host API method name is listed in the allowlist, where such methods are implemented and controlled to be executed.
///
/// @author kongweiguang
pub fn host_api_method_supported(method: &str) -> bool {
    SUPPORTED_HOST_METHODS.contains(&method)
}

/// Window operations must use the resolved instance identity. It is not possible to infer the target from the original parameters or the currently active tab.
#[async_trait]
pub trait PluginUiPort: Send + Sync + 'static {
    /// The specific implementation is responsible for window thread scheduling, interaction cancellation, and user confirmation of terminal targets.
    async fn invoke(
        &self,
        plugin: &PluginId,
        instance: Option<&PluginViewIdentity>,
        method: &str,
        params: Value,
        cancellation: CancellationToken,
    ) -> Result<Value, PluginHostError>;
}

/// The host directory only exposes fields that are considered safe. Newly added directory fields will not automatically be included in the plugin contract.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PluginHostSummary {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub group_id: Option<String>,
}

/// The port return allowlist is displayed; it cannot directly return host configurations or credential references.
#[async_trait]
pub trait PluginHostsPort: Send + Sync + 'static {
    /// The cancel token of the caller only controls the current read operation and does not affect the host directory.
    async fn list(&self, cancellation: CancellationToken) -> AppResult<Vec<PluginHostSummary>>;
}

#[async_trait]
impl PluginHostsPort for HostManagementService {
    /// All three types of hosts are represented as identical read-only summaries; no attempt is made to serialize the complete configuration details.
    async fn list(&self, cancellation: CancellationToken) -> AppResult<Vec<PluginHostSummary>> {
        ensure_active(&cancellation)?;
        let mut summaries = Vec::new();
        for host in self.list_hosts().await?.iter() {
            let kind = match host.protocol {
                RemoteProtocol::Ssh => "ssh",
                RemoteProtocol::Sftp => "sftp",
                RemoteProtocol::Telnet => "telnet",
                RemoteProtocol::Serial => "serial",
                RemoteProtocol::Rdp => "rdp",
            };
            summaries.push(PluginHostSummary {
                id: host.id.as_str().to_owned(),
                name: host.name.clone(),
                kind: kind.into(),
                group_id: host.group_id.clone(),
            });
        }
        ensure_active(&cancellation)?;
        for host in self.list_local_hosts().await?.iter() {
            summaries.push(PluginHostSummary {
                id: host.id.as_str().to_owned(),
                name: host.name.clone(),
                kind: "local".into(),
                group_id: host.group_id.clone(),
            });
        }
        ensure_active(&cancellation)?;
        for host in self.list_plugin_hosts().await?.iter() {
            summaries.push(PluginHostSummary {
                id: host.id.as_str().to_owned(),
                name: host.name.clone(),
                kind: host.type_id.clone(),
                group_id: host.group_id.clone(),
            });
        }
        ensure_active(&cancellation)?;
        Ok(summaries)
    }
}

/// During startup, plugins and settings are frozen. All persistent and runtime functionalities utilize the same namespace and transaction boundaries as existing application services.
pub struct PluginHostApiService {
    schemas: BTreeMap<PluginId, Option<ConfigurationSchema>>,
    runtimes: BTreeMap<PluginId, RuntimeKind>,
    oneshot_plugins: BTreeSet<PluginId>,
    settings: PluginSettingsService,
    hosts: Arc<dyn PluginHostsPort>,
    ui: Arc<dyn PluginUiPort>,
    events: Arc<PluginEventSubscriptions>,
    workspace_context: Option<Arc<dyn PluginWorkspaceContextPort>>,
    sessions: Option<Arc<dyn SessionService>>,
    profiles: Option<ProfileService>,
    remote_connections: Option<Arc<dyn RemoteConnectionService>>,
    files: Option<FileService>,
    port_forwards: Option<PortForwardService>,
    external_browser: Option<Arc<dyn ExternalBrowserPort>>,
    mcp_listen_port: Option<u16>,
    mcp_runtime: Option<Arc<dyn McpRuntimeControl>>,
    process: Option<Arc<dyn PluginProcessPort>>,
    executor: Option<ApplicationTaskExecutor>,
    lifecycle_cancel: CancellationToken,
    monitor_started: Arc<AtomicBool>,
}

impl Drop for PluginHostApiService {
    /// When the host API service is terminated, all lifecycle monitoring tasks should be stopped to prevent backend subscriptions from remaining pending.
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        self.lifecycle_cancel.cancel();
    }
}

impl PluginHostApiService {
    /// Accept the verified startup snapshot; partial availability of services is prohibited when the identity or schema settings are inconsistent.
    pub fn new(
        plugins: impl IntoIterator<Item = Arc<PreparedPlugin>>,
        settings: PluginSettingsService,
        hosts: Arc<dyn PluginHostsPort>,
        ui: Arc<dyn PluginUiPort>,
        events: Arc<PluginEventSubscriptions>,
    ) -> AppResult<Self> {
        let mut schemas = BTreeMap::new();
        let mut runtimes = BTreeMap::new();
        let mut oneshot_plugins = BTreeSet::new();
        for plugin in plugins {
            let manifest = &plugin.package.manifest;
            if manifest.id != plugin.id.as_str() || manifest.version != plugin.version.to_string() {
                return Err(AppError::invalid("插件启动快照身份不一致"));
            }
            let schema = manifest
                .contributes
                .settings
                .as_ref()
                .map(|settings| {
                    plugin
                        .package
                        .configuration_schemas
                        .get(&settings.schema)
                        .cloned()
                        .ok_or_else(|| AppError::invalid("插件设置 schema 不存在"))
                })
                .transpose()?;
            if schemas.insert(plugin.id.clone(), schema).is_some() {
                return Err(AppError::conflict("插件启动快照重复"));
            }
            if manifest.runtime.is_oneshot() {
                oneshot_plugins.insert(plugin.id.clone());
            }
            runtimes.insert(plugin.id.clone(), manifest.runtime.clone());
        }
        Ok(Self {
            schemas,
            runtimes,
            oneshot_plugins,
            settings,
            hosts,
            ui,
            events,
            workspace_context: None,
            sessions: None,
            profiles: None,
            remote_connections: None,
            files: None,
            port_forwards: None,
            external_browser: None,
            mcp_listen_port: None,
            mcp_runtime: None,
            process: None,
            executor: None,
            lifecycle_cancel: CancellationToken::new(),
            monitor_started: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Inject a controlled read-only context port into the workspace, for `workspace.context` to return a security summary.
    ///
    /// @author kongweiguang
    pub fn with_workspace_context(
        mut self,
        workspace_context: Arc<dyn PluginWorkspaceContextPort>,
    ) -> Self {
        self.workspace_context = Some(workspace_context);
        self
    }

    /// Reclaim the unique `SessionService` port, which is used for the plugin backend terminal capabilities and `SessionOwner::Service` cascading reclaim.
    ///
    /// @author kongweiguang
    pub fn with_sessions(mut self, sessions: Arc<dyn SessionService>) -> Self {
        self.sessions = Some(sessions);
        self
    }

    /// The local default shell configuration is applied, ensuring that when `terminal.create` is used as the local target, the managed profile is still utilized.
    ///
    /// @author kongweiguang
    pub fn with_profiles(mut self, profiles: ProfileService) -> Self {
        self.profiles = Some(profiles);
        self
    }

    /// Injected into the SSH connection service, allowing `ssh.exec` to execute controlled individual commands via the independent exec channel.
    ///
    /// @author kongweiguang
    pub fn with_remote_connections(
        mut self,
        remote_connections: Arc<dyn RemoteConnectionService>,
    ) -> Self {
        self.remote_connections = Some(remote_connections);
        self
    }

    /// The application-layer file system service is integrated into the system, enabling `sftp.list` / `sftp.read` / `sftp.write` to use the same SFTP adaptation and concurrency strategies.
    ///
    /// @author kongweiguang
    pub fn with_files(mut self, files: FileService) -> Self {
        self.files = Some(files);
        self
    }

    /// The injection port is used for forwarding services, allowing `port_forward.list` / `port_forward.start` / `port_forward.stop` to reuse this resource.
    ///
    /// @author kongweiguang
    pub fn with_port_forwards(mut self, port_forwards: PortForwardService) -> Self {
        self.port_forwards = Some(port_forwards);
        self
    }

    /// By opening the port in a browser outside of the system, `shell.openExternal` no longer relies on the existence of a window context.
    ///
    /// @author kongweiguang
    pub fn with_external_browser(mut self, external_browser: Arc<dyn ExternalBrowserPort>) -> Self {
        self.external_browser = Some(external_browser);
        self
    }

    /// Inject the static MCP HTTP listening port, which is used for `shell.openExternal` to intercept links directed to the host MCP endpoint.
    ///
    /// @author kongweiguang
    pub fn with_mcp_listen_port(mut self, port: u16) -> Self {
        self.mcp_listen_port = Some(port);
        self
    }

    /// Injects the runtime MCP controller, used for dynamically comparing the currently bound MCP HTTP listening ports.
    ///
    /// @author kongweiguang
    pub fn with_mcp_runtime(mut self, mcp_runtime: Arc<dyn McpRuntimeControl>) -> Self {
        self.mcp_runtime = Some(mcp_runtime);
        self
    }

    /// Injects into the supervised process port to check the running generation and subscribe to process crash/stop events for session-level cascading cleanup.
    ///
    /// At the same time, bind the process port to the shared `PluginSettingsService` parameter. This ensures that when the plugin data is explicitly deleted, any still-running instances of Sidecar/Oneshot can be intercepted.
    ///
    /// @author kongweiguang
    pub fn with_process_port(mut self, process: Arc<dyn PluginProcessPort>) -> Self {
        self.settings.bind_process_port(Arc::clone(&process));
        self.process = Some(process);
        self
    }

    /// Inject the shared application executor to allow the process-level cleanup tasks to be connected to the host’s exit cleanup lifecycle.
    ///
    /// @author kongweiguang
    pub fn with_executor(mut self, executor: ApplicationTaskExecutor) -> Self {
        self.executor = Some(executor);
        self
    }

    /// Returns the allowlist of currently supported host APIs, which can be used for protocol or runtime routing checks.
    ///
    /// @author kongweiguang
    pub fn supported_methods() -> &'static [&'static str] {
        SUPPORTED_HOST_METHODS
    }

    /// Proactively stops the monitoring of background process cleanup, as well as the derived background cleanup and session lifecycle tasks.
    ///
    /// The desktop and headless service must call this method before
    /// `process.shutdown_until(deadline)`, to prevent the process from stopping the broadcast,
    /// which could trigger an independent 5-second background cleanup coroutine. This can lead to
    /// race conditions when sharing `deadline` with the service.
    ///
    /// @author kongweiguang
    pub fn cancel_process_cleanup_monitor(&self) {
        self.lifecycle_cancel.cancel();
    }

    /// The process listens for background tasks at startup. When the plugin crashes, stops, or is unmounted, it can still reclaim resources in a non-blocking manner.
    ///
    /// - When receiving `$/process-state`, retrieve the event `generation`. Use `executor` to
    ///   non-blockingly dispatch tasks to clean up tasks. This prevents other plugins from being
    ///   blocked due to the single plugin closing after 5 seconds (eliminating head-of-line
    ///   blocking).
    /// - When receiving `Lagged`, perform generation-level compensation cleanup on all monitored
    ///   Sidecars. If the status is `Ready { generation }` and `generation > 0`, only the old
    ///   resources of `<= generation - 1` will be cleaned up. If it is not `Ready`, a full cleanup
    ///   will be performed.
    /// - This entry is idempotent, and responds to the `cancel_process_cleanup_monitor` and `executor` shutdown signals.
    ///
    /// @author kongweiguang
    pub fn start_process_cleanup_monitor(&self) {
        if self.lifecycle_cancel.is_cancelled()
            || (self.sessions.is_none() && self.port_forwards.is_none())
        {
            return;
        }
        let (Some(process), Some(executor)) = (self.process.clone(), self.executor.clone()) else {
            return;
        };
        if self.monitor_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let sessions = self.sessions.clone();
        let port_forwards = self.port_forwards.clone();
        let mut receiver = process.subscribe();
        let cancel = self.lifecycle_cancel.clone();
        let runtimes = self.runtimes.clone();
        let monitor_started = Arc::clone(&self.monitor_started);
        let dispatch_executor = executor.clone();
        tokio::spawn(async move {
            let _ = executor
                .run(move |shutdown| async move {
                    loop {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => break,
                            _ = shutdown.cancelled() => break,
                            message = receiver.recv() => match message {
                                Ok(message) if message.method == "$/process-state" => {
                                    let state = message
                                        .params
                                        .get("state")
                                        .and_then(Value::as_str)
                                        .unwrap_or("");
                                    if matches!(state, "crashed" | "failed" | "stopping" | "idle") {
                                        spawn_plugin_cleanup_task(
                                            dispatch_executor.clone(),
                                            sessions.clone(),
                                            port_forwards.clone(),
                                            message.plugin,
                                            Some(message.generation),
                                            cancel.clone(),
                                        );
                                    }
                                }
                                Ok(_) => {}
                                Err(broadcast::error::RecvError::Lagged(_)) => {
                                    for (plugin, runtime) in &runtimes {
                                        if !matches!(runtime, RuntimeKind::Sidecar { .. }) {
                                            continue;
                                        }
                                        let max_generation = match process.state(plugin) {
                                            Ok(PluginRuntimeState::Ready { generation }) => {
                                                if generation > 0 {
                                                    Some(generation - 1)
                                                } else {
                                                    continue;
                                                }
                                            }
                                            _ => None,
                                        };
                                        spawn_plugin_cleanup_task(
                                            dispatch_executor.clone(),
                                            sessions.clone(),
                                            port_forwards.clone(),
                                            plugin.clone(),
                                            max_generation,
                                            cancel.clone(),
                                        );
                                    }
                                }
                                Err(broadcast::error::RecvError::Closed) => break,
                            }
                        }
                    }
                    Ok(())
                })
                .await;
            monitor_started.store(false, Ordering::Release);
        });
    }

    /// Explicitly handle changes in the plugin process status or unmount notifications (fully clean up the plugin resources). Cascade reclaims will occur within a given absolute deadline.
    ///
    /// @author kongweiguang
    pub async fn handle_process_state_event(
        &self,
        plugin: &PluginId,
        state: &str,
        deadline: TokioInstant,
    ) -> AppResult<usize> {
        self.handle_process_state_event_for_generation(plugin, state, None, deadline)
            .await
    }

    /// Explicitly handle changes in plugin states or unmount notifications that carry the generation information; when `max_generation = Some(gen)`, only clean up the old resources associated with `<= gen`.
    ///
    /// @author kongweiguang
    pub async fn handle_process_state_event_for_generation(
        &self,
        plugin: &PluginId,
        state: &str,
        max_generation: Option<u64>,
        deadline: TokioInstant,
    ) -> AppResult<usize> {
        if !matches!(
            state,
            "crashed" | "failed" | "stopping" | "idle" | "unloaded"
        ) {
            return Ok(0);
        }
        self.cleanup_plugin_resources_until(plugin, max_generation, deadline)
            .await
    }

    /// Cascadingly disable all `SessionOwner::Service` sessions that exceed the generation limit under the specified plugin, and forward them to the own port.
    ///
    /// - When `max_generation = Some(gen)` is reached, only the old resources of the generation `<= gen` are cleaned up. The new resources of the generation `gen + 1` that are about to be restarted will never be accidentally destroyed.
    /// - When `max_generation = None`, all resources related to this plugin are cleared.
    ///
    /// @author kongweiguang
    pub async fn cleanup_plugin_resources_until(
        &self,
        plugin: &PluginId,
        max_generation: Option<u64>,
        deadline: TokioInstant,
    ) -> AppResult<usize> {
        cleanup_plugin_resources_until(
            self.sessions.as_deref(),
            self.port_forwards.as_ref(),
            plugin,
            max_generation,
            deadline,
        )
        .await
    }

    /// Unmount all `SessionOwner::Service` sessions under the specified plugin and disable port forwarding for self-owned ports (used when the plugin is stopped, reloaded during development, or unmounted).
    ///
    /// @author kongweiguang
    pub async fn cleanup_plugin_sessions_until(
        &self,
        plugin: &PluginId,
        deadline: TokioInstant,
    ) -> AppResult<usize> {
        self.cleanup_plugin_resources_until(plugin, None, deadline)
            .await
    }

    /// Cascadingly disabling all plugins under the host `SessionOwner::Service` session and forwarding them to the own port (used for desktop/hostless exit cleanup).
    ///
    /// @author kongweiguang
    pub async fn cleanup_all_plugin_sessions_until(
        &self,
        deadline: TokioInstant,
    ) -> AppResult<usize> {
        self.cancel_process_cleanup_monitor();
        cleanup_all_plugin_resources_until(
            self.sessions.as_deref(),
            self.port_forwards.as_ref(),
            deadline,
        )
        .await
    }

    /// Broadcast the change in the masking session lifecycle to plugins that have subscribed to `"session.lifecycle"`.
    ///
    /// @author kongweiguang
    pub async fn publish_session_lifecycle(
        &self,
        session: &SessionInfo,
        deadline: Instant,
        cancellation: CancellationToken,
    ) -> AppResult<usize> {
        self.events
            .publish_cancellable(
                "session.lifecycle",
                session_lifecycle_payload(session),
                deadline,
                cancellation,
            )
            .await
    }

    /// Read the currently effective host MCP HTTP listening port. Prefer using the dynamic runtime-bound port; if no such port is available, use the static port as a fallback option. This port is used for comparison and interception by the `shell.openExternal` security policy.
    ///
    /// @author kongweiguang
    fn blocked_mcp_port(&self) -> Option<u16> {
        self.mcp_runtime
            .as_ref()
            .and_then(|runtime| {
                runtime
                    .snapshot()
                    .endpoint
                    .as_deref()
                    .and_then(parse_endpoint_port)
            })
            .or(self.mcp_listen_port)
    }

    /// Check the current generation of the plugin being called, and ensure it is bound to the correct identity. This prevents unauthorized execution of requests from previous generations that have been stopped or restarted.
    ///
    /// @author kongweiguang
    fn verify_caller_generation(
        &self,
        plugin: &PluginId,
        generation: u64,
    ) -> Result<(), PluginHostError> {
        let Some(process) = self.process.as_ref() else {
            return Ok(());
        };
        match self.runtimes.get(plugin) {
            Some(RuntimeKind::None { .. } | RuntimeKind::Oneshot { .. }) => {
                if generation == 0 {
                    Ok(())
                } else {
                    Err(host_error(error_code::STALE))
                }
            }
            Some(RuntimeKind::Sidecar { .. }) => {
                if process.state(plugin).ok() == Some(PluginRuntimeState::Ready { generation }) {
                    Ok(())
                } else {
                    Err(host_error(error_code::STALE))
                }
            }
            None => Err(host_error(error_code::STALE)),
        }
    }
}

#[async_trait]
impl PluginHostApi for PluginHostApiService {
    /// Permissions and generation levels are verified by the running route; here, the plugin, generation level, instance, parameters, and cancel status are checked independently.
    async fn invoke(
        &self,
        plugin: &PluginId,
        generation: u64,
        instance: Option<&PluginViewIdentity>,
        method: &str,
        mut params: Value,
        cancellation: CancellationToken,
    ) -> Result<Value, PluginHostError> {
        if cancellation.is_cancelled() {
            return Err(host_error(error_code::CANCELLED));
        }
        let schema = self
            .schemas
            .get(plugin)
            .ok_or_else(|| host_error(error_code::STALE))?;
        self.verify_caller_generation(plugin, generation)?;
        if instance.is_some_and(|identity| &identity.plugin != plugin) {
            return Err(host_error(error_code::STALE));
        }
        if !host_api_method_supported(method) {
            return Err(host_error(error_code::METHOD_NOT_FOUND));
        }
        let object = params
            .as_object_mut()
            .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
        match method {
            "settings.get" => {
                let Some(schema) = schema else {
                    return Ok(json!({}));
                };
                let snapshot = self
                    .settings
                    .load(plugin, schema, cancellation)
                    .await
                    .map_err(map_app_error)?;
                Ok(snapshot.values)
            }
            "state.get" => {
                let state = self
                    .settings
                    .state_get(plugin, cancellation)
                    .await
                    .map_err(map_app_error)?;
                Ok(json!({"state": state}))
            }
            "state.set" => {
                let state = object
                    .remove("state")
                    .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
                self.settings
                    .state_set(plugin, state, cancellation)
                    .await
                    .map_err(map_app_error)?;
                Ok(json!({}))
            }
            "secrets.get" => {
                let slot = secret_slot(object)?;
                let value = self
                    .settings
                    .secret_get(plugin, slot, cancellation)
                    .await
                    .map_err(map_app_error)?;
                Ok(json!({"value": value.as_deref().map(String::as_str)}))
            }
            "secrets.set" => {
                let slot = secret_slot(object)?.to_owned();
                let value = match object.remove("value") {
                    Some(Value::String(value)) => value,
                    _ => return Err(host_error(error_code::INVALID_PARAMS)),
                };
                self.settings
                    .secret_set(plugin, &slot, Zeroizing::new(value), cancellation)
                    .await
                    .map_err(map_app_error)?;
                Ok(json!({}))
            }
            "secrets.delete" => {
                let slot = secret_slot(object)?;
                let deleted = self
                    .settings
                    .secret_delete(plugin, slot, cancellation)
                    .await
                    .map_err(map_app_error)?;
                Ok(json!({"deleted": deleted}))
            }
            "hosts.list" => {
                let hosts = self.hosts.list(cancellation).await.map_err(map_app_error)?;
                Ok(json!({"hosts": hosts.into_iter().map(|host| json!({
                    "id": host.id, "name": host.name, "kind": host.kind, "group_id": host.group_id
                })).collect::<Vec<_>>() }))
            }
            "workspace.context" => {
                // For scenarios where there is no workbench, such as in the case of headless MCP, the workspace_context should not be registered. In such cases, METHOD_NOT_FOUND will be returned, which is consistent with the behavior of HeadlessPluginUiPort.
                let context_port = self
                    .workspace_context
                    .as_ref()
                    .ok_or_else(|| host_error(error_code::METHOD_NOT_FOUND))?;
                let summary = context_port
                    .snapshot(plugin, instance, cancellation)
                    .await
                    .map_err(map_app_error)?;
                serde_json::to_value(summary).map_err(|_| host_error(error_code::INTERNAL_ERROR))
            }
            "terminal.create" => {
                // One-shot processes are short-lived processes that are reclaimed after a single trip. They do not have permanent generations or mechanisms for exiting and reclaiming resources. Creating persistent PTYs across calls is prohibited.
                if self.oneshot_plugins.contains(plugin) {
                    return Err(host_error(error_code::METHOD_NOT_FOUND));
                }
                sessions::handle_terminal_create(
                    plugin,
                    generation,
                    self.sessions.as_ref(),
                    self.profiles.as_ref(),
                    &self.events,
                    &self.lifecycle_cancel,
                    object,
                    cancellation,
                )
                .await
            }
            "terminal.write" => {
                if self.oneshot_plugins.contains(plugin) {
                    return Err(host_error(error_code::METHOD_NOT_FOUND));
                }
                sessions::handle_terminal_write(
                    plugin,
                    generation,
                    self.sessions.as_ref(),
                    object,
                    cancellation,
                )
                .await
            }
            "terminal.snapshot" => {
                if self.oneshot_plugins.contains(plugin) {
                    return Err(host_error(error_code::METHOD_NOT_FOUND));
                }
                sessions::handle_terminal_snapshot(
                    plugin,
                    generation,
                    self.sessions.as_ref(),
                    object,
                    cancellation,
                )
                .await
            }
            "terminal.resize" => {
                if self.oneshot_plugins.contains(plugin) {
                    return Err(host_error(error_code::METHOD_NOT_FOUND));
                }
                sessions::handle_terminal_resize(
                    plugin,
                    generation,
                    self.sessions.as_ref(),
                    object,
                    cancellation,
                )
                .await
            }
            "terminal.close" => {
                if self.oneshot_plugins.contains(plugin) {
                    return Err(host_error(error_code::METHOD_NOT_FOUND));
                }
                sessions::handle_terminal_close(
                    plugin,
                    generation,
                    self.sessions.as_ref(),
                    object,
                    cancellation,
                )
                .await
            }
            "ssh.exec" => {
                remote::handle_ssh_exec(self.remote_connections.as_ref(), object, cancellation)
                    .await
            }
            "sftp.list" => {
                remote::handle_sftp_list(self.files.as_ref(), object, cancellation).await
            }
            "sftp.read" => {
                remote::handle_sftp_read(self.files.as_ref(), object, cancellation).await
            }
            "sftp.write" => {
                remote::handle_sftp_write(self.files.as_ref(), object, cancellation).await
            }
            "port_forward.list" => {
                remote::handle_port_forward_list(self.port_forwards.as_ref(), object, cancellation)
                    .await
            }
            "port_forward.start" => {
                // One-shot processes are short-lived processes that are reclaimed after a single trip. It is prohibited to create persistent port forwarding across calls to avoid leaking listening ports.
                if self.oneshot_plugins.contains(plugin) {
                    return Err(host_error(error_code::METHOD_NOT_FOUND));
                }
                remote::handle_port_forward_start(
                    plugin,
                    generation,
                    self.port_forwards.as_ref(),
                    object,
                    cancellation,
                )
                .await
            }
            "port_forward.stop" => {
                if self.oneshot_plugins.contains(plugin) {
                    return Err(host_error(error_code::METHOD_NOT_FOUND));
                }
                remote::handle_port_forward_stop(
                    plugin,
                    generation,
                    self.port_forwards.as_ref(),
                    object,
                    cancellation,
                )
                .await
            }
            "events.subscribe" => {
                if self.oneshot_plugins.contains(plugin) {
                    return Err(host_error(error_code::METHOD_NOT_FOUND));
                }
                let names = object
                    .get("names")
                    .and_then(Value::as_array)
                    .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
                let names = names
                    .iter()
                    .map(|name| {
                        name.as_str()
                            .map(str::to_owned)
                            .ok_or_else(|| host_error(error_code::INVALID_PARAMS))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                self.events
                    .subscribe(plugin, generation, names, cancellation)?;
                Ok(json!({}))
            }
            "log" => {
                let level = object
                    .get("level")
                    .and_then(Value::as_str)
                    .filter(|level| matches!(*level, "trace" | "debug" | "info" | "warn" | "error"))
                    .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
                let message = object
                    .get("message")
                    .and_then(Value::as_str)
                    .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
                tracing::info!(plugin = %plugin.as_str(), level, message_bytes = message.len(), "插件日志正文已隐藏");
                Ok(json!({}))
            }
            "shell.openExternal" => {
                let raw_url = object
                    .get("url")
                    .and_then(Value::as_str)
                    .ok_or_else(|| host_error(error_code::INVALID_PARAMS))?;
                let parsed = validate_external_browser_url(raw_url, self.blocked_mcp_port())
                    .map_err(|_| host_error(error_code::INVALID_PARAMS))?;
                if let Some(browser) = self.external_browser.as_ref() {
                    browser
                        .open_external(parsed.as_str(), cancellation)
                        .await
                        .map_err(map_app_error)?;
                    Ok(json!({}))
                } else {
                    object.remove("instance");
                    self.ui
                        .invoke(plugin, instance, method, params, cancellation)
                        .await
                        .map_err(sanitize_host_error)
                }
            }
            "ui.notify" | "ui.confirm" | "ui.prompt" | "ui.pickFile" | "clipboard.read"
            | "clipboard.write" | "terminal.paste" => {
                if matches!(
                    method,
                    "ui.confirm" | "ui.prompt" | "ui.pickFile" | "terminal.paste"
                ) && instance.is_none()
                {
                    return Err(host_error(error_code::INVALID_PARAMS));
                }
                object.remove("instance");
                self.ui
                    .invoke(plugin, instance, method, params, cancellation)
                    .await
                    .map_err(sanitize_host_error)
            }
            _ => Err(host_error(error_code::METHOD_NOT_FOUND)),
        }
    }
}

/// By using the shared executor's non-blocking method to distribute tasks, it is possible to avoid blocking the monitoring loop due to a certain plugin closing after 5 seconds.
///
/// The task is canceled by the cancellation of both `cancel` and `executor` service tokens, ensuring that the host no longer encounters race conditions when exiting the process.
///
/// @author kongweiguang
fn spawn_plugin_cleanup_task(
    executor: ApplicationTaskExecutor,
    sessions: Option<Arc<dyn SessionService>>,
    port_forwards: Option<PortForwardService>,
    plugin: PluginId,
    max_generation: Option<u64>,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        let _ = executor
            .run_cancellable(cancel, move |task_cancel| async move {
                let deadline = TokioInstant::now() + DEFAULT_SESSION_CLOSE_BUDGET;
                tokio::select! {
                    biased;
                    _ = task_cancel.cancelled() => Ok(()),
                    result = cleanup_plugin_resources_until(
                        sessions.as_deref(),
                        port_forwards.as_ref(),
                        &plugin,
                        max_generation,
                        deadline,
                    ) => {
                        if let Err(error) = result {
                            tracing::warn!(
                                event = "PLUGIN_SESSION_CASCADE_CLEANUP_FAILED",
                                plugin = %plugin,
                                code = error.public_code().as_str(),
                            );
                        }
                        Ok(())
                    }
                }
            })
            .await;
    });
}

/// The concurrent cascading reclaim process reclaims background sessions that meet the generation limit and forwards them through the own ports. Both processes share the same deadline, and neither process skips the cleanup process.
///
/// @author kongweiguang
async fn cleanup_plugin_resources_until(
    sessions: Option<&dyn SessionService>,
    port_forwards: Option<&PortForwardService>,
    plugin: &PluginId,
    max_generation: Option<u64>,
    deadline: TokioInstant,
) -> AppResult<usize> {
    let (sessions_result, forwards_result) = tokio::join!(
        async {
            match sessions {
                Some(sessions) => {
                    cleanup_plugin_sessions_until(sessions, plugin, max_generation, deadline).await
                }
                None => Ok(0),
            }
        },
        remote::cleanup_plugin_port_forwards_until(port_forwards, plugin, max_generation, deadline),
    );
    merge_cleanup_results(sessions_result, forwards_result)
}

/// The concurrent reclaim process will take care of reclaiming all the backend sessions held by the plugins and the own port forwarding, without affecting the resources held by the UI or other host components.
///
/// @author kongweiguang
async fn cleanup_all_plugin_resources_until(
    sessions: Option<&dyn SessionService>,
    port_forwards: Option<&PortForwardService>,
    deadline: TokioInstant,
) -> AppResult<usize> {
    let (sessions_result, forwards_result) = tokio::join!(
        async {
            match sessions {
                Some(sessions) => cleanup_all_plugin_sessions_until(sessions, deadline).await,
                None => Ok(0),
            }
        },
        remote::cleanup_all_plugin_port_forwards_until(port_forwards, deadline),
    );
    merge_cleanup_results(sessions_result, forwards_result)
}

/// Combine the results of session merging and port forwarding, accumulate the counts of released resources, and retain the first error encountered.
///
/// @author kongweiguang
fn merge_cleanup_results(
    sessions_result: AppResult<usize>,
    forwards_result: AppResult<usize>,
) -> AppResult<usize> {
    let mut closed = 0;
    let mut first_error = None;
    match sessions_result {
        Ok(count) => closed += count,
        Err(error) => first_error = Some(error),
    }
    match forwards_result {
        Ok(count) => closed += count,
        Err(error) => {
            first_error.get_or_insert(error);
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(closed),
    }
}

/// The length and character constraints are consistent with those of the Vault slots. This ensures that incorrect parameters are not exposed during the underlying processing steps.
fn secret_slot(object: &serde_json::Map<String, Value>) -> Result<&str, PluginHostError> {
    object
        .get("slot")
        .and_then(Value::as_str)
        .filter(|slot| !slot.is_empty() && slot.len() <= 4096 && !slot.contains('\0'))
        .ok_or_else(|| host_error(error_code::INVALID_PARAMS))
}

/// Only the previous checks are canceled; completed side effects must be returned as they are, and cannot be disguised as not submitted.
fn ensure_active(cancellation: &CancellationToken) -> AppResult<()> {
    if cancellation.is_cancelled() {
        Err(AppError::cancelled("插件操作已取消"))
    } else {
        Ok(())
    }
}

/// Host internal errors only map to stable categories; they never reflect paths across protocols, secrets, or underlying error sources.
///
/// @author kongweiguang
fn map_app_error(error: AppError) -> PluginHostError {
    let code = match error.public_code() {
        PublicErrorCode::Invalid => error_code::INVALID_PARAMS,
        PublicErrorCode::Unsupported => error_code::METHOD_NOT_FOUND,
        PublicErrorCode::Conflict => error_code::STALE,
        PublicErrorCode::CapabilityNotSupported | PublicErrorCode::AuthenticationFailed => {
            error_code::PERMISSION_DENIED
        }
        PublicErrorCode::Cancelled => error_code::CANCELLED,
        PublicErrorCode::Timeout => error_code::TIMEOUT,
        _ => error_code::INTERNAL_ERROR,
    };
    host_error(code)
}

/// The UI port should also not return dynamic errors or third-party text as host protocol errors.
fn sanitize_host_error(error: PluginHostError) -> PluginHostError {
    let code = match error.code {
        error_code::INVALID_PARAMS
        | error_code::METHOD_NOT_FOUND
        | error_code::PERMISSION_DENIED
        | error_code::CANCELLED
        | error_code::OVERLOADED
        | error_code::STALE
        | error_code::TIMEOUT => error.code,
        _ => error_code::INTERNAL_ERROR,
    };
    host_error(code)
}

/// The protocol text is fixed, preventing plugins from using incorrect responses to detect host internal data.
fn host_error(code: i32) -> PluginHostError {
    let message = match code {
        error_code::INVALID_PARAMS => "invalid params",
        error_code::METHOD_NOT_FOUND => "method not found",
        error_code::PERMISSION_DENIED => "permission denied",
        error_code::CANCELLED => "cancelled",
        error_code::OVERLOADED => "overloaded",
        error_code::STALE => "stale",
        error_code::TIMEOUT => "timeout",
        _ => "internal error",
    };
    PluginHostError {
        code,
        message: message.into(),
    }
}
