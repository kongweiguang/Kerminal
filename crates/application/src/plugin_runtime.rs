//! A unified use case for external plugin instances, host capabilities, and lifecycle.
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use kerminal_domain::plugins::{PluginId, PluginRuntimeState};
use kerminal_plugin_protocol::{
    MAX_STATE_BYTES, MAX_VIEW_BYTES, MAX_VIEW_PATCH_BYTES, MAX_VIEW_STATE_BYTES, McpCallParams,
    McpToolContribution, PLUGIN_METHOD_MCP_CALL, PluginRuntime as RuntimeKind, ViewActionResult,
    ViewFetchResult, ViewOpenResult, error_code, host_method_supported,
};
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

#[path = "plugin_runtime_dev.rs"]
mod dev;

use crate::{
    AppError, AppResult,
    executor::ApplicationTaskExecutor,
    plugin_ports::{
        PluginHostApi, PluginHostError, PluginHostRouter, PluginProcessPort,
        PluginResponseObserver, PluginRuntime, PluginRuntimeEvent, PluginViewDataSnapshot,
        PluginViewIdentity, PluginViewSavedState, PreparedPlugin,
    },
};

/// The verified plugin version is frozen. Once enabled, no more permissions will be derived or verified.
#[derive(Clone)]
pub struct PluginRuntimeDescriptor {
    pub prepared: Arc<PreparedPlugin>,
}

/// The MCP tool entries with enabled plugin declarations allow the MCP bridging layer to expose external tool directories.
///
/// @author kongweiguang
#[derive(Clone, Debug, PartialEq)]
pub struct PluginMcpToolDeclaration {
    pub plugin: PluginId,
    pub tool: McpToolContribution,
    pub description: String,
}

impl PluginRuntimeDescriptor {
    /// The composite root only needs to provide a frozen list, thereby avoiding the need to save a second copy of the service’s status during operation.
    pub fn from_prepared(prepared: Arc<PreparedPlugin>) -> Self {
        Self { prepared }
    }
}

struct Instance {
    wire_id: String,
    process_generation: Option<u64>,
    scope: Value,
    state: Option<PluginViewSavedState>,
    data: Value,
    data_revision: u64,
    needs_reopen: bool,
    reopening: bool,
}

struct Shared {
    plugins: BTreeMap<PluginId, PluginRuntimeDescriptor>,
    process: Arc<dyn PluginProcessPort>,
    host: Arc<dyn PluginHostApi>,
    executor: ApplicationTaskExecutor,
    instances: Mutex<BTreeMap<PluginViewIdentity, Instance>>,
    events: broadcast::Sender<PluginRuntimeEvent>,
    listening: AtomicBool,
    dev: dev::DevRuntimeState,
}

/// The view state is only saved in the host. The interface drafts that have not been submitted cannot be overwritten when the process is restarted.
#[derive(Clone)]
pub struct PluginRuntimeService {
    shared: Arc<Shared>,
}

impl PluginRuntimeService {
    /// The combined root only injects the verified startup snapshot; the permission gate has been removed, and weak reference registration still needs to avoid service loopholding.
    pub fn new(
        plugins: Vec<PluginRuntimeDescriptor>,
        process: Arc<dyn PluginProcessPort>,
        host: Arc<dyn PluginHostApi>,
        executor: ApplicationTaskExecutor,
    ) -> AppResult<Arc<Self>> {
        let mut entries = BTreeMap::new();
        for plugin in plugins {
            let manifest = &plugin.prepared.package.manifest;
            if manifest.id != plugin.prepared.id.as_str()
                || manifest.version != plugin.prepared.version.to_string()
            {
                return Err(AppError::invalid("插件运行身份与已验证清单不一致"));
            }
            if entries.insert(plugin.prepared.id.clone(), plugin).is_some() {
                return Err(AppError::conflict("插件运行配置重复"));
            }
        }
        let (events, _) = broadcast::channel(256);
        let service = Arc::new(Self {
            shared: Arc::new(Shared {
                plugins: entries,
                process: Arc::clone(&process),
                host,
                executor,
                instances: Mutex::new(BTreeMap::new()),
                events,
                listening: AtomicBool::new(false),
                dev: dev::DevRuntimeState::default(),
            }),
        });
        let router: Arc<dyn PluginHostRouter> = service.clone();
        process.register_host_router(Arc::downgrade(&router))?;
        Ok(service)
    }

    /// The current generation is provided by the supervisor. Pure declarative plugins and Oneshot plugins are not allowed to have zero generations, and therefore do not create persistent processes.
    ///
    /// @author kongweiguang
    pub fn process_generation(&self, plugin: &PluginId) -> AppResult<Option<u64>> {
        if !self.shared.plugins.contains_key(plugin) {
            return Err(AppError::not_found("插件"));
        }
        if declarative(&self.shared, plugin) || oneshot(&self.shared, plugin) {
            return Ok(Some(0));
        }
        Ok(match self.shared.process.state(plugin)? {
            PluginRuntimeState::Ready { generation } => Some(generation),
            _ => None,
        })
    }

    /// Actively initiate the process of sharing the supervisor with other views. Purely declarative plugins do not trigger any processes.
    pub async fn activate_plugin(&self, plugin: PluginId, deadline: Instant) -> AppResult<u64> {
        self.activate_or_retry(plugin, deadline, false).await
    }

    /// Users must explicitly retry to restore from a failed state; no business requests will be automatically replayed.
    pub async fn retry_plugin(&self, plugin: PluginId, deadline: Instant) -> AppResult<u64> {
        let generation = self
            .activate_or_retry(plugin.clone(), deadline, true)
            .await?;
        // The process may already be in the “Ready” state, but there might still be instances where the last attempt at recovery failed. In such cases, users need to explicitly retry the operation.
        reopen_instances(&self.shared, &plugin, generation);
        Ok(generation)
    }

