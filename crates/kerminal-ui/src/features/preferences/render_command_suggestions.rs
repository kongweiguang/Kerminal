//! Terminal command suggestions settings page: presents the suggestion policy and data source switches in the unified width-limited flowing layout.
//!
//! @author kongweiguang

use gpui_kit::{
    Context, Entity, IntoElement, SharedString, Window,
    assets::IconName,
    component::{Disableable as _, Sizable as _, select::Select, switch::Switch},
    div,
    prelude::*,
    px,
};
use kerminal_application::preferences::{
    TerminalCommandSuggestionPresentation, TerminalCommandSuggestionRemoteRefresh,
};

use crate::theme::ThemeTokens;

use super::{
    layout::{
        settings_block, settings_field, settings_group, settings_group_body, settings_page_header,
        settings_readable_width, settings_row, settings_scroll_page, settings_section_heading,
    },
    panel::{PreferencesPanel, terminal::SuggestionSelectOption},
    render_settings::{SettingsGridGap, settings_grid_rows},
};

#[derive(Clone, Copy)]
enum SuggestionProvider {
    History,
    RemotePath,
    RemoteCommand,
    Git,
    Spec,
}

/// Semantic metadata and state for a data source (provider) row are passed as a group, avoiding mismatch between the switch and the icon text.
///
/// @author kongweiguang
struct ProviderToggleConfig {
    provider: SuggestionProvider,
    id: &'static str,
    icon: IconName,
    label: SharedString,
    description: SharedString,
    checked: bool,
    disabled: bool,
}

