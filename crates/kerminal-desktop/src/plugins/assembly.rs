//! Desktop composition of external plugins: frozen resources, persistent ports, and process owners connect to the same application executor here.
//! @author kongweiguang

use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use kerminal_application::{
    AppError, AppResult,
    connections::{
        host_types::{ExternalHostProvider, HostConfigurationCatalog, HostTypeProvider},
        management::HostManagementService,
    },
    executor::ApplicationTaskExecutor,
    external_contributions::PreparedPlugin,
    plugin_host_api::{PluginEventSubscriptions, PluginHostApiService},
    plugin_ports::PluginProcessPort,
    plugin_runtime::{PluginRuntimeDescriptor, PluginRuntimeService},
    plugin_settings::PluginSettingsService,
};
use kerminal_infrastructure::{
    configuration::ConfigurationStore,
    plugins::{
        process::{OneshotProcessSpec, PluginProcessSpec},
        supervisor::ProcessSupervisor,
    },
    vault::VaultStore,
};
use kerminal_plugin_protocol::{Activation, PluginRuntime as RuntimeKind};
use kerminal_ui::PluginUiBridge;
use serde_json::json;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::{
    dev_reload::DevPluginReloader,
    startup::{HOST_API, StartupPlugins, current_platform},
    view_runtime::DesktopViewRuntime,
};

/// Independent cleanup budget for temporary processes and Host API on construction failure.
const CONSTRUCTION_CLEANUP_BUDGET: Duration = Duration::from_secs(12);

/// Processes and subscription tasks must be held by the composition root until actually reclaimed and cannot be orphaned when the UI factory drops.
pub struct DesktopPlugins {
    pub runtime: Arc<PluginRuntimeService>,
    pub views: Arc<DesktopViewRuntime>,
    pub settings: PluginSettingsService,
    pub ui: Arc<PluginUiBridge>,
    pub events: Arc<PluginEventSubscriptions>,
    pub api: Arc<PluginHostApiService>,
    pub startup: Arc<StartupPlugins>,
    pub host_types: Arc<HostConfigurationCatalog>,
    pub vault: Arc<VaultStore>,
    /// Host providers are kept as candidate specs first and written to the shared config directory only before commit.
    host_provider_specs: Vec<(Arc<PreparedPlugin>, String)>,
    locale: String,
    process: Arc<dyn PluginProcessPort>,
    cancellation: CancellationToken,
    settings_task: Option<JoinHandle<AppResult<()>>>,
    reloader: Option<DevPluginReloader>,
}

