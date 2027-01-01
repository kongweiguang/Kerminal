//! Native views depend only on application ports; desktop connects the UI async contract to the sole runtime service and Vault here.
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Instant,
};

use kerminal_application::{
    AppError, AppResult,
    plugin_ports::{
        PluginProcessPort, PluginRuntime, PluginRuntimeEvent, PluginViewIdentity,
        PluginViewSavedState,
    },
    plugin_runtime::PluginRuntimeService,
    plugin_settings::PluginSecretRepository,
};
use kerminal_domain::plugins::{PluginId, PluginRuntimeState};
use kerminal_ui::plugins::external::runtime::{
    AsyncViewRuntime, RuntimeEvent, RuntimeEventFuture, RuntimeFuture, RuntimeReply,
    RuntimeRequest, RuntimeSubscription,
};
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

/// UI factories share the same adapter; instances exchange only messages carrying full identity.
pub struct DesktopViewRuntime {
    runtime: Arc<PluginRuntimeService>,
    process: Arc<dyn PluginProcessPort>,
    secrets: Arc<dyn PluginSecretRepository>,
    revisions: Arc<Mutex<BTreeMap<PluginViewIdentity, u64>>>,
}

impl DesktopViewRuntime {
    /// All owners are injected by the composition root; adapters create no process, thread pool, or storage root.
    pub fn new(
        runtime: Arc<PluginRuntimeService>,
        process: Arc<dyn PluginProcessPort>,
        secrets: Arc<dyn PluginSecretRepository>,
    ) -> Self {
        Self {
            runtime,
            process,
            secrets,
            revisions: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }
}

/// Static and Oneshot plugins use generation zero to mean no resident process; an unready Sidecar cannot be treated as ready.
///
/// @author kongweiguang
fn generation(
    process: &dyn PluginProcessPort,
    runtime: &dyn PluginRuntime,
    plugin: &PluginId,
) -> AppResult<u64> {
    if matches!(
        runtime.prepared_plugin(plugin)?.package.manifest.runtime,
        kerminal_plugin_protocol::PluginRuntime::None { .. }
            | kerminal_plugin_protocol::PluginRuntime::Oneshot { .. }
    ) {
        return Ok(0);
    }
    match process.state(plugin)? {
        PluginRuntimeState::Ready { generation } => Ok(generation),
        _ => Err(AppError::conflict("插件进程尚未就绪")),
    }
}

/// Uniformly parse the optional persisted recovery state in `view.open` requests; never supply only the version or only the state body.
///
/// @author kongweiguang
fn parse_open_saved_state(params: &Value) -> AppResult<Option<PluginViewSavedState>> {
    match (params.get("state_version"), params.get("state")) {
        (Some(version), Some(state)) => Ok(Some(PluginViewSavedState {
            state_version: version
                .as_u64()
                .and_then(|version| version.try_into().ok())
                .ok_or_else(|| AppError::invalid("插件视图状态版本"))?,
            state: state.clone(),
        })),
        (None, None) => Ok(None),
        _ => Err(AppError::invalid("插件视图恢复状态不完整")),
    }
}

impl AsyncViewRuntime for DesktopViewRuntime {
    /// Retrying a specified instance reuses the application-layer registered identity and the same deadline; never replays prior actions.
    fn retry_reopen(
        &self,
        identity: PluginViewIdentity,
        deadline: Instant,
        cancellation: CancellationToken,
    ) -> RuntimeFuture<u64> {
        let runtime = self.runtime.clone();
        Box::pin(async move { runtime.retry_reopen(identity, deadline, cancellation).await })
    }

    /// Explicit retry after an initial open failure goes through `retry_open`, clearing the supervisor failure state before re-handshaking to open the view.
    ///
    /// @author kongweiguang
    fn retry_open(&self, request: RuntimeRequest) -> RuntimeFuture<RuntimeReply> {
        let runtime = self.runtime.clone();
        let process = self.process.clone();
        Box::pin(async move {
            if request.method != "view.open" {
                return Err(AppError::invalid("插件视图重试方法无效"));
            }
            let saved = parse_open_saved_state(&request.params)?;
            let identity = request.identity;
            let value = runtime
                .retry_open(
                    identity.clone(),
                    request
                        .params
                        .get("scope")
                        .cloned()
                        .unwrap_or_else(|| json!({})),
                    saved,
                    request.deadline,
                    request.cancellation,
                )
                .await?;
            Ok(RuntimeReply {
                process_generation: generation(
                    process.as_ref(),
                    runtime.as_ref(),
                    &identity.plugin,
                )?,
                value,
            })
        })
    }

