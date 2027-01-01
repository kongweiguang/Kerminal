//! GPUI Terminal Settings Page: retains the theme, font preview, interactions, and cursor settings of the main interface.
//!
//! @author kongweiguang

use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, AppContext as _, ClickEvent, Context, Entity,
    FontWeight, IntoElement, SharedString, Subscription, Window,
    assets::IconName,
    component::{
        Disableable as _, FocusableExt as _, Icon, IndexPath, Selectable as _, Sizable as _,
        button::{Button, ButtonCustomVariant, ButtonVariants as _},
        input::{InputState, NumberInput, NumberStep},
        menu::{DropdownMenu as _, PopupMenuItem},
        radio::{Radio, RadioGroup},
        searchable_list::SearchableVec,
        select::{Select, SelectEvent, SelectState},
    },
    div,
    prelude::*,
    px, rems,
};
use kerminal_application::preferences::{
    SettingsSnapshot, TerminalColorScheme, TerminalCursorStyle, TerminalFontWeight,
    TerminalRightClickBehavior, ThemeMode, settings::TerminalBellMode,
};
use std::time::Duration;

#[cfg(test)]
#[path = "../../../tests/unit/preferences_terminal_extended.rs"]
mod tests;

use crate::{
    terminal_metrics::{TerminalMetrics, font_weight},
    theme::ThemeTokens,
};

use super::{
    DraftStatus, SettingsIssueKind,
    layout::{
        SETTINGS_CONTENT_MAX_WIDTH_REMS, SETTINGS_PAGE_PAD_X_REMS, SettingsSwitchRowSpec,
        settings_block, settings_choice_style, settings_field, settings_field_label,
        settings_group, settings_group_body, settings_inline_notice, settings_page_header,
        settings_readable_width, settings_row, settings_scroll_page, settings_section_heading,
        settings_switch_row,
    },
    panel::{PreferencesPanel, SettingsInputs, SettingsSuccessStatus},
    render_settings::{
        SettingsGridGap, issue_row, settings_grid_rows, settings_input, settings_issue_row,
    },
};

#[derive(Clone, Copy)]
struct SchemeOption {
    id: &'static str,
    value: TerminalColorScheme,
    label: &'static str,
}

/// The field names, current values, and optional options of the drop-down control are transmitted in groups, thereby avoiding any oversight in specifying visible labels during the calling process.
///
/// @author kongweiguang
struct SettingsDropdownSpec<T> {
    id: &'static str,
    label: SharedString,
    accessibility_label: SharedString,
    current_label: SharedString,
    current: T,
    options: Vec<(T, SharedString)>,
    update: fn(&mut SettingsSnapshot, T),
}

/// On the terminal settings page, switches are arranged in rows. Identities, descriptions, and status information are transmitted in groups along with the checkboxes at the top. This prevents issues caused by misalignment of long parameter lists.
///
/// @author kongweiguang
struct PolicySwitchSpec {
    id: &'static str,
    label: SharedString,
    description: Option<SharedString>,
    checked: bool,
    disabled: bool,
    divider: bool,
}

const SCHEME_OPTIONS: [SchemeOption; 9] = [
    SchemeOption {
        id: "kerminal",
        value: TerminalColorScheme::Kerminal,
        label: "Kerminal",
    },
    SchemeOption {
        id: "tokyo-night",
        value: TerminalColorScheme::TokyoNight,
        label: "Tokyo Night",
    },
    SchemeOption {
        id: "solarized",
        value: TerminalColorScheme::Solarized,
        label: "Solarized",
    },
    SchemeOption {
        id: "github",
        value: TerminalColorScheme::Github,
        label: "GitHub",
    },
    SchemeOption {
        id: "catppuccin",
        value: TerminalColorScheme::Catppuccin,
        label: "Catppuccin",
    },
    SchemeOption {
        id: "dracula",
        value: TerminalColorScheme::Dracula,
        label: "Dracula",
    },
    SchemeOption {
        id: "nord",
        value: TerminalColorScheme::Nord,
        label: "Nord",
    },
    SchemeOption {
        id: "gruvbox",
        value: TerminalColorScheme::Gruvbox,
        label: "Gruvbox",
    },
    SchemeOption {
        id: "one-dark",
        value: TerminalColorScheme::OneDark,
        label: "One Dark",
    },
];

#[derive(Clone, Copy)]
pub(in crate::features::preferences) struct TerminalPreviewColors {
    pub(in crate::features::preferences) background: u32,
    pub(in crate::features::preferences) foreground: u32,
    pub(in crate::features::preferences) green: u32,
    pub(in crate::features::preferences) cyan: u32,
    cursor: u32,
}

/// The retention selector and subscription are retained during the render cycle on the settings page; they will be released automatically after switching to the settings page.
struct SystemFontPicker {
    installed: Vec<String>,
    select: Entity<SelectState<SearchableVec<String>>>,
    _subscriptions: Vec<Subscription>,
}

impl SystemFontPicker {
    /// Only enumerate the system fonts when displayed for the first time, and synchronize the actual fallback family with changes in configuration.
    ///
    /// @author kongweiguang
    fn new(
        owner: Entity<PreferencesPanel>,
        terminal: &kerminal_application::preferences::TerminalSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let installed = window.text_system().all_font_names();
        let resolved = TerminalMetrics::from_settings(terminal, &installed)
            .font_family
            .to_string();
        let mut options = installed.clone();
        if !options.iter().any(|option| option == &resolved) {
            options.push(resolved.clone());
        }
        let selected = options
            .iter()
            .position(|option| option == &resolved)
            .map(IndexPath::new);
        let select = cx.new(|cx| {
            SelectState::new(SearchableVec::new(options), selected, window, cx).searchable(true)
        });
        let weak_owner = owner.downgrade();
        let selection = cx.subscribe(
            &select,
            move |_, _, event: &SelectEvent<SearchableVec<String>>, cx| {
                let SelectEvent::Confirm(Some(value)) = event else {
                    return;
                };
                let value = value.clone();
                let _ = weak_owner.update(cx, |panel, cx| {
                    panel.edit_settings(|settings| settings.terminal.font_family = value, cx);
                });
            },
        );
        let observation = cx.observe_in(&owner, window, |picker, owner, window, cx| {
            let Some(terminal) = owner
                .read(cx)
                .settings
                .as_ref()
                .map(|settings| settings.value().terminal.clone())
            else {
                return;
            };
            let resolved = TerminalMetrics::from_settings(&terminal, &picker.installed)
                .font_family
                .to_string();
            if picker.select.read(cx).selected_value() != Some(&resolved) {
                picker.select.update(cx, |select, cx| {
                    select.set_selected_value(&resolved, window, cx)
                });
            }
        });
        Self {
            installed,
            select,
            _subscriptions: vec![selection, observation],
        }
    }
}

