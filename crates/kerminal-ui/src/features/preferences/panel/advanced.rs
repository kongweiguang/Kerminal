//! Notification, external launch, transfer, and Agent Launcher preference controls.
//!
//! Uniformly reuse `crate::primitives::{SettingSection, SettingRow, FormBuilder, FormFieldSpec}` and the
//! `layout` width-limited canvas primitives, eliminating the old parallel hand-written cards, fixed pixel font sizes, and repeated switch/number field assembly.
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, ClickEvent, Context, Entity, IntoElement, SharedString, Window,
    assets::IconName,
    component::{
        Disableable,
        button::{Button, ButtonVariants},
        input::InputState,
        switch::Switch,
    },
    div,
    prelude::*,
    px,
};
use kerminal_application::preferences::{
    CustomAgentDefinition, ExternalLaunchToolSetting, SettingsSnapshot,
};

use crate::{
    primitives::{FormBuilder, FormFieldSpec, SettingRow, SettingSection},
    theme::ThemeTokens,
};

use super::forms::set_input;
use super::{PreferencesPanel, PreferencesSection};
use crate::features::preferences::{
    layout::{settings_block, settings_inline_notice, settings_page_header, settings_scroll_page},
    render_settings::{issue_row, settings_input},
};

/// Declarative spec of a boolean switch row, centralizing element IDs, bilingual copy, and snapshot write functions.
///
/// @author kongweiguang
struct ToggleSpec {
    id: &'static str,
    label_zh: &'static str,
    label_en: &'static str,
    checked: bool,
    disabled: bool,
    apply: fn(&mut SettingsSnapshot, bool),
}