impl PreferencesPanel {
    /// Render the command suggestions page on the unified width-limited scroll canvas: direct child 0 is the suggestion policy and child 1 is the data sources section,
    /// strictly aligned with the navigation search `scroll_index`, with a 3/2/1-column picker grid adapting to the current readable width;
    /// when the settings snapshot is not ready or failed to load, reuse the unified loading/error views so a failure is never stuck on "Loading...".
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn render_command_suggestions(
        &mut self,
        theme: ThemeTokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(settings) = self.settings.as_ref().map(|draft| draft.value().clone()) else {
            return self.render_settings_loading(theme);
        };

        let rem = window.rem_size().as_f32().max(12.0);
        let readable_width = settings_readable_width(&self.content_scroll, window);
        let select_columns: &[f32] = if readable_width >= rem * 36.0 {
            &[1.0, 1.0, 1.0]
        } else if readable_width >= rem * 24.0 {
            &[1.0, 1.0]
        } else {
            &[1.0]
        };
        let suggestion = settings.terminal.inline_suggestion;
        let locked = self.settings_controls_locked();

        let master_switch = Switch::new("suggestions-enabled")
            .small()
            .checked(suggestion.enabled)
            .disabled(locked)
            .accessibility_label(crate::locale::text(
                "启用灰色提示",
                "Enable command suggestions",
            ))
            .flex_shrink_0()
            .on_change(cx.listener(|panel, enabled: &bool, window, cx| {
                panel.edit_settings(
                    |settings| {
                        let suggestion = &mut settings.terminal.inline_suggestion;
                        suggestion.enabled = *enabled;
                        suggestion.presentation = if *enabled {
                            TerminalCommandSuggestionPresentation::InlineAndMenu
                        } else {
                            TerminalCommandSuggestionPresentation::Off
                        };
                    },
                    cx,
                );
                if let Some(settings) = panel.settings.as_ref().map(|draft| draft.value().clone()) {
                    panel
                        .suggestion_selects
                        .sync_from_settings(&settings, window, cx);
                }
            }));

        let select_specs = [
            (
                "suggestion-presentation",
                crate::locale::text("展示方式", "Display mode"),
                crate::locale::text("命令建议展示方式", "Command suggestion display mode"),
                &self.suggestion_selects.presentation,
            ),
            (
                "suggestion-accept-key",
                crate::locale::text("接受按键", "Accept key"),
                crate::locale::text("灰色提示接受按键", "Command suggestion accept key"),
                &self.suggestion_selects.accept_key,
            ),
            (
                "suggestion-remote-refresh",
                crate::locale::text("远端刷新", "Remote refresh"),
                crate::locale::text("命令建议远端刷新", "Command suggestion remote refresh"),
                &self.suggestion_selects.remote_refresh,
            ),
        ];
        let select_grid = settings_grid_rows(
            select_specs
                .into_iter()
                .map(|(id, label, a11y, state)| {
                    suggestion_select_field(label, a11y, id, state, locked, theme)
                        .into_any_element()
                })
                .collect(),
            select_columns,
            SettingsGridGap::Standard,
            false,
        );

        let policy_toggles = [
            (
                "suggestion-partial-accept",
                None,
                crate::locale::text(
                    "允许 Alt+Right 分段接受",
                    "Allow partial acceptance with Alt+Right",
                ),
                crate::locale::text(
                    "允许分段接受命令建议",
                    "Allow partial command suggestion acceptance",
                ),
                suggestion.partial_accept,
                false,
            ),
            (
                "suggestion-tab-opens-menu",
                None,
                crate::locale::text(
                    "允许 Tab 打开候选列表",
                    "Allow Tab to open the suggestion list",
                ),
                crate::locale::text(
                    "允许 Tab 打开命令建议列表",
                    "Allow Tab to open command suggestions",
                ),
                suggestion.tab_opens_menu,
                false,
            ),
            (
                "suggestion-remote-probe",
                Some(IconName::Network),
                crate::locale::text("允许远端只读探测", "Allow read-only remote probes"),
                crate::locale::text("允许远端只读探测", "Allow read-only remote probes"),
                suggestion.remote_probe_enabled,
                true,
            ),
        ];

        let policy_block = settings_block()
            .id("settings-command-suggestions-policy-panel")
            .gap(theme.metrics.gap * 1.5)
            .child(settings_page_header(
                crate::locale::text("命令提示", "Command suggestions"),
                Some(crate::locale::text(
                    "配置终端灰色补全、接受方式、候选列表与远端刷新策略。",
                    "Configure inline ghost suggestions, acceptance keys, candidate menus, and remote refresh behavior.",
                )),
                None,
                theme,
            ))
            .child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    .gap(theme.metrics.gap)
                    .child(settings_section_heading(
                        crate::locale::text("提示策略", "Suggestion policy"),
                        None,
                        theme,
                    ))
                    .child(
                        settings_group(theme)
                            .child(settings_row(
                                Some(IconName::Sparkles),
                                crate::locale::text("启用命令灰色提示", "Enable command suggestions"),
                                Some(crate::locale::text(
                                    "在终端输入时显示行内灰色补全与候选建议。",
                                    "Show inline ghost completions and candidate suggestions while typing.",
                                )),
                                master_switch,
                                false,
                                theme,
                            ))
                            .child(
                                settings_group_body(theme)
                                    .border_t_1()
                                    .border_color(theme.border)
                                    .child(select_grid),
                            )
                            .children(policy_toggles.into_iter().map(
                                |(id, icon, label, a11y, checked, sync_remote)| {
                                    settings_row(
                                        icon,
                                        label,
                                        None,
                                        Switch::new(id)
                                            .small()
                                            .checked(checked)
                                            .disabled(locked)
                                            .accessibility_label(a11y)
                                            .flex_shrink_0()
                                            .on_change(cx.listener(
                                                move |panel, enabled: &bool, window, cx| {
                                                    panel.edit_settings(
                                                        |settings| {
                                                            let s = &mut settings
                                                                .terminal
                                                                .inline_suggestion;
                                                            match id {
                                                                "suggestion-partial-accept" => {
                                                                    s.partial_accept = *enabled
                                                                }
                                                                "suggestion-tab-opens-menu" => {
                                                                    s.tab_opens_menu = *enabled
                                                                }
                                                                _ => {
                                                                    s.remote_probe_enabled =
                                                                        *enabled;
                                                                    s.remote_refresh = if *enabled {
                                                                        TerminalCommandSuggestionRemoteRefresh::Safe
                                                                    } else {
                                                                        TerminalCommandSuggestionRemoteRefresh::Off
                                                                    };
                                                                }
                                                            }
                                                        },
                                                        cx,
                                                    );
                                                    if sync_remote
                                                        && let Some(settings) = panel
                                                            .settings
                                                            .as_ref()
                                                            .map(|d| d.value().clone())
                                                    {
                                                        panel
                                                            .suggestion_selects
                                                            .sync_from_settings(
                                                                &settings, window, cx,
                                                            );
                                                    }
                                                },
                                            )),
                                        true,
                                        theme,
                                    )
                                },
                            )),
                    ),
            );