impl PreferencesPanel {
    /// Initialize the boundaries and steps of the Kit numerical input device, so that keyboard inputs, blur correction, and adjustment buttons can all use the same range.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn configure_settings_number_inputs(
        inputs: &SettingsInputs,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        configure_number(&inputs.font_size, 10., 24., 1., window, cx);
        configure_number(&inputs.line_height, 1., 1.8, 0.05, window, cx);
        configure_number(&inputs.minimum_contrast, 1., 21., 0.1, window, cx);
        configure_number(
            &inputs.background_command_notify_seconds,
            0.,
            3600.,
            1.,
            window,
            cx,
        );
        configure_number(&inputs.scrollback, 1_000., 50_000., 500., window, cx);
        configure_number(&inputs.sftp_global_transfers, 1., 16., 1., window, cx);
        configure_number(&inputs.sftp_host_transfers, 1., 8., 1., window, cx);
        configure_number(&inputs.sftp_pipeline_depth, 1., 256., 1., window, cx);
        configure_number(
            &inputs.sftp_packet_bytes,
            0.03125,
            0.25,
            0.03125,
            window,
            cx,
        );
        configure_number(&inputs.sftp_idle_timeout, 30., 3_600., 1., window, cx);
    }

    /// All elements related to the same terminal are organized around three main categories:
    /// appearance, operations, and cursor/scroll history. Sub-items are arranged in a specific
    /// order based on their relevance: navigation/search (`scroll_index`), where 0 refers to
    /// appearance and font, 1 to operations and connections, 2 to the cursor, and 3 to scroll
    /// history. Transaction errors are displayed in the bottom bar.
    ///
    /// @author kongweiguang
    pub(super) fn render_terminal(
        &mut self,
        theme: ThemeTokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(settings) = self.settings.as_ref().map(|draft| draft.value().clone()) else {
            return self.render_settings_loading(theme).into_any_element();
        };
        let locked = self.settings_controls_locked();
        let terminal = settings.terminal;
        let rem = window.rem_size().as_f32().max(12.0);
        let readable_width = settings_readable_width(&self.content_scroll, window);
        let medium_layout = readable_width >= rem * 28.0;
        let wide_layout = readable_width >= rem * 40.0;
        let scheme_columns: &[f32] = if readable_width >= rem * 30.0 {
            &[1.0, 1.0, 1.0]
        } else if readable_width >= rem * 18.0 {
            &[1.0, 1.0]
        } else {
            &[1.0]
        };
        let is_dark = match settings.theme_mode {
            ThemeMode::Dark => true,
            ThemeMode::Light => false,
            ThemeMode::System => matches!(
                window.appearance(),
                gpui_kit::WindowAppearance::Dark | gpui_kit::WindowAppearance::VibrantDark
            ),
        };
        let owner = cx.entity();
        let initial_terminal = terminal.clone();
        let font_picker =
            window.use_keyed_state("preferences-terminal-font-picker", cx, move |window, cx| {
                SystemFontPicker::new(owner, &initial_terminal, window, cx)
            });
        let picker = font_picker.read(cx);
        let resolved_font_family =
            TerminalMetrics::from_settings(&terminal, &picker.installed).font_family;
        let font_select = picker.select.clone();

        let font_weight_options = vec![
            (
                TerminalFontWeight::Normal,
                crate::locale::text("常规", "Normal"),
            ),
            (
                TerminalFontWeight::Medium,
                crate::locale::text("中等", "Medium"),
            ),
            (
                TerminalFontWeight::Bold,
                crate::locale::text("加粗", "Bold"),
            ),
        ];
        let right_click_options = vec![
            (
                TerminalRightClickBehavior::None,
                crate::locale::text("不执行", "None"),
            ),
            (
                TerminalRightClickBehavior::Paste,
                crate::locale::text("粘贴", "Paste"),
            ),
            (
                TerminalRightClickBehavior::Menu,
                crate::locale::text("菜单", "Menu"),
            ),
        ];

        let import_theme_button = Button::new("terminal-import-theme")
            .debug_selector(|| "terminal-import-theme".into())
            .compact()
            .outline()
            .label(crate::locale::text("导入主题…", "Import theme…"))
            .loading(self.theme_import_loading)
            .disabled(locked || self.theme_import_loading)
            .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| panel.choose_terminal_theme(cx)))
            .into_any_element();

        let font_family_control = settings_field(
            crate::locale::text("字体", "Font"),
            Select::new(&font_select)
                .id("terminal-font-family")
                .h(theme.metrics.control_height)
                .accessibility_label(crate::locale::text("终端字体", "Terminal font"))
                .search_placeholder(crate::locale::text("搜索字体", "Search fonts"))
                .disabled(locked)
                .bg(theme.field_surface())
                .border_color(theme.strong_border())
                .rounded(theme.control_radius)
                .w_full(),
            None,
            theme,
        )
        .children(self.terminal_field_error(
            "font_family",
            Some(SettingsIssueKind::InvalidFontFamily),
            theme,
        ))
        .into_any_element();

        let font_fallbacks_control = settings_field(
            crate::locale::text("备用字体", "Fallback fonts"),
            gpui_kit::Styled::h(
                settings_input(&self.settings_inputs.font_fallbacks, theme),
                theme.metrics.control_height,
            )
            .accessibility_id("terminal-font-fallbacks")
            .disabled(locked)
            .w_full(),
            None,
            theme,
        )
        .into_any_element();

        let font_metric_controls = vec![
            number_setting_field(
                crate::locale::text("字号", "Font size"),
                &self.settings_inputs.font_size,
                Some(crate::locale::text("px", "px")),
                None,
                locked,
                theme,
            )
            .id("terminal-font-size")
            .children(self.terminal_field_error(
                "font_size",
                Some(SettingsIssueKind::InvalidFontSize),
                theme,
            ))
            .into_any_element(),
            number_setting_field(
                crate::locale::text("行高", "Line height"),
                &self.settings_inputs.line_height,
                None,
                None,
                locked,
                theme,
            )
            .id("terminal-line-height")
            .children(self.terminal_field_error(
                "line_height",
                Some(SettingsIssueKind::InvalidLineHeight),
                theme,
            ))
            .into_any_element(),
            settings_dropdown(
                SettingsDropdownSpec {
                    id: "terminal-font-weight",
                    label: crate::locale::text("字重", "Font weight"),
                    accessibility_label: crate::locale::text("终端字重", "Terminal weight"),
                    current_label: font_weight_label(terminal.font_weight),
                    current: terminal.font_weight,
                    options: font_weight_options,
                    update: set_font_weight,
                },
                locked,
                theme,
                cx,
            )
            .into_any_element(),
            number_setting_field(
                crate::locale::text("最小对比度", "Minimum contrast"),
                &self.settings_inputs.minimum_contrast,
                None,
                Some(crate::locale::text(
                    "1.0 保留原色；最大 21.0。",
                    "1.0 preserves original colors; maximum 21.0.",
                )),
                locked,
                theme,
            )
            .id("terminal-minimum-contrast")
            .children(self.terminal_field_error("minimum_contrast", None, theme))
            .into_any_element(),
        ];

        let font_family_columns: &[f32] = if medium_layout { &[1.0, 1.0] } else { &[1.0] };
        let font_metric_columns: &[f32] = if wide_layout {
            &[1.0, 1.0, 1.0, 1.0]
        } else if medium_layout {
            &[1.0, 1.0]
        } else {
            &[1.0]
        };

        let appearance = settings_block()
            .gap(theme.metrics.gap * 1.5)
            .child(settings_page_header(
                crate::locale::text("终端", "Terminal"),
                Some(crate::locale::text(
                    "配置终端配色、字体排版、交互行为与光标样式。",
                    "Configure terminal color schemes, typography, interaction behavior, and cursor style.",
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
                        crate::locale::text("外观与字体", "Appearance and font"),
                        Some(import_theme_button),
                        theme,
                    ))
                    .child(
                        settings_group(theme)
                            .child(
                                settings_group_body(theme)
                                    .child(scheme_picker(
                                        "terminal-scheme",
                                        terminal
                                            .custom_color_scheme_id
                                            .is_none()
                                            .then_some(terminal.color_scheme),
                                        is_dark,
                                        scheme_columns,
                                        locked,
                                        theme,
                                        cx,
                                    ))
                                    .when_some(self.theme_import_error.clone(), |body, error| {
                                        body.child(settings_inline_notice(
                                            IconName::TriangleAlert,
                                            error,
                                            theme.error,
                                            theme,
                                        ))
                                    })
                                    .when_some(
                                        custom_scheme_picker(&terminal, locked, theme, cx),
                                        |body, custom_list| body.child(custom_list),
                                    )
                                    .child(font_preview(
                                        &terminal,
                                        is_dark,
                                        resolved_font_family,
                                        theme,
                                    )),
                            )
                            .child(
                                settings_group_body(theme)
                                    .border_t_1()
                                    .border_color(theme.border)
                                    .child(settings_grid_rows(
                                        vec![font_family_control, font_fallbacks_control],
                                        font_family_columns,
                                        SettingsGridGap::Standard,
                                        false,
                                    ))
                                    .child(settings_grid_rows(
                                        font_metric_controls,
                                        font_metric_columns,
                                        SettingsGridGap::Standard,
                                        false,
                                    )),
                            )
                            .child(policy_switch(
                                PolicySwitchSpec {
                                    id: "terminal-font-ligatures",
                                    label: crate::locale::text("字体连字", "Font ligatures"),
                                    description: Some(crate::locale::text(
                                        "启用等宽字体的连字渲染，如 ->、=>、!=。",
                                        "Render programming ligatures such as ->, =>, and != when supported by the font.",
                                    )),
                                    checked: terminal.font_ligatures,
                                    disabled: locked,
                                    divider: true,
                                },
                                theme,
                                cx.listener(|panel, enabled: &bool, _, cx| {
                                    panel.edit_settings(
                                        |settings| settings.terminal.font_ligatures = *enabled,
                                        cx,
                                    );
                                }),
                            )),
                    ),
            );

        let interaction_grid_columns: &[f32] = if medium_layout { &[1.0, 1.0] } else { &[1.0] };
        let interaction = settings_block()
            .gap(theme.metrics.gap)
            .child(settings_section_heading(
                crate::locale::text("操作与连接", "Interaction and connections"),
                None,
                theme,
            ))
            .child(
                settings_group(theme)
                    .child(
                        settings_group_body(theme)
                            .child(
                                div()
                                    .w_full()
                                    .min_w(px(0.))
                                    .flex()
                                    .flex_col()
                                    .gap(theme.metrics.gap)
                                    .child(field_label(
                                        crate::locale::text("终端响铃", "Terminal bell"),
                                        theme,
                                    ))
                                    .child(
                                        RadioGroup::horizontal("terminal-bell-mode")
                                            .w_full()
                                            .min_w(px(0.))
                                            .flex_wrap()
                                            .disabled(locked)
                                            .selected_index(Some(match terminal.bell_mode {
                                                TerminalBellMode::None => 0,
                                                TerminalBellMode::Visual => 1,
                                                TerminalBellMode::Sound => 2,
                                                TerminalBellMode::Notification => 3,
                                            }))
                                            .children([
                                                Radio::new("off")
                                                    .label(crate::locale::text("关闭", "Off")),
                                                Radio::new("visual").label(crate::locale::text(
                                                    "视觉闪烁",
                                                    "Visual",
                                                )),
                                                Radio::new("sound")
                                                    .label(crate::locale::text("提示音", "Sound")),
                                                Radio::new("notification").label(
                                                    crate::locale::text("桌面通知", "Notification"),
                                                ),
                                            ])
                                            .on_change(cx.listener(
                                                |panel, index: &usize, _, cx| {
                                                    let mode = match index {
                                                        0 => TerminalBellMode::None,
                                                        1 => TerminalBellMode::Visual,
                                                        2 => TerminalBellMode::Sound,
                                                        _ => TerminalBellMode::Notification,
                                                    };
                                                    panel.edit_settings(
                                                        |settings| {
                                                            settings.terminal.bell_mode = mode
                                                        },
                                                        cx,
                                                    );
                                                },
                                            )),
                                    ),
                            )
                            .child(settings_grid_rows(
                                vec![
                                    settings_dropdown(
                                        SettingsDropdownSpec {
                                            id: "terminal-right-click",
                                            label: crate::locale::text(
                                                "右键操作",
                                                "Right-click action",
                                            ),
                                            accessibility_label: crate::locale::text(
                                                "终端右键行为",
                                                "Terminal right-click behavior",
                                            ),
                                            current_label: right_click_label(
                                                terminal.right_click_behavior,
                                            ),
                                            current: terminal.right_click_behavior,
                                            options: right_click_options,
                                            update: set_right_click,
                                        },
                                        locked,
                                        theme,
                                        cx,
                                    )
                                    .into_any_element(),
                                    number_setting_field(
                                        crate::locale::text(
                                            "后台命令完成通知阈值",
                                            "Background command notification threshold",
                                        ),
                                        &self.settings_inputs.background_command_notify_seconds,
                                        Some(crate::locale::text("秒", "seconds")),
                                        Some(crate::locale::text(
                                            "0 表示关闭，最大 3600 秒。",
                                            "0 disables; maximum 3,600 seconds.",
                                        )),
                                        locked,
                                        theme,
                                    )
                                    .id("terminal-background-command-notify")
                                    .children(self.terminal_field_error(
                                        "background_command_notify_seconds",
                                        None,
                                        theme,
                                    ))
                                    .into_any_element(),
                                ],
                                interaction_grid_columns,
                                SettingsGridGap::Standard,
                                false,
                            )),
                    )
                    .children({
                        type ToggleSetter = fn(&mut kerminal_application::preferences::TerminalSettings, bool);
                        let toggles: [(
                            &'static str,
                            SharedString,
                            Option<SharedString>,
                            bool,
                            ToggleSetter,
                        ); 7] = [
                            (
                                "terminal-selection-copy",
                                crate::locale::text("选中即复制", "Copy on selection"),
                                Some(crate::locale::text("选中的文本自动复制到剪贴板。", "Automatically copy selected text to the clipboard.")),
                                terminal.selection_copy,
                                |t, v| t.selection_copy = v,
                            ),
                            (
                                "terminal-confirm-multiline-paste",
                                crate::locale::text("多行粘贴安全确认", "Confirm multiline paste"),
                                None,
                                terminal.confirm_multiline_paste,
                                |t, v| t.confirm_multiline_paste = v,
                            ),
                            (
                                "terminal-osc52-clipboard",
                                crate::locale::text("允许 OSC 52 写入系统剪贴板", "Allow OSC 52 clipboard writes"),
                                None,
                                terminal.osc52_clipboard_write,
                                |t, v| t.osc52_clipboard_write = v,
                            ),
                            (
                                "terminal-show-tab-numbers",
                                crate::locale::text("显示标签序号", "Show tab numbers"),
                                None,
                                terminal.show_tab_numbers,
                                |t, v| t.show_tab_numbers = v,
                            ),
                            (
                                "terminal-confirm-close",
                                crate::locale::text("关闭终端标签前确认", "Confirm before closing terminal tab"),
                                Some(crate::locale::text("关闭终端标签或批量关闭包含终端的标签时弹出确认框；关闭后直接关闭，不再提示。", "Show a confirmation dialog when closing a terminal tab or a batch containing terminals. Turn off to close immediately.")),
                                terminal.confirm_close_tab,
                                |t, v| t.confirm_close_tab = v,
                            ),
                            (
                                "terminal-auto-reconnect",
                                crate::locale::text("SSH 断线自动重连", "Reconnect SSH automatically"),
                                None,
                                terminal.auto_reconnect,
                                |t, v| t.auto_reconnect = v,
                            ),
                            (
                                "terminal-agent-commands-in-terminal",
                                crate::locale::text("在终端标签页显示助手命令", "Show sidebar assistant commands in the terminal tab"),
                                Some(crate::locale::text("开启后，右栏助手通过 Kerminal 执行的命令和输出显示在绑定的终端标签页。关闭后走后台。", "Kerminal commands from the sidebar assistant appear with their output in the linked terminal tab. Turn off to run in the background.")),
                                terminal.agent_commands_in_terminal,
                                |t, v| t.agent_commands_in_terminal = v,
                            ),
                        ];
                        toggles.into_iter().map(|(id, label, description, checked, setter)| {
                            policy_switch(
                                PolicySwitchSpec { id, label, description, checked, disabled: locked, divider: true },
                                theme,
                                cx.listener(move |panel, enabled: &bool, _, cx| {
                                    panel.edit_settings(|settings| setter(&mut settings.terminal, *enabled), cx);
                                }),
                            )
                        })
                    })
                    .when(cfg!(target_os = "macos"), |group| {
                        group.child(policy_switch(
                            PolicySwitchSpec {
                                id: "terminal-mac-option-meta",
                                label: crate::locale::text(
                                    "将 Option 键用作 Meta",
                                    "Use Option as Meta",
                                ),
                                description: None,
                                checked: terminal.mac_option_is_meta,
                                disabled: locked,
                                divider: true,
                            },
                            theme,
                            cx.listener(|panel, enabled: &bool, _, cx| {
                                panel.edit_settings(
                                    |settings| settings.terminal.mac_option_is_meta = *enabled,
                                    cx,
                                );
                            }),
                        ))
                    }),
            );

        let scrollback_control = div()
            .id((
                "number-setting-group",
                self.settings_inputs.scrollback.entity_id(),
            ))
            .w(rems(10.5))
            .role(gpui_kit::Role::Group)
            .aria_label(crate::locale::text("保留行数", "Lines to keep"))
            .child(
                gpui_kit::Styled::h(
                    settings_input(&self.settings_inputs.scrollback, theme),
                    theme.metrics.control_height,
                )
                .w_full()
                .disabled(locked)
                .suffix(crate::locale::text("行", "lines")),
            );
        let scrollback_error = self.terminal_field_error(
            "scrollback",
            Some(SettingsIssueKind::InvalidScrollback),
            theme,
        );
        let history = settings_block()
            .gap(theme.metrics.gap)
            .child(settings_section_heading(
                crate::locale::text("滚屏历史", "Scrollback history"),
                None,
                theme,
            ))
            .child(
                settings_group(theme)
                    .child(settings_row(
                        None,
                        crate::locale::text("保留行数", "Lines to keep"),
                        Some(crate::locale::text(
                            "保留 1,000–50,000 行；更多历史会占用更多内存。",
                            "Keep 1,000–50,000 lines. More history uses more memory.",
                        )),
                        scrollback_control,
                        false,
                        theme,
                    ))
                    .when_some(scrollback_error, |group, error| {
                        group.child(
                            div()
                                .w_full()
                                .px(theme.metrics.panel_padding)
                                .pb(theme.metrics.gap)
                                .child(error),
                        )
                    }),
            );

        let extra_errors: Vec<AnyElement> = self
            .settings_issues
            .iter()
            .filter(|issue| {
                !matches!(
                    issue.kind,
                    SettingsIssueKind::InvalidFontFamily
                        | SettingsIssueKind::InvalidFontSize
                        | SettingsIssueKind::InvalidLineHeight
                        | SettingsIssueKind::InvalidScrollback
                )
            })
            .map(|issue| settings_issue_row(issue, theme).into_any_element())
            .chain(
                self.settings_input_errors
                    .iter()
                    .filter(|(key, _)| {
                        !matches!(
                            **key,
                            "font_family"
                                | "font_size"
                                | "line_height"
                                | "minimum_contrast"
                                | "background_command_notify_seconds"
                                | "scrollback"
                        )
                    })
                    .map(|(_, message)| issue_row(message, theme).into_any_element()),
            )
            .collect();

        let content = settings_scroll_page("preferences-terminal", &self.content_scroll, theme)
            .child(appearance)
            .child(interaction)
            .child(cursor_section(&terminal, is_dark, locked, theme, cx))
            .child(history)
            .when(!extra_errors.is_empty(), |page| {
                page.child(settings_block().gap_1().children(extra_errors))
            });

        div()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .flex()
            .flex_col()
            .child(content)
            .child(self.render_terminal_save_status(theme, cx))
            .into_any_element()
    }

    /// Errors related to numerical format and domain scope occur frequently. It’s recommended to retain the intermediate state of the input data. Errors involving cross-page navigation are still indicated by the text and status bars.
    ///
    /// @author kongweiguang
    fn terminal_field_error(
        &self,
        key: &str,
        kind: Option<SettingsIssueKind>,
        theme: ThemeTokens,
    ) -> Option<impl IntoElement> {
        let message = self
            .settings_input_errors
            .get(key)
            .map(String::as_str)
            .or_else(|| {
                let kind = kind?;
                self.settings_issues
                    .iter()
                    .find(|issue| issue.kind == kind)
                    .map(|issue| issue.message.as_str())
            })?;
        Some(
            div()
                .id(format!("terminal-{key}-error"))
                .debug_selector({
                    let selector = format!("terminal-{key}-error");
                    move || selector.clone()
                })
                .text_size(theme.text_xs)
                .text_color(theme.error)
                .child(message.to_owned()),
        )
    }

    /// The Fixed Status Area only displays the actual draft status. Errors and items that need to
    /// be saved are not marked as “successful”. It shares the same border layout and width-based
    /// positioning mechanics with `render_save_recovery`. This ensures continuity in the visual
    /// presentation of the bottom bar.
    ///
    /// @author kongweiguang
    fn render_terminal_save_status(
        &self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let draft = self.settings.as_ref();
        let state = draft.map(|draft| draft.status());
        let dirty = draft.is_some_and(|draft| draft.is_dirty());
        let invalid = !self.settings_input_errors.is_empty()
            || self.settings_issues.iter().any(|issue| issue.blocks_save());
        let failed = matches!(
            state,
            Some(DraftStatus::Failed | DraftStatus::ExternalConflict | DraftStatus::OutcomeUnknown)
        );
        let saved = state == Some(DraftStatus::Ready)
            && !dirty
            && !invalid
            && self.settings_error.is_none()
            && self.status.is_none()
            && self.settings_success_status == Some(SettingsSuccessStatus::Saved);
        let message = if invalid {
            crate::locale::text(
                "尚未保存，请修正标记的内容。",
                "Not saved. Review the marked fields.",
            )
        } else if failed || self.settings_error.is_some() {
            self.settings_error
                .as_deref()
                .or(self.status.as_deref())
                .map(|message| SharedString::from(message.to_owned()))
                .unwrap_or_else(|| {
                    crate::locale::text(
                        "尚未保存，更改已保留。",
                        "Not saved. Your changes are preserved.",
                    )
                })
        } else if state == Some(DraftStatus::Saving) {
            crate::locale::text("正在保存…", "Saving…")
        } else if dirty {
            crate::locale::text("等待自动保存…", "Waiting to save…")
        } else if let Some(status) = self.status.as_deref() {
            SharedString::from(status.to_owned())
        } else if saved {
            crate::locale::text("设置已保存", "Settings saved")
        } else {
            crate::locale::text("更改将自动保存", "Changes save automatically")
        };
        div()
            .id("terminal-save-status")
            .debug_selector(|| "terminal-save-status".into())
            .w_full()
            .flex_shrink_0()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.content_surface())
            .px(rems(SETTINGS_PAGE_PAD_X_REMS))
            .py(theme.metrics.gap)
            .flex()
            .justify_center()
            .child(
                div()
                    .w_full()
                    .max_w(rems(SETTINGS_CONTENT_MAX_WIDTH_REMS))
                    .min_w(px(0.))
                    .flex()
                    .items_center()
                    .gap(theme.metrics.gap)
                    .text_size(theme.text_xs)
                    .text_color(if invalid || failed || self.settings_error.is_some() {
                        theme.error
                    } else {
                        theme.muted
                    })
                    .when(saved, |row| {
                        row.child(Icon::new(IconName::Check).size_3().flex_shrink_0())
                    })
                    .child(div().flex_1().min_w_0().child(message))
                    .when_some(self.render_save_recovery_action(cx), |row, action| {
                        row.child(action)
                    }),
            )
    }
}