    /// Explicit retries only re-open the specified instance and wait for the real `view.open` response. No business actions are performed again.
    pub async fn retry_reopen(
        &self,
        identity: PluginViewIdentity,
        deadline: Instant,
        cancellation: CancellationToken,
    ) -> AppResult<u64> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("插件视图恢复已取消"));
        }
        let mut events = self.subscribe();
        let generation = self
            .activate_or_retry(identity.plugin.clone(), deadline, true)
            .await?;
        {
            let instances = self
                .shared
                .instances
                .lock()
                .map_err(|_| AppError::infrastructure("插件实例锁不可用"))?;
            let instance = instances.get(&identity).ok_or_else(stale)?;
            if !instance.needs_reopen
                && !instance.reopening
                && instance.process_generation == Some(generation)
            {
                return Ok(generation);
            }
        }
        reopen_matching(&self.shared, &identity.plugin, generation, Some(&identity));
        loop {
            let event = tokio::select! {
                _ = cancellation.cancelled() => return Err(AppError::cancelled("插件视图恢复已取消")),
                result = tokio::time::timeout_at(deadline.into(), events.recv()) => {
                    result.map_err(|_| AppError::timeout("插件视图恢复"))?
                        .map_err(|_| AppError::conflict("插件视图恢复事件丢失"))?
                }
            };
            match event {
                PluginRuntimeEvent::ViewReopened {
                    identity: current,
                    process_generation,
                } if current == identity && process_generation == generation => {
                    return Ok(generation);
                }
                PluginRuntimeEvent::ViewReopenFailed {
                    identity: current,
                    process_generation,
                    ..
                } if current == identity && process_generation == generation => {
                    return Err(AppError::conflict("插件视图恢复失败"));
                }
                PluginRuntimeEvent::ViewClosed {
                    identity: current, ..
                } if current == identity => return Err(stale()),
                _ => {}
            }
        }
    }

    /// Both startup and retries share the same absolute deadline and executor, ensuring that the UI does not have direct control over the processes.
    async fn activate_or_retry(
        &self,
        plugin: PluginId,
        deadline: Instant,
        retry: bool,
    ) -> AppResult<u64> {
        if !self.shared.plugins.contains_key(&plugin) {
            return Err(AppError::not_found("插件"));
        }
        if dev::reloading(&self.shared, &plugin) {
            return Err(AppError::conflict("插件正在开发重载"));
        }
        if Instant::now() >= deadline {
            return Err(AppError::timeout("插件启动"));
        }
        if declarative(&self.shared, &plugin) || oneshot(&self.shared, &plugin) {
            return Ok(0);
        }
        let shared = Arc::clone(&self.shared);
        self.shared
            .executor
            .run(move |_| async move {
                ensure_listener(&shared);
                if retry {
                    shared.process.retry(&plugin, deadline).await
                } else {
                    shared.process.activate(&plugin, deadline).await
                }
            })
            .await
    }

    /// For ordinary reading, only data can be retrieved; for subscription recovery, it is necessary to use snapshots with revision numbers to filter out events that have already been included.
    pub fn cached_data(&self, identity: &PluginViewIdentity) -> AppResult<Option<Value>> {
        Ok(self
            .cached_data_snapshot(identity)?
            .map(|snapshot| snapshot.data))
    }

    /// Data and events are retrieved from the same lock. During recovery, it’s safe to discard any buffer patches that exceed this threshold.
    pub fn cached_data_snapshot(
        &self,
        identity: &PluginViewIdentity,
    ) -> AppResult<Option<PluginViewDataSnapshot>> {
        let instances = self
            .shared
            .instances
            .lock()
            .map_err(|_| AppError::infrastructure("插件实例锁不可用"))?;
        Ok(instances
            .get(identity)
            .map(|instance| PluginViewDataSnapshot {
                revision: instance.data_revision,
                data: instance.data.clone(),
            }))
    }

    /// List the statements of MCP tools that have enabled non-declarative plugins; hide details about internal operation modes and process generations.
    ///
    /// @author kongweiguang
    pub fn list_mcp_tools(&self) -> Vec<PluginMcpToolDeclaration> {
        self.list_mcp_tools_for_locale("en")
    }

    /// Parse the localized descriptions in the specified language, and list the MCP tools that have enabled certain plugins.
    ///
    /// @author kongweiguang
    pub fn list_mcp_tools_for_locale(&self, locale: &str) -> Vec<PluginMcpToolDeclaration> {
        let mut tools = Vec::new();
        for descriptor in self.shared.plugins.values() {
            let prepared = &descriptor.prepared;
            if matches!(prepared.package.manifest.runtime, RuntimeKind::None { .. }) {
                continue;
            }
            for tool in &prepared.package.manifest.contributes.mcp_tools {
                let description = resolve_l10n_text(prepared, locale, &tool.description);
                tools.push(PluginMcpToolDeclaration {
                    plugin: prepared.id.clone(),
                    tool: tool.clone(),
                    description,
                });
            }
        }
        tools
    }

    /// Calls the MCP tool, which uses enabled plugins. It applies these settings to both Sidecar and Oneshot. Additionally, it verifies the parameter schemas before launching the process.
    ///
    /// @author kongweiguang
    pub async fn call_mcp_tool(
        &self,
        plugin: PluginId,
        tool: String,
        arguments: Value,
        deadline: Instant,
        cancellation: CancellationToken,
    ) -> AppResult<Value> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("插件 MCP 工具调用已取消"));
        }
        if Instant::now() >= deadline {
            return Err(AppError::timeout("插件 MCP 工具调用"));
        }
        let descriptor = self
            .shared
            .plugins
            .get(&plugin)
            .ok_or_else(|| AppError::not_found("插件"))?;
        if matches!(
            descriptor.prepared.package.manifest.runtime,
            RuntimeKind::None { .. }
        ) {
            return Err(AppError::unsupported("声明式插件没有运行进程"));
        }
        let declaration = descriptor
            .prepared
            .package
            .manifest
            .contributes
            .mcp_tools
            .iter()
            .find(|entry| entry.name == tool)
            .ok_or_else(|| AppError::not_found("插件 MCP 工具"))?;
        declaration
            .validate_arguments(&arguments)
            .map_err(|_| AppError::invalid("插件 MCP 工具参数不符合 schema"))?;
        let params = serde_json::to_value(McpCallParams { tool, arguments })
            .map_err(|_| AppError::invalid("插件 MCP 工具参数"))?;
        self.call_plugin(
            plugin,
            PLUGIN_METHOD_MCP_CALL.to_owned(),
            params,
            deadline,
            cancellation,
        )
        .await
    }

    /// Non-view operations are also executed through shared executors and specified plugin generations, without automatically replaying write operations.
    ///
    /// During the Sidecar activation handshake, it is also subject to the constraint that `cancellation` can interrupt immediately, to avoid waiting for the canceled request to time out.
    ///
    /// @author kongweiguang
    pub async fn call_plugin(
        &self,
        plugin: PluginId,
        method: String,
        params: Value,
        deadline: Instant,
        cancellation: CancellationToken,
    ) -> AppResult<Value> {
        if !matches!(
            method.as_str(),
            "command.run" | "host.test" | "host.open" | PLUGIN_METHOD_MCP_CALL
        ) {
            return Err(AppError::invalid("插件调用方法"));
        }
        if !self.shared.plugins.contains_key(&plugin) {
            return Err(AppError::not_found("插件"));
        }
        if dev::reloading(&self.shared, &plugin) {
            return Err(AppError::conflict("插件正在开发重载"));
        }
        if declarative(&self.shared, &plugin) {
            return Err(AppError::unsupported("声明式插件没有运行进程"));
        }
        let shared = Arc::clone(&self.shared);
        self.shared
            .executor
            .run_cancellable(cancellation, move |token| async move {
                ensure_listener(&shared);
                let generation = if oneshot(&shared, &plugin) {
                    0
                } else {
                    tokio::select! {
                        biased;
                        _ = token.cancelled() => {
                            return Err(AppError::cancelled("插件调用已取消"));
                        }
                        result = shared.process.activate(&plugin, deadline) => result?,
                    }
                };
                shared
                    .process
                    .call(&plugin, generation, &method, params, deadline, token)
                    .await
            })
            .await
    }

    /// It clearly indicates the visibility of processes in the view. Processes that are hidden will not be destroyed, nor will their drafts be removed. This functionality is independent of any persistent processes that require notification.
    ///
    /// @author kongweiguang
    pub async fn visibility(
        &self,
        identity: PluginViewIdentity,
        visible: bool,
        focused: bool,
        deadline: Instant,
    ) -> AppResult<()> {
        let shared = Arc::clone(&self.shared);
        self.shared
            .executor
            .run(move |_| async move {
                let (generation, wire) = binding(&shared, &identity)?;
                if declarative(&shared, &identity.plugin) || oneshot(&shared, &identity.plugin) {
                    return Ok(());
                }
                shared
                    .process
                    .notify(
                        &identity.plugin,
                        generation,
                        "view.visibility",
                        json!({"instance":wire,"visible":visible,"focused":focused}),
                        deadline,
                    )
                    .await
            })
            .await
    }
    /// Explicitly retry opening the view that has not been successfully registered: First clear the
    /// monitor's failed status, then complete `view.open` to avoid being permanently intercepted by
    /// the regular `activate` after a first-time startup failure (such as a missing DLL or
    /// handshake timeout).
    ///
    /// @author kongweiguang
    pub async fn retry_open(
        &self,
        identity: PluginViewIdentity,
        scope: Value,
        state: Option<PluginViewSavedState>,
        deadline: Instant,
        cancellation: CancellationToken,
    ) -> AppResult<Value> {
        self.open_inner(identity, scope, state, deadline, cancellation, true)
            .await
    }

    /// The logic for opening the gate and canceling the reclaim process is the same for both initial opening and explicit retry operations. The only difference lies in the process startup strategy, with `retry` being used to distinguish between them.
    ///
    /// @author kongweiguang
    async fn open_inner(
        &self,
        identity: PluginViewIdentity,
        scope: Value,
        state: Option<PluginViewSavedState>,
        deadline: Instant,
        cancellation: CancellationToken,
        retry: bool,
    ) -> AppResult<Value> {
        let descriptor = self
            .shared
            .plugins
            .get(&identity.plugin)
            .ok_or_else(|| AppError::not_found("插件"))?;
        if !descriptor
            .prepared
            .package
            .manifest
            .views
            .contains_key(&identity.view)
        {
            return Err(AppError::not_found("插件视图"));
        }
        if let Some(saved) = &state {
            validate_state(saved)?;
        }
        let shared = Arc::clone(&self.shared);
        self.shared
            .executor
            .run_cancellable(cancellation, move |token| async move {
                // Share the gate with developers during reloading, to ensure that after taking a snapshot, no new instances of the old process are registered.
                let _gate = tokio::select! {
                    _ = token.cancelled() => return Err(AppError::cancelled("插件视图打开已取消")),
                    result = tokio::time::timeout_at(deadline.into(), shared.dev.gate.lock()) => {
                        result.map_err(|_| AppError::timeout("插件视图打开"))?
                    }
                };
                ensure_listener(&shared);
                let wire_id = uuid::Uuid::new_v4().to_string();
                {
                    let mut instances = shared
                        .instances
                        .lock()
                        .map_err(|_| AppError::infrastructure("插件实例锁不可用"))?;
                    if instances.contains_key(&identity) {
                        return Err(AppError::conflict("插件视图实例已存在"));
                    }
                    instances.insert(
                        identity.clone(),
                        Instance {
                            wire_id: wire_id.clone(),
                            process_generation: None,
                            scope: scope.clone(),
                            state: state.clone(),
                            data: initial_view_data(&shared, &identity)?,
                            data_revision: 0,
                            needs_reopen: false,
                            reopening: false,
                        },
                    );
                }
                let result = async {
                    if declarative(&shared, &identity.plugin) {
                        let mut instances = shared
                            .instances
                            .lock()
                            .map_err(|_| AppError::infrastructure("插件实例锁不可用"))?;
                        let instance = instances
                            .get_mut(&identity)
                            .filter(|instance| instance.wire_id == wire_id)
                            .ok_or_else(stale)?;
                        instance.process_generation = Some(0);
                        return Ok(json!({}));
                    }
                    let generation = if oneshot(&shared, &identity.plugin) {
                        0
                    } else if retry {
                        tokio::select! {
                            biased;
                            _ = token.cancelled() => {
                                return Err(AppError::cancelled("插件视图打开已取消"));
                            }
                            result = shared.process.retry(&identity.plugin, deadline) => result?,
                        }
                    } else {
                        tokio::select! {
                            biased;
                            _ = token.cancelled() => {
                                return Err(AppError::cancelled("插件视图打开已取消"));
                            }
                            result = shared.process.activate(&identity.plugin, deadline) => result?,
                        }
                    };
                    {
                        let mut instances = shared
                            .instances
                            .lock()
                            .map_err(|_| AppError::infrastructure("插件实例锁不可用"))?;
                        let instance = instances
                            .get_mut(&identity)
                            .filter(|instance| instance.wire_id == wire_id)
                            .ok_or_else(stale)?;
                        instance.process_generation = Some(generation);
                    }
                    let observer = view_response_observer(
                        Arc::clone(&shared),
                        identity.clone(),
                        generation,
                        wire_id.clone(),
                        "view.open",
                    );
                    let result = shared
                        .process
                        .call_observed(
                            &identity.plugin,
                            generation,
                            "view.open",
                            open_params(&identity, &wire_id, scope, state),
                            deadline,
                            token,
                            observer,
                        )
                        .await?;
                    ensure_binding(&shared, &identity, generation, &wire_id)?;
                    Ok(result)
                }
                .await;
                if result.is_err()
                    && let Ok(mut instances) = shared.instances.lock()
                    && instances
                        .get(&identity)
                        .is_some_and(|instance| instance.wire_id == wire_id)
                {
                    instances.remove(&identity);
                }
                result
            })
            .await
    }
}

