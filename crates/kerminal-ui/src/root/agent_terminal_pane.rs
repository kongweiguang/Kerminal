//! Agent 右栏内嵌终端窗格与工作台顶部横幅渲染模块，从 `RootView::render` 剥离长组合逻辑。
//!
//! 设计约束：
//! - 工具配置（会话绑定、日志可用性、命令块轨道、关键词高亮）在状态变更入口完成，
//!   不再于每帧 `render()` 中重复调用 `configure_terminal_tools`；
//! - 画布与搜索浮层作为兄弟节点挂载，保障 `TERMINAL_INPUT_CONTEXT` 稳定且不阻断浮层 Tab 焦点。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, ClickEvent, Context, Window, component::button::Button, div, prelude::*, px,
};
use kerminal_domain::sessions::SessionOwner;

#[cfg(target_os = "macos")]
use kerminal_application::preferences::TerminalSettings;

use super::{RootView, terminal_search_overlay::terminal_search_overlay_element};
use crate::{
    terminal_canvas::{TerminalCanvasFrame, terminal_canvas},
    theme::{ThemeTokens, terminal_background_color},
};

impl RootView {
    /// 构建 Agent 右栏内嵌终端画布与兄弟搜索浮层。
    ///
    /// @author kongweiguang
    pub(super) fn render_agent_terminal_pane(
        &mut self,
        theme: ThemeTokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (((session_id, snapshot), tools), agent_session_id) = self
            .agent_terminal_session_id
            .clone()
            .zip(self.agent_terminal_snapshot.clone())
            .zip(self.agent_terminal_tools.clone())
            .zip(self.selected_agent_session_id.clone())?;

        // 关键词规则、命令块轨道与会话绑定已在变更事件处同步；这里仅读取当前帧叠层投影。
        let (overlays, search_overlay) = tools.update(cx, |tools, _| {
            (tools.render_overlays(&snapshot), tools.search_overlay())
        });
        let input_handler = self.ensure_pane_input_handler(
            session_id.clone(),
            SessionOwner::Agent { agent_session_id },
            cx,
        );
        let (focus, ime_preview) = if let Some(input) = input_handler.as_ref() {
            let binding = input.read(cx).binding().clone();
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
        let blink_visible = !self.cursor_blink_enabled || self.cursor_blink_phase_visible;
        let right_click_behavior = self
            .settings_snapshot
            .as_ref()
            .map(|settings| settings.terminal.right_click_behavior)
            .unwrap_or_default();
        #[cfg(target_os = "macos")]
        let mac_option_is_meta = super::preferences::interaction_policy(self)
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
                on_external_files_dropped: None,
            },
            cx.entity(),
            input_handler.clone(),
            tools,
            focus.clone(),
            right_click_behavior,
        );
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

    /// 收集工作台顶部仅在异常或待处理状态下挂载的横幅；RDP 全屏与常态保持零占位。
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