    /// New views use resources already confirmed after dev reload and do not revisit the plugin directory.
    fn prepared_plugin(
        &self,
        plugin: &PluginId,
    ) -> AppResult<Option<Arc<kerminal_application::plugin_ports::PreparedPlugin>>> {
        self.runtime.prepared_plugin(plugin).map(Some)
    }

    /// Explicitly map lifecycle methods so arbitrary UI methods cannot bypass application-layer instance and permission gates.
    fn request(&self, request: RuntimeRequest) -> RuntimeFuture<RuntimeReply> {
        let runtime = self.runtime.clone();
        let process = self.process.clone();
        Box::pin(async move {
            let closing = request.method == "view.close";
            let expected_generation = request.process_generation;
            if !closing
                && let Some(expected) = expected_generation
                && generation(process.as_ref(), runtime.as_ref(), &request.identity.plugin)?
                    != expected
            {
                return Err(AppError::conflict("插件进程代次已改变"));
            }
            let identity = request.identity;
            let value = match request.method.as_str() {
                "view.open" => {
                    let saved = parse_open_saved_state(&request.params)?;
                    runtime
                        .open(
                            identity.clone(),
                            request
                                .params
                                .get("scope")
                                .cloned()
                                .unwrap_or_else(|| json!({})),
                            saved,
                            request.deadline,
                            request.cancellation,
                        )
                        .await?
                }
                "view.action" | "view.fetch" => {
                    runtime
                        .invoke(
                            &identity,
                            &request.method,
                            request.params,
                            request.deadline,
                            request.cancellation,
                        )
                        .await?
                }
                "view.snapshot" => {
                    let saved = runtime
                        .snapshot(&identity, request.deadline, request.cancellation)
                        .await?;
                    json!({ "state_version": saved.state_version, "state": saved.state })
                }
                "view.close" => match runtime.close(&identity, request.deadline).await? {
                    Some(saved) => {
                        json!({ "state_version": saved.state_version, "state": saved.state })
                    }
                    None => json!({}),
                },
                _ => return Err(AppError::invalid("原生视图请求方法无效")),
            };
            Ok(RuntimeReply {
                // Close only confirms the instance is reclaimed; after a process crash there is no ready generation to query.
                process_generation: if closing {
                    expected_generation.unwrap_or(0)
                } else {
                    generation(process.as_ref(), runtime.as_ref(), &identity.plugin)?
                },
                value,
            })
        })
    }

    /// Show/hide neither destroys the process nor rebuilds the view; all parameters bind to the original instance.
    fn notify(&self, request: RuntimeRequest) -> RuntimeFuture<()> {
        let runtime = self.runtime.clone();
        Box::pin(async move {
            if request.method != "view.visibility" {
                return Err(AppError::invalid("原生视图通知方法无效"));
            }
            let visible = request
                .params
                .get("visible")
                .and_then(Value::as_bool)
                .ok_or_else(|| AppError::invalid("视图可见性"))?;
            let focused = request
                .params
                .get("focused")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            runtime
                .visibility(request.identity, visible, focused, request.deadline)
                .await
        })
    }

    /// Subscribe before opening the view so the first patch is not lost to async activation.
    fn subscribe(&self, identity: &PluginViewIdentity) -> AppResult<Box<dyn RuntimeSubscription>> {
        Ok(Box::new(DesktopViewSubscription {
            receiver: self.runtime.subscribe(),
            identity: identity.clone(),
            revisions: self.revisions.clone(),
        }))
    }

    /// Synchronous snapshots only access application memory and must not block waiting for processes while GPUI saves the workspace.
    fn cached_state(
        &self,
        identity: &PluginViewIdentity,
    ) -> AppResult<Option<PluginViewSavedState>> {
        self.runtime.cached_state(identity)
    }

    /// After the subscription falls behind, read authoritative application data; the UI still keeps uncommitted drafts in its own state.
    fn cached_data(&self, identity: &PluginViewIdentity) -> AppResult<Option<Value>> {
        let mut revisions = self
            .revisions
            .lock()
            .map_err(|_| AppError::infrastructure("插件视图修订锁不可用"))?;
        let snapshot = self.runtime.cached_data_snapshot(identity)?;
        if let Some(snapshot) = &snapshot {
            revisions
                .entry(identity.clone())
                .and_modify(|revision| *revision = (*revision).max(snapshot.revision))
                .or_insert(snapshot.revision);
        }
        Ok(snapshot.map(|snapshot| snapshot.data))
    }

