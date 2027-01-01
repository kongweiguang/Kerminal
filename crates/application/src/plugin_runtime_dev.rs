//! The development mode involves a targeted replacement of resources. During official operation, this entry will not be called, and the registrar will not be frozen again.
//! @author kongweiguang

use super::*;

/// It only covers the resources of those plugins that have been registered. The statement and permissions still refer to the immutable startup directory.
#[derive(Default)]
pub(super) struct DevRuntimeState {
    prepared: Mutex<BTreeMap<PluginId, Arc<PreparedPlugin>>>,
    active: Mutex<Option<PluginId>>,
    pub(super) gate: tokio::sync::Mutex<()>,
}

/// To restore listening normally, it is necessary to re-enable the exclusive mode for development purposes. This prevents the occurrence of two instances of view.open during the same ready frame.
pub(super) fn reloading(shared: &Shared, plugin: &PluginId) -> bool {
    shared
        .dev
        .active
        .lock()
        .map_or(true, |active| active.as_ref() == Some(plugin))
}

/// All resources share this memory entry for accessing data. In the future, any new views will also be able to obtain the development resources confirmed last time.
pub(super) fn prepared_plugin(
    shared: &Shared,
    plugin: &PluginId,
) -> AppResult<Arc<PreparedPlugin>> {
    let prepared = shared
        .dev
        .prepared
        .lock()
        .map_err(|_| AppError::infrastructure("开发插件资源锁不可用"))?;
    if let Some(prepared) = prepared.get(plugin) {
        return Ok(prepared.clone());
    }
    shared
        .plugins
        .get(plugin)
        .map(|descriptor| descriptor.prepared.clone())
        .ok_or_else(|| AppError::not_found("插件"))
}

/// RAII only releases the coordination marker. The owner of the submitted process is still held by the supervisor, waiting for actual reclaiming.
struct ReloadLease {
    shared: Arc<Shared>,
}

