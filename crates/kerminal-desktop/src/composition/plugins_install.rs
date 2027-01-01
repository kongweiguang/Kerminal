//! 桌面组合根的外部插件与扩展市场原子装配逻辑。
//!
//! @author kongweiguang

use std::sync::Arc;

use kerminal_application::{
    AppError, AppResult, SessionService, connections::RemoteConnectionService,
    extensions::ExtensionsService,
};
use kerminal_infrastructure::plugins::{catalog::CatalogClient, installer::PackageInstaller};
use tokio::time::Instant;

use super::{
    DesktopComposition, EXTERNAL_PLUGIN_CLEANUP_BUDGET, helpers::DesktopWorkspaceContextAdapter,
};

impl DesktopComposition {
    /// 基础服务就绪后装配插件与扩展市场，二者共享状态仓储、设置事务和信任目录；
    /// 优先消费启动构建时已读取的设置快照，避免冷启动重复读盘解析 `settings.toml`。
    /// 可失败的目录准备先于后台任务，任务启动后立即保留 owner，后续失败仍可统一收尾。
    ///
    /// @author kongweiguang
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
        // 复用启动阶段读取的一次性设置快照；后续重复或测试调用仍回源读取以保持一致性。
        let plugin_defaults = match self.startup_plugin_settings.take() {
            Some(cached) => cached,
            None => match self.preferences.load_settings().await {
                Ok(loaded) => super::runtime_settings::InitialPluginSettings {
                    theme_mode: loaded.settings.theme_mode,
                    plugin_catalog_url: loaded.settings.plugin_catalog_url,
                },
                Err(error) => {
                    // 设置读取失败不能让已经打开的主工作台回退到恢复窗口；不装配外部插件，
                    // 比用默认目录地址误启动外置代码更安全，原文件仍由仓储 CAS/恢复门禁保护。
                    tracing::warn!(
                        event = "DESKTOP_SETTINGS_LOAD_FALLBACK",
                        code = error.public_code().as_str(),
                    );
                    return Ok(());
                }
            },
        };
        let theme = match plugin_defaults.theme_mode {
            kerminal_application::preferences::settings::ThemeMode::Dark => "dark",
            kerminal_application::preferences::settings::ThemeMode::Light => "light",
            kerminal_application::preferences::settings::ThemeMode::System => "system",
        };
        let catalog = Arc::new(CatalogClient::for_runtime(
            self.storage.clone(),
            &plugin_defaults.plugin_catalog_url,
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
}