impl PreferencesPanel {
    /// Extension options only show existing typed use cases; settings transaction errors go to the shared fixed area instead of scrolling out of view with the content.
    /// Direct child order must keep index 4 pointing at Agent Launcher, aligning with the `show_agent_launcher_settings` jump.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn render_integrations(
        &mut self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(settings) = self.settings.as_ref().map(|draft| draft.value().clone()) else {
            return div()
                .id("preferences-integrations-loading")
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme.muted)
                .child(self.settings_error.clone().unwrap_or_else(|| {
                    if self.loading_settings {
                        crate::locale::text("正在读取设置…", "Loading preferences…").to_string()
                    } else {
                        crate::locale::text(
                            "设置快照不可用。",
                            "The settings snapshot is unavailable.",
                        )
                        .to_string()
                    }
                }))
                .into_any_element();
        };
        let locked = self.settings_controls_locked();
        let notification = settings.desktop_notifications;
        let external = settings.external_launch;
        let selected_agent = settings.agent_launcher.selected_agent_key.clone();
        let custom_agents = settings.agent_launcher.custom_agents.clone();
        let protocol_error_is_operation = self.external_protocol_error_is_operation;
        let protocol_unknown_readback_supported = !self.external_protocol_requires_refresh
            && self
                .external_protocol_status
                .is_some_and(|status| status.supported);
        let protocol_action = super::protocol::external_protocol_action(
            self.external_protocol.is_some(),
            self.external_protocol_status,
            self.external_protocol_loading,
            self.external_protocol_requires_refresh,
        );
        let protocol_message = self.external_protocol_status_message();

        let notification_toggles = [
            ToggleSpec {
                id: "notification-enabled",
                label_zh: "启用桌面通知",
                label_en: "Enable desktop notifications",
                checked: notification.enabled,
                disabled: locked,
                apply: |s, v| s.desktop_notifications.enabled = v,
            },
            ToggleSpec {
                id: "notification-background-only",
                label_zh: "仅后台会话通知",
                label_en: "Notify only for background sessions",
                checked: notification.background_only,
                disabled: locked || !notification.enabled,
                apply: |s, v| s.desktop_notifications.background_only = v,
            },
            ToggleSpec {
                id: "notification-important-only",
                label_zh: "仅重要事件通知",
                label_en: "Notify only for important events",
                checked: notification.important_only,
                disabled: locked || !notification.enabled,
                apply: |s, v| s.desktop_notifications.important_only = v,
            },
        ];

        let notification_fields = [
            (
                crate::locale::text("最短显示时长（毫秒）", "Minimum display duration (ms)"),
                &self.settings_inputs.notification_min_duration,
                locked || !notification.enabled,
            ),
            (
                crate::locale::text(
                    "相同通知节流（毫秒）",
                    "Duplicate notification interval (ms)",
                ),
                &self.settings_inputs.notification_throttle,
                locked || !notification.enabled,
            ),
        ];

        let external_toggles = [
            ToggleSpec {
                id: "external-launch-enabled",
                label_zh: "接收外部 SSH 启动请求",
                label_en: "Accept external SSH launch requests",
                checked: external.enabled,
                disabled: locked,
                apply: |s, v| s.external_launch.enabled = v,
            },
            ToggleSpec {
                id: "external-launch-vendor-args",
                label_zh: "兼容第三方命令行参数",
                label_en: "Accept third-party command-line arguments",
                checked: external.accept_vendor_args,
                disabled: locked || !external.enabled,
                apply: |s, v| s.external_launch.accept_vendor_args = v,
            },
            ToggleSpec {
                id: "external-launch-auto-sftp",
                label_zh: "外部 SFTP 请求自动打开文件面板",
                label_en: "Open the file panel for external SFTP requests",
                checked: external.auto_open_sftp,
                disabled: locked || !external.enabled,
                apply: |s, v| s.external_launch.auto_open_sftp = v,
            },
        ];

        let sftp_fields = [
            (
                crate::locale::text("全局并发任务", "Global concurrent transfers"),
                &self.settings_inputs.sftp_global_transfers,
                locked,
            ),
            (
                crate::locale::text("单主机并发任务", "Per-host concurrent transfers"),
                &self.settings_inputs.sftp_host_transfers,
                locked,
            ),
            (
                crate::locale::text("Pipeline 深度", "Pipeline depth"),
                &self.settings_inputs.sftp_pipeline_depth,
                locked,
            ),
            (
                crate::locale::text("数据包字节数", "Packet size (bytes)"),
                &self.settings_inputs.sftp_packet_bytes,
                locked,
            ),
            (
                crate::locale::text("空闲超时（秒）", "Idle timeout (seconds)"),
                &self.settings_inputs.sftp_idle_timeout,
                locked,
            ),
        ];

        let source_rows = external_launch_sources()
            .into_iter()
            .map(|(tool, label)| {
                let disabled = external.disabled_tools.contains(&tool);
                let label = if disabled {
                    crate::locale::text(format!("{label}（已禁用）"), format!("{label} (disabled)"))
                } else {
                    crate::locale::text(format!("{label}（已启用）"), format!("{label} (enabled)"))
                };
                Button::new(format!("external-launch-source-{tool:?}"))
                    .compact()
                    .label(label)
                    .disabled(locked)
                    .when(disabled, Button::primary)
                    .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                        panel.edit_settings(
                            |settings| {
                                let disabled_tools = &mut settings.external_launch.disabled_tools;
                                if let Some(index) = disabled_tools
                                    .iter()
                                    .position(|candidate| *candidate == tool)
                                {
                                    disabled_tools.remove(index);
                                } else {
                                    disabled_tools.push(tool);
                                }
                            },
                            cx,
                        );
                    }))
            })
            .collect::<Vec<_>>();

        let agent_rows = custom_agents
            .iter()
            .map(|agent| {
                let key = format!("custom:{}", agent.id);
                let selected = selected_agent == key;
                let agent_id = agent.id.clone();
                let choose_key = key.clone();
                SettingRow::new(
                    format!("agent-row-{}", agent.id),
                    if selected {
                        crate::locale::text(
                            format!("{}（当前）", agent.name),
                            format!("{} (current)", agent.name),
                        )
                    } else {
                        agent.name.clone().into()
                    },
                    theme,
                )
                .description(agent.command.clone())
                .control(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Button::new(format!("agent-select-{}", agent.id))
                                .compact()
                                .label(if selected {
                                    crate::locale::text("当前", "Current")
                                } else {
                                    crate::locale::text("使用", "Use")
                                })
                                .disabled(locked)
                                .when(selected, Button::primary)
                                .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                                    panel.edit_settings(
                                        |settings| {
                                            settings.agent_launcher.selected_agent_key =
                                                choose_key.clone();
                                        },
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            Button::new(format!("agent-remove-{}", agent.id))
                                .compact()
                                .label(crate::locale::text("移除", "Remove"))
                                .disabled(locked)
                                .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                                    panel.remove_custom_agent(&agent_id, cx);
                                })),
                        ),
                )
                .into_any_element()
            })
            .collect::<Vec<_>>();

        let custom_agent_form = FormBuilder::vertical(theme)
            .field_spec(FormFieldSpec::new(
                crate::locale::text("名称", "Name"),
                settings_input(&self.agent_launcher_inputs.name, theme)
                    .disabled(locked)
                    .w(px(360.)),
            ))
            .field_spec(
                FormFieldSpec::new(
                    crate::locale::text("启动命令", "Launch command"),
                    settings_input(&self.agent_launcher_inputs.command, theme)
                        .disabled(locked)
                        .w(px(520.)),
                )
                .description(crate::locale::text(
                    "启动命令以明文保存在 settings.toml；请勿填写密码、令牌或私钥。",
                    "The launch command is stored in plain text in settings.toml. Do not enter passwords, tokens, or private keys.",
                )),
            )
            .action(
                Button::new("agent-add-custom")
                    .compact()
                    .primary()
                    .label(crate::locale::text("添加自定义 Agent", "Add custom agent"))
                    .disabled(locked)
                    .on_click(cx.listener(|panel, _: &ClickEvent, window, cx| {
                        panel.add_custom_agent(window, cx);
                    })),
            );

        let protocol_section = SettingSection::new(
            "integrations-protocol",
            crate::locale::text("kerminal:// 链接", "kerminal:// links"),
            theme,
        )
        .bordered(false)
        .row(
            SettingRow::new("integrations-protocol-status", protocol_message, theme)
                .description(crate::locale::text(
                    "可为当前用户注册或移除协议；不会覆盖其他程序的关联。",
                    "Register or remove the current user's handler. Another application's association will not be overwritten.",
                ))
                .control(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .when_some(protocol_action, |row, action| {
                            row.child(
                                Button::new("external-protocol-change")
                                    .compact()
                                    .primary()
                                    .label(protocol_action_label(
                                        self.external_protocol_loading,
                                        action,
                                    ))
                                    .disabled(self.external_protocol_loading)
                                    .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                                        panel.change_external_protocol(action, cx);
                                    })),
                            )
                        })
                        .child(
                            Button::new("external-protocol-refresh")
                                .compact()
                                .ghost()
                                .label(if self.external_protocol_loading {
                                    crate::locale::text("读取中…", "Reading…")
                                } else {
                                    crate::locale::text("刷新状态", "Refresh status")
                                })
                                .disabled(
                                    self.external_protocol_loading
                                        || self.external_protocol.is_none(),
                                )
                                .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                    panel.refresh_external_protocol(cx);
                                })),
                        ),
                ),
        )
        .when_some(self.external_protocol_error.as_ref(), |section, error| {
            section.row(settings_inline_notice(
                IconName::CircleAlert,
                crate::locale::text(
                    if protocol_error_is_operation {
                        format!("上次操作：{error}")
                    } else {
                        format!("状态读取失败：{error}")
                    },
                    if protocol_error_is_operation {
                        format!("Last operation: {error}")
                    } else {
                        format!("Status refresh failed: {error}")
                    },
                ),
                theme.error,
                theme,
            ))
        })
        .when(self.external_protocol_requires_refresh, |section| {
            section.row(settings_inline_notice(
                IconName::TriangleAlert,
                crate::locale::text(
                    "请先刷新状态，再决定是否继续。",
                    "Refresh the status before deciding whether to continue.",
                ),
                theme.warning,
                theme,
            ))
        })
        .when(self.external_protocol_outcome_unknown, |section| {
            section.row(settings_inline_notice(
                IconName::TriangleAlert,
                if self.external_protocol_requires_refresh {
                    crate::locale::text(
                        "上次操作结果未知，当前状态需要重新读取。",
                        "The previous operation result is unknown; read the current state again.",
                    )
                } else if protocol_unknown_readback_supported {
                    crate::locale::text(
                        "上次操作结果未知；当前状态已回读，但不能证明上次操作成功。",
                        "The previous operation result is unknown. The current state was read back, but this does not prove the operation succeeded.",
                    )
                } else {
                    crate::locale::text(
                        "上次操作结果未知；当前平台无法确认当前关联状态。",
                        "The previous operation result is unknown, and this platform cannot confirm the current handler state.",
                    )
                },
                theme.warning,
                theme,
            ))
        });

        settings_scroll_page("preferences-integrations", &self.content_scroll, theme)
            .child(settings_block().child(settings_page_header(
                crate::locale::text("通知与集成", "Notifications & integrations"),
                Some(crate::locale::text(
                    "这些偏好保存在本机配置目录。",
                    "These preferences are stored in the local configuration folder.",
                )),
                None,
                theme,
            )))
            .child(
                settings_block().child(
                    SettingSection::new(
                        "integrations-notifications",
                        crate::locale::text("桌面通知", "Desktop notifications"),
                        theme,
                    )
                    .rows(render_toggle_rows(notification_toggles, theme, cx))
                    .row(render_number_form(notification_fields, theme)),
                ),
            )
            .child(
                settings_block().child(
                    SettingSection::new(
                        "integrations-external-launch",
                        crate::locale::text("外部启动", "External launch"),
                        theme,
                    )
                    .rows(render_toggle_rows(external_toggles, theme, cx))
                    .row(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.field_label)
                                    .child(crate::locale::text("允许的来源", "Allowed sources")),
                            )
                            .child(div().flex().flex_wrap().gap_2().children(source_rows)),
                    ),
                ),
            )
            .child(
                settings_block().child(
                    SettingSection::new(
                        "integrations-sftp",
                        crate::locale::text("SFTP 传输", "SFTP transfers"),
                        theme,
                    )
                    .description(crate::locale::text(
                        "并发和 pipeline 范围会在保存时按传输预算归一化。",
                        "Concurrency and pipeline values are normalized to the transfer budget when saved.",
                    ))
                    .row(render_number_form(sftp_fields, theme)),
                ),
            )
            .child(
                settings_block().child(
                    SettingSection::new(
                        "integrations-agent-launcher",
                        crate::locale::text("Agent 启动器", "Agent Launcher"),
                        theme,
                    )
                    .description(crate::locale::text("默认启动器", "Default launcher"))
                    .row(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .children(builtin_agent_buttons(&selected_agent, locked, cx)),
                    )
                    .rows(agent_rows)
                    .row(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(theme.text_sm)
                                    .font_weight(theme.settings_medium_font_weight())
                                    .text_color(theme.foreground)
                                    .child(crate::locale::text(
                                        "添加自定义启动器",
                                        "Add a custom launcher",
                                    )),
                            )
                            .child(custom_agent_form),
                    ),
                ),
            )
            .child(settings_block().child(protocol_section))
            .when(!self.settings_input_errors.is_empty(), |page| {
                page.child(
                    settings_block()
                        .gap(theme.metrics.gap / 2.)
                        .children(
                            self.settings_input_errors
                                .values()
                                .map(|message| issue_row(message, theme)),
                        ),
                )
            })
            .into_any_element()
    }

    /// Aggregate the external protocol loading, read-back results, and platform-support hint copy.
    ///
    /// @author kongweiguang
    fn external_protocol_status_message(&self) -> SharedString {
        if self.external_protocol_loading {
            return match self.external_protocol_operation {
                Some(super::protocol::ExternalProtocolAction::Register) => {
                    crate::locale::text("正在请求注册 kerminal://…", "Registering kerminal://…")
                }
                Some(super::protocol::ExternalProtocolAction::Unregister) => {
                    crate::locale::text("正在请求注销 kerminal://…", "Unregistering kerminal://…")
                }
                None => crate::locale::text("正在读取协议状态…", "Reading protocol status…"),
            };
        }
        if self.external_protocol_last_result.is_some() {
            return match self.external_protocol_last_result {
                Some(super::protocol::ExternalProtocolAction::Register) => crate::locale::text(
                    "注册已完成，系统状态回读已确认。",
                    "Registration completed and confirmed by a system readback.",
                ),
                Some(super::protocol::ExternalProtocolAction::Unregister) => crate::locale::text(
                    "注销已完成，系统状态回读已确认。",
                    "Unregistration completed and confirmed by a system readback.",
                ),
                None => crate::locale::text("协议状态已回读。", "Protocol status was read back."),
            };
        }
        match self.external_protocol_status {
            Some(status) if !status.supported => crate::locale::text(
                "当前平台尚不支持检查 kerminal:// 注册状态。",
                "This platform cannot inspect kerminal:// registration status.",
            ),
            Some(status) if status.registered => crate::locale::text(
                "kerminal:// 已注册到当前用户。",
                "kerminal:// is registered for the current user.",
            ),
            Some(_) => crate::locale::text(
                "当前用户尚未注册 kerminal://。",
                "kerminal:// is not registered for the current user.",
            ),
            None if self.external_protocol_error.is_some() => crate::locale::text(
                "无法确认当前 kerminal:// 状态。",
                "The current kerminal:// status could not be confirmed.",
            ),
            None => crate::locale::text(
                "尚未检查协议状态。",
                "Protocol status has not been checked.",
            ),
        }
    }

    /// Agent Launcher drafts only update ordinary input boxes; they only become persistable settings after explicit addition.
    pub(super) fn update_custom_agent_text(
        &mut self,
        field: super::AgentLauncherTextField,
        value: String,
        cx: &mut Context<Self>,
    ) {
        if self.settings_controls_locked() {
            return;
        }
        match field {
            super::AgentLauncherTextField::Name => self.custom_agent_name = value,
            super::AgentLauncherTextField::Command => self.custom_agent_command = value,
        }
        self.settings_input_errors.remove("custom_agent");
        cx.notify();
    }

    /// Custom Agents join the settings snapshot only through the application-defined identity constructor; no IDs are generated in the UI.
    pub(super) fn add_custom_agent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_controls_locked() {
            return;
        }
        let name = self.custom_agent_name.trim();
        let command = self.custom_agent_command.trim();
        let Some(settings) = self.settings.as_ref().map(|draft| draft.value()) else {
            return;
        };
        let duplicate = settings
            .agent_launcher
            .custom_agents
            .iter()
            .any(|agent| agent.name.eq_ignore_ascii_case(name));
        if name.is_empty() || command.is_empty() || duplicate || name.chars().count() > 64 {
            self.settings_input_errors.insert(
                "custom_agent",
                if duplicate {
                    crate::locale::text(
                        "自定义 Agent 名称不能重复。",
                        "Custom agent names must be unique.",
                    )
                    .to_string()
                } else {
                    crate::locale::text(
                        "请输入名称和启动命令；名称不能超过 64 个字符。",
                        "Enter a name and launch command. Names must be at most 64 characters.",
                    )
                    .to_string()
                },
            );
            cx.notify();
            return;
        }
        if settings.agent_launcher.custom_agents.len() >= 32 {
            self.settings_input_errors.insert(
                "custom_agent",
                crate::locale::text(
                    "自定义 Agent 最多保存 32 个。",
                    "At most 32 custom agents can be saved.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        let new_agent = CustomAgentDefinition::new(name.to_owned(), command.to_owned());
        let selected_key = format!("custom:{}", new_agent.id);
        self.edit_settings(
            |settings| {
                settings.agent_launcher.custom_agents.push(new_agent);
                settings.agent_launcher.selected_agent_key = selected_key;
            },
            cx,
        );
        self.custom_agent_name.clear();
        self.custom_agent_command.clear();
        set_input(&self.agent_launcher_inputs.name, String::new(), window, cx);
        set_input(
            &self.agent_launcher_inputs.command,
            String::new(),
            window,
            cx,
        );
        self.settings_input_errors.remove("custom_agent");
    }

    /// When deleting the selected launcher, first fall back to a stable built-in entry, avoiding saving a dangling custom ID.
    pub(super) fn remove_custom_agent(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.settings_controls_locked() {
            return;
        }
        self.edit_settings(
            |settings| {
                settings
                    .agent_launcher
                    .custom_agents
                    .retain(|agent| agent.id != id);
                if settings.agent_launcher.selected_agent_key == format!("custom:{id}") {
                    settings.agent_launcher.selected_agent_key = "builtin:codex".to_owned();
                }
            },
            cx,
        );
    }

    /// The Agent creation entry navigates to the existing settings anchor without rebuilding the draft or changing its revision.
    ///
    /// @author kongweiguang
    pub fn show_agent_launcher_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.navigation_search_query.is_empty() {
            self.navigation_search_query.clear();
            set_input(&self.navigation_search, String::new(), window, cx);
        }
        self.section = PreferencesSection::Integrations;
        self.selected_navigation_target = None;
        let scroll = self.content_scroll.clone();
        window.on_next_frame(move |_, _| scroll.scroll_to_top_of_item(4));
        cx.notify();
    }
}

