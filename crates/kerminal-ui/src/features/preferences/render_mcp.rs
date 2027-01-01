//! Native settings page for MCP listener and connection information.
//!
//! @author kongweiguang

use gpui_kit::{
    ClickEvent, Context, FontWeight, Hsla, IntoElement, SharedString,
    assets::IconName,
    base::TestSupportExt as _,
    component::{
        Disableable as _, Icon, Selectable as _,
        button::{Button, ButtonGroup, ButtonVariants as _},
    },
    div,
    prelude::*,
    px, rems,
};
use kerminal_application::{mcp_runtime::McpRuntimeState, preferences::settings::McpBindMode};

use super::{
    layout::{
        settings_badge, settings_block, settings_disclosure, settings_field_label, settings_group,
        settings_group_body, settings_inline_notice, settings_page_header, settings_row,
        settings_scroll_page, settings_section_heading,
    },
    panel::{
        McpAccessMode, McpConfigTarget, McpStdioClient, PreferencesPanel,
        render_stdio_client_config,
    },
};
use crate::theme::ThemeTokens;

impl PreferencesPanel {
    /// The top uniformly distinguishes "local stdio" from "HTTP service": the former gives Claude/Codex/Pi
    /// configuration directly without opening the desktop, while the latter keeps the listener draft, start/stop, and LAN token protection, avoiding the two integration modes interfering on the same screen.
    ///
    /// @author kongweiguang
    pub(super) fn render_mcp_settings(
        &mut self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let access_mode = self.mcp_settings.access_mode;
        let is_stdio = access_mode == McpAccessMode::Stdio;
        let snapshot = self.connectivity.current_mcp_snapshot();
        let busy = self.connectivity.mcp_operation.is_some() || self.mcp_settings.busy;
        let state = if busy {
            if self.mcp_settings.busy || self.connectivity.mcp_starting() {
                McpRuntimeState::Starting
            } else {
                McpRuntimeState::Stopping
            }
        } else {
            snapshot.state
        };
        let running = state == McpRuntimeState::Running;
        let stopping = state == McpRuntimeState::Stopping;
        let toggle_label = if busy || state == McpRuntimeState::Starting {
            if state == McpRuntimeState::Starting {
                crate::locale::text("启动中…", "Starting…")
            } else {
                crate::locale::text("停止中…", "Stopping…")
            }
        } else if running {
            crate::locale::text("停止", "Stop")
        } else if stopping {
            crate::locale::text("重试停止", "Retry stop")
        } else if state == McpRuntimeState::Synchronizing {
            crate::locale::text("重试同步", "Retry sync")
        } else {
            crate::locale::text("启动", "Start")
        };
        let toggle_available = match state {
            McpRuntimeState::Unavailable | McpRuntimeState::Starting => false,
            McpRuntimeState::Running | McpRuntimeState::Stopping => {
                snapshot.endpoint.is_some() || snapshot.endpoint_sync_pending
            }
            _ => true,
        };
        let current_lan = snapshot.bind_mode == McpBindMode::Lan;
        // The auto-start preference only comes from authoritative read-back; the abandon entry is only offered when manual start failed or a sync is pending retry,
        // no persistent control is added in normal state, and a true preference is not treated as a running listener.
        let auto_start_abandonable = self.mcp_settings.confirmed_auto_start
            && !busy
            && match state {
                McpRuntimeState::Stopped | McpRuntimeState::Failed => true,
                McpRuntimeState::Synchronizing => snapshot.endpoint_sync_pending,
                _ => false,
            };
        let running_port = snapshot.endpoint.as_deref().and_then(endpoint_port);
        let selected_address = self
            .mcp_settings
            .selected_address
            .filter(|address| self.mcp_settings.addresses.contains(address));
        let lan_target =
            running && current_lan && self.mcp_settings.config_target == McpConfigTarget::Lan;
        let addresses_pending =
            self.mcp_settings.addresses_loading || self.mcp_settings.addresses_generation == 0;
        let lan_target_ready = lan_target && selected_address.is_some();
        let lan_target_loading = lan_target && selected_address.is_none() && addresses_pending;
        let lan_target_empty = lan_target && selected_address.is_none() && !addresses_pending;
        let lan_url = selected_address
            .zip(running_port)
            .map(|(address, port)| format!("http://{address}:{port}/mcp"));
        let local_url = snapshot
            .endpoint
            .as_deref()
            .map(|endpoint| listening_address(endpoint, false));
        let target_url = if lan_target_ready {
            lan_url.clone()
        } else {
            local_url.clone()
        };
        let listen_endpoint = snapshot.endpoint.as_deref().map_or_else(
            || crate::locale::text("启动后显示", "Available after startup").to_string(),
            |endpoint| listening_address(endpoint, current_lan),
        );
        let local_json = if busy {
            None
        } else {
            self.connectivity.pretty_client_json(&snapshot)
        };
        let json_display = if !running {
            crate::locale::text("启动后显示", "Available after startup").to_string()
        } else if lan_target_loading {
            crate::locale::text("正在读取可用网卡地址…", "Loading network addresses…").to_string()
        } else if lan_target_empty {
            crate::locale::text("未发现可用的局域网地址", "No local network address found")
                .to_string()
        } else if lan_target_ready {
            lan_url.as_deref().map(masked_lan_json).unwrap_or_else(|| {
                crate::locale::text("启动后显示", "Available after startup").to_string()
            })
        } else {
            local_json.clone().unwrap_or_else(|| {
                crate::locale::text("启动后显示", "Available after startup").to_string()
            })
        };
        let connect_display = if lan_target_loading {
            crate::locale::text("正在读取…", "Loading…").to_string()
        } else if lan_target_empty {
            crate::locale::text("未发现可用的局域网地址", "No local network address found")
                .to_string()
        } else {
            target_url.clone().unwrap_or_else(|| {
                crate::locale::text("启动后显示", "Available after startup").to_string()
            })
        };
        let copy_is_lan = lan_target;
        let target_available = if copy_is_lan {
            lan_target_ready
        } else {
            local_json.is_some()
        };
        let copy_enabled = !busy && !self.mcp_settings.busy && target_available;
        let locked = busy || self.mcp_settings.busy || self.settings_controls_locked();
        let invalid_port = self.settings.is_some() && self.mcp_settings.valid_port(cx).is_none();
        let restart_pending = running
            && (self.mcp_settings.bind_mode != snapshot.bind_mode
                || self.mcp_settings.valid_port(cx) != running_port);
        let draft_lan = self.mcp_settings.bind_mode == McpBindMode::Lan;
        let port = super::render_settings::settings_input(&self.mcp_settings.port, theme)
            .disabled(locked || self.mcp_settings.outcome_unknown)
            .when(invalid_port, |input| input.border_color(theme.error))
            .aria_label(crate::locale::text("监听端口", "Listening port"));
        let port = gpui_kit::Styled::w(port, rems(7.));

        let access_button = |mode, id, label| {
            Button::new(id)
                .compact()
                .outline()
                .selected(access_mode == mode)
                .toggled(access_mode == mode)
                .label(label)
                .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                    panel.select_mcp_access_mode(mode, cx)
                }))
        };
        let mode_button = |mode, id, label| {
            Button::new(id)
                .compact()
                .outline()
                .selected(self.mcp_settings.bind_mode == mode)
                .toggled(self.mcp_settings.bind_mode == mode)
                .label(label)
                .disabled(locked || self.mcp_settings.outcome_unknown)
                .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                    panel.select_mcp_bind_mode(mode, cx)
                }))
        };

        let mode_description = if is_stdio {
            crate::locale::text(
                "无需打开 Kerminal 桌面，由 AI 客户端自动拉起。",
                "No Kerminal window required. Launched automatically by your AI client.",
            )
        } else {
            crate::locale::text(
                "用于操作已打开的终端标签页、内置助手或局域网连接。",
                "For open terminal tabs, the built-in agent, or LAN clients.",
            )
        };
        let mode_switcher = ButtonGroup::new("mcp-access-mode")
            .child(access_button(
                McpAccessMode::Stdio,
                "mcp-access-mode-stdio",
                crate::locale::text("本地 stdio", "Local stdio"),
            ))
            .child(access_button(
                McpAccessMode::Http,
                "mcp-access-mode-http",
                crate::locale::text("HTTP 服务", "HTTP server"),
            ));

        let header_block = settings_block().child(settings_page_header(
            "MCP",
            Some(mode_description),
            Some(mode_switcher.into_any_element()),
            theme,
        ));

        if is_stdio {
            return settings_scroll_page("preferences-mcp-settings", &self.content_scroll, theme)
                .child(header_block)
                .child(self.render_mcp_stdio_section(theme, cx));
        }

        let (state_label, state_tone) = mcp_runtime_status_badge(state, theme);
        let status_summary = if running {
            SharedString::from(listen_endpoint.clone())
        } else if state == McpRuntimeState::Failed {
            crate::locale::text(
                "上次启动未成功，请检查端口或下方错误信息后重试。",
                "Last startup failed. Check the port or error below and retry.",
            )
        } else if state == McpRuntimeState::Unavailable {
            crate::locale::text(
                "当前运行环境未装配 MCP HTTP 服务。",
                "MCP HTTP server is unavailable in this environment.",
            )
        } else {
            crate::locale::text(
                "启动后将开放本机或局域网 MCP HTTP 端点。",
                "Start to expose the local or LAN MCP HTTP endpoint.",
            )
        };

        let mut toggle_button = Button::new("mcp-settings-toggle")
            .compact()
            .icon(
                Icon::new(if running || stopping {
                    IconName::PowerOff
                } else {
                    IconName::Power
                })
                .size(theme.metrics.icon_size),
            )
            .label(toggle_label)
            .loading(busy)
            .disabled(
                !toggle_available
                    || locked
                    || self.mcp_settings.outcome_unknown
                    || (!running && !stopping && (invalid_port || self.mcp_settings.conflict)),
            )
            .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| panel.toggle_mcp_settings(cx)));
        toggle_button = if running || stopping {
            toggle_button.outline()
        } else {
            toggle_button.primary()
        };

        let status_card = settings_block().child(
            settings_group(theme).child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .px(theme.metrics.panel_padding)
                    .py(theme.metrics.gap * 1.25)
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(theme.metrics.gap)
                    .child(
                        div()
                            .flex_1()
                            .min_w(rems(12.))
                            .flex()
                            .items_center()
                            .gap(theme.metrics.gap)
                            .child(
                                Icon::new(IconName::Server)
                                    .size(theme.metrics.icon_size)
                                    .text_color(if running { theme.accent } else { theme.muted })
                                    .flex_shrink_0(),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_wrap()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_size(theme.text_sm)
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(theme.foreground)
                                                    .child(crate::locale::text(
                                                        "HTTP 服务状态",
                                                        "HTTP server status",
                                                    )),
                                            )
                                            .child(mcp_status_pill(state_label, state_tone, theme)),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme.text_xs)
                                            .text_color(theme.muted)
                                            .when(running, |el| el.font_family("monospace"))
                                            .child(status_summary),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .when(auto_start_abandonable, |row| {
                                // When the preference is still true after a start failure, use the same manual-stop entry to turn it off;
                                // that action does not depend on the port draft or endpoint, making recovery easy on port conflicts.
                                row.child(
                                    Button::new("mcp-auto-start-disable")
                                        .compact()
                                        .custom(super::render_settings::settings_ghost_variant(
                                            theme, cx,
                                        ))
                                        .label(crate::locale::text(
                                            "关闭自动启动",
                                            "Turn off auto start",
                                        ))
                                        .disabled(locked || self.mcp_settings.outcome_unknown)
                                        .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                            panel.disable_mcp_auto_start(cx)
                                        })),
                                )
                            })
                            .child(toggle_button),
                    ),
            ),
        );

        let listening_section = settings_block()
            .gap(theme.metrics.gap)
            .child(settings_section_heading(
                crate::locale::text("监听设置", "Listening settings"),
                None,
                theme,
            ))
            .child(
                settings_group(theme)
                    .child(settings_row(
                        None,
                        crate::locale::text("监听端口", "Listening port"),
                        Some(crate::locale::text(
                            "1–65535，下次启动时生效",
                            "1–65535. Used on next start.",
                        )),
                        div()
                            .flex()
                            .flex_col()
                            .items_end()
                            .gap_1()
                            .child(div().id("mcp-settings-port").child(port))
                            .when(invalid_port, |field| {
                                field.child(
                                    div()
                                        .id("mcp-port-validation")
                                        .text_size(theme.text_xs)
                                        .text_color(theme.error)
                                        .child(crate::locale::text(
                                            "请输入 1–65535",
                                            "Enter 1–65535",
                                        )),
                                )
                            }),
                        false,
                        theme,
                    ))
                    .child(settings_row(
                        None,
                        crate::locale::text("监听范围", "Listening scope"),
                        Some(if draft_lan {
                            crate::locale::text(
                                "需令牌连接，仅在可信网络使用。",
                                "Token required. Use on trusted networks only.",
                            )
                        } else {
                            crate::locale::text(
                                "仅允许此电脑上的客户端连接。",
                                "Only clients on this computer can connect.",
                            )
                        }),
                        ButtonGroup::new("mcp-bind-mode")
                            .disabled(locked || self.mcp_settings.outcome_unknown)
                            .child(mode_button(
                                McpBindMode::Loopback,
                                "mcp-bind-loopback",
                                crate::locale::text("仅本机", "Local only"),
                            ))
                            .child(mode_button(
                                McpBindMode::Lan,
                                "mcp-bind-lan",
                                crate::locale::text("局域网", "Local network"),
                            )),
                        true,
                        theme,
                    ))
                    .when(restart_pending, |group| {
                        group.child(
                            div()
                                .id("mcp-settings-restart-hint")
                                .w_full()
                                .border_t_1()
                                .border_color(theme.border)
                                .px(theme.metrics.panel_padding)
                                .py(theme.metrics.gap)
                                .text_size(theme.text_xs)
                                .text_color(theme.warning)
                                .child(crate::locale::text(
                                    "监听范围或端口与当前运行服务不一致，停止后重新启动生效。",
                                    "Listening scope or port differs from the running server. Stop and start again to apply.",
                                ))
                                .test_support(),
                        )
                    }),
            )
            .when(
                self.mcp_settings.conflict || self.mcp_settings.outcome_unknown,
                |section| {
                    let tone = if self.mcp_settings.outcome_unknown {
                        theme.warning
                    } else {
                        theme.error
                    };
                    section.child(
                        div()
                            .w_full()
                            .rounded(theme.control_radius)
                            .border_1()
                            .border_color(tone.opacity(0.24))
                            .bg(tone.opacity(0.08))
                            .px(theme.metrics.panel_padding)
                            .py(theme.metrics.gap)
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap(theme.metrics.gap)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(rems(10.))
                                    .text_size(theme.text_xs)
                                    .text_color(tone)
                                    .child(if self.mcp_settings.outcome_unknown {
                                        crate::locale::text(
                                            "上次设置写入结果未确认，请先核对当前配置。",
                                            "The previous settings update outcome is unknown. Check the current state first.",
                                        )
                                    } else {
                                        crate::locale::text(
                                            "设置已在其他位置更改，请先重新读取。",
                                            "Settings changed elsewhere. Reload before starting.",
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .when(!self.mcp_settings.outcome_unknown, |row| {
                                        row.child(
                                            Button::new("mcp-settings-reset")
                                                .compact()
                                                .custom(
                                                    super::render_settings::settings_ghost_variant(
                                                        theme, cx,
                                                    ),
                                                )
                                                .label(crate::locale::text("重新读取", "Reload"))
                                                .disabled(locked)
                                                .on_click(cx.listener(
                                                    |panel, _: &ClickEvent, window, cx| {
                                                        panel.reset_mcp_settings(window, cx)
                                                    },
                                                )),
                                        )
                                    })
                                    .when(self.mcp_settings.outcome_unknown, |row| {
                                        row.child(
                                            Button::new("mcp-settings-check")
                                                .compact()
                                                .outline()
                                                .label(crate::locale::text(
                                                    "核对结果",
                                                    "Check result",
                                                ))
                                                .on_click(cx.listener(
                                                    |panel, _: &ClickEvent, _, cx| {
                                                        panel.check_mcp_settings(cx)
                                                    },
                                                )),
                                        )
                                    }),
                            ),
                    )
                },
            )
            .when_some(self.mcp_settings.message.clone(), |section, status| {
                section.child(if self.mcp_settings.is_error {
                    settings_inline_notice(IconName::CircleAlert, status, theme.error, theme)
                } else {
                    settings_inline_notice(IconName::Info, status, theme.muted, theme)
                })
            });

        let connection_body = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(theme.metrics.gap * 1.25)
            .child(info_row(
                "mcp-listen-address",
                crate::locale::text("监听地址", "Listen address"),
                &listen_endpoint,
                theme,
            ))
            .when(current_lan && running, |body| {
                body.child(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .text_size(theme.text_xs)
                                .text_color(theme.field_label)
                                .child(crate::locale::text("连接配置", "Connection")),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .child(
                                    Button::new("mcp-config-local")
                                        .compact()
                                        .outline()
                                        .selected(!lan_target)
                                        .toggled(!lan_target)
                                        .when(!lan_target, |button| {
                                            button.icon(Icon::new(IconName::Check).size(theme.text_xs))
                                        })
                                        .label(crate::locale::text("本机", "Local"))
                                        .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                            panel.select_mcp_config_target(
                                                McpConfigTarget::Local,
                                                None,
                                                cx,
                                            )
                                        })),
                                )
                                .children(self.mcp_settings.addresses.iter().copied().map(
                                    |address| {
                                        let selected =
                                            lan_target_ready && selected_address == Some(address);
                                        Button::new(format!("mcp-lan-address-{address}"))
                                            .compact()
                                            .outline()
                                            .selected(selected)
                                            .toggled(selected)
                                            .when(selected, |button| {
                                                button.icon(
                                                    Icon::new(IconName::Check).size(theme.text_xs),
                                                )
                                            })
                                            .label(address.to_string())
                                            .on_click(cx.listener(
                                                move |panel, _: &ClickEvent, _, cx| {
                                                    panel.select_mcp_config_target(
                                                        McpConfigTarget::Lan,
                                                        Some(address),
                                                        cx,
                                                    )
                                                },
                                            ))
                                    },
                                ))
                                .child(
                                    Button::new("mcp-lan-refresh")
                                        .compact()
                                        .custom(super::render_settings::settings_ghost_variant(
                                            theme, cx,
                                        ))
                                        .icon(IconName::RefreshCw)
                                        .loading(self.mcp_settings.addresses_loading)
                                        .disabled(self.mcp_settings.addresses_loading)
                                        .label(crate::locale::text("重新读取", "Reload"))
                                        .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                            panel.refresh_mcp_addresses(cx)
                                        })),
                                ),
                        )
                        .when(self.mcp_settings.addresses.is_empty(), |section| {
                            section.child(
                                div()
                                    .id("mcp-lan-addresses-empty")
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(
                                        if lan_target_loading || self.mcp_settings.addresses_loading
                                        {
                                            crate::locale::text(
                                                "正在读取可用网卡地址…",
                                                "Loading network addresses…",
                                            )
                                        } else {
                                            crate::locale::text(
                                                "未发现可用的局域网地址",
                                                "No local network address found",
                                            )
                                        },
                                    )
                                    .test_support(),
                            )
                        }),
                )
                .child(info_row(
                    "mcp-connect-address",
                    crate::locale::text("连接地址", "Connect address"),
                    &connect_display,
                    theme,
                ))
            })
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.field_label)
                                    .child("JSON"),
                            )
                            .child(
                                Button::new("mcp-settings-copy-json")
                                    .compact()
                                    .outline()
                                    .icon(
                                        Icon::new(if self.connectivity.mcp_copied {
                                            IconName::Check
                                        } else {
                                            IconName::Copy
                                        })
                                        .size(theme.metrics.icon_size),
                                    )
                                    .label(if self.connectivity.mcp_copied {
                                        crate::locale::text("已复制", "Copied")
                                    } else if copy_is_lan {
                                        crate::locale::text("复制局域网配置", "Copy LAN config")
                                    } else {
                                        crate::locale::text("复制 JSON", "Copy JSON")
                                    })
                                    .disabled(!copy_enabled)
                                    .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                        panel.copy_mcp_config(cx)
                                    })),
                            ),
                    )
                    .when_some(self.connectivity.mcp_copy_error.clone(), |body, error| {
                        body.child(settings_inline_notice(
                            IconName::CircleAlert,
                            error,
                            theme.error,
                            theme,
                        ))
                    })
                    .when(lan_target_ready, |body| {
                        body.child(
                            div()
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .child(crate::locale::text(
                                    "访问令牌仅在复制时填入，不会显示在页面中。",
                                    "The access token is only added when copying and is never shown here.",
                                )),
                        )
                    })
                    .child(
                        div()
                            .id("mcp-json-preview")
                            .w_full()
                            // Reserve enough height to fully show the HTTP config with headers (11 lines plus scrollbar allowance); longer content still scrolls vertically.
                            .max_h(rems(18.))
                            .overflow_y_scroll()
                            .overflow_x_scroll()
                            .p_3()
                            .rounded(theme.control_radius)
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.code_surface())
                            .font_family("monospace")
                            .text_size(theme.text_xs)
                            .child(json_display),
                    ),
            );

        let connection_summary: SharedString = if running {
            listen_endpoint.into()
        } else {
            crate::locale::text("启动后显示", "Available after startup")
        };

        let disclosure = settings_block().child(settings_disclosure(
            super::layout::SettingsDisclosureSpec {
                button_id: "mcp-connection-info-toggle".into(),
                title: crate::locale::text("连接信息", "Connection information"),
                summary: Some(connection_summary),
                expanded: self.connectivity.mcp_connection_expanded,
                disabled: false,
            },
            cx.listener(|panel, _: &ClickEvent, _, cx| {
                panel.connectivity.mcp_connection_expanded =
                    !panel.connectivity.mcp_connection_expanded;
                if panel.connectivity.mcp_connection_expanded {
                    panel.refresh_mcp_addresses(cx);
                }
                cx.notify();
            }),
            Some(connection_body.into_any_element()),
            theme,
            cx,
        ));

        let runtime_error = self
            .connectivity
            .mcp_status
            .clone()
            .filter(|_| self.connectivity.mcp_status_is_error);

        settings_scroll_page("preferences-mcp-settings", &self.content_scroll, theme)
            .child(header_block)
            .child(status_card)
            .child(listening_section)
            .child(disclosure)
            .when_some(runtime_error, |page, status| {
                page.child(settings_block().child(settings_inline_notice(
                    IconName::CircleAlert,
                    status,
                    theme.error,
                    theme,
                )))
            })
    }

    /// Render the minimal local stdio MCP view: command path + Claude / Codex / Pi templates + one-click copy.
    /// No standalone install, version update, or Node.js checks are shown, keeping the lightweight mental model of distribution alongside the main application.
    ///
    /// @author kongweiguang
    fn render_mcp_stdio_section(
        &self,
        theme: ThemeTokens,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let launch = self.mcp_settings.stdio_launch.as_ref();
        let client = self.mcp_settings.stdio_client;
        let command_display = launch.map_or_else(
            || {
                crate::locale::text(
                    "无法确定 kerminal-mcp 路径",
                    "kerminal-mcp path unavailable",
                )
                .to_string()
            },
            |info| info.command.clone(),
        );
        let config_display = launch.map_or_else(
            || {
                crate::locale::text(
                    "当前构建未提供 kerminal-mcp 路径。",
                    "kerminal-mcp path is unavailable in this build.",
                )
                .to_string()
            },
            |info| render_stdio_client_config(info, client),
        );
        let client_hint = match client {
            McpStdioClient::Claude => crate::locale::text(
                "配置文件：.mcp.json 或 ~/.claude.json",
                "Config: .mcp.json or ~/.claude.json",
            ),
            McpStdioClient::Codex => crate::locale::text(
                "配置文件：~/.codex/config.toml",
                "Config: ~/.codex/config.toml",
            ),
            McpStdioClient::Pi => crate::locale::text(
                "配置文件：~/.pi/agent/mcp.json",
                "Config: ~/.pi/agent/mcp.json",
            ),
        };
        let copy_available = launch.is_some();
        let executable_missing = launch.is_some_and(|info| !info.executable_exists);
        let client_button = |target, id, label: &'static str| {
            Button::new(id)
                .compact()
                .outline()
                .selected(client == target)
                .toggled(client == target)
                .label(label)
                .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                    panel.select_mcp_stdio_client(target, cx)
                }))
        };

        settings_block()
            .gap(theme.metrics.section_gap)
            .child(
                settings_group(theme)
                    .child(
                        div()
                            .w_full()
                            .min_w(px(0.))
                            .px(theme.metrics.panel_padding)
                            .py(theme.metrics.gap * 1.25)
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap(theme.metrics.gap)
                            .child(div().flex_1().min_w(rems(12.)).child(info_row(
                                "mcp-stdio-command",
                                crate::locale::text("命令路径", "Command path"),
                                &command_display,
                                theme,
                            )))
                            .child(
                                Button::new("mcp-stdio-copy-command")
                                    .compact()
                                    .outline()
                                    .icon(
                                        Icon::new(if self.mcp_settings.stdio_path_copied {
                                            IconName::Check
                                        } else {
                                            IconName::Copy
                                        })
                                        .size(theme.metrics.icon_size),
                                    )
                                    .label(if self.mcp_settings.stdio_path_copied {
                                        crate::locale::text("已复制", "Copied")
                                    } else {
                                        crate::locale::text("复制路径", "Copy path")
                                    })
                                    .disabled(!copy_available)
                                    .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                        panel.copy_mcp_stdio_command(cx)
                                    })),
                            ),
                    )
                    .when(executable_missing, |group| {
                        group.child(
                            div()
                                .id("mcp-stdio-executable-missing")
                                .w_full()
                                .border_t_1()
                                .border_color(theme.border)
                                .px(theme.metrics.panel_padding)
                                .py(theme.metrics.gap)
                                .text_size(theme.text_xs)
                                .text_color(theme.warning)
                                .child(crate::locale::text(
                                    "未在程序目录找到 kerminal-mcp，请先构建或重新安装。",
                                    "kerminal-mcp was not found next to Kerminal. Build or reinstall it first.",
                                ))
                                .test_support(),
                        )
                    }),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(theme.metrics.gap)
                    .child(settings_section_heading(
                        crate::locale::text("客户端配置", "Client configuration"),
                        None,
                        theme,
                    ))
                    .child(
                        settings_group(theme).child(
                            settings_group_body(theme)
                                .gap(theme.metrics.gap)
                                .child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            ButtonGroup::new("mcp-stdio-client")
                                                .child(client_button(
                                                    McpStdioClient::Claude,
                                                    "mcp-stdio-client-claude",
                                                    "Claude",
                                                ))
                                                .child(client_button(
                                                    McpStdioClient::Codex,
                                                    "mcp-stdio-client-codex",
                                                    "Codex",
                                                ))
                                                .child(client_button(
                                                    McpStdioClient::Pi,
                                                    "mcp-stdio-client-pi",
                                                    "Pi",
                                                )),
                                        )
                                        .child(
                                            Button::new("mcp-stdio-copy-config")
                                                .compact()
                                                .outline()
                                                .icon(
                                                    Icon::new(if self.mcp_settings.stdio_copied {
                                                        IconName::Check
                                                    } else {
                                                        IconName::Copy
                                                    })
                                                    .size(theme.metrics.icon_size),
                                                )
                                                .label(if self.mcp_settings.stdio_copied {
                                                    crate::locale::text("已复制", "Copied")
                                                } else {
                                                    crate::locale::text("复制配置", "Copy config")
                                                })
                                                .disabled(!copy_available)
                                                .on_click(cx.listener(
                                                    |panel, _: &ClickEvent, _, cx| {
                                                        panel.copy_mcp_stdio_config(cx)
                                                    },
                                                )),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(theme.text_xs)
                                        .text_color(theme.muted)
                                        .child(client_hint),
                                )
                                .when_some(
                                    self.mcp_settings.stdio_copy_error.clone(),
                                    |body, error| {
                                        body.child(settings_inline_notice(
                                            IconName::CircleAlert,
                                            error,
                                            theme.error,
                                            theme,
                                        ))
                                    },
                                )
                                .child(
                                    div()
                                        .id("mcp-stdio-config-preview")
                                        .aria_label(config_display.clone())
                                        .w_full()
                                        // Fully fit the 10-line JSON preview containing env.KERMINAL_CONFIG_ROOT, avoiding the trailing closing brace being truncated.
                                        .max_h(rems(18.))
                                        .overflow_y_scroll()
                                        .overflow_x_scroll()
                                        .p_3()
                                        .rounded(theme.control_radius)
                                        .border_1()
                                        .border_color(theme.border)
                                        .bg(theme.code_surface())
                                        .font_family("monospace")
                                        .text_size(theme.text_xs)
                                        .child(config_display)
                                        .test_support(),
                                ),
                        ),
                    ),
            )
    }
}

