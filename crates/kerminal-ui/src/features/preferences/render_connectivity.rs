//! 设置页内的外部启动与协议注册状态。
//!
//! @author kongweiguang

use gpui_kit::{
    ClickEvent, ClipboardItem, Context, IntoElement, StatefulInteractiveElement, Window,
    assets::IconName,
    component::{
        Disableable, FocusableExt as _,
        button::{Button, ButtonCustomVariant, ButtonVariants},
        switch::Switch,
    },
    div,
    prelude::*,
    px,
};
use kerminal_application::preferences::ExternalLaunchToolSetting;

use crate::theme::ThemeTokens;

use super::{
    layout::{
        settings_block, settings_disclosure, settings_group, settings_group_body,
        settings_group_inner_radius, settings_inline_notice, settings_page_header,
        settings_readable_width, settings_row, settings_scroll_page, settings_section_heading,
    },
    panel::PreferencesPanel,
    render_settings::{settings_choice_variant_fill, settings_ghost_variant},
};

const LAUNCH_COMMANDS: [(&str, &str); 9] = [
    ("PuTTY 参数", "kerminal.exe -ssh ${USER}@${HOST} -P ${PORT}"),
    (
        "MobaXterm 参数",
        "kerminal.exe -newtab \"ssh -p ${PORT} ${USER}@${HOST}\"",
    ),
    (
        "Xshell 参数",
        "kerminal.exe -url \"ssh://${USER}@${HOST}:${PORT}\"",
    ),
    (
        "SecureCRT 参数",
        "kerminal.exe /SSH2 /L ${USER} /P ${PORT} ${HOST}",
    ),
    ("OpenSSH 参数", "kerminal.exe -p ${PORT} -l ${USER} ${HOST}"),
    (
        "WinSCP / FileZilla SFTP URL",
        "kerminal.exe \"sftp://${USER}@${HOST}:${PORT}/path/\"",
    ),
    (
        "Kerminal flags",
        "kerminal.exe --external-ssh --host ${HOST} --port ${PORT} --user ${USER}",
    ),
    (
        "Kerminal JSON",
        "kerminal.exe --external-ssh-json \"{\\\"host\\\":\\\"${HOST}\\\",\\\"port\\\":${PORT},\\\"username\\\":\\\"${USER}\\\"}\"",
    ),
    (
        "Kerminal URL",
        "kerminal://ssh?host=${HOST}&port=${PORT}&user=${USER}&openSftp=true",
    ),
];

const LAUNCH_SOURCES: [(ExternalLaunchToolSetting, &str, &str); 7] = [
    (
        ExternalLaunchToolSetting::Putty,
        "PuTTY",
        "PuTTY / Plink 连接参数。",
    ),
    (
        ExternalLaunchToolSetting::Mobaxterm,
        "MobaXterm",
        "MobaXterm newtab / exec 参数。",
    ),
    (
        ExternalLaunchToolSetting::Xshell,
        "Xshell",
        "Xshell ssh:// URL 参数。",
    ),
    (
        ExternalLaunchToolSetting::Securecrt,
        "SecureCRT",
        "SecureCRT /SSH2 参数。",
    ),
    (
        ExternalLaunchToolSetting::Openssh,
        "OpenSSH",
        "OpenSSH ssh 命令参数。",
    ),
    (
        ExternalLaunchToolSetting::SftpClient,
        "SFTP 客户端参数",
        "WinSCP / FileZilla / 通用 SFTP URL 参数。",
    ),
    (
        ExternalLaunchToolSetting::KerminalNative,
        "Kerminal native",
        "Kerminal flags / JSON / URL。",
    ),
];

