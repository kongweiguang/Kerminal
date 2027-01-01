//! 工作区单个终端窗格的画布、叠加层、搜索框与拖拽宿主渲染模块。
//!
//! @author kongweiguang

use super::*;

impl RootView {
    /// 为 ready pane 组合工具；split candidate 只绘制无输入探针，普通待恢复 pane 继续走原恢复测量。
    /// 本机与 SSH 文件落放都绑定同代会话；串口调试只挂载精确匹配的设备实例。
    /// 搜索控件作为 Canvas 的绝对定位子层挂载，避免显隐或错误反馈改动 PTY 行列测量。
    /// 原位重启期间保留画面但不重新安装旧代次输入，直到新连接完成身份核对。
    /// Tab 覆盖仅在画布真实聚焦时启用，使终端补全与搜索框的焦点导航各归其主。
    /// 行内后缀只占光标到 pane 右缘的剩余宽度，窄分屏时裁切而不覆盖相邻工具。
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
        // 工具配置、输入绑定、链接发现与独立窗格快照同步均在非渲染事件路径完成；
        // 这里仅做纯读取，挂载已保活的 `Entity<TerminalPaneView>`。
        let tools = self.workspace_tools.get(&session_id).cloned();
        let search_overlay = tools
            .as_ref()
            .and_then(|tools| tools.read(cx).search_overlay());
        let owner = SessionOwner::Ui {
            tab_id: tab_id.clone(),
            pane_id: pane_id.clone(),
        };
        // 重新连接持有旧 binding 的整个期间保持只读，避免重绘把 Starting 阶段的旧代次重新装回。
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
        // 画布叶子独立承载焦点与 TERMINAL_INPUT_CONTEXT，搜索/建议/ZMODEM 等浮层作为兄弟节点挂载在
        // 外层 host 上：画布获焦首帧即受 Tab/Ctrl+C 保护，无需等二次重绘，同时不遮蔽浮层控件的 Tab 导航。
        let mut canvas_region = div()
            .id(format!("workspace-terminal-canvas-{}", pane_id.as_str()))
            // 普通 Div 的 ElementId 不进入 Kit 观察树；验收从实际布局定位输入区域。
            .debug_selector(|| format!("workspace-terminal-canvas-{}", pane_id.as_str()))
            .size_full()
            .min_w(px(0.))
            .min_h(px(0.))
            .overflow_hidden();
        if input_handler.is_none() {
            let click_tab_id = tab_id.clone();
            let click_pane_id = pane_id.clone();
            // 尚无 handler 时先在按下阶段申请绑定；已有 handler 由 Canvas 校验 owner 后聚焦。
            // 右键菜单不激活 pane，避免开菜单时改变分屏与选择位置。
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