#[async_trait]
impl PluginRuntime for PluginRuntimeService {
    /// Static resources are frozen during the snapshot creation process, and reading them does not trigger any processes or file I/O operations.
    fn prepared_plugin(&self, id: &PluginId) -> AppResult<Arc<PreparedPlugin>> {
        dev::prepared_plugin(&self.shared, id)
    }

    /// First, register the independent instance. Then, send a request to open the instance, using a random identity. Late acknowledgments will not be able to trigger the reopening of the instance.
    ///
    /// During the activation handshake of Sidecar, it is interrupted immediately by `cancellation` when aligned with `call_plugin`. When canceled, any unfinished instance placements will be automatically cleared.
    ///
    /// @author kongweiguang
    async fn open(
        &self,
        identity: PluginViewIdentity,
        scope: Value,
        state: Option<PluginViewSavedState>,
        deadline: Instant,
        cancellation: CancellationToken,
    ) -> AppResult<Value> {
        self.open_inner(identity, scope, state, deadline, cancellation, false)
            .await
    }

    /// Actions and pagination are fixed at the instance level. The parameters used in the calls cannot be used to replace views or process targets directly.
    async fn invoke(
        &self,
        identity: &PluginViewIdentity,
        method: &str,
        mut params: Value,
        deadline: Instant,
        cancellation: CancellationToken,
    ) -> AppResult<Value> {
        if !matches!(method, "view.action" | "view.fetch") {
            return Err(AppError::invalid("插件视图调用方法"));
        }
        let identity = identity.clone();
        let method = method.to_owned();
        let shared = Arc::clone(&self.shared);
        self.shared
            .executor
            .run_cancellable(cancellation, move |token| async move {
                let (generation, wire) = binding(&shared, &identity)?;
                if declarative(&shared, &identity.plugin) {
                    return Err(AppError::unsupported("声明式插件没有运行进程"));
                }
                let object = params
                    .as_object_mut()
                    .ok_or_else(|| AppError::invalid("插件视图调用参数"))?;
                object.insert("instance".into(), wire.clone().into());
                object.insert("view".into(), identity.view.clone().into());
                let observed_method = if method == "view.action" {
                    "view.action"
                } else {
                    "view.fetch"
                };
                let observer = view_response_observer(
                    Arc::clone(&shared),
                    identity.clone(),
                    generation,
                    wire.clone(),
                    observed_method,
                );
                let result = shared
                    .process
                    .call_observed(
                        &identity.plugin,
                        generation,
                        &method,
                        params,
                        deadline,
                        token,
                        observer,
                    )
                    .await?;
                ensure_binding(&shared, &identity, generation, &wire)?;
                Ok(result)
            })
            .await
    }