impl Drop for ReloadLease {
    /// Both failures and cancellations will result in a restart of the exclusive process. The next explicit reload or user retry will allow continued recovery.
    fn drop(&mut self) {
        self.shared
            .dev
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
}

impl PluginRuntimeService {
    /// Only explicit session calls are allowed; first, declare changes to be canceled, then cancel the old generation and wait for the target instances to open and confirm one by one.
    pub async fn dev_reload(
        &self,
        prepared: Arc<PreparedPlugin>,
        deadline: Instant,
        cancellation: CancellationToken,
    ) -> AppResult<u64> {
        let original = self
            .shared
            .plugins
            .get(&prepared.id)
            .ok_or_else(|| AppError::not_found("开发插件"))?;
        validate_contract(&original.prepared, &prepared)?;
        let shared = self.shared.clone();
        self.shared
            .executor
            .run_cancellable(cancellation, move |token| async move {
                let _gate = tokio::select! {
                    biased;
                    _ = token.cancelled() => return Err(AppError::cancelled("开发插件重载已取消")),
                    result = tokio::time::timeout_at(deadline.into(), shared.dev.gate.lock()) => {
                        result.map_err(|_| AppError::timeout("开发插件重载"))?
                    }
                };
                *shared
                    .dev
                    .active
                    .lock()
                    .map_err(|_| AppError::infrastructure("开发插件重载锁不可用"))? =
                    Some(prepared.id.clone());
                let _lease = ReloadLease {
                    shared: shared.clone(),
                };
                let result = reload(&shared, prepared.clone(), deadline, token).await;
                if let Err(error) = &result {
                    let _ = shared
                        .events
                        .send(PluginRuntimeEvent::ResourcesReloadFailed {
                            plugin: prepared.id.clone(),
                            message: error.public_message().into(),
                        });
                }
                result
            })
            .await
    }
}

/// The application layer continues to enforce the frozen boundaries, preventing other parties from bypassing the desktop-level verification processes and replacing the authorized credentials or codec settings.
fn validate_contract(original: &PreparedPlugin, prepared: &PreparedPlugin) -> AppResult<()> {
    if original.id != prepared.id
        || original.version != prepared.version
        || original.package.manifest != prepared.package.manifest
        || original.package.configuration_schemas != prepared.package.configuration_schemas
        || original.localizations != prepared.localizations
    {
        return Err(AppError::conflict(
            "插件清单、配置或贡献已改变，请重新启动开发会话",
        ));
    }
    Ok(())
}

/// The old wire is removed within the synchronization lock. All subsequent waiting processes occur outside of the lock. The instance can be removed at any time if it becomes disconnected.
async fn reload(
    shared: &Arc<Shared>,
    prepared: Arc<PreparedPlugin>,
    deadline: Instant,
    cancellation: CancellationToken,
) -> AppResult<u64> {
    if cancellation.is_cancelled() {
        return Err(AppError::cancelled("开发插件重载已取消"));
    }
    if Instant::now() >= deadline {
        return Err(AppError::timeout("开发插件重载"));
    }
    ensure_listener(shared);
    let reopening = {
        let mut instances = shared
            .instances
            .lock()
            .map_err(|_| AppError::infrastructure("插件实例锁不可用"))?;
        if instances.iter().any(|(identity, instance)| {
            identity.plugin == prepared.id && instance.data_revision == u64::MAX
        }) {
            return Err(AppError::conflict("插件视图修订号已用尽"));
        }
        // The "open" variable also takes its initial values based on instance locks and resource locks. The same lock order helps to avoid deadlocks, and ensures that resource replacement and binding operations are executed together.
        shared
            .dev
            .prepared
            .lock()
            .map_err(|_| AppError::infrastructure("开发插件资源锁不可用"))?
            .insert(prepared.id.clone(), prepared.clone());
        let mut reopening = Vec::new();
        for (identity, instance) in instances
            .iter_mut()
            .filter(|(identity, _)| identity.plugin == prepared.id)
        {
            instance.wire_id = uuid::Uuid::new_v4().to_string();
            instance.process_generation = None;
            instance.needs_reopen = true;
            instance.reopening = false;
            // Restore service data to the initial value of the new resource. If the persistent state has been confirmed, please provide view.open. Draft files that have not been submitted locally will be retained by the renderer.
            instance.data = prepared
                .native_views
                .get(&identity.view)
                .and_then(|view| view.get("data"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            instance.data_revision += 1;
            reopening.push((identity.clone(), instance.wire_id.clone()));
        }
        reopening
    };
    let _ = shared.events.send(PluginRuntimeEvent::ResourcesReloaded {
        plugin: prepared.id.clone(),
        prepared: prepared.clone(),
    });
    // Restart: First, reclaim the old process tree, and then engage with the new processes. The interrupted processes must retain their supervisor owners; they cannot be discarded and left waiting for a future opportunity.
    let generation = if matches!(prepared.package.manifest.runtime, RuntimeKind::None { .. }) {
        0
    } else {
        shared.process.restart(&prepared.id, deadline).await?
    };
    let mut first_error = None;
    for (identity, wire) in reopening {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("开发插件重载已取消"));
        }
        if let Err(error) = reopen(
            shared,
            identity,
            wire,
            generation,
            deadline,
            cancellation.clone(),
        )
        .await
        {
            first_error.get_or_insert(error);
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(generation),
    }
}

/// Before reopening each view, ensure that the host instance is still alive. After closing, no new data will be created to overwrite outdated requests.
async fn reopen(
    shared: &Arc<Shared>,
    identity: PluginViewIdentity,
    wire: String,
    generation: u64,
    deadline: Instant,
    cancellation: CancellationToken,
) -> AppResult<()> {
    let opening = {
        let mut instances = shared
            .instances
            .lock()
            .map_err(|_| AppError::infrastructure("插件实例锁不可用"))?;
        let Some(instance) = instances
            .get_mut(&identity)
            .filter(|instance| instance.wire_id == wire)
        else {
            return Ok(());
        };
        instance.process_generation = Some(generation);
        instance.needs_reopen = false;
        (instance.scope.clone(), instance.state.clone())
    };
    let result = if declarative(shared, &identity.plugin) {
        let data = prepared_plugin(shared, &identity.plugin)?
            .native_views
            .get(&identity.view)
            .and_then(|view| view.get("data"))
            .cloned()
            .unwrap_or_else(|| json!({}));
        apply_data_patch(shared, &identity, generation, &wire, &data)
    } else {
        shared
            .process
            .call_observed(
                &identity.plugin,
                generation,
                "view.open",
                open_params(&identity, &wire, opening.0, opening.1),
                deadline,
                cancellation,
                view_response_observer(
                    shared.clone(),
                    identity.clone(),
                    generation,
                    wire.clone(),
                    "view.open",
                ),
            )
            .await
            .map(|_| ())
    };
    match result {
        Ok(()) => {
            // Closing may be completed during the RPC waiting period. The missing instances indicate that the view has been terminated; they should not be restored.
            if ensure_binding(shared, &identity, generation, &wire).is_ok() {
                let _ = shared.events.send(PluginRuntimeEvent::ViewReopened {
                    identity,
                    process_generation: generation,
                });
            }
            Ok(())
        }
        Err(error) => {
            let mut instances = shared
                .instances
                .lock()
                .map_err(|_| AppError::infrastructure("插件实例锁不可用"))?;
            if let Some(instance) = instances
                .get_mut(&identity)
                .filter(|instance| instance.wire_id == wire)
            {
                // The failure of view.open in the same generation does not mean that the plugin side has not created any instances. The binding remains retained for future closure or retry operations to reclaim resources.
                instance.needs_reopen = true;
            } else {
                // The cancellation receipts received from canceled instances do not restore the objects, so other views are not prevented from completing the reload process.
                return Ok(());
            }
            Err(error)
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/plugin_runtime_dev.rs"]
mod tests;