    /// Native secret fields create only Vault references; plaintext never enters plugin data snapshots or RPC.
    fn store_secret(
        &self,
        identity: PluginViewIdentity,
        binding: String,
        secret: Zeroizing<String>,
        deadline: Instant,
        cancellation: CancellationToken,
    ) -> RuntimeFuture<String> {
        let secrets = self.secrets.clone();
        let runtime = self.runtime.clone();
        Box::pin(async move {
            runtime.prepared_plugin(&identity.plugin)?;
            tokio::time::timeout_at(
                deadline.into(),
                secrets.create_setting(&identity.plugin, &binding, secret, cancellation),
            )
            .await
            .map_err(|_| AppError::timeout("保存插件秘密"))?
        })
    }
}

struct DesktopViewSubscription {
    receiver: broadcast::Receiver<PluginRuntimeEvent>,
    identity: PluginViewIdentity,
    revisions: Arc<Mutex<BTreeMap<PluginViewIdentity, u64>>>,
}

impl Drop for DesktopViewSubscription {
    /// Release the revision cursor when the owning instance ends, so repeated tab open/close does not accumulate identity entries.
    fn drop(&mut self) {
        if let Ok(mut revisions) = self.revisions.lock() {
            revisions.remove(&self.identity);
        }
    }
}

impl RuntimeSubscription for DesktopViewSubscription {
    /// Each instance consumes its own events; cancellation and sender closure end the wait separately without borrowing the currently selected Tab.
    fn recv(&mut self, cancellation: CancellationToken) -> RuntimeEventFuture<'_> {
        Box::pin(async move {
            loop {
                let received = tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => return Err(AppError::cancelled("插件视图订阅已取消")),
                    received = self.receiver.recv() => received,
                };
                match received {
                    Ok(PluginRuntimeEvent::ViewUpdate {
                        identity,
                        process_generation,
                        revision,
                        patch,
                    }) if identity == self.identity => {
                        let mut revisions = self
                            .revisions
                            .lock()
                            .map_err(|_| AppError::infrastructure("插件视图修订锁不可用"))?;
                        let current = revisions.entry(identity.clone()).or_default();
                        if revision <= *current {
                            continue;
                        }
                        *current = revision;
                        return Ok(Some(RuntimeEvent::ViewUpdate {
                            identity,
                            process_generation,
                            patch,
                        }));
                    }
                    Ok(PluginRuntimeEvent::ViewState { identity, state })
                        if identity == self.identity =>
                    {
                        return Ok(Some(RuntimeEvent::ViewState { identity, state }));
                    }
                    Ok(PluginRuntimeEvent::ProcessState { plugin, state })
                        if plugin == self.identity.plugin =>
                    {
                        return Ok(Some(RuntimeEvent::ProcessState { plugin, state }));
                    }
                    Ok(PluginRuntimeEvent::ResourcesReloaded { plugin, prepared })
                        if plugin == self.identity.plugin =>
                    {
                        return Ok(Some(RuntimeEvent::ResourcesReloaded { plugin, prepared }));
                    }
                    Ok(PluginRuntimeEvent::ViewReopened {
                        identity,
                        process_generation,
                    }) if identity == self.identity => {
                        return Ok(Some(RuntimeEvent::ViewReopened {
                            identity,
                            process_generation,
                        }));
                    }
                    Ok(PluginRuntimeEvent::ViewReopenFailed {
                        identity,
                        process_generation,
                        message,
                    }) if identity == self.identity => {
                        return Ok(Some(RuntimeEvent::ViewReopenFailed {
                            identity,
                            process_generation,
                            message,
                        }));
                    }
                    Ok(PluginRuntimeEvent::ResourcesReloadFailed { plugin, message })
                        if plugin == self.identity.plugin =>
                    {
                        return Ok(Some(RuntimeEvent::ResourcesReloadFailed {
                            plugin,
                            message,
                        }));
                    }
                    Ok(PluginRuntimeEvent::Progress {
                        plugin,
                        generation,
                        params,
                    }) if plugin == self.identity.plugin => {
                        return Ok(Some(RuntimeEvent::Progress {
                            identity: self.identity.clone(),
                            process_generation: generation,
                            token: params
                                .get("token")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .into(),
                            message: params
                                .get("message")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            percent: params.get("percent").and_then(Value::as_f64),
                        }));
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        return Ok(Some(RuntimeEvent::ResyncRequired { skipped }));
                    }
                    Err(broadcast::error::RecvError::Closed) => return Ok(None),
                }
            }
        })
    }
}