impl PreferencesPanel {
    /// 外部启动页采用统一限宽表单原语：顶部说明与安全提示、扁平分组开关与协议注册、
    /// 紧凑来源切换网格以及可折叠的一键复制命令示例，断点按真实可读宽度决策。
    ///
    /// @author kongweiguang
    pub(super) fn render_external_launch(
        &mut self,
        theme: ThemeTokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(settings) = self.settings.as_ref().map(|draft| draft.value().clone()) else {
            let message = self.settings_error.clone().unwrap_or_else(|| {
                if self.loading_settings {
                    crate::locale::text("正在读取设置…", "Loading preferences…").to_string()
                } else {
                    crate::locale::text("设置快照不可用。", "The settings snapshot is unavailable.")
                        .to_string()
                }
            });
            return div()
                .id("preferences-external-launch-loading")
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_color(if self.settings_error.is_some() {
                    theme.error
                } else {
                    theme.muted
                })
                .child(message);
        };
        let launch = settings.external_launch;
        let rem = window.rem_size().as_f32().max(12.0);
        let readable_width = settings_readable_width(&self.content_scroll, window);
        let source_columns = if readable_width < rem * 28.0 {
            1
        } else if readable_width < rem * 44.0 {
            2
        } else {
            3
        };
        let locked = self.settings_controls_locked();
        let protocol_action = super::panel::protocol::external_protocol_action(
            self.external_protocol.is_some(),
            self.external_protocol_status,
            self.external_protocol_loading,
            self.external_protocol_requires_refresh,
        );
        let show_protocol_refresh = self.external_protocol.is_some()
            && (self.external_protocol_requires_refresh || self.external_protocol_error.is_some());
        let protocol_status = if self.external_protocol_loading {
            crate::locale::text("正在读取协议状态…", "Reading protocol status…")
        } else if let Some(status) = self.external_protocol_status {
            if !status.supported {
                crate::locale::text(
                    "当前平台不提供生产级协议注册",
                    "Protocol registration is unavailable on this platform",
                )
            } else if status.registered {
                crate::locale::text("已为当前用户注册", "Registered for the current user")
            } else {
                crate::locale::text(
                    "未注册，外部链接不会唤起 Kerminal",
                    "Not registered; external links will not open Kerminal",
                )
            }
        } else {
            crate::locale::text(
                "无法读取协议注册状态",
                "Could not read protocol registration status",
            )
        };

        let allowed_source_count = LAUNCH_SOURCES
            .iter()
            .filter(|(tool, _, _)| !launch.disabled_tools.contains(tool))
            .count();
        let source_cards = LAUNCH_SOURCES
            .iter()
            .map(|(tool, label, description)| {
                let enabled = !launch.disabled_tools.contains(tool);
                let selected = *tool;
                let fill = if enabled {
                    theme.surface_selected()
                } else {
                    theme.muted_surface()
                };
                let border = if enabled {
                    theme.accent.opacity(0.45)
                } else {
                    theme.border
                };
                let hover = if enabled {
                    theme.surface_selected()
                } else {
                    theme.surface_hover()
                };
                let active = if enabled {
                    theme.surface_selected()
                } else {
                    theme.muted_surface()
                };
                let fg = theme.settings_choice_foreground(enabled);

                Button::new(format!("external-source-{selected:?}"))
                    .role(gpui_kit::Role::Switch)
                    .toggled(enabled)
                    .accessibility_label(crate::locale::text(
                        format!("允许 {label}"),
                        format!("Allow {label}"),
                    ))
                    .tab_stop(true)
                    .tab_index(0)
                    .focus_ring(true)
                    .outline()
                    .w_full()
                    .min_w(px(0.))
                    .h_auto()
                    .px(theme.metrics.gap * 1.25)
                    .py(theme.metrics.gap)
                    .rounded(theme.control_radius)
                    .border_1()
                    .border_color(border)
                    .disabled(locked)
                    .custom(
                        ButtonCustomVariant::new(cx)
                            .color(settings_choice_variant_fill(fill))
                            .foreground(fg)
                            .hover(hover)
                            .active(active),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .items_start()
                            .gap(px(4.))
                            .whitespace_normal()
                            .child(
                                div()
                                    .w_full()
                                    .min_w(px(0.))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(theme.metrics.gap)
                                    .child(
                                        div()
                                            .min_w(px(0.))
                                            .flex_1()
                                            .text_left()
                                            .whitespace_normal()
                                            .text_size(theme.text_sm)
                                            .font_weight(if enabled {
                                                gpui_kit::FontWeight::SEMIBOLD
                                            } else {
                                                theme.settings_medium_font_weight()
                                            })
                                            .text_color(fg)
                                            .child(*label),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .px(px(6.))
                                            .py(px(1.))
                                            .rounded(theme.radius_sm)
                                            .border_1()
                                            .border_color(if enabled {
                                                theme.accent.opacity(0.35)
                                            } else {
                                                theme.border
                                            })
                                            .bg(if enabled {
                                                theme.accent.opacity(0.14)
                                            } else {
                                                theme.muted_surface()
                                            })
                                            .text_size(px(11.))
                                            .text_color(if enabled {
                                                theme.accent
                                            } else {
                                                theme.muted
                                            })
                                            .child(if enabled {
                                                crate::locale::text("允许", "Allowed")
                                            } else {
                                                crate::locale::text("禁用", "Disabled")
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .text_left()
                                    .whitespace_normal()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(*description),
                            ),
                    )
                    .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                        panel.edit_settings(
                            |settings| {
                                let disabled = &mut settings.external_launch.disabled_tools;
                                if let Some(index) =
                                    disabled.iter().position(|item| *item == selected)
                                {
                                    disabled.remove(index);
                                } else {
                                    disabled.push(selected);
                                }
                            },
                            cx,
                        );
                    }))
            })
            .collect::<Vec<_>>();

        let inner_radius = settings_group_inner_radius(theme);
        let enabled_row = settings_row(
            Some(IconName::Power),
            crate::locale::text("启用外部 SSH 启动", "Enable external SSH launch"),
            Some(crate::locale::text(
                "允许外部命令行或协议链接直接拉起 SSH 会话。",
                "Allow external commands or protocol links to open SSH sessions.",
            )),
            Switch::new("external-launch-enabled")
                .track_size(px(40.), px(24.))
                .checked(launch.enabled)
                .disabled(locked)
                .accessibility_label(crate::locale::text(
                    "启用外部 SSH 启动",
                    "Enable external SSH launch",
                ))
                .on_change(cx.listener(|panel, value: &bool, _, cx| {
                    cx.stop_propagation();
                    panel.edit_settings(
                        |settings| {
                            settings.external_launch.enabled = *value;
                        },
                        cx,
                    );
                })),
            false,
            theme,
        )
        .id("external-launch-enabled-row")
        .rounded_t(inner_radius)
        .when(!locked, |row| {
            row.hover(|style| style.bg(theme.surface_hover()))
                .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                    panel.edit_settings(
                        |settings| {
                            settings.external_launch.enabled = !settings.external_launch.enabled;
                        },
                        cx,
                    );
                }))
        });

        let vendor_args_row = settings_row(
            Some(IconName::Terminal),
            crate::locale::text("接受常见终端参数", "Accept common terminal arguments"),
            Some(crate::locale::text(
                "兼容 PuTTY、MobaXterm、Xshell、SecureCRT 与 OpenSSH 参数格式。",
                "Accept PuTTY, MobaXterm, Xshell, SecureCRT, and OpenSSH argument formats.",
            )),
            Switch::new("external-launch-vendor-args")
                .track_size(px(40.), px(24.))
                .checked(launch.accept_vendor_args)
                .disabled(locked)
                .accessibility_label(crate::locale::text(
                    "接受常见终端参数",
                    "Accept common terminal arguments",
                ))
                .on_change(cx.listener(|panel, value: &bool, _, cx| {
                    cx.stop_propagation();
                    panel.edit_settings(
                        |settings| {
                            settings.external_launch.accept_vendor_args = *value;
                        },
                        cx,
                    );
                })),
            true,
            theme,
        )
        .id("external-launch-vendor-args-row")
        .when(!locked, |row| {
            row.hover(|style| style.bg(theme.surface_hover()))
                .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                    panel.edit_settings(
                        |settings| {
                            settings.external_launch.accept_vendor_args =
                                !settings.external_launch.accept_vendor_args;
                        },
                        cx,
                    );
                }))
        });

        let auto_sftp_row = settings_row(
            Some(IconName::FolderOpen),
            crate::locale::text("连接后自动打开 SFTP", "Open SFTP after connecting"),
            Some(crate::locale::text(
                "通过外部 SSH 入口建立终端会话后自动展开 SFTP 面板。",
                "Automatically open the SFTP panel after an external SSH launch connects.",
            )),
            Switch::new("external-launch-auto-sftp")
                .track_size(px(40.), px(24.))
                .checked(launch.auto_open_sftp)
                .disabled(locked)
                .accessibility_label(crate::locale::text(
                    "连接后自动打开 SFTP",
                    "Open SFTP after connecting",
                ))
                .on_change(cx.listener(|panel, value: &bool, _, cx| {
                    cx.stop_propagation();
                    panel.edit_settings(
                        |settings| {
                            settings.external_launch.auto_open_sftp = *value;
                        },
                        cx,
                    );
                })),
            true,
            theme,
        )
        .id("external-launch-auto-sftp-row")
        .when(!locked, |row| {
            row.hover(|style| style.bg(theme.surface_hover()))
                .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                    panel.edit_settings(
                        |settings| {
                            settings.external_launch.auto_open_sftp =
                                !settings.external_launch.auto_open_sftp;
                        },
                        cx,
                    );
                }))
        });

        let protocol_controls = div()
            .flex()
            .items_center()
            .gap(theme.metrics.gap / 2.)
            .when(show_protocol_refresh, |row| {
                row.child(
                    Button::new("external-protocol-refresh")
                        .compact()
                        .custom(settings_ghost_variant(theme, cx))
                        .icon(IconName::RefreshCw)
                        .loading(self.external_protocol_loading)
                        .disabled(self.external_protocol_loading)
                        .tooltip(crate::locale::text(
                            "刷新协议状态",
                            "Refresh protocol status",
                        ))
                        .accessibility_label(crate::locale::text(
                            "刷新协议状态",
                            "Refresh protocol status",
                        ))
                        .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                            panel.refresh_external_protocol(cx);
                        })),
                )
            })
            .when_some(protocol_action, |row, action| {
                row.child(
                    Button::new("external-protocol-registration")
                        .compact()
                        .outline()
                        .label(match action {
                            super::panel::protocol::ExternalProtocolAction::Register => {
                                crate::locale::text("注册协议", "Register protocol")
                            }
                            super::panel::protocol::ExternalProtocolAction::Unregister => {
                                crate::locale::text("注销协议", "Unregister protocol")
                            }
                        })
                        .disabled(self.external_protocol_loading)
                        .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                            panel.change_external_protocol(action, cx);
                        })),
                )
            });

        let protocol_row = settings_row(
            Some(IconName::Link2),
            crate::locale::text("kerminal:// 协议注册", "kerminal:// protocol registration"),
            Some(protocol_status),
            protocol_controls,
            true,
            theme,
        );

        let command_examples = launch_command_rows(theme, cx).into_any_element();

        settings_scroll_page("preferences-external-launch", &self.content_scroll, theme)
            .child(
                settings_block()
                    .gap(theme.metrics.gap * 1.5)
                    .child(settings_page_header(
                        crate::locale::text("外部启动", "External launch"),
                        Some(crate::locale::text(
                            "配置堡垒机、第三方 SSH 工具参数与 kerminal:// 协议唤起行为。",
                            "Configure jump hosts, external SSH client arguments, and kerminal:// protocol handling.",
                        )),
                        None,
                        theme,
                    ))
                    .child(settings_inline_notice(
                        IconName::ShieldAlert,
                        crate::locale::text(
                            "外部启动参数不接受密码和密钥口令。",
                            "External launch arguments cannot contain passwords or key passphrases.",
                        ),
                        theme.warning,
                        theme,
                    )),
            )
            .child(
                settings_block()
                    .gap(theme.metrics.gap)
                    .child(settings_section_heading(
                        crate::locale::text("启动与协议注册", "Launch & protocol registration"),
                        None,
                        theme,
                    ))
                    .child(
                        settings_group(theme)
                            .overflow_hidden()
                            .child(enabled_row)
                            .child(vendor_args_row)
                            .child(auto_sftp_row)
                            .child(protocol_row),
                    )
                    .when_some(self.external_protocol_error.clone(), |block, error| {
                        block.child(settings_inline_notice(
                            IconName::TriangleAlert,
                            error,
                            theme.error,
                            theme,
                        ))
                    }),
            )
            .child(
                settings_block()
                    .gap(theme.metrics.gap)
                    .child(settings_section_heading(
                        crate::locale::text("允许的来源格式", "Allowed source formats"),
                        Some(
                            div()
                                .text_size(theme.text_xs)
                                .text_color(theme.muted)
                                .child(crate::locale::text(
                                    format!(
                                        "{allowed_source_count} / {} 已允许",
                                        LAUNCH_SOURCES.len()
                                    ),
                                    format!(
                                        "{allowed_source_count} / {} allowed",
                                        LAUNCH_SOURCES.len()
                                    ),
                                ))
                                .into_any_element(),
                        ),
                        theme,
                    ))
                    .child(
                        settings_group(theme).child(
                            settings_group_body(theme).child(
                                div()
                                    .w_full()
                                    .min_w(px(0.))
                                    .grid()
                                    .grid_cols(source_columns)
                                    .gap(theme.metrics.gap)
                                    .children(source_cards),
                            ),
                        ),
                    ),
            )
            .child(settings_block().child(settings_disclosure(
                super::layout::SettingsDisclosureSpec {
                    button_id: "external-launch-compatibility-toggle".into(),
                    title: crate::locale::text("命令与参数示例", "Command & argument examples"),
                    summary: Some(crate::locale::text(
                        format!("{} 种工具模板", LAUNCH_COMMANDS.len()),
                        format!("{} tool templates", LAUNCH_COMMANDS.len()),
                    )),
                    expanded: self.connectivity.external_compatibility_expanded,
                    disabled: false,
                },
                cx.listener(|panel, _: &ClickEvent, _, cx| {
                    panel.connectivity.external_compatibility_expanded =
                        !panel.connectivity.external_compatibility_expanded;
                    cx.notify();
                }),
                Some(command_examples),
                theme,
                cx,
            )))
            .child(settings_block().child(self.render_save_notice(theme)))
    }

    /// 搜索定位应展开命中的原生 disclosure，而密钥编辑区始终可见，不维护重复展开状态。
    /// 展开 MCP 连接信息时同步触发网卡地址刷新，确保搜索直达局域网配置时能立即列出可用地址。
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn reveal_connectivity_target(
        &mut self,
        target: &str,
        cx: &mut Context<Self>,
    ) {
        let changed = match target {
            "external-sources" => {
                let changed = !self.connectivity.external_compatibility_expanded;
                self.connectivity.external_compatibility_expanded = true;
                changed
            }
            "mcp-connection" => {
                let changed = !self.connectivity.mcp_connection_expanded;
                self.connectivity.mcp_connection_expanded = true;
                self.refresh_mcp_addresses(cx);
                changed
            }
            "sync-vault-key" => false,
            _ => false,
        };
        if changed {
            cx.notify();
        }
    }
}

