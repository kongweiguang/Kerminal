//! 外部插件的桌面组合：冻结资源、持久端口与进程 owner 在这里接到同一应用执行器。
//! @author kongweiguang

use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use kerminal_application::{
    AppError, AppResult,
    connections::{
        host_types::{ExternalHostProvider, HostConfigurationCatalog},
        management::HostManagementService,
    },
    executor::ApplicationTaskExecutor,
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

/// 进程与订阅任务必须由组合根持有到实际回收，不能随着 UI 工厂被释放而脱管。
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
    process: Arc<dyn PluginProcessPort>,
    cancellation: CancellationToken,
    settings_task: Option<JoinHandle<AppResult<()>>>,
    reloader: Option<DevPluginReloader>,
}

impl DesktopPlugins {
    /// 在冻结组合阶段允许调用方通过构建器注入完整宿主端口（会话、SSH、SFTP、端口转发、浏览器等）。
    /// 自动挂载受控进程端口与共享执行器，并启动插件崩溃/停止时的会话级联清理监听。
    ///
    /// @author kongweiguang
    #[allow(clippy::too_many_arguments)]
    pub fn new_with<F>(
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
        let ui = PluginUiBridge::new()?;
        let events = Arc::new(PluginEventSubscriptions::new(process.clone()));
        let api = PluginHostApiService::new(
            startup.enabled.clone(),
            settings.clone(),
            Arc::new(hosts),
            ui.clone(),
            events.clone(),
        )?
        .with_process_port(process.clone())
        .with_executor(executor.clone());
        let api = Arc::new(configure_api(api));
        api.start_process_cleanup_monitor();
        let runtime = PluginRuntimeService::new(
            startup
                .enabled
                .iter()
                .cloned()
                .map(PluginRuntimeDescriptor::from_prepared)
                .collect(),
            process.clone(),
            api.clone(),
            executor.clone(),
        )?;
        for plugin in &startup.enabled {
            for host in &plugin.package.manifest.contributes.host_types {
                let provider = ExternalHostProvider::new(
                    plugin.clone(),
                    Arc::downgrade(&runtime),
                    host.id.clone(),
                    locale.clone(),
                    vault.clone(),
                )?;
                host_types.bind_runtime_provider(
                    plugin.id.as_str(),
                    &format!("{}/{}", plugin.id.as_str(), host.id),
                    Arc::new(provider),
                )?;
            }
        }
        let reloader =
            DevPluginReloader::start(&startup, &root, runtime.clone(), executor.clone())?;
        let views = Arc::new(DesktopViewRuntime::new(
            runtime.clone(),
            process.clone(),
            vault.clone(),
        ));
        let cancellation = CancellationToken::new();
        // 保存成功事件只传脱敏投影；没有运行的插件等下次激活读取 settings.get。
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
                        // 未启用、待重启或安全模式下插件不在运行时表内，NotFound 属正常跳过，绝不能中断全局订阅循环。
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
            process,
            cancellation,
            settings_task: Some(settings_task),
            reloader,
        })
    }

    /// 返回共享受监督进程端口句柄，供安装器等组合根组件显式绑定运行态进程核查。
    ///
    /// @author kongweiguang
    pub fn process_port(&self) -> Arc<dyn PluginProcessPort> {
        self.process.clone()
    }

    /// 声明为 startup 的进程在所有宿主服务可用后启动；失败保留监督器的可重试状态。
    pub async fn activate_startup(&self) {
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
            }
        }
    }

    /// 与桌面共享绝对截止时间；任务、进程或插件后台会话未回收时保留 owner 以便退出重试。
    ///
    /// 停服前先取消后台进程状态清理监听，避免 `process.shutdown_until` 广播再拉起独立的 5 秒后台清理协程，
    /// 再由 `cleanup_all_plugin_sessions_until` 使用同一共享 `deadline` 统一回收全部插件会话与端口转发。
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
        // 先停掉后台进程状态清理监听，避免 process.shutdown_until 广播触发独立的 5 秒后台清理竞态。
        self.api.cancel_process_cleanup_monitor();
        // 监听器失败也必须向进程监督器与插件后台会话传递同一截止时间，不能跳过资源回收。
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

/// 只解析锁定版本内的入口，Sidecar 与 Oneshot 均不会意外回退到 PATH 或另一平台程序。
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
