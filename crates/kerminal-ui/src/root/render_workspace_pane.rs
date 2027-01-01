//! The workspace includes individual terminal panes, layers, search boxes, and drag-and-drop functions for the host’s render module.
//!
//! @author kongweiguang

use super::*;

impl RootView {
    /// The “ready pane” combination tool; the “split candidate” only draws without input probes,
    /// while the normal pending restoration pane continues with the original restoration
    /// measurement. This machine and SSH file mounting are both bound to the same generation
    /// session; serial port debugging only mounts device instances that match exactly. The search
    /// control is mounted as an absolute positioning sub-layer of the Canvas, avoiding any issues
    /// or incorrect feedback during PTY row and column measurements. During in-place restarts, the
    /// screen remains intact, but the old generation inputs are not reinstalled until the new
    /// connection completes identity verification. Tab overlay is only enabled when the canvas is
    /// truly focused, ensuring that terminal completion and the search box's focus navigation each
    /// remain in their proper places. The inline suffix only occupies the remaining width from the
    /// cursor to the right edge of the pane; it is cut off when splitting the pane into narrow
    /// panes, without covering adjacent tools.
    ///
    /// @author kongweiguang
    pub(super) fn render_workspace_pane(
        &mut self,
        tab_id: TabId,
        projection: workspace_render::WorkspacePaneProjection,
        probe_context: Option<SplitCandidateProbeContext>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(probe_context) = probe_context {
            return self.workspace_split_candidate_probe_element(probe_context, cx);
        }
        let (Some(session_id), Some(snapshot)) = (projection.session_id, projection.snapshot)
        else {
            return self.workspace_restore_size_probe_element(tab_id, projection.pane_id, cx);
        };
        if snapshot.session_id != session_id {
            return div()
                .size_full()
                .text_color(ThemeTokens::current(window, cx).error)
                .child("终端快照与分屏会话不匹配")
                .into_any_element();
        }

        let pane_id = projection.pane_id;
        // Tool configuration, input binding, link discovery, and independent pane snapshot
        // synchronization are all completed during non-render events. Here, only pure reading is
        // performed, and the mounted `Entity<TerminalPaneView>` is kept active.
        let tools = self.workspace_tools.get(&session_id).cloned();
        let search_overlay = tools
            .as_ref()
            .and_then(|tools| tools.read(cx).search_overlay());
        let owner = SessionOwner::Ui {
            tab_id: tab_id.clone(),
            pane_id: pane_id.clone(),
        };
        // Keep the entire period during which the old binding is held in a read-only state, to avoid redrawing the old generation during the starting phase.
        let input_handler = if projection
            .session_action
            .as_ref()
            .is_some_and(|action| action.busy)
        {
            None
        } else {
            self.pane_input_handlers
                .get(&session_id)
                .filter(|registration| registration.binding.owner == owner)
                .map(|registration| registration.entity.clone())
        };
        let focus = input_handler
            .as_ref()
            .map(|input| input.read(cx).focus_handle())
            .unwrap_or_else(|| self.focus_handle.clone());
        let ime_composing = input_handler
            .as_ref()
            .is_some_and(|input| input.read(cx).is_composing());
        let selection_gesture_active =
            tools
                .as_ref()
                .zip(input_handler.as_ref())
                .is_some_and(|(tools, input)| {
                    tools
                        .read(cx)
                        .has_active_selection_gesture(input.read(cx).binding())
                });
        let selection_update_pending = tools.as_ref().is_some_and(|tools| {
            terminal_tools_runtime::resolve_owner(self, tools, &session_id, cx)
                .is_some_and(|owner| self.terminal_tools_runtime.selection_may_be_present(&owner))
        });
        let suggestion_anchor_available = suggestion_overlay::anchor_available(
            &snapshot,
            selection_gesture_active || selection_update_pending,
        );
        let terminal_body_opacity = ThemeTokens::current(window, cx)
            .materials
            .terminal_body_opacity;
        let canvas = self
            .terminal_pane_views
            .get(&session_id)
            .cloned()
            .map(IntoElement::into_any_element)
            .unwrap_or_else(|| div().size_full().into_any_element());
        // The canvas leaf independently carries the focus and other floating layers such as
        // TERMINAL_INPUT_CONTEXT, search/suggestion, ZMODEM, etc. These layers are mounted on the
        // outer host. The first frame captured by the canvas is protected from tab/ctrl+c
        // interruptions, eliminating the need for a second redraw. At the same time, the tab
        // navigation of the floating layer controls is not obscured.
        let mut canvas_region = div()
            .id(format!("workspace-terminal-canvas-{}", pane_id.as_str()))
            // The ElementId of ordinary Divs does not enter the Kit observation tree; acceptance is based on the actual layout and input area.
            .debug_selector(|| format!("workspace-terminal-canvas-{}", pane_id.as_str()))
            .size_full()
            .min_w(px(0.))
            .min_h(px(0.))
            .overflow_hidden();
        if input_handler.is_none() {
            let click_tab_id = tab_id.clone();
            let click_pane_id = pane_id.clone();
            // When there is no handler, apply for binding during the press stage. If there is
            // already a handler, the Canvas will verify the owner and then focus on it. The
            // right-click menu does not activate the pane, to avoid changing the split pane and
            // selection position when opening the menu.
            canvas_region = canvas_region.on_mouse_down(
                MouseButton::Left,
                cx.listener(move |root, _, window, cx| {
                    root.focus_workspace_pane(
                        click_tab_id.clone(),
                        click_pane_id.clone(),
                        window,
                        cx,
                    );
                }),
            );
        }
        if let Some(input) = input_handler.as_ref() {
            let key_down_input = input.clone();
            let key_up_input = input.clone();
            canvas_region = canvas_region
                .track_focus(&focus)
                .key_context(crate::terminal_input_handler::TERMINAL_INPUT_CONTEXT)
                .on_key_down(cx.listener(move |root, event, window, cx| {
                    root.handle_pane_key_down(key_down_input.clone(), event, window, cx);
                }))
                .on_key_up(cx.listener(move |root, event, window, cx| {
                    root.handle_pane_key_up(key_up_input.clone(), event, window, cx);
                }));
        }
        canvas_region = canvas_region.child(canvas);
        let mut canvas_host = div()
            .id(format!(
                "workspace-terminal-canvas-host-{}",
                pane_id.as_str()
            ))
            .size_full()
            .flex_1()
            .relative()
            .min_w(px(0.))
            .min_h(px(0.))
            .overflow_hidden()
            .bg(terminal_background_color(snapshot.palette).opacity(terminal_body_opacity))
            .child(canvas_region);
        if let Some(search) = search_overlay {
            let placement = search.read(cx).overlay_placement();
            canvas_host = canvas_host.child(terminal_search_overlay_element(
                search,
                placement,
                &self.terminal_metrics,
            ));
        }
        let mut container = div()
            .id(format!("workspace-terminal-pane-body-{}", pane_id.as_str()))
            .size_full()
            .min_w(px(0.))
            .min_h(px(0.))
            .flex()
            .flex_col();
        let active_binding = input_handler
            .as_ref()
            .map(|input| input.read(cx).binding().clone());
        if ime_composing && let Some(binding) = active_binding.as_ref() {
            self.suspend_suggestions_for_ime(binding, cx);
        }
        let menu_matches_binding = self.suggestion_menu.is_some()
            && active_binding
                .as_ref()
                .is_some_and(|binding| self.suggestion_menu_binding.as_ref() == Some(binding));
        let inline_ghost = active_binding.as_ref().and_then(|binding| {
            self.terminal_command_suggestions
                .inline_ghost()
                .filter(|ghost| &ghost.binding == binding)
        });
        let show_suggestion_overlays = suggestion_anchor_available
            && keybinding_focus::suggestion_overlays_visible(
                ime_composing,
                menu_matches_binding,
                inline_ghost.is_some(),
            );
        if show_suggestion_overlays
            && menu_matches_binding
            && let Some(menu) = self.suggestion_menu.as_ref()
        {
            canvas_host = canvas_host.child(suggestion_overlay::anchored_menu(
                menu.clone(),
                snapshot.cursor,
                self.terminal_metrics.clone(),
            ));
        } else if show_suggestion_overlays
            && !suggestion_overlay::has_native_prediction(&snapshot)
            && let Some(ghost) = inline_ghost
        {
            let foreground = snapshot.palette.dim_foreground;
            let color = gpui_kit::rgb(
                u32::from(foreground.red) << 16
                    | u32::from(foreground.green) << 8
                    | u32::from(foreground.blue),
            );
            canvas_host = canvas_host.child(suggestion_overlay::inline_ghost(
                format!("suggestion-ghost-{}", pane_id.as_str()).into(),
                ghost.text.into(),
                snapshot.cursor,
                self.terminal_metrics.clone(),
                color.into(),
            ));
        }
        if let Some(binding) = active_binding.as_ref()
            && let Some(overlay) = self.render_keyboard_copy_overlay(binding, window, cx)
        {
            canvas_host = canvas_host.child(overlay);
        }
        if let Some(binding) = active_binding.as_ref()
            && let Some(overlay) = self.render_zmodem_overlay(binding, window, cx)
        {
            canvas_host = canvas_host.child(overlay);
        }
        if let Some(binding) = active_binding.as_ref()
            && let Some(overlay) = self.render_ssh_drop_overlay(binding, window, cx)
        {
            canvas_host = canvas_host.child(overlay);
        }
        if matches!(projection.target.as_ref(), Some(SessionTarget::Serial(_)))
            && let Some(binding) = active_binding.as_ref()
            && let Some(toolbar) = self.render_serial_debug_toolbar(binding, window, cx)
        {
            container = container.child(toolbar);
        }
        container = container.child(canvas_host);
        container.into_any_element()
    }
}