        let provider_specs = [
            ProviderToggleConfig {
                provider: SuggestionProvider::History,
                id: "suggestion-provider-history",
                icon: IconName::RotateCcwClock,
                label: crate::locale::text("历史", "History"),
                description: crate::locale::text(
                    "从已执行命令历史中匹配高频命令。",
                    "Suggest frequent commands from command history.",
                ),
                checked: suggestion.providers.history,
                disabled: locked,
            },
            ProviderToggleConfig {
                provider: SuggestionProvider::RemotePath,
                id: "suggestion-provider-remote-path",
                icon: IconName::FolderTree,
                label: crate::locale::text("远端路径", "Remote paths"),
                description: crate::locale::text(
                    "基于远端工作目录补全文件与目录路径。",
                    "Complete file and directory paths from the remote working directory.",
                ),
                checked: suggestion.providers.remote_path,
                disabled: locked,
            },
            ProviderToggleConfig {
                provider: SuggestionProvider::RemoteCommand,
                id: "suggestion-provider-remote-command",
                icon: IconName::Terminal,
                label: crate::locale::text("远端命令", "Remote commands"),
                description: crate::locale::text(
                    "补全远端主机上可用的可执行命令。",
                    "Suggest available executables on the remote host.",
                ),
                checked: suggestion.providers.remote_command,
                disabled: locked,
            },
            ProviderToggleConfig {
                provider: SuggestionProvider::Git,
                id: "suggestion-provider-git",
                icon: IconName::GitBranch,
                label: crate::locale::text("Git", "Git"),
                description: crate::locale::text(
                    "提供分支、子命令与常用 Git 参数提示。",
                    "Suggest Git subcommands, branches, and common options.",
                ),
                checked: suggestion.providers.git,
                disabled: locked,
            },
            ProviderToggleConfig {
                provider: SuggestionProvider::Spec,
                id: "suggestion-provider-spec",
                icon: IconName::BookOpen,
                label: crate::locale::text("CLI Spec", "CLI Spec"),
                description: crate::locale::text(
                    "基于内置命令规格提供子命令与选项提示。",
                    "Suggest subcommands and flags from built-in CLI specs.",
                ),
                checked: suggestion.providers.spec,
                disabled: locked,
            },
        ];

        let mut providers_group = settings_group(theme);
        for (index, provider) in provider_specs.into_iter().enumerate() {
            providers_group =
                providers_group.child(provider_toggle(provider, index > 0, theme, cx));
        }

        let providers_block = settings_block()
            .id("settings-command-suggestions-providers-panel")
            .gap(theme.metrics.gap)
            .child(settings_section_heading(
                crate::locale::text("数据来源", "Data sources"),
                None,
                theme,
            ))
            .child(providers_group);

        settings_scroll_page("settings-suggestions-panel", &self.content_scroll, theme)
            .child(policy_block)
            .child(providers_block)
            .child(settings_block().child(self.render_save_notice(theme)))
    }
}

/// Reuse the unified `settings_field` to render the command suggestions dropdown, removing the previous double-bordered nested box.
///
/// @author kongweiguang
fn suggestion_select_field(
    label: SharedString,
    accessibility_label: SharedString,
    id: &'static str,
    state: &Entity<gpui_kit::component::select::SelectState<Vec<SuggestionSelectOption>>>,
    disabled: bool,
    theme: ThemeTokens,
) -> impl IntoElement {
    settings_field(
        label,
        Select::new(state)
            .id(id)
            .h(theme.metrics.control_height)
            .bg(theme.field_surface())
            .border_color(theme.strong_border())
            .rounded(theme.control_radius)
            .accessibility_label(accessibility_label)
            .disabled(disabled)
            .w_full(),
        None,
        theme,
    )
}

/// A single data source (provider) switch row: reuses the standard hairline-separated settings row with icon, source name, description, and a controlled switch.
///
/// @author kongweiguang
fn provider_toggle(
    config: ProviderToggleConfig,
    divider: bool,
    theme: ThemeTokens,
    cx: &mut Context<PreferencesPanel>,
) -> impl IntoElement {
    let ProviderToggleConfig {
        provider,
        id,
        icon,
        label,
        description,
        checked,
        disabled,
    } = config;
    let accessibility_label = label.clone();
    settings_row(
        Some(icon),
        label,
        Some(description),
        Switch::new(id)
            .small()
            .checked(checked)
            .disabled(disabled)
            .accessibility_label(accessibility_label)
            .flex_shrink_0()
            .on_change(cx.listener(move |panel, enabled: &bool, _, cx| {
                panel.edit_settings(
                    |settings| {
                        let providers = &mut settings.terminal.inline_suggestion.providers;
                        match provider {
                            SuggestionProvider::History => providers.history = *enabled,
                            SuggestionProvider::RemotePath => providers.remote_path = *enabled,
                            SuggestionProvider::RemoteCommand => {
                                providers.remote_command = *enabled
                            }
                            SuggestionProvider::Git => providers.git = *enabled,
                            SuggestionProvider::Spec => providers.spec = *enabled,
                        }
                    },
                    cx,
                );
            })),
        divider,
        theme,
    )
}