/// Apply min/max/step to the same set of inputers; the state itself is responsible for keeping the step size and blur correction within acceptable limits.
///
/// @author kongweiguang
fn configure_number(
    input: &Entity<InputState>,
    min: f64,
    max: f64,
    step: f64,
    window: &mut Window,
    cx: &mut Context<PreferencesPanel>,
) {
    input.update(cx, |state, cx| {
        state.set_min(Some(min), window, cx);
        state.set_max(Some(max), window, cx);
        state.set_step(Some(NumberStep::Fixed(step)), window, cx);
    });
}

/// The field titles share the same alignment rules as the native controls, ensuring that each field is displayed at the correct level. This prevents issues where different fields may be displayed at different levels.
///
/// @author kongweiguang
fn field_label(label: SharedString, theme: ThemeTokens) -> gpui_kit::Div {
    settings_field_label(label, theme)
}

/// For each theme, the color samples are displayed with varying levels of brightness and darkness,
/// based on the current application settings. A fixed-width grid is used, with empty cells added at
/// the end of each row. This helps prevent any imbalance where one of the nine themes fills an
/// entire row when it’s placed in the 2nd or 4th column.
///
/// @author kongweiguang
fn scheme_picker(
    id_prefix: &'static str,
    current: Option<TerminalColorScheme>,
    is_dark: bool,
    column_weights: &[f32],
    disabled: bool,
    theme: ThemeTokens,
    cx: &mut Context<PreferencesPanel>,
) -> impl IntoElement {
    let cards =
        SCHEME_OPTIONS
            .iter()
            .copied()
            .map(|option| {
                let selected = current == Some(option.value);
                let value = option.value;
                let colors = terminal_preview_colors(value, is_dark);
                let swatches = [
                    colors.background,
                    colors.foreground,
                    colors.green,
                    colors.cyan,
                ];
                let (border, fg, variant) = settings_choice_style(selected, theme, cx);
                Button::new(format!("{id_prefix}-{}", option.id))
                    .w_full()
                    .min_w(px(0.))
                    .h_auto()
                    .px(theme.metrics.panel_padding)
                    .py(theme.metrics.gap)
                    .rounded(theme.control_radius)
                    .outline()
                    .border_1()
                    .border_color(border)
                    .custom(variant)
                    .selected(selected)
                    .toggled(selected)
                    .tab_stop(true)
                    .tab_index(0)
                    .focus_ring(true)
                    .disabled(disabled)
                    .accessibility_label(crate::locale::text(
                        format!("{} 终端主题", option.label),
                        format!("{} terminal theme", option.label),
                    ))
                    .child(
                        div()
                            .w_full()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .gap(theme.metrics.gap * 0.75)
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(theme.metrics.gap)
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .truncate()
                                            .text_left()
                                            .text_size(theme.text_sm)
                                            .font_weight(if selected {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                theme.settings_medium_font_weight()
                                            })
                                            .text_color(fg)
                                            .child(option.label),
                                    )
                                    .when(selected, |row| {
                                        row.child(
                                            Icon::new(IconName::Check)
                                                .size(theme.metrics.icon_size)
                                                .text_color(theme.accent)
                                                .flex_shrink_0(),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .overflow_hidden()
                                    .rounded_full()
                                    .border_1()
                                    .border_color(theme.border)
                                    .children(swatches.into_iter().map(|color| {
                                        div().flex_1().h_2().bg(gpui_kit::rgb(color))
                                    })),
                            ),
                    )
                    .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                        panel.edit_settings(|settings| set_terminal_scheme(settings, value), cx);
                    }))
                    .into_any_element()
            })
            .collect();
    settings_grid_rows(cards, column_weights, SettingsGridGap::Compact, false)
}