    /// The snapshot only returns the verified state, which can be used for restoration by views without asynchronous capabilities.
    fn cached_state(
        &self,
        identity: &PluginViewIdentity,
    ) -> AppResult<Option<PluginViewSavedState>> {
        let instances = self
            .shared
            .instances
            .lock()
            .map_err(|_| AppError::infrastructure("插件实例锁不可用"))?;
        Ok(instances.get(identity).ok_or_else(stale)?.state.clone())
    }

    /// The receipt is updated in the cache and notified to subscribers only after being verified for identity and size compliance.
    async fn snapshot(
        &self,
        identity: &PluginViewIdentity,
        deadline: Instant,
        cancellation: CancellationToken,
    ) -> AppResult<PluginViewSavedState> {
        let identity = identity.clone();
        let shared = Arc::clone(&self.shared);
        self.shared
            .executor
            .run_cancellable(cancellation, move |token| async move {
                let (generation, wire) = binding(&shared, &identity)?;
                if declarative(&shared, &identity.plugin) {
                    let instances = shared
                        .instances
                        .lock()
                        .map_err(|_| AppError::infrastructure("插件实例锁不可用"))?;
                    return instances
                        .get(&identity)
                        .and_then(|instance| instance.state.clone())
                        .ok_or_else(|| AppError::not_found("插件视图状态"));
                }
                let value = shared
                    .process
                    .call(
                        &identity.plugin,
                        generation,
                        "view.snapshot",
                        json!({"instance":wire}),
                        deadline,
                        token,
                    )
                    .await?;
                let state =
                    parse_state(&value)?.ok_or_else(|| AppError::invalid("插件快照缺少状态"))?;
                update_state(&shared, &identity, generation, &wire, state.clone())?;
                Ok(state)
            })
            .await
    }

    /// Whether it is successful or a timeout, the host instance will be reclaimed. If a timeout occurs and an error is still reported, only the confirmed cache will be used in the final state.
    async fn close(
        &self,
        identity: &PluginViewIdentity,
        deadline: Instant,
    ) -> AppResult<Option<PluginViewSavedState>> {
        let identity = identity.clone();
        let shared = Arc::clone(&self.shared);
        self.shared
            .executor
            .run(move |token| async move {
                // Instances that have become disconnected can be deleted directly during the reloading process, eliminating the need for both shutdown and restart operations.
                if let Some(state) = finish_disconnected_view_close(&shared, &identity)? {
                    return Ok(state);
                }
                // It is important to ensure that wires cannot be replaced with those from development phases. Otherwise, disabling the feedback mechanism may lead to incorrect judgments, potentially causing issues with the view rendering.
                let _gate = tokio::select! {
                    _ = token.cancelled() => return Err(AppError::cancelled("插件视图关闭已取消")),
                    result = tokio::time::timeout_at(deadline.into(), shared.dev.gate.lock()) => {
                        result.map_err(|_| AppError::timeout("插件视图关闭"))?
                    }
                };
                // After the process crashes, there are no generations available to send a close request. However, it is still necessary to release the host instance and retain the confirmed status.
                if let Some(state) = finish_disconnected_view_close(&shared, &identity)? {
                    return Ok(state);
                }
                let (generation, wire) = match binding(&shared, &identity) {
                    Ok(binding) => binding,
                    Err(error) => {
                        return finish_disconnected_view_close(&shared, &identity)?
                            .ok_or(error);
                    }
                };
                let state = if declarative(&shared, &identity.plugin) {
                    None
                } else {
                    match shared
                        .process
                        .call(
                            &identity.plugin,
                            generation,
                            "view.close",
                            json!({"instance":wire}),
                            deadline,
                            token,
                        )
                        .await
                    {
                        Ok(value) => parse_state(&value)?,
                        Err(error) => {
                            // Timeouts with detailed dynamic steps also fall under the Timeout category and cannot be misclassified as ordinary failures.
                            let timed_out = matches!(
                                error,
                                AppError::Timeout { .. } | AppError::TimeoutDetail { .. }
                            );
                            let process_gone = shared.process.state(&identity.plugin).is_ok_and(|state| {
                                !matches!(state, PluginRuntimeState::Ready { generation: current } if current == generation)
                            });
                            if timed_out && !process_gone {
                                let instances = shared.instances.lock().map_err(|_| AppError::infrastructure("插件实例锁不可用"))?;
                                if instances.get(&identity).is_some_and(|instance| instance.wire_id == wire && (instance.needs_reopen || instance.reopening)) {
                                    // After the attempt fails and the plugin side has already created an instance, it is necessary to retain the owner information in case it needs to be reclaimed later.
                                    return Err(error);
                                }
                            }
                            if timed_out || process_gone || oneshot(&shared, &identity.plugin) {
                                // Both crash events and one-shot processes require cleaning up the host instance to prevent leaks from being closed.
                                let saved = match finish_view_close(&shared, &identity, generation, &wire, None) {
                                    Ok(saved) => Some(saved),
                                    Err(_) => finish_disconnected_view_close(&shared, &identity)?,
                                };
                                if let Some(saved) = saved {
                                    return if timed_out { Err(error) } else { Ok(saved) };
                                }
                            }
                            return Err(error);
                        }
                    }
                };
                finish_view_close(&shared, &identity, generation, &wire, state)
            })
            .await
    }

