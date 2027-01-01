//! MCP status cards and lifecycle buttons.
//!
//! @author kongweiguang

use gpui_kit::{
    ClickEvent, Context, IntoElement, Window,
    component::{
        Disableable, Sizable as _,
        button::{Button, ButtonVariants},
    },
    div,
    prelude::*,
    px,
};
use kerminal_application::mcp_runtime::{McpRuntimeSnapshot, McpRuntimeState};

use crate::theme::ThemeTokens;
use crate::ui_button::icon_button;

use super::{McpRuntimePanel, RuntimeOperation};

impl McpRuntimePanel {
    /// It consists of several independent components: status information, actual endpoint details, client JSON data, and retry-allowed actions.
    pub(super) fn render_panel(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        let snapshot = self.snapshot.clone();
        let start_label =
            if snapshot.state == McpRuntimeState::Failed || snapshot.endpoint_sync_pending {
                crate::locale::text("重试启动", "Retry start")
            } else {
                crate::locale::text("启动服务", "Start server")
            };
        let stop_label =
            if self.operation == Some(RuntimeOperation::Stop) || snapshot.endpoint_sync_pending {
                crate::locale::text("重试停止 / 同步", "Retry stop / sync")
            } else {
                crate::locale::text("停止服务", "Stop server")
            };
        let client_json = snapshot.client_json.clone();
        let controls = render_controls(self, theme, start_label, stop_label, cx);

        div()
            .id("mcp-runtime-panel")
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .overflow_y_scroll()
            .bg(theme.background)
            .text_color(theme.foreground)
            .p_4()
            .child(render_header(theme, &snapshot))
            .child(controls)
            .child(render_endpoint(theme, &snapshot))
            .when_some(client_json, |panel, config| {
                panel.child(render_client_config(theme, config))
            })
            .when_some(self.status.clone(), |panel, status| {
                panel.child(
                    div()
                        .id("mcp-runtime-message")
                        .w_full()
                        .p_3()
                        .rounded_md()
                        .bg(theme.panel)
                        .text_size(px(12.))
                        .text_color(if snapshot.failure_reason.is_some() {
                            theme.error
                        } else {
                            theme.muted
                        })
                        .child(status),
                )
            })
    }
}

/// The summary at the top remains clear in terms of semantics. Options like “Synchronizing” and “Stopping” are not displayed as “Running” or “Stopped”.
fn render_header(theme: ThemeTokens, snapshot: &McpRuntimeSnapshot) -> impl IntoElement {
    div()
        .id("mcp-runtime-header")
        .w_full()
        .p_4()
        .rounded_lg()
        .bg(theme.panel)
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_size(px(16.))
                .child(crate::locale::text("MCP 服务", "MCP server")),
        )
        .child(
            div()
                .text_size(px(12.))
                .text_color(state_color(theme, snapshot.state))
                .child(state_label(snapshot.state)),
        )
        .when_some(snapshot.unavailable_reason.clone(), |header, reason| {
            header.child(
                div()
                    .text_size(px(11.))
                    .text_color(theme.muted)
                    .child(reason),
            )
        })
}

/// Only the explicit refresh commands are compressed into icons. Start, stop, and cancel actions
/// still display the actual service lifecycle actions. The stop timeout retains the “owner” status,
/// and the same button becomes a retry option. The semantics of retry cannot be changed simply by
/// changing the icon.
///
/// @author kongweiguang
fn render_controls(
    panel: &mut McpRuntimePanel,
    theme: ThemeTokens,
    start_label: gpui_kit::SharedString,
    stop_label: gpui_kit::SharedString,
    cx: &mut Context<McpRuntimePanel>,
) -> impl IntoElement {
    let busy = panel.operation.is_some();
    let starting = panel.operation == Some(RuntimeOperation::Start);
    let unavailable = panel.snapshot.state == McpRuntimeState::Unavailable;
    let start_unavailable = !matches!(
        panel.snapshot.state,
        McpRuntimeState::Stopped | McpRuntimeState::Synchronizing | McpRuntimeState::Failed
    );
    let has_owner_or_pending_sync =
        panel.snapshot.endpoint.is_some() || panel.snapshot.endpoint_sync_pending;
    let copy_available = panel.snapshot.client_json.is_some();

    div()
        .id("mcp-runtime-controls")
        .w_full()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_2()
        .child(
            Button::new("mcp-runtime-start")
                .label(if busy && starting {
                    crate::locale::text("启动中…", "Starting…")
                } else {
                    start_label
                })
                .when(!unavailable && !start_unavailable, Button::primary)
                .disabled(busy || unavailable || start_unavailable)
                .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| panel.start(cx))),
        )
        .child(
            Button::new("mcp-runtime-stop")
                .compact()
                .label(if busy && !starting {
                    crate::locale::text("停止中…", "Stopping…")
                } else {
                    stop_label
                })
                .disabled(busy || unavailable || !has_owner_or_pending_sync)
                .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| panel.stop(cx))),
        )
        .when(starting, |controls| {
            controls.child(
                Button::new("mcp-runtime-cancel-start")
                    .compact()
                    .label(crate::locale::text("取消启动", "Cancel start"))
                    .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| panel.cancel_start(cx))),
            )
        })
        .child(
            icon_button(
                "mcp-runtime-refresh",
                gpui_kit::assets::IconName::RefreshCw,
                crate::locale::text("刷新 MCP 服务状态", "Refresh MCP server status"),
            )
            .with_size(gpui_kit::component::Size::Medium)
            .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| panel.refresh(cx))),
        )
        .child(
            Button::new("mcp-runtime-copy")
                .compact()
                .icon(gpui_kit::assets::IconName::Copy)
                .label(crate::locale::text("复制客户端配置", "Copy client config"))
                .disabled(!copy_available)
                .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| panel.copy_client_config(cx))),
        )
        .bg(theme.background)
}