/// Custom color palette ensures stable selection and deletion of IDs; an empty collection returns
/// `None` to avoid additional vertical whitespace. When deleting the current selection, it
/// immediately reverts to the saved default theme.
///
/// @author kongweiguang
fn custom_scheme_picker(
    terminal: &kerminal_application::preferences::TerminalSettings,
    disabled: bool,
    theme: ThemeTokens,
    cx: &mut Context<PreferencesPanel>,
) -> Option<impl IntoElement> {
    if terminal.custom_color_schemes.is_empty() {
        return None;
    }
    let mut list = div().w_full().min_w(px(0.)).flex().flex_col().gap_2();
    for scheme in &terminal.custom_color_schemes {
        let selected = terminal.custom_color_scheme_id.as_deref() == Some(scheme.id.as_str());
        let select_id = scheme.id.clone();
        let delete_id = scheme.id.clone();
        let swatches = [
            &scheme.background,
            &scheme.foreground,
            &scheme.ansi[2],
            &scheme.ansi[6],
        ]
        .into_iter()
        .filter_map(|color| preview_rgb(color))
        .collect::<Vec<_>>();
        let (border, fg, variant) = settings_choice_style(selected, theme, cx);
        list = list.child(
            div()
                .w_full()
                .min_w(px(0.))
                .flex()
                .items_center()
                .gap_2()
                .child(
                    Button::new(format!("terminal-custom-{}", scheme.id))
                        .flex_1()
                        .min_w(px(0.))
                        .compact()
                        .outline()
                        .rounded(theme.control_radius)
                        .border_1()
                        .border_color(border)
                        .custom(variant)
                        .selected(selected)
                        .toggled(selected)
                        .focus_ring(true)
                        .disabled(disabled)
                        .accessibility_label(crate::locale::text(
                            format!("选择 {} 终端主题", scheme.name),
                            format!("Select {} terminal theme", scheme.name),
                        ))
                        .child(
                            div()
                                .w_full()
                                .min_w(px(0.))
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_left()
                                        .text_color(fg)
                                        .child(scheme.name.clone()),
                                )
                                .when(selected, |row| {
                                    row.child(
                                        Icon::new(IconName::Check)
                                            .size(theme.metrics.icon_size)
                                            .text_color(theme.accent)
                                            .flex_shrink_0(),
                                    )
                                })
                                .children(swatches.into_iter().map(|color| {
                                    div()
                                        .size_3()
                                        .rounded_sm()
                                        .border_1()
                                        .border_color(theme.border)
                                        .bg(gpui_kit::rgb(color))
                                })),
                        )
                        .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                            panel.edit_settings(
                                |settings| {
                                    settings.terminal.custom_color_scheme_id =
                                        Some(select_id.clone())
                                },
                                cx,
                            );
                        })),
                )
                .child(
                    Button::new(format!("terminal-custom-delete-{}", scheme.id))
                        .compact()
                        .danger()
                        .disabled(disabled)
                        .label(crate::locale::text("删除", "Delete"))
                        .accessibility_label(crate::locale::text(
                            format!("删除 {} 主题", scheme.name),
                            format!("Delete {} theme", scheme.name),
                        ))
                        .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                            panel.edit_settings(
                                |settings| {
                                    settings
                                        .terminal
                                        .custom_color_schemes
                                        .retain(|scheme| scheme.id != delete_id);
                                    if settings.terminal.custom_color_scheme_id.as_deref()
                                        == Some(delete_id.as_str())
                                    {
                                        settings.terminal.custom_color_scheme_id = None;
                                    }
                                },
                                cx,
                            );
                        })),
                ),
        );
    }
    Some(list.text_color(theme.foreground))
}

