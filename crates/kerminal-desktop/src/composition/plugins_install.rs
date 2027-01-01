//! Atomic assembly logic for external plugins and the extension marketplace in the desktop composition root.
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
    /// Assemble plugins and the extension marketplace after base services are ready; both share the state repository, settings transaction, and trust catalog;
    /// Prefer the settings snapshot already read during startup build to avoid re-reading and parsing `settings.toml` on cold start.
    /// Fallible directory preparation precedes background tasks; once a task starts its owner is retained immediately so later failures can still be cleaned up uniformly.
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
        // Reuse the one-shot settings snapshot read during startup; later repeated or test calls still read from source for consistency.
        let plugin_defaults = match self.startup_plugin_settings.take() {
            Some(cached) => cached,
            None => match self.preferences.load_settings().await {
                Ok(loaded) => super::runtime_settings::InitialPluginSettings {
                    theme_mode: loaded.settings.theme_mode,
                    plugin_catalog_url: loaded.settings.plugin_catalog_url,
                },
                Err(error) => {
                    // A settings read failure must not push an already open main workbench back to the recovery window; do not assemble external plugins,
                    // which is safer than mistakenly launching external code from a default directory address; original files remain protected by repository CAS/recovery gates.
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
            // Explicitly bind the supervised process port so Sidecar/Oneshot active process state can be checked before deleting plugin data.
            .with_process_port(plugins.process_port()),
        );
        use kerminal_application::extensions::ExternalPluginStartupMode;
        // Install preference does not change with safe mode; the UI needs the actual loaded state frozen for this run.
        let startup_mode = match (
            startup.snapshot.safe_mode,
            startup.restart_options().safe_mode,
        ) {
            (false, _) => ExternalPluginStartupMode::Normal,
            (true, false) => ExternalPluginStartupMode::AutomaticSafeMode,
            (true, true) => ExternalPluginStartupMode::ExplicitSafeMode,
        };
        // Candidate services accumulate external fields only on a local clone; any failure leaves the running built-in composition root unpolluted.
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
        // All fallible steps have completed; publish the shared runtime and candidate services last, forming a single commit point.
        self.mcp_controller
            .set_plugin_runtime(plugins.runtime.clone(), locale.clone());
        self.app_services = candidate_services;
        self.external_plugins = Some(plugins);
        Ok(())
    }
}
