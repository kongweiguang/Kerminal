//! The external plugin acceptance only borrows the production navigation and read-only entity status, without creating an acceptance factory or modifying the plugin data.
//! @author kongweiguang

use super::*;
use crate::plugins::{
    actions::OpenContentTab, content::ContentScope, external::renderer::NativeRenderer,
};
use serde_json::{Value, json};

const NOTES_CONTENT: &str = "acme.notes/notes-editor";
const NOTES_TOOL: &str = "acme.notes/notes-panel";

impl RootView {
    /// The snapshot comes from entities created by actual external factories; any missing or downcast failures will result in a null value, leading to acceptance failure.
    pub fn external_plugin_acceptance_snapshot(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> Value {
        let mut snapshot = self.plugin_acceptance_snapshot(cx);
        if let Some(tabs) = snapshot["tabs"].as_array_mut() {
            for tab in tabs {
                let renderer = tab["tabId"]
                    .as_str()
                    .and_then(|id| TabId::parse(id).ok())
                    .and_then(|id| self.content_host.view(&ContentScope::Tab(id)))
                    .and_then(|view| view.downcast::<NativeRenderer>().ok())
                    .map(|view| view.read(cx).external_plugin_acceptance_snapshot(cx));
                tab["renderer"] = renderer.unwrap_or(Value::Null);
            }
        }
        let context = self.plugin_tool_context(cx);
        let tool = ToolRailToolId::from_id(NOTES_TOOL).ok();
        let tool_view = tool.and_then(|tool| self.plugin_tools.view(tool, &context));
        let tool_mounted = tool.is_some_and(|tool| {
            self.plugin_tools
                .view_for_mount(
                    tool,
                    &context,
                    window.is_window_active() || self.right_rail_acceptance_active_override,
                )
                .is_some()
        });
        let tool_snapshot = tool_view
            .and_then(|view| view.downcast::<NativeRenderer>().ok())
            .map(|view| view.read(cx).external_plugin_acceptance_snapshot(cx));
        snapshot["tool"] = tool_snapshot.unwrap_or(Value::Null);
        snapshot["toolMounted"] = json!(tool_mounted);
        snapshot["preferencesOpen"] = json!(self.preferences_tab_is_selected());
        snapshot["settingsReady"] = json!(self.settings_snapshot.is_some());
        snapshot["settings"] = self
            .preferences_panel
            .read(cx)
            .external_plugin_acceptance_snapshot(cx);
        snapshot["windowActive"] = json!(window.is_window_active());
        snapshot["registeredContent"] =
            json!(self.services.plugins.content_type(NOTES_CONTENT).is_some());
        snapshot
    }

    /// Formal content tags are created through workspace transactions. The status restoration and closure are still the responsibility of the original host.
    pub fn external_plugin_acceptance_open_notes(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> kerminal_application::AppResult<TabId> {
        self.open_plugin_tab(
            &OpenContentTab {
                content_id: NOTES_CONTENT.into(),
                title: "Workspace Notes".into(),
                state_version: 1,
                state: json!({}),
            },
            window,
            cx,
        )
    }

    /// The navigation reuse toolbar actually switches the path, without mounting dummy entities in advance or modifying the layout snapshot.
    pub fn external_plugin_acceptance_toggle_notes_tool(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> kerminal_application::AppResult<()> {
        let tool = ToolRailToolId::from_id(NOTES_TOOL)
            .map_err(|_| kerminal_application::AppError::invalid("笔记工具身份无效"))?;
        self.toggle_tool_rail_panel(tool, window, cx);
        Ok(())
    }

    /// The settings page can be accessed by using the singleton method to set the tags. If there are any failures, a read-only diagnostic report will be generated, thereby preventing common navigation issues from masking the actual causes of the problems in the page structure.
    pub fn external_plugin_acceptance_open_settings(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> kerminal_application::AppResult<()> {
        self.open_preferences_tab(window, cx);
        let result = self.preferences_panel.update(cx, |panel, cx| {
            panel.external_plugin_acceptance_open("acme.notes", window, cx)
        });
        result.map_err(|error| {
            let snapshot = self
                .preferences_panel
                .read(cx)
                .external_plugin_acceptance_snapshot(cx);
            error.with_source(std::io::Error::other(format!("设置页诊断：{snapshot}")))
        })
    }
}