/// Only complete RGB color values can be displayed in the preview section. This prevents ineffective configurations from being displayed as part of another theme.
/// @author kongweiguang
fn preview_rgb(color: &str) -> Option<u32> {
    let digits = color.strip_prefix('#')?;
    if digits.len() != 6 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(digits, 16).ok()
}

/// The font and cursor preview uses the current custom color scheme, rather than continuing to display the old default theme.
/// @author kongweiguang
fn custom_preview_colors(
    terminal: &kerminal_application::preferences::TerminalSettings,
) -> Option<TerminalPreviewColors> {
    let id = terminal.custom_color_scheme_id.as_deref()?;
    let scheme = terminal
        .custom_color_schemes
        .iter()
        .find(|scheme| scheme.id == id)?;
    Some(TerminalPreviewColors {
        background: preview_rgb(&scheme.background)?,
        foreground: preview_rgb(&scheme.foreground)?,
        cursor: preview_rgb(&scheme.cursor)?,
        green: preview_rgb(&scheme.ansi[2])?,
        cyan: preview_rgb(&scheme.ansi[6])?,
    })
}

/// Synchronize the old versions of shallow and deep fields for a single topic. This ensures that readers of the old configurations do not get different results from those selected in the current configuration.
///
/// @author kongweiguang
fn set_terminal_scheme(settings: &mut SettingsSnapshot, value: TerminalColorScheme) {
    settings.terminal.color_scheme = value;
    settings.terminal.custom_color_scheme_id = None;
    settings.terminal.dark_color_scheme = value;
    settings.terminal.light_color_scheme = value;
    settings.terminal.legacy_color_scheme_missing = false;
}

