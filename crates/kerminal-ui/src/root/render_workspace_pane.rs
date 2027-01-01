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

        let (tools, new_tools_view) = if let Some(tools) = self.workspace_tools.get(&session_id) {
            (tools.clone(), false)
        } else {
            let tools = cx.new(|cx| {
                crate::features::terminal_tools::TerminalToolsView::new(
                    Some(session_id.clone()),
                    window,
                    cx,
                )
            });
            let subscription = cx.subscribe_in(&tools, window, |root, tools, event, window, cx| {
                if !command_blocks::handle_event_from(root, tools.clone(), event, window, cx) {
                    root.handle_terminal_tools_event_from(tools.clone(), event, window, cx);
                }
            });
            self.workspace_tool_subscriptions
                .insert(session_id.clone(), subscription);
            self.workspace_tools
                .insert(session_id.clone(), tools.clone());
            (tools, true)
        };
        self.configure_terminal_tools(&tools, Some(session_id.clone()), window, cx);
        if new_tools_view {
            command_blocks::refresh_from_event(self, tools.clone(), session_id.clone(), cx);
        }
        let (overlays, search_overlay) = tools.update(cx, |tools, _| {
            (tools.render_overlays(&snapshot), tools.search_overlay())
        });
        let pane_id = projection.pane_id;
        // 重新连接持有旧 binding 的整个期间保持只读，避免重绘把 Starting 阶段的旧代次重新装回。
        let input_handler = if projection
            .session_action
            .as_ref()
            .is_some_and(|action| action.busy)
        {
            None
        } else {
            self.ensure_pane_input_handler(
                session_id.clone(),
                SessionOwner::Ui {
                    tab_id: tab_id.clone(),
                    pane_id: pane_id.clone(),
                },
                cx,
            )
        };
        let (focus, ime_preview) = if let Some(input) = input_handler.as_ref() {
            let binding = input.read(cx).binding().clone();
            self.update_terminal_link_discovery_cache(&tab_id, &pane_id, &binding, &snapshot, cx);
            let _ = input.update(cx, |handler, _| {
                handler.update_projection(
                    &binding,
                    &snapshot.session_id,
                    Some(snapshot.cursor),
                    snapshot.scrollback_offset,
                    self.terminal_metrics.clone(),
                )
            });
            let input = input.read(cx);
            let preview = input
                .ime_preview()
                .map(|preview| (preview.text, preview.selection_bytes));
            (input.focus_handle(), preview)
        } else {
            (self.focus_handle.clone(), None)
        };
        let ime_composing = input_handler
            .as_ref()
            .is_some_and(|input| input.read(cx).is_composing());
        let selection_gesture_active = input_handler.as_ref().is_some_and(|input| {
            tools
                .read(cx)
                .has_active_selection_gesture(input.read(cx).binding())
        });
        let selection_update_pending =
            terminal_tools_runtime::resolve_owner(self, &tools, &session_id, cx)
                .is_some_and(|owner| self.terminal_tools_runtime.selection_may_be_present(&owner));
        let suggestion_anchor_available = suggestion_overlay::anchor_available(
            &snapshot,
            selection_gesture_active || selection_update_pending,
        );
        let blink_visible = !self.cursor_blink_enabled || self.cursor_blink_phase_visible;
        let right_click_behavior = self
            .settings_snapshot
            .as_ref()
            .map(|settings| settings.terminal.right_click_behavior)
            .unwrap_or_default();
        let terminal_body_opacity = ThemeTokens::current(window, cx)
            .materials
            .terminal_body_opacity;
        #[cfg(target_os = "macos")]
        let mac_option_is_meta = preferences::interaction_policy(self)
            .map(|policy| policy.mac_option_is_meta())
            .unwrap_or_else(|| TerminalSettings::default().mac_option_is_meta);
        #[cfg(not(target_os = "macos"))]
        let mac_option_is_meta = false;
        let (quick_select_matches, quick_select_prefix) =
            self.quick_select_frame(self.terminal_view_bindings.get(&session_id), &snapshot);
        let canvas = terminal_canvas(
            TerminalCanvasFrame {
                theme: ThemeTokens::current(window, cx),
                view_binding: self.terminal_view_bindings.get(&session_id).cloned(),
                snapshot: Some(self.keyboard_copy_snapshot(
                    self.terminal_view_bindings.get(&session_id),
                    snapshot.clone(),
                )),
                ime_preview,
                mac_option_is_meta,
                metrics: self.terminal_metrics.clone(),
                overlays,
                cursor_blink_phase_visible: blink_visible,
                visual_bell_active: self.visual_bells.contains_key(&session_id),
                quick_select_matches,
                quick_select_prefix,
                copy_mode_cursor: self
                    .keyboard_copy_cursor(self.terminal_view_bindings.get(&session_id)),
                on_external_files_dropped: match projection.target.as_ref() {
                    Some(SessionTarget::Local(_)) => self
                        .terminal_command_contexts
                        .get(&session_id)
                        .filter(|cached| {
                            self.terminal_view_bindings.get(&session_id) == Some(&cached.binding)
                        })
                        .map(|cached| ExternalFileDropHandler::Local(cached.context.shell_dialect)),
                    Some(SessionTarget::Ssh(_)) => input_handler.as_ref().map(|input| {
                        ssh_file_drop::handler(
                            cx.entity().downgrade(),
                            input.clone(),
                            tools.clone(),
                        )
                    }),
                    _ => None,
                },
            },
            cx.entity(),
            input_handler.clone(),
            tools,
            focus.clone(),
            right_click_behavior,
        );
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