/// 命令模板以紧凑等宽代码行呈现，每行提供一键复制入口并在页尾安静回显复制状态。
///
/// @author kongweiguang
fn launch_command_rows(theme: ThemeTokens, cx: &Context<PreferencesPanel>) -> impl IntoElement {
    let rows = LAUNCH_COMMANDS
        .iter()
        .enumerate()
        .map(|(index, (label, command))| {
            let label_copy = *label;
            let command_copy = *command;
            div()
                .w_full()
                .min_w(px(0.))
                .when(index > 0, |row| row.border_t_1().border_color(theme.border))
                .py(theme.metrics.gap)
                .flex()
                .flex_wrap()
                .items_center()
                .gap(theme.metrics.gap)
                .child(
                    div()
                        .w(px(140.))
                        .flex_shrink_0()
                        .text_size(theme.text_xs)
                        .font_weight(theme.settings_medium_font_weight())
                        .text_color(theme.muted)
                        .child(*label),
                )
                .child(
                    div()
                        .id(format!("external-command-template-{label}"))
                        .flex_1()
                        .min_w(px(0.))
                        .px(theme.metrics.gap)
                        .py(px(6.))
                        .rounded(theme.control_radius)
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.code_surface())
                        .overflow_x_scroll()
                        .font_family("monospace")
                        .text_size(theme.text_xs)
                        .text_color(theme.foreground)
                        .child(*command),
                )
                .child(
                    Button::new(format!("external-command-copy-{index}"))
                        .compact()
                        .custom(settings_ghost_variant(theme, cx))
                        .icon(IconName::Copy)
                        .tooltip(crate::locale::text("复制命令模板", "Copy command template"))
                        .accessibility_label(crate::locale::text(
                            format!("复制 {label} 模板"),
                            format!("Copy {label} template"),
                        ))
                        .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(
                                command_copy.to_owned(),
                            ));
                            panel.status = Some(
                                crate::locale::text(
                                    format!("已复制 {label_copy} 模板。"),
                                    format!("Copied {label_copy} template."),
                                )
                                .to_string(),
                            );
                            panel.status_is_error = false;
                            cx.notify();
                        })),
                )
        })
        .collect::<Vec<_>>();

    div()
        .w_full()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .children(rows)
}