/// The numerical values represent the boundaries, steps, and intermediate states of the same
/// `InputState`. The height is determined by the density tokens; the minimum width is not fixed,
/// ensuring that the component can shrink safely both in 2/4-column layouts and when there is
/// significant height reduction.
///
/// @author kongweiguang
fn number_setting_field(
    label: SharedString,
    input: &Entity<InputState>,
    suffix: Option<SharedString>,
    help: Option<SharedString>,
    disabled: bool,
    theme: ThemeTokens,
) -> gpui_kit::Div {
    let accessibility_label = label.clone();
    let field = NumberInput::new(input)
        .small()
        .h(theme.metrics.control_height)
        .w_full()
        .bg(theme.field_surface())
        .border_color(theme.strong_border())
        .rounded(theme.control_radius)
        .disabled(disabled)
        .when_some(suffix, |field, suffix| field.suffix(suffix));
    div()
        .w_full()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .gap_1()
        .child(field_label(label, theme))
        .child(
            div()
                .id(("number-setting-group", input.entity_id()))
                .w_full()
                .min_w(px(0.))
                .role(gpui_kit::Role::Group)
                .aria_label(accessibility_label)
                .child(field),
        )
        .when_some(help, |field, help| {
            field.child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(help),
            )
        })
}

/// Displays the field labels corresponding to the “main” element, along with arrows at the end of each field. This ensures that the current value is separated from the accessible name. The height of these fields is aligned with those in the same row.
///
/// @author kongweiguang
fn settings_dropdown<T>(
    spec: SettingsDropdownSpec<T>,
    disabled: bool,
    theme: ThemeTokens,
    cx: &mut Context<PreferencesPanel>,
) -> impl IntoElement
where
    T: Clone + PartialEq + 'static,
{
    let SettingsDropdownSpec {
        id,
        label,
        accessibility_label,
        current_label,
        current,
        options,
        update,
    } = spec;
    let entity = cx.entity().clone();
    div()
        .w_full()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .gap_1()
        .child(field_label(label, theme))
        .child(
            Button::new(id)
                .compact()
                .h(theme.metrics.control_height)
                .rounded(theme.control_radius)
                .border_1()
                .border_color(theme.strong_border())
                .custom(
                    ButtonCustomVariant::new(cx)
                        .color(theme.field_surface())
                        .foreground(theme.foreground)
                        .hover(theme.field_hover_surface())
                        .active(theme.field_hover_surface()),
                )
                .w_full()
                .min_w(px(0.))
                .label(current_label)
                .dropdown_caret(true)
                .accessibility_label(accessibility_label)
                .disabled(disabled)
                .dropdown_menu(move |mut menu, _, _| {
                    menu = crate::ui_popup::dropdown_menu(menu, theme);
                    for (value, label) in &options {
                        let selected = value == &current;
                        let value = value.clone();
                        let entity = entity.clone();
                        menu = menu.item(
                            PopupMenuItem::new(label.clone())
                                .checked(selected)
                                .on_click(move |_, _, app| {
                                    entity.update(app, |panel, cx| {
                                        panel.edit_settings(
                                            |settings| update(settings, value.clone()),
                                            cx,
                                        );
                                    });
                                }),
                        );
                    }
                    menu
                }),
        )
}

/// The font weight selected by the user is written into the snapshot. The font preview and the actual font used during operation will read the same field.
///
/// @author kongweiguang
fn set_font_weight(settings: &mut SettingsSnapshot, value: TerminalFontWeight) {
    settings.terminal.font_weight = value;
}

