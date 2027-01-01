//! External settings pages are owned by the preferences panel; navigation switching must not release drafts or bypass close receipts.
//! @author kongweiguang

use super::{PreferencesEvent, PreferencesPanel};
use crate::plugins::{
    external::factories::ExternalViewServices,
    external_settings::{ExternalSettingsCloseState, ExternalSettingsPages},
};
use gpui_kit::{App, Context, Window};
use kerminal_application::{
    external_contributions::PreparedPlugin, plugin_settings::PluginSettingsService,
};
use kerminal_domain::plugins::PluginId;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Default)]
pub(in crate::features::preferences) struct ExternalPreferencesState {
    pub(in crate::features::preferences) plugins: Vec<Arc<PreparedPlugin>>,
    service: Option<PluginSettingsService>,
    views: Option<ExternalViewServices>,
    pub(in crate::features::preferences) pages: ExternalSettingsPages,
    pub(in crate::features::preferences) selected: Option<PluginId>,
    closing: bool,
}

impl PreferencesPanel {
    /// Acceptance only reuses normal settings navigation; real forms still receive keyboard and mouse events.
    #[cfg(feature = "right-rail-acceptance")]
    pub(crate) fn external_plugin_acceptance_open(
        &mut self,
        plugin: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> kerminal_application::AppResult<()> {
        let id: PluginId = plugin
            .parse()
            .map_err(|_| kerminal_application::AppError::invalid("插件身份无效"))?;
        self.open_external_plugin(&id, window, cx);
        if self.external_plugins.selected.as_ref() == Some(&id) {
            Ok(())
        } else {
            Err(kerminal_application::AppError::conflict(
                "插件设置页面无法打开",
            ))
        }
    }

    /// The snapshot only exposes the active page and its existing gate, avoiding acceptance tests rewriting user settings directly.
    #[cfg(feature = "right-rail-acceptance")]
    pub(crate) fn external_plugin_acceptance_snapshot(&self, cx: &App) -> serde_json::Value {
        let page = self
            .external_plugins
            .selected
            .as_ref()
            .and_then(|id| self.external_plugins.pages.page(id));
        serde_json::json!({
            "selected": self.external_plugins.selected.as_ref().map(PluginId::as_str),
            "closing": self.external_plugins.closing,
            "status": self.status,
            "page": page.map(|page| page.read(cx).external_plugin_acceptance_snapshot(cx)),
        })
    }

    /// Only inject resources frozen at startup; entities are created on demand, avoiding disk access or draft rebuilding during painting.
    pub(crate) fn with_external_plugin_settings(
        mut self,
        plugins: Vec<Arc<PreparedPlugin>>,
        service: Option<PluginSettingsService>,
        views: Option<ExternalViewServices>,
    ) -> Self {
        self.external_plugins.plugins = plugins
            .into_iter()
            .filter(|plugin| plugin.package.manifest.contributes.settings.is_some())
            .collect();
        self.external_plugins.service = service;
        self.external_plugins.views = views;
        self
    }

    /// Cache pages by stable plugin identity; on switching, notify the old instance to lose focus while keeping its draft.
    pub(in crate::features::preferences) fn open_external_plugin(
        &mut self,
        id: &PluginId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.external_plugins.closing {
            return;
        }
        let Some(plugin) = self
            .external_plugins
            .plugins
            .iter()
            .find(|plugin| &plugin.id == id)
            .cloned()
        else {
            return;
        };
        let (Some(service), Some(views)) = (
            self.external_plugins.service.clone(),
            self.external_plugins.views.clone(),
        ) else {
            self.status = Some("插件设置服务不可用".into());
            cx.notify();
            return;
        };
        let plugin = match views.runtime.prepared_plugin(&plugin.id) {
            Ok(Some(latest)) => latest,
            Ok(None) => plugin,
            Err(error) => {
                self.status = Some(error.to_string());
                cx.notify();
                return;
            }
        };
        match self
            .external_plugins
            .pages
            .get_or_open(plugin, service, views, window, cx)
        {
            Ok(page) => {
                self.hide_external_plugin(cx);
                self.cancel_shortcut_capture(cx);
                // Once the external plugin page takes over the content, the extensions page is no longer visible; a late pre-flight confirmation must expire before the window-level overlay.
                self.extensions.deactivate(cx);
                self.external_plugins.selected = Some(id.clone());
                self.selected_navigation_target = None;
                page.update(cx, |page, cx| page.visibility_changed(true, false, cx));
            }
            Err(error) => self.status = Some(error.to_string()),
        }
        cx.notify();
    }

    /// Page caching and visible selection are separate; leaving only notifies visibility changes, avoiding discarding unsaved input by mistake.
    pub(in crate::features::preferences) fn hide_external_plugin(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        if let Some(id) = self.external_plugins.selected.take() {
            if let Some(page) = self.external_plugins.pages.page(&id) {
                page.update(cx, |page, cx| page.visibility_changed(false, false, cx));
            }
            cx.notify();
        }
    }

    /// Collect all open pages; in-flight or pending-review state takes precedence over ordinary draft confirmation.
    pub(super) fn external_close_state(&self, cx: &App) -> ExternalSettingsCloseState {
        if self.external_plugins.closing {
            return ExternalSettingsCloseState::Working;
        }
        let mut dirty = false;
        for id in self.external_plugins.pages.mounted_plugins() {
            if let Some(page) = self.external_plugins.pages.page(&id) {
                match page.read(cx).close_state(cx) {
                    ExternalSettingsCloseState::Ready => {}
                    ExternalSettingsCloseState::UnsavedChanges => dirty = true,
                    state => return state,
                }
            }
        }
        if dirty {
            ExternalSettingsCloseState::UnsavedChanges
        } else {
            ExternalSettingsCloseState::Ready
        }
    }

    /// Freeze all pages first, then wait for close receipts with the same deadline; failures keep un-closed entities and report clearly.
    pub(super) fn close_external_pages(
        &mut self,
        discard: bool,
        quit: bool,
        cx: &mut Context<Self>,
    ) {
        let ids = self.external_plugins.pages.mounted_plugins();
        if ids.is_empty() {
            if quit {
                self.extensions.deactivate(cx);
                cx.emit(PreferencesEvent::QuitConfirmed);
            } else {
                self.emit_leave_event(cx);
            }
            return;
        }
        self.hide_external_plugin(cx);
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut pending = Vec::new();
        for id in ids {
            match self
                .external_plugins
                .pages
                .begin_close(&id, deadline, discard, cx)
            {
                Ok(pair) => pending.push(pair),
                Err(error) => {
                    for (ticket, _) in pending {
                        let failure = Err(kerminal_application::AppError::conflict(
                            "插件页面关闭未启动",
                        ));
                        let _ = self.external_plugins.pages.finish_close(&ticket, &failure);
                    }
                    self.status = Some(error.to_string());
                    if quit {
                        cx.emit(PreferencesEvent::QuitDeferred {
                            message: error.to_string(),
                        });
                    }
                    cx.notify();
                    return;
                }
            }
        }
        self.external_plugins.closing = true;
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            for (ticket, future) in pending {
                let result = executor.clone().run(move |_| future).await;
                let _ = this.update(cx, |panel, _| {
                    let _ = panel.external_plugins.pages.finish_close(&ticket, &result);
                    if let Err(error) = result {
                        panel.status = Some(error.to_string());
                    }
                });
            }
            let _ = this.update(cx, |panel, cx| {
                panel.external_plugins.closing = false;
                if panel.external_plugins.pages.mounted_plugins().is_empty() {
                    if quit {
                        panel.extensions.deactivate(cx);
                        cx.emit(PreferencesEvent::QuitConfirmed);
                    } else {
                        panel.emit_leave_event(cx);
                    }
                } else if quit {
                    cx.emit(PreferencesEvent::QuitDeferred {
                        message: panel
                            .status
                            .clone()
                            .unwrap_or_else(|| "插件设置关闭失败".into()),
                    });
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}