impl DesktopPlugins {
    /// During the frozen composition phase, allow callers to inject full host ports via the builder (session, SSH, SFTP, port forwarding, browser, etc.).
    /// Auto-mount supervised process ports and the shared executor, and start the session cascade cleanup listener on plugin crash/stop.
    ///
    /// @author kongweiguang
    #[allow(clippy::too_many_arguments)]
    pub async fn new_with<F>(
        startup: Arc<StartupPlugins>,
        configuration: ConfigurationStore,
        vault: Arc<VaultStore>,
        hosts: HostManagementService,
        executor: ApplicationTaskExecutor,
        locale: String,
        theme: String,
        configure_api: F,
    ) -> AppResult<Self>
    where
        F: FnOnce(PluginHostApiService) -> PluginHostApiService,
    {
        let root = configuration.root().to_path_buf();
        let host_types = configuration.host_types().clone();
        let (sidecar_specs, oneshot_specs) = process_specs(&startup, &root, &locale, &theme)?;
        let process: Arc<dyn PluginProcessPort> = Arc::new(ProcessSupervisor::new_with_oneshot(
            sidecar_specs,
            oneshot_specs,
            executor.clone(),
        )?);
        let settings = PluginSettingsService::new(
            Arc::new(configuration.clone()),
            Arc::new(configuration),
            vault.clone(),
        );
        let ui = match PluginUiBridge::new() {
            Ok(ui) => ui,
            Err(error) => return fail_construction(error, &process, None).await,
        };
        let events = Arc::new(PluginEventSubscriptions::new(process.clone()));
        let api = match PluginHostApiService::new(
            startup.enabled.clone(),
            settings.clone(),
            Arc::new(hosts),
            ui.clone(),
            events.clone(),
        ) {
            Ok(api) => api,
            Err(error) => return fail_construction(error, &process, None).await,
        };
        let api = api
            .with_process_port(process.clone())
            .with_executor(executor.clone());
        let api = Arc::new(configure_api(api));
        let runtime = match PluginRuntimeService::new(
            startup
                .enabled
                .iter()
                .cloned()
                .map(PluginRuntimeDescriptor::from_prepared)
                .collect(),
            process.clone(),
            api.clone(),
            executor.clone(),
        ) {
            Ok(runtime) => runtime,
            Err(error) => return fail_construction(error, &process, Some(&api)).await,
        };
        // Only collect immutable specs; shared directory binding is deferred until the composition root confirms the whole candidate succeeds.
        let mut host_provider_specs = Vec::new();
        for plugin in &startup.enabled {
            for host in &plugin.package.manifest.contributes.host_types {
                host_provider_specs.push((plugin.clone(), host.id.clone()));
            }
        }
        let reloader =
            match DevPluginReloader::start(&startup, &root, runtime.clone(), executor.clone()) {
                Ok(reloader) => reloader,
                Err(error) => return fail_construction(error, &process, Some(&api)).await,
            };
        let views = Arc::new(DesktopViewRuntime::new(
            runtime.clone(),
            process.clone(),
            vault.clone(),
        ));
        let cancellation = CancellationToken::new();
        // Save success events pass only sanitized projections; plugins that are not running wait for the next activation to read settings.get.
        let mut changes = settings.subscribe();
        let worker_process = process.clone();
        let worker_runtime = runtime.clone();
        let worker_cancel = cancellation.clone();
        let worker_executor = executor.clone();
        let worker_settings = settings.clone();
        let worker_plugins = startup.enabled.clone();
        let settings_task = tokio::spawn(async move {
            worker_executor.run(move |shutdown| async move {
                loop {
                    let change = tokio::select! {
                        _ = worker_cancel.cancelled() => return Ok(()),
                        _ = shutdown.cancelled() => return Ok(()),
                        value = changes.recv() => value,
                    };
                    let updates = match change {
                        Ok(change) => vec![(change.plugin, change.snapshot.values)],
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return Ok(()),
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let mut updates = Vec::new();
                            for plugin in &worker_plugins {
                                let schema = plugin.package.manifest.contributes.settings.as_ref()
                                    .and_then(|declaration| plugin.package.configuration_schemas.get(&declaration.schema));
                                let Some(schema) = schema else { continue; };
                                match worker_settings.load(&plugin.id, schema, worker_cancel.clone()).await {
                                    Ok(snapshot) => updates.push((plugin.id.clone(), snapshot.values)),
                                    Err(error) => tracing::warn!(event = "PLUGIN_SETTINGS_REFRESH_FAILED", plugin = %plugin.id, code = error.public_code().as_str()),
                                }
                            }
                            updates
                        }
                    };
                    for (plugin, values) in updates {
                        // Disabled, pending-restart, or safe-mode plugins are not in the runtime table; NotFound is a normal skip and must never interrupt the global subscription loop.
                        match worker_runtime.process_generation(&plugin) {
                            Ok(Some(generation)) if generation > 0 => {
                                if let Err(error) = worker_process
                                    .notify(
                                        &plugin,
                                        generation,
                                        "settings.changed",
                                        json!({"settings": values}),
                                        Instant::now() + Duration::from_secs(5),
                                    )
                                    .await
                                {
                                    tracing::warn!(event = "PLUGIN_SETTINGS_NOTIFY_FAILED", plugin = %plugin, code = error.public_code().as_str());
                                }
                            }
                            Ok(_) => {}
                            Err(error)
                                if error.public_code()
                                    == kerminal_application::PublicErrorCode::NotFound => {}
                            Err(error) => {
                                tracing::warn!(event = "PLUGIN_SETTINGS_LOOKUP_FAILED", plugin = %plugin, code = error.public_code().as_str());
                            }
                        }
                    }
                }
            }).await
        });
        // Listeners go after all fallible steps; earlier failures only reclaim process/API and never miss background tasks.
        api.start_process_cleanup_monitor();
        Ok(Self {
            runtime,
            views,
            settings,
            ui,
            events,
            api,
            startup,
            host_types,
            vault,
            host_provider_specs,
            locale,
            process,
            cancellation,
            settings_task: Some(settings_task),
            reloader,
        })
    }

    /// Return the shared supervised process port handle for explicit runtime process checks by composition root components such as installers.
    ///
    /// @author kongweiguang
    pub fn process_port(&self) -> Arc<dyn PluginProcessPort> {
        self.process.clone()
    }

    /// Build and precheck all host providers before writing to the shared directory; a candidate failure leaves no bound providers behind.
    ///
    /// @author kongweiguang
    pub fn bind_host_providers(&self) -> AppResult<()> {
        let providers = self
            .host_provider_specs
            .iter()
            .map(|(plugin, local_type)| {
                let provider = ExternalHostProvider::new(
                    plugin.clone(),
                    Arc::downgrade(&self.runtime),
                    local_type.clone(),
                    self.locale.clone(),
                    self.vault.clone(),
                )?;
                let type_id = format!("{}/{}", plugin.id.as_str(), local_type);
                Ok((
                    plugin.id.as_str().to_owned(),
                    type_id,
                    Arc::new(provider) as Arc<dyn HostTypeProvider>,
                ))
            })
            .collect::<AppResult<Vec<_>>>()?;
        // Check all identities and duplicates uniformly first so deterministic failures occur before any shared writes.
        for (provider_id, type_id, _) in &providers {
            if self.host_types.get(provider_id, type_id).is_none() {
                return Err(AppError::not_found("主机类型未注册"));
            }
            if self
                .host_types
                .runtime_provider(provider_id, type_id)?
                .is_some()
            {
                return Err(AppError::conflict("主机运行提供方重复注册"));
            }
        }
        for (provider_id, type_id, provider) in providers {
            self.host_types
                .bind_runtime_provider(&provider_id, &type_id, provider)?;
        }
        Ok(())
    }

    /// Processes declared startup launch after all host services are available; after all attempts return the first failure,
    /// so the caller reclaims the candidate runtime instead of mistakenly committing a failed plugin as a healthy first frame.
    ///
    /// @author kongweiguang
    pub async fn activate_startup(&self) -> AppResult<()> {
        let mut first_error = None;
        for plugin in &self.startup.enabled {
            if matches!(
                plugin.package.manifest.runtime,
                RuntimeKind::Sidecar {
                    activation: Activation::Startup,
                    ..
                }
            ) && let Err(error) = self
                .runtime
                .activate_plugin(plugin.id.clone(), Instant::now() + Duration::from_secs(10))
                .await
            {
                tracing::warn!(event = "PLUGIN_STARTUP_FAILED", plugin = %plugin.id, code = error.public_code().as_str());
                first_error.get_or_insert(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Share the absolute deadline with desktop; keep the owner for exit retry while tasks, processes, or plugin background sessions are unreclaimed.
    ///
    /// Cancel the background process state cleanup listener before shutdown to avoid the `process.shutdown_until` broadcast starting an independent 5-second background cleanup coroutine,
    /// and then let `cleanup_all_plugin_sessions_until` reclaim all plugin sessions and port forwarding uniformly against the same shared `deadline`.
    ///
    /// @author kongweiguang
    pub async fn shutdown_until(&mut self, deadline: Instant) -> AppResult<()> {
        self.cancellation.cancel();
        let mut first_error = None;
        if let Some(reloader) = self.reloader.as_mut() {
            match reloader.shutdown_until(deadline).await {
                Ok(()) => self.reloader = None,
                Err(error) => first_error = Some(error),
            }
        }
        // Stop the background process state cleanup listener first to avoid the process.shutdown_until broadcast triggering an independent 5-second background cleanup race.
        self.api.cancel_process_cleanup_monitor();
        // Listener failure must still pass the same deadline to the process supervisor and plugin background sessions; resource reclamation cannot be skipped.
        if let Err(error) = self.process.shutdown_until(deadline).await {
            first_error.get_or_insert(error);
        }
        if let Err(error) = self
            .api
            .cleanup_all_plugin_sessions_until(deadline.into())
            .await
        {
            first_error.get_or_insert(error);
        }
        if let Some(task) = self.settings_task.as_mut() {
            match tokio::time::timeout_at(deadline.into(), task).await {
                Ok(result) => {
                    self.settings_task = None;
                    let result = result
                        .map_err(|source| {
                            AppError::infrastructure_with_source("插件设置订阅异常退出", source)
                        })
                        .and_then(|result| result);
                    if let Err(error) = result {
                        first_error.get_or_insert(error);
                    }
                }
                Err(_) => {
                    first_error.get_or_insert(AppError::timeout("插件设置订阅退出"));
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

/// On construction failure, explicitly reclaim created processes and Host API, preserving the original error code for the caller's built-in fallback.
///
/// @author kongweiguang
async fn fail_construction<T>(
    error: AppError,
    process: &Arc<dyn PluginProcessPort>,
    api: Option<&Arc<PluginHostApiService>>,
) -> AppResult<T> {
    let deadline = Instant::now() + CONSTRUCTION_CLEANUP_BUDGET;
    if let Some(api) = api {
        api.cancel_process_cleanup_monitor();
    }
    if let Err(cleanup) = process.shutdown_until(deadline).await {
        tracing::warn!(
            event = "PLUGIN_STARTUP_CLEANUP_FAILED",
            code = cleanup.public_code().as_str(),
        );
    }
    if let Some(api) = api
        && let Err(cleanup) = api.cleanup_all_plugin_sessions_until(deadline.into()).await
    {
        tracing::warn!(
            event = "PLUGIN_STARTUP_CLEANUP_FAILED",
            code = cleanup.public_code().as_str(),
        );
    }
    Err(error)
}

/// Resolve only the entry within the locked version; neither Sidecar nor Oneshot unexpectedly falls back to PATH or a program for another platform.
///
/// @author kongweiguang
fn process_specs(
    startup: &StartupPlugins,
    root: &Path,
    locale: &str,
    theme: &str,
) -> AppResult<(Vec<PluginProcessSpec>, Vec<OneshotProcessSpec>)> {
    let platform = current_platform()?;
    let mut sidecar_specs = Vec::new();
    let mut oneshot_specs = Vec::new();
    for plugin in &startup.enabled {
        let build_spec = |main: &std::collections::BTreeMap<
            kerminal_plugin_protocol::Platform,
            String,
        >|
         -> AppResult<PluginProcessSpec> {
            let executable = plugin.directory.join(
                main.get(&platform)
                    .ok_or_else(|| AppError::unsupported("插件没有当前平台程序"))?,
            );
            Ok(PluginProcessSpec {
                id: plugin.id.clone(),
                version: plugin.version.clone(),
                executable,
                arguments: Vec::new(),
                data_directory: root.join("plugins/data").join(plugin.id.as_str()),
                log_directory: root.join("plugins/logs"),
                locale: locale.into(),
                theme: theme.into(),
                host_api: HOST_API.into(),
            })
        };
        match &plugin.package.manifest.runtime {
            RuntimeKind::None { .. } => continue,
            RuntimeKind::Sidecar { main, .. } => {
                sidecar_specs.push(build_spec(main)?);
            }
            RuntimeKind::Oneshot {
                main, timeout_ms, ..
            } => {
                oneshot_specs.push(OneshotProcessSpec {
                    process: build_spec(main)?,
                    timeout: Some(Duration::from_millis(
                        timeout_ms.unwrap_or(kerminal_plugin_protocol::DEFAULT_ONESHOT_TIMEOUT_MS),
                    )),
                });
            }
        }
    }
    Ok((sidecar_specs, oneshot_specs))
}