/// Use a unique terminal sample to simultaneously reflect the color scheme, font style, and cursor appearance. The font weight is directly derived from the runtime mapping, ensuring that the text displayed matches the actual appearance on the target device. This prevents the display of text with a thicker thickness than what is actually possible on the target device.
///
/// @author kongweiguang
fn font_preview(
    terminal: &kerminal_application::preferences::TerminalSettings,
    is_dark: bool,
    resolved_font_family: SharedString,
    theme: ThemeTokens,
) -> impl IntoElement {
    let colors = custom_preview_colors(terminal)
        .unwrap_or_else(|| terminal_preview_colors(terminal.color_scheme, is_dark));
    // The preview uses a simulated terminal grid, thus maintaining the same physical font size and line height as during actual operation. It does not undergo any secondary scaling based on the screen’s rem value.
    let font_size = px(f32::from(terminal.font_size));
    let line_height = px(f32::from(terminal.font_size) * terminal.line_height as f32);
    let weight = font_weight(terminal.font_weight);
    let summary = format!("{resolved_font_family} · {}px", terminal.font_size);
    div()
        .id("terminal-font-preview")
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .flex()
        .flex_col()
        .rounded(theme.control_radius)
        .border_1()
        .border_color(theme.border)
        .child(
            div()
                .w_full()
                .min_w(px(0.))
                .bg(theme.muted_surface())
                .border_b_1()
                .border_color(theme.border)
                .flex()
                .items_center()
                .gap(theme.metrics.gap)
                .px(theme.metrics.panel_padding)
                .py(theme.metrics.gap * 0.75)
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(crate::locale::text("终端预览", "Terminal preview"))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .text_right()
                        .child(summary),
                ),
        )
        .child(
            div()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .bg(gpui_kit::rgb(colors.background))
                .px(theme.metrics.panel_padding)
                .py(theme.metrics.gap * 1.25)
                .children([
                    preview_line(
                        "$ ssh user@server.example.com".to_owned(),
                        &resolved_font_family,
                        font_size,
                        line_height,
                        weight,
                        gpui_kit::rgb(colors.green).into(),
                    ),
                    preview_line(
                        "中文路径 /var/log/app · 0123456789".to_owned(),
                        &resolved_font_family,
                        font_size,
                        line_height,
                        weight,
                        gpui_kit::rgb(colors.foreground).into(),
                    ),
                    preview_line(
                        "Aa Bb Cc  Il1 O0  {} [] <>".to_owned(),
                        &resolved_font_family,
                        font_size,
                        line_height,
                        weight,
                        gpui_kit::rgb(colors.foreground).into(),
                    ),
                    preview_line(
                        "$ ".to_owned(),
                        &resolved_font_family,
                        font_size,
                        line_height,
                        weight,
                        gpui_kit::rgb(colors.cyan).into(),
                    )
                    .flex()
                    .items_center()
                    .child(cursor_marker(
                        terminal.cursor_style,
                        colors.cursor,
                        terminal.cursor_blink,
                        "terminal-font-preview-cursor",
                    )),
                ]),
        )
}

/// The preview row uses the font, size, and absolute line height parsed by the terminal. This ensures that the fallback font and line height remain consistent.
///
/// @author kongweiguang
fn preview_line(
    text: String,
    family: &SharedString,
    font_size: gpui_kit::Pixels,
    line_height: gpui_kit::Pixels,
    weight: gpui_kit::FontWeight,
    color: gpui_kit::Hsla,
) -> gpui_kit::Div {
    div()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .font_family(family.clone())
        .font_weight(weight)
        .text_size(font_size)
        .line_height(line_height)
        .text_color(color)
        .child(text)
}

/// The cursor preview follows the current blinking settings. The animation is repeated via GPUI, thereby respecting the system’s preferences for reducing dynamic effects.
///
/// @author kongweiguang
fn cursor_marker(
    style: TerminalCursorStyle,
    color: u32,
    blink: bool,
    animation_id: &'static str,
) -> impl IntoElement {
    let marker = div().bg(gpui_kit::rgb(color));
    let marker = match style {
        TerminalCursorStyle::Block => marker.w(px(8.)).h(px(15.)),
        TerminalCursorStyle::Bar => marker.w(px(2.)).h(px(16.)),
        TerminalCursorStyle::Underline => marker.w(px(8.)).h(px(2.)).mt(px(13.)),
    };
    if blink {
        marker
            .with_animation(
                animation_id,
                Animation::new(Duration::from_secs(2))
                    .repeat_synced()
                    .with_max_fps(30.),
                |marker, phase| {
                    let pulse = 0.5 - 0.5 * (std::f32::consts::TAU * phase).cos();
                    marker.opacity(1. - pulse * 0.5)
                },
            )
            .into_any_element()
    } else {
        marker.into_any_element()
    }
}

/// The preview color values are consistent with those used in the main xtermThemeFor configuration. These values can be shared between the terminal and other components that require color previews, thereby avoiding the need to maintain duplicate color palettes.
///
/// @author kongweiguang
pub(in crate::features::preferences) fn terminal_preview_colors(
    scheme: TerminalColorScheme,
    is_dark: bool,
) -> TerminalPreviewColors {
    let c = |background, foreground, green, cyan, cursor| TerminalPreviewColors {
        background,
        foreground,
        green,
        cyan,
        cursor,
    };
    match (scheme, is_dark) {
        (TerminalColorScheme::Kerminal, false) => {
            c(0xf7f7fa, 0x1d1d1f, 0x248a3d, 0x007aff, 0x1d1d1f)
        }
        (TerminalColorScheme::Kerminal, true) => {
            c(0x1f1f21, 0xe4e4e7, 0x4ade80, 0x22d3ee, 0xf8fafc)
        }
        (TerminalColorScheme::TokyoNight, false) => {
            c(0xe1e2e7, 0x343b58, 0x485e30, 0x166775, 0x343b58)
        }
        (TerminalColorScheme::TokyoNight, true) => {
            c(0x1a1b26, 0xc0caf5, 0x9ece6a, 0x2ac3de, 0xc0caf5)
        }
        (TerminalColorScheme::Solarized, false) => {
            c(0xfdf6e3, 0x657b83, 0x859900, 0x2aa198, 0x586e75)
        }
        (TerminalColorScheme::Solarized, true) => {
            c(0x002b36, 0x839496, 0x859900, 0x2aa198, 0x93a1a1)
        }
        (TerminalColorScheme::Github, false) => c(0xffffff, 0x24292f, 0x1a7f37, 0x1b7c83, 0x24292f),
        (TerminalColorScheme::Github, true) => c(0x0d1117, 0xc9d1d9, 0x3fb950, 0x39c5cf, 0xf0f6fc),
        (TerminalColorScheme::Catppuccin, false) => {
            c(0xeff1f5, 0x4c4f69, 0x40a02b, 0x179299, 0x4c4f69)
        }
        (TerminalColorScheme::Catppuccin, true) => {
            c(0x1e1e2e, 0xcdd6f4, 0xa6e3a1, 0x94e2d5, 0xf5e0dc)
        }
        (TerminalColorScheme::Dracula, false) => {
            c(0xf8f8f2, 0x282a36, 0x2b8a5e, 0x087f8c, 0x6272a4)
        }
        (TerminalColorScheme::Dracula, true) => c(0x282a36, 0xf8f8f2, 0x50fa7b, 0x8be9fd, 0xf8f8f2),
        (TerminalColorScheme::Nord, false) => c(0xeceff4, 0x2e3440, 0x6b8055, 0x528b91, 0x4c566a),
        (TerminalColorScheme::Nord, true) => c(0x2e3440, 0xd8dee9, 0xa3be8c, 0x88c0d0, 0xd8dee9),
        (TerminalColorScheme::Gruvbox, false) => {
            c(0xfbf1c7, 0x3c3836, 0x98971a, 0x689d6a, 0x3c3836)
        }
        (TerminalColorScheme::Gruvbox, true) => c(0x282828, 0xebdbb2, 0x98971a, 0x689d6a, 0xebdbb2),
        (TerminalColorScheme::OneDark, false) => {
            c(0xfafafa, 0x383a42, 0x50a14f, 0x0184bc, 0x526fff)
        }
        (TerminalColorScheme::OneDark, true) => c(0x282c34, 0xabb2bf, 0x98c379, 0x56b6c2, 0x528bff),
    }
}

