//! The right rail embeds a terminal pane and a render module at the top of the workbench, removing the complex logic from `RootView::render`.
//!
//! Design constraints:
//! - Tool configuration, input binding, and independent `TerminalPaneView` snapshot synchronization
//!   are completed at the non-render event entry. This module remains purely for reading purposes,
//!   and no calls to `.update()` or cloning entire snapshots are performed in `render()`.
//! - The canvas and search overlay are mounted as sibling nodes, ensuring that `TERMINAL_INPUT_CONTEXT` remains stable while not blocking the focus of the overlay tab.
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, ClickEvent, Context, Window, component::button::Button, div, prelude::*, px,
};
use kerminal_core::model::sessions::SessionOwner;

use super::{RootView, terminal_search_overlay::terminal_search_overlay_element};
use crate::theme::{ThemeTokens, terminal_background_color};

impl RootView {
    /// Build the agent, with the right rail containing the terminal canvas and the sibling search overlay.
    ///
    /// @author kongweiguang
    pub(super) fn render_agent_terminal_pane(
        &mut self,
        theme: ThemeTokens,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (((session_id, snapshot), tools), agent_session_id) = self
            .agent_terminal_session_id
            .clone()
            .zip(self.agent_terminal_snapshot.clone())
            .zip(self.agent_terminal_tools.clone())
            .zip(self.selected_agent_session_id.clone())?;

        // Snapshot, keyword rules, command block tracks, overlay layers, and independent panes all synchronize at the change event. Here, only pure reading is performed.
        let search_overlay = tools.read(cx).search_overlay();
        let owner = SessionOwner::Agent { agent_session_id };
        let input_handler = self
            .pane_input_handlers
            .get(&session_id)
            .filter(|registration| registration.binding.owner == owner)
            .map(|registration| registration.entity.clone());
        let focus = input_handler
            .as_ref()
            .map(|input| input.read(cx).focus_handle())
            .unwrap_or_else(|| self.focus_handle.clone());
        let canvas = self
            .terminal_pane_views
            .get(&session_id)
            .cloned()
            .map(IntoElement::into_any_element)
            .unwrap_or_else(|| div().size_full().into_any_element());
        let mut canvas_leaf = div()
            .id("agent-terminal-canvas-leaf")
            .absolute()
            .inset_0()
            .child(canvas);
        if let Some(input) = input_handler {
            let key_down_input = input.clone();
            let key_up_input = input.clone();
            canvas_leaf = canvas_leaf
                .track_focus(&focus)
                .key_context(crate::terminal_input_handler::TERMINAL_INPUT_CONTEXT)
                .on_key_down(cx.listener(move |root, event, window, cx| {
                    root.handle_pane_key_down(key_down_input.clone(), event, window, cx);
                }))
                .on_key_up(cx.listener(move |root, event, window, cx| {
                    root.handle_pane_key_up(key_up_input.clone(), event, window, cx);
                }));
        }
        let mut canvas_slot = div()
            .id("agent-terminal-canvas-slot")
            .w_full()
            .flex_1()
            .relative()
            .min_w(px(0.))
            .min_h(px(0.))
            .overflow_hidden()
            .child(canvas_leaf);
        if let Some(search) = search_overlay {
            let placement = search.read(cx).overlay_placement();
            canvas_slot = canvas_slot.child(terminal_search_overlay_element(
                search,
                placement,
                &self.terminal_metrics,
            ));
        }
        Some(
            div()
                .id("agent-terminal-content")
                .w_full()
                .flex_1()
                .min_h(px(0.))
                .flex()
                .flex_col()
                .overflow_hidden()
                .bg(terminal_background_color(snapshot.palette)
                    .opacity(theme.materials.terminal_body_opacity))
                .child(canvas_slot)
                .key_context(crate::keybindings::KeybindingContext::Terminal.as_gpui_identifier())
                .into_any_element(),
        )
    }

    /// Collect the banners that are mounted only in abnormal or pending states at the top of the workbench; RDP full screen maintains zero placeholder during normal operations.
    ///
    /// @author kongweiguang
    pub(super) fn render_workbench_top_banners(
        &mut self,
        theme: ThemeTokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        if self.rdp_fullscreen_visible() {
            return Vec::new();
        }
        let mut banners = Vec::new();
        if let Some(notice) = self.render_quit_preparation_failure(window, cx) {
            banners.push(notice);
        }
        if let Some(panel) = self
            .workspace_orphan_cleanup_panel
            .as_ref()
            .filter(|panel| !panel.read(cx).is_empty())
        {
            banners.push(panel.clone().into_any_element());
        }
        if let Some(notice) = self.initial_proxy_notice.as_ref() {
            let message = notice.message.clone();
            let retryable = notice.retry_intent.is_some()
                && !notice.retrying
                && self.initial_proxy_binding_is_current(&notice.binding);
            let mut notice_row = div()
                .id("initial-ssh-proxy-result")
                .w_full()
                .px(theme.metrics.panel_padding)
                .py(theme.metrics.gap)
                .flex()
                .items_center()
                .gap(theme.metrics.gap)
                .bg(theme.materials.panel)
                .border_b_1()
                .border_color(theme.sidebar)
                .child(div().flex_1().text_color(theme.muted).child(message));
            if retryable {
                notice_row = notice_row.child(
                    Button::new("initial-ssh-proxy-retry")
                        .compact()
                        .label(crate::locale::text("重试代理", "Retry proxy"))
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.retry_initial_proxy_policy(cx);
                        })),
                );
            }
            banners.push(notice_row.into_any_element());
        }
        banners
    }
}