    /// The event includes detailed information about the instance’s identity. If the consumer falls behind, the state can be reloaded from the cache.
    fn subscribe(&self) -> broadcast::Receiver<PluginRuntimeEvent> {
        self.shared.events.subscribe()
    }
}

#[async_trait]
impl PluginHostRouter for PluginRuntimeService {
    /// Synchronize the entry for RPC readers to serially submit view patches; do not wait for asynchronous host capabilities.
    fn ordered_view_update(
        &self,
        plugin: &PluginId,
        generation: u64,
        params: Value,
    ) -> Result<Value, PluginHostError> {
        route_view_update(&self.shared, plugin, generation, params)
    }

    /// All sources first confirm that the host implements this method, and then bind specific host capabilities based on processes and instance generations.
    async fn route(
        &self,
        plugin: &PluginId,
        generation: u64,
        method: &str,
        params: Value,
        cancellation: CancellationToken,
    ) -> Result<Value, PluginHostError> {
        if cancellation.is_cancelled() {
            return Err(host_error(error_code::CANCELLED, "cancelled"));
        }
        if method == "view.update" {
            return route_view_update(&self.shared, plugin, generation, params);
        }
        self.shared
            .plugins
            .get(plugin)
            .ok_or_else(|| host_error(error_code::STALE, "stale"))?;
        if !((declarative(&self.shared, plugin) || oneshot(&self.shared, plugin))
            && generation == 0)
        {
            match self.shared.process.state(plugin) {
                Ok(PluginRuntimeState::Ready {
                    generation: current,
                }) if current == generation => {}
                _ => return Err(host_error(error_code::STALE, "stale")),
            }
        }
        host_method_supported(method)
            .map_err(|_| host_error(error_code::METHOD_NOT_FOUND, "method not found"))?;
        let object = params
            .as_object()
            .ok_or_else(|| host_error(error_code::INVALID_PARAMS, "invalid params"))?;
        let wire = object.get("instance").and_then(Value::as_str);
        let identity = if let Some(wire) = wire {
            let instances = self
                .shared
                .instances
                .lock()
                .map_err(|_| host_error(error_code::STALE, "stale"))?;
            Some(
                instances
                    .iter()
                    .find(|(identity, instance)| {
                        &identity.plugin == plugin
                            && instance.process_generation == Some(generation)
                            && instance.wire_id == wire
                    })
                    .map(|(identity, _)| identity.clone())
                    .ok_or_else(|| host_error(error_code::STALE, "stale"))?,
            )
        } else {
            None
        };
        if matches!(
            method,
            "view.update" | "ui.confirm" | "ui.prompt" | "ui.pickFile" | "terminal.paste"
        ) && identity.is_none()
        {
            return Err(host_error(error_code::INVALID_PARAMS, "instance required"));
        }
        if method == "$/progress" {
            let _ = self.shared.events.send(PluginRuntimeEvent::Progress {
                plugin: plugin.clone(),
                generation,
                params,
            });
            return Ok(json!({}));
        }
        if method == "state.set" {
            let state = object
                .get("state")
                .ok_or_else(|| host_error(error_code::INVALID_PARAMS, "state required"))?;
            if json_size(state).is_none_or(|size| size > MAX_STATE_BYTES) {
                return Err(host_error(error_code::INVALID_PARAMS, "state too large"));
            }
        }
        if method == "shell.openExternal" {
            let Some(raw_url) = object.get("url").and_then(Value::as_str) else {
                return Err(host_error(
                    error_code::INVALID_PARAMS,
                    "external URL invalid",
                ));
            };
            crate::plugin_host_api::validate_external_browser_url(raw_url, None)
                .map_err(|_| host_error(error_code::INVALID_PARAMS, "external URL invalid"))?;
        }
        if cancellation.is_cancelled() {
            return Err(host_error(error_code::CANCELLED, "cancelled"));
        }
        self.shared
            .host
            .invoke(
                plugin,
                generation,
                identity.as_ref(),
                method,
                params,
                cancellation,
            )
            .await
    }
}

/// The view data synchronization frame must undergo strict process generation and instance identity verification. Patches submitted cannot be returned to other instances.
fn route_view_update(
    shared: &Shared,
    plugin: &PluginId,
    generation: u64,
    params: Value,
) -> Result<Value, PluginHostError> {
    if !shared.plugins.contains_key(plugin) {
        return Err(host_error(error_code::STALE, "stale"));
    }
    if !((declarative(shared, plugin) || oneshot(shared, plugin)) && generation == 0)
        && !matches!(shared.process.state(plugin), Ok(PluginRuntimeState::Ready { generation: current }) if current == generation)
    {
        return Err(host_error(error_code::STALE, "stale"));
    }
    let object = params
        .as_object()
        .ok_or_else(|| host_error(error_code::INVALID_PARAMS, "invalid params"))?;
    let wire = object
        .get("instance")
        .and_then(Value::as_str)
        .ok_or_else(|| host_error(error_code::INVALID_PARAMS, "instance required"))?;
    let patch = object
        .get("patch")
        .ok_or_else(|| host_error(error_code::INVALID_PARAMS, "patch required"))?;
    if json_size(patch).is_none_or(|size| size > MAX_VIEW_PATCH_BYTES) {
        return Err(host_error(error_code::INVALID_PARAMS, "patch too large"));
    }
    let identity = {
        let instances = shared
            .instances
            .lock()
            .map_err(|_| host_error(error_code::STALE, "stale"))?;
        instances
            .iter()
            .find(|(identity, instance)| {
                &identity.plugin == plugin
                    && instance.process_generation == Some(generation)
                    && instance.wire_id == wire
            })
            .map(|(identity, _)| identity.clone())
            .ok_or_else(|| host_error(error_code::STALE, "stale"))?
    };
    apply_data_patch(shared, &identity, generation, wire, patch).map_err(|error| match error {
        AppError::Conflict { .. } => host_error(error_code::STALE, "stale"),
        _ => host_error(error_code::INVALID_PARAMS, "invalid view data"),
    })?;
    Ok(json!({}))
}