/// Displays the endpoint returned by the actual socket owner. It can still be used for troubleshooting during the stopping process, but no replication capabilities are available.
fn render_endpoint(theme: ThemeTokens, snapshot: &McpRuntimeSnapshot) -> impl IntoElement {
    let endpoint = snapshot
        .endpoint
        .clone()
        .unwrap_or_else(|| crate::locale::text("尚未绑定地址", "No endpoint bound").to_string());
    div()
        .id("mcp-runtime-endpoint")
        .w_full()
        .p_3()
        .rounded_md()
        .bg(theme.panel)
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .text_size(px(11.))
                .text_color(theme.muted)
                .child(crate::locale::text("HTTP endpoint", "HTTP endpoint")),
        )
        .child(
            div()
                .font_family("monospace")
                .text_size(px(12.))
                .child(endpoint),
        )
        .when(snapshot.endpoint_sync_pending, |card| {
            card.child(
                div()
                    .text_size(px(11.))
                    .text_color(theme.muted)
                    .child(crate::locale::text(
                        "Agent 工作区同步待完成；可重试对应操作。",
                        "Agent workspace synchronization is pending; retry the current action.",
                    )),
            )
        })
}

/// Only the client JSON, endpoint, and copy button data published by the controller when it is fully running are displayed. All these data are based on the same snapshot.
fn render_client_config(theme: ThemeTokens, config: String) -> impl IntoElement {
    div()
        .id("mcp-runtime-client-config")
        .w_full()
        .p_3()
        .rounded_md()
        .bg(theme.panel)
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .text_size(px(11.))
                .text_color(theme.muted)
                .child(crate::locale::text("客户端配置", "Client configuration")),
        )
        .child(
            div()
                .w_full()
                .p_2()
                .rounded_md()
                .bg(theme.background)
                .font_family("monospace")
                .text_size(px(11.))
                .child(config),
        )
}

/// The names of stable states are mapped according to the UI locale. The internal enum names are not exposed to the interface directly.
fn state_label(state: McpRuntimeState) -> gpui_kit::SharedString {
    match state {
        McpRuntimeState::Unavailable => crate::locale::text("不可用", "Unavailable"),
        McpRuntimeState::Stopped => crate::locale::text("已停止", "Stopped"),
        McpRuntimeState::Starting => crate::locale::text("启动中", "Starting"),
        McpRuntimeState::Synchronizing => {
            crate::locale::text("同步 Agent 工作区", "Syncing Agent workspaces")
        }
        McpRuntimeState::Running => crate::locale::text("运行中", "Running"),
        McpRuntimeState::Stopping => crate::locale::text("停止中", "Stopping"),
        McpRuntimeState::Failed => crate::locale::text("启动失败", "Start failed"),
    }
}

/// Distinguish between errors, running states, and transitional conditions based on semantic tokens. This distinction does not change with the application’s brand palette.
///
/// @author kongweiguang
fn state_color(theme: ThemeTokens, state: McpRuntimeState) -> gpui_kit::Hsla {
    match state {
        McpRuntimeState::Unavailable | McpRuntimeState::Failed => theme.error,
        McpRuntimeState::Running => theme.success,
        _ => theme.muted,
    }
}