/// The cursor's shape and flickering behavior are combined into a single group. The static options
/// only determine the shape of the cursor, while `focus_ring` is explicitly enabled on the
/// keyboard. Only terminal preview displays flickering effects, to avoid distractions caused by
/// multiple animations competing for attention.
///
/// @author kongweiguang
fn cursor_section(
    terminal: &kerminal_application::preferences::TerminalSettings,
    is_dark: bool,
    locked: bool,
    theme: ThemeTokens,
    cx: &mut Context<PreferencesPanel>,
) -> impl IntoElement {
    let colors = custom_preview_colors(terminal)
        .unwrap_or_else(|| terminal_preview_colors(terminal.color_scheme, is_dark));
    let choices = [
        (TerminalCursorStyle::Block, "cursor-block", "块状", "Block"),
        (TerminalCursorStyle::Bar, "cursor-bar", "竖线", "Bar"),
        (
            TerminalCursorStyle::Underline,
            "cursor-underline",
            "下划线",
            "Underline",
        ),
    ];
    let cards = choices
        .into_iter()
        .map(|(style, id, label_zh, label_en)| {
            let animation_id = match style {
                TerminalCursorStyle::Block => "terminal-cursor-preview-block",
                TerminalCursorStyle::Bar => "terminal-cursor-preview-bar",
                TerminalCursorStyle::Underline => "terminal-cursor-preview-underline",
            };
            let selected = terminal.cursor_style == style;
            let (border, fg, variant) = settings_choice_style(selected, theme, cx);
            Button::new(format!("terminal-{id}"))
                .compact()
                .w(rems(8.25))
                .flex_shrink_0()
                .min_w(px(0.))
                .h(theme.metrics.control_height)
                .px(theme.metrics.gap)
                .rounded(theme.control_radius)
                .outline()
                .border_1()
                .border_color(border)
                .custom(variant)
                .selected(selected)
                .toggled(selected)
                .tab_stop(true)
                .tab_index(0)
                .focus_ring(true)
                .disabled(locked)
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .size(px(22.))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(theme.radius_sm)
                                .border_1()
                                .border_color(theme.border)
                                .bg(gpui_kit::rgb(colors.background))
                                .child(cursor_marker(style, colors.cursor, false, animation_id)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_left()
                                .text_size(theme.text_sm)
                                .font_weight(if selected {
                                    FontWeight::SEMIBOLD
                                } else {
                                    theme.settings_medium_font_weight()
                                })
                                .text_color(fg)
                                .child(crate::locale::text(label_zh, label_en)),
                        )
                        .when(selected, |row| {
                            row.child(
                                Icon::new(IconName::Check)
                                    .size(theme.metrics.icon_size)
                                    .text_color(theme.accent)
                                    .flex_shrink_0(),
                            )
                        }),
                )
                .accessibility_label(crate::locale::text(
                    format!("{label_zh}光标"),
                    format!("{label_en} cursor"),
                ))
                .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                    panel.edit_settings(move |settings| settings.terminal.cursor_style = style, cx);
                }))
                .into_any_element()
        })
        .collect::<Vec<_>>();
    let cards = div()
        .id("terminal-cursor-choices")
        .flex()
        .flex_wrap()
        .gap(theme.metrics.gap)
        .children(cards);
    settings_block()
        .gap(theme.metrics.gap)
        .child(settings_section_heading(
            crate::locale::text("光标", "Cursor"),
            None,
            theme,
        ))
        .child(
            settings_group(theme)
                .child(settings_row(
                    None,
                    crate::locale::text("光标形状", "Cursor style"),
                    None,
                    cards,
                    false,
                    theme,
                ))
                .child(policy_switch(
                    PolicySwitchSpec {
                        id: "terminal-cursor-blink",
                        label: crate::locale::text("光标闪烁", "Blink cursor"),
                        description: None,
                        checked: terminal.cursor_blink,
                        disabled: locked,
                        divider: true,
                    },
                    theme,
                    cx.listener(|panel, enabled: &bool, _, cx| {
                        panel.edit_settings(
                            |settings| settings.terminal.cursor_blink = *enabled,
                            cx,
                        );
                    }),
                )),
        )
}

/// The selected terminal font weight has been changed and submitted to the same draft setting. No second copy of the control state will be generated.
///
/// @author kongweiguang
fn font_weight_label(value: TerminalFontWeight) -> SharedString {
    match value {
        TerminalFontWeight::Normal => crate::locale::text("常规", "Normal"),
        TerminalFontWeight::Medium => crate::locale::text("中等", "Medium"),
        TerminalFontWeight::Bold => crate::locale::text("加粗", "Bold"),
    }
}

/// Use the right-click button to maintain the three mutually exclusive options of the main function. This prevents both menu options and paste operations from being triggered simultaneously.
///
/// @author kongweiguang
fn set_right_click(settings: &mut SettingsSnapshot, value: TerminalRightClickBehavior) {
    settings.terminal.right_click_behavior = value;
}

/// Map the current right-click context menu items to meaningful menu button labels.
///
/// @author kongweiguang
fn right_click_label(value: TerminalRightClickBehavior) -> SharedString {
    match value {
        TerminalRightClickBehavior::None => crate::locale::text("不执行", "None"),
        TerminalRightClickBehavior::Paste => crate::locale::text("粘贴", "Paste"),
        TerminalRightClickBehavior::Menu => crate::locale::text("菜单", "Menu"),
    }
}

/// Row-level switches within the flat grouping: Shared with `settings_row` regarding left/right
/// spacing and a 1-pixel thin line at the top. Also, it retains the entire row of clickable areas,
/// along with the `{id}-row` debugging selector. The sub-switches provide additional functionality
/// for bubbling effects, as well as keyboard interaction and disablement semantics.
///
/// @author kongweiguang
fn policy_switch(
    spec: PolicySwitchSpec,
    theme: ThemeTokens,
    listener: impl Fn(&bool, &mut Window, &mut gpui_kit::App) + 'static,
) -> impl IntoElement {
    let PolicySwitchSpec {
        id,
        label,
        description,
        checked,
        disabled,
        divider,
    } = spec;
    let row_id: SharedString = format!("{id}-row").into();
    settings_switch_row(
        SettingsSwitchRowSpec {
            id: id.into(),
            row_id: row_id.clone(),
            debug_selector: Some(row_id),
            icon: None,
            label,
            description,
            checked,
            disabled,
            divider,
            first: false,
            last: false,
        },
        theme,
        move |next, window, cx| listener(&next, window, cx),
    )
}