/// Map the MCP runtime snapshot into short status copy and semantic colors for the service status bar capsule.
///
/// @author kongweiguang
fn mcp_runtime_status_badge(state: McpRuntimeState, theme: ThemeTokens) -> (SharedString, Hsla) {
    match state {
        McpRuntimeState::Running => (crate::locale::text("运行中", "Running"), theme.success),
        McpRuntimeState::Starting => (crate::locale::text("启动中…", "Starting…"), theme.accent),
        McpRuntimeState::Stopping => (crate::locale::text("停止中…", "Stopping…"), theme.warning),
        McpRuntimeState::Synchronizing => {
            (crate::locale::text("同步中…", "Syncing…"), theme.accent)
        }
        McpRuntimeState::Failed => (crate::locale::text("启动失败", "Failed"), theme.error),
        McpRuntimeState::Stopped => (crate::locale::text("已停止", "Stopped"), theme.muted),
        McpRuntimeState::Unavailable => (crate::locale::text("不可用", "Unavailable"), theme.muted),
    }
}

/// Status capsule styling consistent with the About/Sync pages, expressing live service health with restraint.
///
/// @author kongweiguang
fn mcp_status_pill(label: SharedString, tone: Hsla, theme: ThemeTokens) -> impl IntoElement {
    settings_badge(label, Some(tone), false, theme)
}

