//! 插件已授权调用的宿主应用适配；窗口能力、终端、远程运维与事件发布均由此统一门禁协调。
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

/// 宿主 API 支持的完整方法白名单；与 `PluginHostApiService::invoke` 路由严格一一对应。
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

/// 判断宿主 API 方法名是否在已实现并受控放行的白名单内。
///
/// @author kongweiguang
pub fn host_api_method_supported(method: &str) -> bool {
    SUPPORTED_HOST_METHODS.contains(&method)
}

/// 窗口操作必须使用已解析的实例身份，不能从原始参数或当前活动 Tab 推断目标。
#[async_trait]
pub trait PluginUiPort: Send + Sync + 'static {
    /// 具体实现负责窗口线程调度、交互取消和终端目标的用户确认。
    async fn invoke(
        &self,
        plugin: &PluginId,
        instance: Option<&PluginViewIdentity>,
        method: &str,
        params: Value,
        cancellation: CancellationToken,
    ) -> Result<Value, PluginHostError>;
}

/// 主机目录只暴露确定安全的字段，新增目录字段不会自动进入插件契约。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PluginHostSummary {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub group_id: Option<String>,
}

/// 端口返回白名单投影，不能直接返回主机配置或凭据引用。
#[async_trait]
pub trait PluginHostsPort: Send + Sync + 'static {
    /// 调用者的取消令牌只控制当前读取，不改变主机目录。
    async fn list(&self, cancellation: CancellationToken) -> AppResult<Vec<PluginHostSummary>>;
}

#[async_trait]
impl PluginHostsPort for HostManagementService {
    /// 三类主机都投影为相同的只读摘要，绝不序列化完整配置。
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

/// 启动时冻结插件及设置 schema；所有持久化与运行态能力均复用既有应用服务的命名空间与事务边界。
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
    /// 宿主 API 服务销毁时通知所有生命周期监听任务停止，防止后台订阅悬空。
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        self.lifecycle_cancel.cancel();
    }
}

impl PluginHostApiService {
    /// 接受已验证的启动快照；身份或设置 schema 不一致时禁止产生部分可用服务。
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

    /// 注入受控工作区只读上下文端口，供 `workspace.context` 返回安全摘要。
    ///
    /// @author kongweiguang
    pub fn with_workspace_context(
        mut self,
        workspace_context: Arc<dyn PluginWorkspaceContextPort>,
    ) -> Self {
        self.workspace_context = Some(workspace_context);
        self
    }

    /// 注入唯一 `SessionService` 端口，用于插件后台终端能力及 `SessionOwner::Service` 级联回收。
    ///
    /// @author kongweiguang
    pub fn with_sessions(mut self, sessions: Arc<dyn SessionService>) -> Self {
        self.sessions = Some(sessions);
        self
    }

    /// 注入本地默认 shell 配置服务，使 `terminal.create` 缺省本地目标时沿用受管 Profile。
    ///
    /// @author kongweiguang
    pub fn with_profiles(mut self, profiles: ProfileService) -> Self {
        self.profiles = Some(profiles);
        self
    }

    /// 注入 SSH 连接服务，供 `ssh.exec` 在独立 exec channel 上执行受控单条命令。
    ///
    /// @author kongweiguang
    pub fn with_remote_connections(
        mut self,
        remote_connections: Arc<dyn RemoteConnectionService>,
    ) -> Self {
        self.remote_connections = Some(remote_connections);
        self
    }

    /// 注入应用层文件系统服务，供 `sftp.list` / `sftp.read` / `sftp.write` 复用同一 SFTP 适配与并发策略。
    ///
    /// @author kongweiguang
    pub fn with_files(mut self, files: FileService) -> Self {
        self.files = Some(files);
        self
    }

    /// 注入端口转发应用服务，供 `port_forward.list` / `port_forward.start` / `port_forward.stop` 复用。
    ///
    /// @author kongweiguang
    pub fn with_port_forwards(mut self, port_forwards: PortForwardService) -> Self {
        self.port_forwards = Some(port_forwards);
        self
    }

    /// 注入系统外部浏览器打开端口，使 `shell.openExternal` 不再假设存在窗口上下文。
    ///
    /// @author kongweiguang
    pub fn with_external_browser(mut self, external_browser: Arc<dyn ExternalBrowserPort>) -> Self {
        self.external_browser = Some(external_browser);
        self
    }

    /// 注入静态 MCP HTTP 监听端口，用于 `shell.openExternal` 拦截指向宿主 MCP 端点的链接。
    ///
    /// @author kongweiguang
    pub fn with_mcp_listen_port(mut self, port: u16) -> Self {
        self.mcp_listen_port = Some(port);
        self
    }

    /// 注入运行时 MCP 控制器，用于动态比对当前已绑定的 MCP HTTP 监听端口。
    ///
    /// @author kongweiguang
    pub fn with_mcp_runtime(mut self, mcp_runtime: Arc<dyn McpRuntimeControl>) -> Self {
        self.mcp_runtime = Some(mcp_runtime);
        self
    }

    /// 注入受监督进程端口以核对运行代次并订阅进程崩溃/停止事件做会话级联清理。
    ///
    /// 同时把进程端口绑定到共享的 `PluginSettingsService`，使显式删除插件数据时能够拦截仍在运行中的 Sidecar/Oneshot。
    ///
    /// @author kongweiguang
    pub fn with_process_port(mut self, process: Arc<dyn PluginProcessPort>) -> Self {
        self.settings.bind_process_port(Arc::clone(&process));
        self.process = Some(process);
        self
    }