/// Batch-render a slice of switch descriptors as declarative `SettingRow` lists, eliminating repeated callback boilerplate.
///
/// @author kongweiguang
fn render_toggle_rows(
    specs: impl IntoIterator<Item = ToggleSpec>,
    theme: ThemeTokens,
    cx: &mut Context<PreferencesPanel>,
) -> Vec<AnyElement> {
    specs
        .into_iter()
        .map(|spec| {
            let label = crate::locale::text(spec.label_zh, spec.label_en);
            let apply = spec.apply;
            SettingRow::new(format!("{}-row", spec.id), label.clone(), theme)
                .control(
                    Switch::new(spec.id)
                        .checked(spec.checked)
                        .disabled(spec.disabled)
                        .accessibility_label(label)
                        .on_change(cx.listener(move |panel, enabled: &bool, _, cx| {
                            panel.edit_settings(|settings| apply(settings, *enabled), cx);
                        })),
                )
                .into_any_element()
        })
        .collect()
}

/// Batch-assemble numeric fields into the shared `FormBuilder` horizontal form, unifying label column width and input surface tokens.
///
/// @author kongweiguang
fn render_number_form<'a>(
    fields: impl IntoIterator<Item = (SharedString, &'a Entity<InputState>, bool)>,
    theme: ThemeTokens,
) -> FormBuilder {
    fields.into_iter().fold(
        FormBuilder::horizontal(theme).label_width(px(200.)),
        |form, (label, input, disabled)| {
            form.field_spec(FormFieldSpec::new(
                label,
                settings_input(input, theme).disabled(disabled).w(px(170.)),
            ))
        },
    )
}