/// Long addresses keep their own line, avoiding compressing the port and action buttons; the text also serves as an observable accessibility label.
///
/// @author kongweiguang
fn info_row(
    id: &'static str,
    label: SharedString,
    value: &str,
    theme: ThemeTokens,
) -> impl IntoElement {
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_1()
        .child(settings_field_label(label, theme))
        .child(
            div()
                .id(id)
                .aria_label(value.to_owned())
                .w_full()
                .min_w(px(0.))
                .font_family("monospace")
                .text_size(theme.text_xs)
                .text_color(theme.foreground)
                .child(value.to_owned())
                .test_support(),
        )
}

/// Read the actual port from the runtime endpoint for comparing the draft against the running listener.
fn endpoint_port(endpoint: &str) -> Option<u16> {
    endpoint
        .strip_prefix("http://")?
        .split('/')
        .next()?
        .rsplit_once(':')?
        .1
        .parse()
        .ok()
}

/// The LAN preview only exposes the address and mask; the real Bearer token is still only read by the runtime at copy time.
fn masked_lan_json(url: &str) -> String {
    let value = serde_json::json!({
        "mcpServers": {
            "kerminal": {
                "type": "http",
                "url": url,
                "headers": {
                    "Authorization": crate::locale::text(
                        "Bearer <复制时自动填入>",
                        "Bearer <filled on copy>",
                    ),
                },
            },
        },
    });
    serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string())
}

/// A running listener's display address follows the actual binding scope, while the port always comes from the real endpoint;
/// local targets show the loopback client configuration, LAN targets show the selected interface's masked configuration.
fn listening_address(endpoint: &str, lan: bool) -> String {
    let Some(rest) = endpoint.strip_prefix("http://") else {
        return endpoint.to_owned();
    };
    let (authority, path) = rest.split_once('/').unwrap_or((rest, "mcp"));
    let port = authority
        .rsplit_once(':')
        .map_or(authority, |(_, port)| port);
    let host = if lan { "0.0.0.0" } else { "127.0.0.1" };
    format!("http://{host}:{port}/{path}")
}