    /// 注入共享应用任务执行器，供进程级联清理监听任务接入宿主退出收尾生命周期。
    ///
    /// @author kongweiguang
    pub fn with_executor(mut self, executor: ApplicationTaskExecutor) -> Self {
        self.executor = Some(executor);
        self
    }

    /// 返回当前支持的宿主 API 方法白名单，供协议或运行路由检查。
    ///
    /// @author kongweiguang
    pub fn supported_methods() -> &'static [&'static str] {
        SUPPORTED_HOST_METHODS
    }

    /// 主动停止后台进程状态清理监听及已派生的后台清理与会话生命周期任务。
    ///
    /// 桌面与无头停服必须先于 `process.shutdown_until(deadline)` 调用此方法，
    /// 防止进程停止广播触发独立的 5 秒后台清理协程与停服共享 `deadline` 产生竞态。
    ///
    /// @author kongweiguang
    pub fn cancel_process_cleanup_monitor(&self) {
        self.lifecycle_cancel.cancel();
    }

    /// 启动进程状态监听后台任务，在插件崩溃、停止或卸载时非阻塞派发代次级联回收。
    ///
    /// - 收到 `$/process-state` 时取出事件 `generation`，通过 `executor` 非阻塞派发单插件清理任务，
    ///   避免单插件 5 秒关闭超时阻塞其他插件事件（消除队头阻塞）；
    /// - 收到 `Lagged` 时对所有受监控 Sidecar 执行代次补偿清理：若处于 `Ready { generation }` 且
    ///   `generation > 0` 则仅清理 `<= generation - 1` 的旧资源；若非 `Ready` 则执行全量清理；
    /// - 该入口幂等，并响应 `cancel_process_cleanup_monitor` 与 `executor` 关闭信号。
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

    /// 显式处理插件进程状态变更或卸载通知（全量清理该插件资源），在给定绝对截止时间内级联回收。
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

    /// 显式处理携带进程代次的插件状态变更或卸载通知；`max_generation = Some(gen)` 时仅清理 `<= gen` 的旧资源。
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

    /// 级联关闭指定插件名下符合代次上限的 `SessionOwner::Service` 会话与自有端口转发。
    ///
    /// - `max_generation = Some(gen)` 时仅清理代次 `<= gen` 的旧资源，绝不误杀快重启后的 `gen + 1` 新资源；
    /// - `max_generation = None` 时清理该插件全部资源。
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

    /// 级联关闭指定插件名下全部 `SessionOwner::Service` 会话与自有端口转发（用于插件停止、开发重载或卸载）。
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

    /// 级联关闭宿主内全部插件名下 `SessionOwner::Service` 会话与自有端口转发（用于桌面/无头退出收尾）。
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

    /// 向已订阅 `"session.lifecycle"` 的插件广播脱敏会话生命周期变更。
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

    /// 读取当前生效的宿主 MCP HTTP 监听端口，优先采用动态运行时绑定端口，缺省回退静态端口，供 `shell.openExternal` 安全策略对比拦截。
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

    /// 核对调用插件的当前运行代次与身份绑定，防止已停止或重启前代次的迟到请求越权执行。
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
    /// 权限和进程代次由运行路由验证；此处独立核对插件、代次、实例、参数和取消状态。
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
                // 无头 MCP 等无工作台场景不注册 workspace_context，返回 METHOD_NOT_FOUND 与 HeadlessPluginUiPort 对齐。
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
                // Oneshot 为单次往返即回收的短生命周期进程，不具备常驻代次与退出回收监听，禁止创建跨调用持久 PTY。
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
                // Oneshot 为单次往返即回收的短生命周期进程，禁止创建跨调用持久化端口转发以免泄漏监听端口。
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

/// 通过共享执行器非阻塞派发单插件清理任务，避免某个插件 5 秒关闭超时造成监控循环队头阻塞。
///
/// 任务受 `cancel` 与 `executor` 停服令牌双重协作取消，确保宿主退出时不再与统一步骤竞态。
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

/// 并发级联回收指定插件符合代次上限的后台会话与自有端口转发；两者共享同一截止时间且互不跳过清理。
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

/// 并发级联回收全部插件持有的后台会话与自有端口转发，不影响 UI 或其他宿主组件持有的资源。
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

/// 合并会话与端口转发两条并行清理结果，累加已释放计数并保留首个错误。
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

/// 长度与字符约束与 Vault 槽一致，避免参数错误落入底层后暴露输入值。
fn secret_slot(object: &serde_json::Map<String, Value>) -> Result<&str, PluginHostError> {
    object
        .get("slot")
        .and_then(Value::as_str)
        .filter(|slot| !slot.is_empty() && slot.len() <= 4096 && !slot.contains('\0'))
        .ok_or_else(|| host_error(error_code::INVALID_PARAMS))
}

/// 仅读取前检查取消；已完成的副作用必须如实返回，不能伪装成未提交。
fn ensure_active(cancellation: &CancellationToken) -> AppResult<()> {
    if cancellation.is_cancelled() {
        Err(AppError::cancelled("插件操作已取消"))
    } else {
        Ok(())
    }
}

/// 宿主内部错误只映射稳定分类，绝不跨协议回显路径、秘密或底层错误源。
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

/// UI 端口同样不能把动态异常或第三方文本作为宿主协议错误返回。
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

/// 协议文案固定，避免插件利用错误响应探测宿主内部数据。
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