/// Map the register/unregister protocol button copy in idle and in-progress states.
///
/// @author kongweiguang
fn protocol_action_label(
    loading: bool,
    action: super::protocol::ExternalProtocolAction,
) -> SharedString {
    match (loading, action) {
        (true, super::protocol::ExternalProtocolAction::Register) => {
            crate::locale::text("注册中…", "Registering…")
        }
        (true, super::protocol::ExternalProtocolAction::Unregister) => {
            crate::locale::text("注销中…", "Unregistering…")
        }
        (false, super::protocol::ExternalProtocolAction::Register) => {
            crate::locale::text("注册协议", "Register handler")
        }
        (false, super::protocol::ExternalProtocolAction::Unregister) => {
            crate::locale::text("注销协议", "Unregister handler")
        }
    }
}

/// Built-in launcher keys and application use cases share the same stable-key contract.
fn builtin_agent_buttons(
    selected_agent: &str,
    locked: bool,
    cx: &mut Context<PreferencesPanel>,
) -> Vec<Button> {
    [
        ("builtin:codex", "Codex"),
        ("builtin:claude", "Claude"),
        ("builtin:pi", "Pi"),
    ]
    .into_iter()
    .map(move |(key, label)| {
        let key = key.to_owned();
        let selected = selected_agent == key;
        Button::new(format!("agent-select-{key}"))
            .compact()
            .label(label)
            .disabled(locked)
            .when(selected, Button::primary)
            .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                let selected_key = key.clone();
                panel.edit_settings(
                    |settings| settings.agent_launcher.selected_agent_key = selected_key,
                    cx,
                );
            }))
    })
    .collect()
}

/// List legacy external-launch sources via a stable enum; disabled state only updates the settings draft.
fn external_launch_sources() -> [(ExternalLaunchToolSetting, SharedString); 7] {
    [
        (ExternalLaunchToolSetting::Putty, "PuTTY".into()),
        (ExternalLaunchToolSetting::Mobaxterm, "MobaXterm".into()),
        (ExternalLaunchToolSetting::Xshell, "Xshell".into()),
        (ExternalLaunchToolSetting::Securecrt, "SecureCRT".into()),
        (ExternalLaunchToolSetting::Openssh, "OpenSSH".into()),
        (
            ExternalLaunchToolSetting::SftpClient,
            crate::locale::text("SFTP 客户端", "SFTP client"),
        ),
        (ExternalLaunchToolSetting::KerminalNative, "Kerminal".into()),
    ]
}