/// The receipt observer only performs synchronization checks and memory commits, ensuring that subsequent frames from the same connection do not override the current view of the results.
fn view_response_observer(
    shared: Arc<Shared>,
    identity: PluginViewIdentity,
    generation: u64,
    wire: String,
    method: &'static str,
) -> PluginResponseObserver {
    Box::new(move |value| {
        validate_view_result(method, value)?;
        let field = match method {
            "view.open" => Some("data"),
            "view.action" => Some("patch"),
            _ => None,
        };
        if let Some(patch) = field
            .and_then(|field| value.get(field))
            .filter(|patch| !patch.is_null())
        {
            apply_data_patch(&shared, &identity, generation, &wire, patch)
        } else {
            ensure_binding(&shared, &identity, generation, &wire)
        }
    })
}

/// The pure declaration plugin has no processes, but it can still display views and utilize the implemented host capabilities.
fn declarative(shared: &Shared, plugin: &PluginId) -> bool {
    shared.plugins.get(plugin).is_some_and(|descriptor| {
        matches!(
            descriptor.prepared.package.manifest.runtime,
            RuntimeKind::None { .. }
        )
    })
}

/// The OneShot plugin launches and reclaims controlled processes based on each individual request, without retaining resident process generations.
///
/// @author kongweiguang
fn oneshot(shared: &Shared, plugin: &PluginId) -> bool {
    shared.plugins.get(plugin).is_some_and(|descriptor| {
        matches!(
            descriptor.prepared.package.manifest.runtime,
            RuntimeKind::Oneshot { .. }
        )
    })
}

/// Parsing the localization text for `%key%`; if the target language is not available, revert to English or keep the literal text.
///
/// @author kongweiguang
fn resolve_l10n_text(prepared: &PreparedPlugin, locale: &str, text: &str) -> String {
    match text
        .strip_prefix('%')
        .and_then(|value| value.strip_suffix('%'))
    {
        Some(key) if !key.is_empty() => prepared
            .localizations
            .get(locale)
            .and_then(|messages| messages.get(key))
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                prepared
                    .localizations
                    .get("en")
                    .and_then(|messages| messages.get(key))
                    .filter(|value| !value.trim().is_empty())
            })
            .cloned()
            .unwrap_or_else(|| text.to_owned()),
        _ => text.to_owned(),
    }
}

/// Register status monitoring with the shared application executor. The service itself will not create a new Tokio runtime instance.
fn ensure_listener(shared: &Arc<Shared>) {
    if shared.listening.swap(true, Ordering::AcqRel) {
        return;
    }
    let mut events = shared.process.subscribe();
    let owned = Arc::clone(shared);
    let executor = shared.executor.clone();
    tokio::spawn(async move {
        let listening = Arc::clone(&owned);
        let _ = executor.run(move |cancellation| async move {
            loop {
                tokio::select! {
                    _ = cancellation.cancelled() => break,
                    event = events.recv() => match event {
                        Ok(event) if event.method == "$/process-state" => {
                            let state = event.params.get("state").and_then(Value::as_str).unwrap_or("");
                            match state {
                                "crashed" => mark_crashed(&owned, &event.plugin, event.generation),
                                "ready" => reopen_instances(&owned, &event.plugin, event.generation),
                                _ => {}
                            }
                            if let Ok(state) = owned.process.state(&event.plugin) {
                                let _ = owned.events.send(PluginRuntimeEvent::ProcessState { plugin: event.plugin, state });
                            }
                        }
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Lagged(_)) => reconcile(&owned),
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
            Ok(())
        }).await;
        listening.listening.store(false, Ordering::Release);
    });
}

/// The collapse only revokes the binding of the matched generation. The final state and the host draft remain intact.
fn mark_crashed(shared: &Shared, plugin: &PluginId, generation: u64) {
    if let Ok(mut instances) = shared.instances.lock() {
        for (identity, instance) in instances.iter_mut() {
            if &identity.plugin == plugin && instance.process_generation == Some(generation) {
                instance.process_generation = None;
                instance.needs_reopen = true;
                instance.reopening = false;
            }
        }
    }
}

/// When monitoring is delayed, the current status of the supervisor is read. After detecting changes in generation, instances that are still alive are re-enabled (skipping pure declarative and Oneshot plugins).
fn reconcile(shared: &Arc<Shared>) {
    for plugin in shared.plugins.keys() {
        if declarative(shared, plugin) || oneshot(shared, plugin) {
            continue;
        }
        if let Ok(state) = shared.process.state(plugin) {
            match state {
                PluginRuntimeState::Ready { generation } => {
                    reopen_instances(shared, plugin, generation)
                }
                PluginRuntimeState::Crashed { generation } => {
                    mark_crashed(shared, plugin, generation)
                }
                _ => {}
            }
            let _ = shared.events.send(PluginRuntimeEvent::ProcessState {
                plugin: plugin.clone(),
                state,
            });
        }
    }
}

/// Each time the process resumes execution, it is assigned a new identity. The previously retained state remains active, while the draft version is still stored in the interface.
fn reopen_instances(shared: &Arc<Shared>, plugin: &PluginId, generation: u64) {
    reopen_matching(shared, plugin, generation, None);
}

/// Explicit retries can be used to target specific instances, while automatic recovery handles all instances that need to be reopened.
fn reopen_matching(
    shared: &Arc<Shared>,
    plugin: &PluginId,
    generation: u64,
    target: Option<&PluginViewIdentity>,
) {
    if dev::reloading(shared, plugin) {
        return;
    }
    if !matches!(shared.process.state(plugin), Ok(PluginRuntimeState::Ready { generation: current }) if current == generation)
    {
        return;
    }
    let reopening = match shared.instances.lock() {
        Ok(mut instances) => instances
            .iter_mut()
            .filter_map(|(identity, instance)| {
                if &identity.plugin != plugin || target.is_some_and(|target| target != identity) {
                    return None;
                }
                if instance
                    .process_generation
                    .is_some_and(|current| current != generation)
                {
                    instance.needs_reopen = true;
                }
                if !instance.needs_reopen || instance.reopening {
                    return None;
                }
                // In the same generation, failures may have led to the creation of plugin instances. It is recommended to retain the old wires until they are confirmed through the close operation.
                let previous = (instance.process_generation == Some(generation))
                    .then(|| instance.wire_id.clone());
                let wire = uuid::Uuid::new_v4().to_string();
                if previous.is_none() {
                    instance.wire_id = wire.clone();
                    instance.process_generation = Some(generation);
                }
                instance.needs_reopen = false;
                instance.reopening = true;
                Some((
                    identity.clone(),
                    wire,
                    previous,
                    instance.scope.clone(),
                    instance.state.clone(),
                ))
            })
            .collect::<Vec<_>>(),
        Err(_) => return,
    };
    for (identity, wire, previous, scope, mut state) in reopening {
        let shared = Arc::clone(shared);
        let executor = shared.executor.clone();
        tokio::spawn(async move {
            let _ = executor
                .run(move |token| async move {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    // Share the gate with “close” and development overload; the instance may have been closed during the waiting period. Please recheck before sending it.
                    let result = async {
                        let _gate = tokio::select! {
                            _ = token.cancelled() => return Err(AppError::cancelled("插件视图恢复已取消")),
                            result = tokio::time::timeout_at(deadline.into(), shared.dev.gate.lock()) => {
                                result.map_err(|_| AppError::timeout("插件视图恢复"))?
                            }
                        };
                        if let Some(previous) = &previous {
                            ensure_binding(&shared, &identity, generation, previous)?;
                            let closed = shared.process.call(
                                &identity.plugin, generation, "view.close",
                                json!({"instance": previous}), deadline, token.child_token(),
                            ).await?;
                            let saved = parse_state(&closed)?;
                            let mut instances = shared.instances.lock()
                                .map_err(|_| AppError::infrastructure("插件实例锁不可用"))?;
                            let instance = instances.get_mut(&identity)
                                .filter(|instance| instance.wire_id == *previous && instance.process_generation == Some(generation))
                                .ok_or_else(stale)?;
                            if let Some(saved) = saved {
                                instance.state = Some(saved.clone());
                                state = Some(saved);
                            }
                            instance.wire_id = wire.clone();
                        } else {
                            ensure_binding(&shared, &identity, generation, &wire)?;
                        }
                        let observer = view_response_observer(
                            Arc::clone(&shared), identity.clone(), generation, wire.clone(), "view.open",
                        );
                        let response = shared.process.call_observed(
                            &identity.plugin, generation, "view.open",
                            open_params(&identity, &wire, scope, state), deadline, token, observer,
                        ).await?;
                        ensure_binding(&shared, &identity, generation, &wire)?;
                        Ok::<_, AppError>(response)
                    }.await;
                    match result {
                        Ok(_) => {
                            ensure_binding(&shared, &identity, generation, &wire)?;
                            if let Ok(mut instances) = shared.instances.lock()
                                && let Some(instance) = instances.get_mut(&identity).filter(|instance| instance.wire_id == wire)
                            {
                                instance.reopening = false;
                            }
                            let _ = shared.events.send(PluginRuntimeEvent::ViewReopened {
                                identity: identity.clone(),
                                process_generation: generation,
                            });
                        }
                        Err(error) => {
                            if let Ok(mut instances) = shared.instances.lock()
                                && let Some(instance) = instances
                                    .get_mut(&identity)
                                    .filter(|instance| (instance.wire_id == wire || previous.as_ref().is_some_and(|old| &instance.wire_id == old)) && instance.process_generation == Some(generation))
                            {
                                // Whether the close or open operation fails, the wire still exists and can be reclaimed later. Continue the process by closing or retrying the operation.
                                instance.needs_reopen = true;
                                instance.reopening = false;
                                let _ = shared.events.send(PluginRuntimeEvent::ViewReopenFailed {
                                    identity: identity.clone(),
                                    process_generation: generation,
                                    message: error.public_message().into(),
                                });
                            }
                            return Err(error);
                        }
                    }
                    Ok(())
                })
                .await;
        });
    }
}

/// Only returns an empty object when there is no initial value in the view. Resource lock errors must be passed to the caller.
fn initial_view_data(shared: &Shared, identity: &PluginViewIdentity) -> AppResult<Value> {
    let prepared = dev::prepared_plugin(shared, &identity.plugin)?;
    Ok(prepared
        .native_views
        .get(&identity.view)
        .and_then(|view| view.get("data"))
        .cloned()
        .unwrap_or_else(|| json!({})))
}

/// First, merge the data on the replicas and limit the total amount of data. Then, perform atomic replacements to ensure that no updates exceed the allowed limit, thereby avoiding contamination of the authoritative cache.
fn apply_data_patch(
    shared: &Shared,
    identity: &PluginViewIdentity,
    generation: u64,
    wire: &str,
    patch: &Value,
) -> AppResult<()> {
    if json_size(patch).is_none_or(|size| size > MAX_VIEW_PATCH_BYTES) {
        return Err(AppError::invalid("插件视图补丁过大"));
    }
    let mut instances = shared
        .instances
        .lock()
        .map_err(|_| AppError::infrastructure("插件实例锁不可用"))?;
    let instance = instances
        .get_mut(identity)
        .filter(|instance| {
            instance.process_generation == Some(generation) && instance.wire_id == wire
        })
        .ok_or_else(stale)?;
    let mut updated = instance.data.clone();
    merge_data_patch(&mut updated, patch);
    if json_size(&updated).is_none_or(|size| size > MAX_VIEW_BYTES) {
        return Err(AppError::invalid("插件视图数据过大"));
    }
    let revision = instance
        .data_revision
        .checked_add(1)
        .ok_or_else(|| AppError::conflict("插件视图修订号耗尽"))?;
    instance.data = updated;
    instance.data_revision = revision;
    let _ = shared.events.send(PluginRuntimeEvent::ViewUpdate {
        identity: identity.clone(),
        process_generation: generation,
        revision,
        patch: patch.clone(),
    });
    Ok(())
}

/// In RFC 7386, the null value of the object key is removed, and all other non-object values replace the entire target.
fn merge_data_patch(target: &mut Value, patch: &Value) {
    if let Value::Object(patch) = patch {
        if !target.is_object() {
            *target = json!({});
        }
        if let Value::Object(target) = target {
            for (key, value) in patch {
                if value.is_null() {
                    target.remove(key);
                } else {
                    merge_data_patch(target.entry(key.clone()).or_insert(Value::Null), value);
                }
            }
        }
    } else {
        *target = patch.clone();
    }
}

/// The application-layer wire instances are separated from the publicly accessible instances, thereby preventing the reuse of existing business IDs to receive old messages after the system is shut down.
fn binding(shared: &Shared, identity: &PluginViewIdentity) -> AppResult<(u64, String)> {
    let instances = shared
        .instances
        .lock()
        .map_err(|_| AppError::infrastructure("插件实例锁不可用"))?;
    let instance = instances.get(identity).ok_or_else(stale)?;
    Ok((
        instance.process_generation.ok_or_else(stale)?,
        instance.wire_id.clone(),
    ))
}

/// Each asynchronous notification triggers a recheck of the bindings, to prevent issues caused by closing, reopening, or crashes during the update process.
fn ensure_binding(
    shared: &Shared,
    identity: &PluginViewIdentity,
    generation: u64,
    wire: &str,
) -> AppResult<()> {
    let (current, current_wire) = binding(shared, identity)?;
    if current != generation || current_wire != wire {
        return Err(stale());
    }
    Ok(())
}

/// After a crash, the instance becomes unbound from any processes it was connected to. Deleting objects within the same lock can prevent concurrent restarts and reopened closed views.
fn finish_disconnected_view_close(
    shared: &Shared,
    identity: &PluginViewIdentity,
) -> AppResult<Option<Option<PluginViewSavedState>>> {
    let saved = {
        let mut instances = shared
            .instances
            .lock()
            .map_err(|_| AppError::infrastructure("插件实例锁不可用"))?;
        let instance = instances.get(identity).ok_or_else(stale)?;
        if instance.process_generation.is_some() {
            return Ok(None);
        }
        let saved = instance.state.clone();
        instances.remove(identity);
        saved
    };
    let _ = shared.events.send(PluginRuntimeEvent::ViewClosed {
        identity: identity.clone(),
        state: saved.clone(),
    });
    Ok(Some(saved))
}
/// After the receipt is closed or the timeout occurs, the original instance is removed and the confirmed status is released. Late messages cannot be matched again to re-open the instance.
fn finish_view_close(
    shared: &Shared,
    identity: &PluginViewIdentity,
    generation: u64,
    wire: &str,
    state: Option<PluginViewSavedState>,
) -> AppResult<Option<PluginViewSavedState>> {
    let final_state = {
        let mut instances = shared
            .instances
            .lock()
            .map_err(|_| AppError::infrastructure("插件实例锁不可用"))?;
        let instance = instances
            .get(identity)
            .filter(|instance| {
                instance.process_generation == Some(generation) && instance.wire_id == wire
            })
            .ok_or_else(stale)?;
        let saved = state.or_else(|| instance.state.clone());
        instances.remove(identity);
        saved
    };
    let _ = shared.events.send(PluginRuntimeEvent::ViewClosed {
        identity: identity.clone(),
        state: final_state.clone(),
    });
    Ok(final_state)
}

/// The status object is only replaced after confirming that the original instance is still alive, to prevent old snapshots from overwriting new drafts.
fn update_state(
    shared: &Shared,
    identity: &PluginViewIdentity,
    generation: u64,
    wire: &str,
    state: PluginViewSavedState,
) -> AppResult<()> {
    {
        let mut instances = shared
            .instances
            .lock()
            .map_err(|_| AppError::infrastructure("插件实例锁不可用"))?;
        let instance = instances
            .get_mut(identity)
            .filter(|instance| {
                instance.process_generation == Some(generation) && instance.wire_id == wire
            })
            .ok_or_else(stale)?;
        instance.state = Some(state.clone());
    }
    let _ = shared.events.send(PluginRuntimeEvent::ViewState {
        identity: identity.clone(),
        state,
    });
    Ok(())
}

/// The plugin response must follow a single protocol format. The maximum number of patches cannot be determined solely based on the number of transmission frames.
fn validate_view_result(method: &str, value: &Value) -> AppResult<()> {
    let patch = match method {
        "view.open" => {
            serde_json::from_value::<ViewOpenResult>(value.clone())
                .map_err(|_| AppError::invalid("插件视图打开回复"))?
                .data
        }
        "view.action" => {
            serde_json::from_value::<ViewActionResult>(value.clone())
                .map_err(|_| AppError::invalid("插件视图动作回复"))?
                .patch
        }
        "view.fetch" => {
            serde_json::from_value::<ViewFetchResult>(value.clone())
                .map_err(|_| AppError::invalid("插件视图分页回复"))?;
            None
        }
        _ => return Err(AppError::invalid("插件视图调用方法")),
    };
    if patch
        .as_ref()
        .is_some_and(|patch| json_size(patch).is_none_or(|size| size > MAX_VIEW_PATCH_BYTES))
    {
        return Err(AppError::invalid("插件视图补丁过大"));
    }
    Ok(())
}

/// The optional status information is provided in pairs according to the protocol. An empty response cannot be used to create a new status.
fn parse_state(value: &Value) -> AppResult<Option<PluginViewSavedState>> {
    let object = value
        .as_object()
        .ok_or_else(|| AppError::invalid("插件状态回复"))?;
    match (object.get("state_version"), object.get("state")) {
        (None, None) => Ok(None),
        (Some(version), Some(state)) => {
            let version = version
                .as_u64()
                .and_then(|version| u32::try_from(version).ok())
                .ok_or_else(|| AppError::invalid("插件状态版本"))?;
            let saved = PluginViewSavedState {
                state_version: version,
                state: state.clone(),
            };
            validate_state(&saved)?;
            Ok(Some(saved))
        }
        _ => Err(AppError::invalid("插件状态字段不完整")),
    }
}

/// The size of the state is limited by the protocol specifications. It’s not possible to rely on the interface layer to detect overflow situations only during recovery processes.
fn validate_state(state: &PluginViewSavedState) -> AppResult<()> {
    if json_size(&state.state).is_none_or(|size| size > MAX_VIEW_STATE_BYTES) {
        return Err(AppError::invalid("插件视图状态过大"));
    }
    Ok(())
}

/// The status only includes the JSON defined by the plugin. The version is stored by the host and verified before restoration.
fn open_params(
    identity: &PluginViewIdentity,
    wire: &str,
    scope: Value,
    state: Option<PluginViewSavedState>,
) -> Value {
    let mut params = json!({"view":identity.view,"instance":wire,"scope":scope});
    if let Some(state) = state {
        params["state"] = state.state;
    }
    params
}

/// Serialization failed. The data is rejected as being unreliable. Size constraints cannot be bypassed.
fn json_size(value: &Value) -> Option<usize> {
    serde_json::to_vec(value).ok().map(|bytes| bytes.len())
}

/// Only return fixed protocol messages to avoid disclosing the host path and credentials to plugins.
fn host_error(code: i32, message: &'static str) -> PluginHostError {
    PluginHostError {
        code,
        message: message.into(),
    }
}

/// Changes in the generation of instances are explicit conflicts, and cannot be rolled back to the current active view.
fn stale() -> AppError {
    AppError::conflict("插件视图实例已失效")
}
