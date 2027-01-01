//! GPUI settings include options for desktop notifications, platform shortcuts, and an about page.
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, ClickEvent, Context, Div, Entity, FocusHandle, FontWeight, IntoElement, Keystroke,
    SharedString,
    assets::IconName,
    base::Selectable,
    component::{
        Disableable, Icon,
        button::{Button, ButtonCustomVariant, ButtonVariants},
        input::InputState,
        switch::Switch,
    },
    div,
    prelude::*,
    px, relative, rems,
};
use kerminal_application::preferences::{KeybindingPreference, KeybindingScope, SettingsSnapshot};

use crate::{
    features::updates::{AboutUpdateAction, about_identity, about_repository_url},
    theme::ThemeTokens,
};

use super::{
    KeyboardPlatform,
    layout::{
        SettingsSwitchRowSpec, settings_badge, settings_block, settings_disclosure, settings_group,
        settings_group_inner_radius, settings_page_header, settings_scroll_page,
        settings_section_heading, settings_switch_row,
    },
    panel::{PreferencesPanel, ShortcutBindingField, keyboard_platform},
    validate_settings,
    validation::{binding_for_platform, binding_is_customized, missing_default_keybindings},
};

/// The action description for main v0.3.48 is used as the default text. However, the actual values are always determined by the configuration settings.
#[derive(Clone, Copy)]
pub(super) struct MainShortcutPresentation {
    pub(super) action: &'static str,
    pub(super) label_zh: &'static str,
    pub(super) label_en: &'static str,
    pub(super) description_zh: &'static str,
    pub(super) description_en: &'static str,
}

/// The order of actions and descriptions remains unchanged. The display layer projection does not overwrite the settings related to user bindings.
impl MainShortcutPresentation {
    const fn new(
        action: &'static str,
        label_zh: &'static str,
        label_en: &'static str,
        description_zh: &'static str,
        description_en: &'static str,
    ) -> Self {
        Self {
            action,
            label_zh,
            label_en,
            description_zh,
            description_en,
        }
    }
}

pub(super) const MAIN_SHORTCUT_PRESENTATIONS: [MainShortcutPresentation; 16] = [
    MainShortcutPresentation::new(
        "settings.open",
        "打开设置",
        "Open settings",
        "参考 IntelliJ IDEA 的设置入口打开设置。",
        "Open Settings using the IntelliJ IDEA shortcut.",
    ),
    MainShortcutPresentation::new(
        "settings.keybindings",
        "查看快捷键与动作",
        "View shortcuts and actions",
        "打开快捷键与动作列表。",
        "Open the shortcut and action list directly.",
    ),
    MainShortcutPresentation::new(
        "terminal.focus",
        "回到终端",
        "Return to terminal",
        "显示终端工作区并收起右栏。",
        "Show the terminal workspace and collapse the right pane.",
    ),
    MainShortcutPresentation::new(
        "terminal.newTab",
        "新建本地终端",
        "New local terminal",
        "新建本地终端 tab。",
        "Open a new local terminal workspace tab.",
    ),
    MainShortcutPresentation::new(
        "terminal.closeTab",
        "关闭当前终端 tab",
        "Close current terminal tab",
        "关闭当前终端 tab。",
        "Close the current terminal workspace tab.",
    ),
    MainShortcutPresentation::new(
        "terminal.closePane",
        "关闭当前分屏",
        "Close current pane",
        "关闭当前分屏，多分屏时生效。",
        "Close the current split when multiple panes are open.",
    ),
    MainShortcutPresentation::new(
        "terminal.splitHorizontal",
        "左右分屏",
        "Split right",
        "在当前终端右侧创建分屏。",
        "Create a pane to the right of the current terminal.",
    ),
    MainShortcutPresentation::new(
        "terminal.splitVertical",
        "上下分屏",
        "Split below",
        "在当前终端下方创建分屏。",
        "Create a pane below the current terminal.",
    ),
    MainShortcutPresentation::new(
        "terminal.previousTab",
        "上一个终端 tab",
        "Previous terminal tab",
        "切到左侧终端 tab。",
        "Switch to the terminal tab immediately to the left.",
    ),
    MainShortcutPresentation::new(
        "terminal.nextTab",
        "下一个终端 tab",
        "Next terminal tab",
        "切到右侧终端 tab。",
        "Switch to the terminal tab immediately to the right.",
    ),
    MainShortcutPresentation::new(
        "tool.agentLauncher",
        "打开 Agent Launcher",
        "Open Agent Launcher",
        "打开 Agent Launcher。",
        "Open the Agent Launcher tool window.",
    ),
    MainShortcutPresentation::new(
        "tool.system",
        "打开系统信息",
        "Open system information",
        "打开系统信息。",
        "Open the system information tool window.",
    ),
    MainShortcutPresentation::new(
        "tool.sftp",
        "打开 SFTP",
        "Open SFTP",
        "打开 SFTP。",
        "Open the SFTP tool window.",
    ),
    MainShortcutPresentation::new(
        "tool.ports",
        "打开端口转发",
        "Open port forwarding",
        "打开端口转发。",
        "Open the port forwarding tool window.",
    ),
    MainShortcutPresentation::new(
        "tool.snippets",
        "打开脚本片段",
        "Open snippets",
        "打开脚本片段。",
        "Open the snippets tool window.",
    ),
    MainShortcutPresentation::new(
        "tool.logs",
        "打开命令历史",
        "Open command history",
        "打开当前终端的命令历史。",
        "Open the current terminal's command history.",
    ),
];

/// GPUI’s exclusive actions come with localized descriptions, while the order of these actions within each group remains unchanged.
const GPUI_SHORTCUT_PRESENTATIONS: [MainShortcutPresentation; 39] = [
    MainShortcutPresentation::new(
        "terminal.search",
        "搜索终端",
        "Search terminal",
        "搜索当前终端的内容。",
        "Search the current terminal.",
    ),
    MainShortcutPresentation::new(
        "terminal.clearScrollback",
        "清空终端与历史",
        "Clear terminal and scrollback",
        "清空当前终端屏幕与历史滚动缓冲区。",
        "Clear the current terminal screen and scrollback history.",
    ),
    MainShortcutPresentation::new(
        "terminal.paste",
        "粘贴到终端",
        "Paste into terminal",
        "将剪贴板内容粘贴到当前终端。",
        "Paste clipboard text into the current terminal.",
    ),
    MainShortcutPresentation::new(
        "workspace.newWindow",
        "新建窗口",
        "New window",
        "打开一个新的独立应用窗口。",
        "Open a new independent application window.",
    ),
    MainShortcutPresentation::new(
        "terminal.detachTabToNewWindow",
        "移动终端标签到其他窗口",
        "Move terminal tab to another window",
        "将当前终端标签移出到其他窗口。",
        "Move the current terminal tab to another window.",
    ),
    MainShortcutPresentation::new(
        "workspace.quickOpen",
        "快速打开",
        "Quick open",
        "打开快速选择。",
        "Open quick navigation.",
    ),
    MainShortcutPresentation::new(
        "workspace.commandPalette",
        "命令面板",
        "Command palette",
        "打开命令面板。",
        "Open the command palette.",
    ),
    MainShortcutPresentation::new(
        "terminal.jumpPreviousPrompt",
        "跳到上一个提示符",
        "Jump to previous prompt",
        "向上滚动到上一个 Shell 命令提示符。",
        "Scroll up to the previous shell prompt.",
    ),
    MainShortcutPresentation::new(
        "terminal.jumpNextPrompt",
        "跳到下一个提示符",
        "Jump to next prompt",
        "向下滚动到下一个 Shell 命令提示符。",
        "Scroll down to the next shell prompt.",
    ),
    MainShortcutPresentation::new(
        "terminal.duplicateTab",
        "复制当前终端标签",
        "Duplicate terminal tab",
        "使用当前连接目标打开一个新的终端标签。",
        "Open a new terminal tab with the current target.",
    ),
    MainShortcutPresentation::new(
        "terminal.copyLastCommandOutput",
        "复制上一条命令输出",
        "Copy last command output",
        "将最近一次完整命令的输出复制到剪贴板。",
        "Copy the output of the most recent completed command.",
    ),
    MainShortcutPresentation::new(
        "terminal.toggleCopyMode",
        "切换 Vi 复制模式",
        "Toggle Vi Copy Mode",
        "进入或退出键盘 Vi 风格终端复制模式。",
        "Enter or exit keyboard Vi-style terminal copy mode.",
    ),
    MainShortcutPresentation::new(
        "terminal.quickSelect",
        "快速选择终端内容",
        "Quick Select terminal content",
        "高亮终端可见文本中的路径、链接与标识以便快速复制。",
        "Highlight visible paths, URLs, and tokens for quick copying.",
    ),
    MainShortcutPresentation::new(
        "terminal.toggleSessionLog",
        "开始或停止终端录制",
        "Toggle terminal recording",
        "开始或停止录制当前终端的会话输出。",
        "Start or stop recording output from the current terminal.",
    ),
    MainShortcutPresentation::new(
        "terminal.toggleBroadcast",
        "切换分屏同步输入",
        "Toggle synchronized input",
        "开启或关闭当前标签内多个分屏的同步键盘输入。",
        "Enable or disable synchronized keyboard input across panes.",
    ),
    MainShortcutPresentation::new(
        "terminal.zoomIn",
        "放大终端字号",
        "Zoom terminal text in",
        "临时增大当前窗口的终端字体大小。",
        "Temporarily increase terminal font size in this window.",
    ),
    MainShortcutPresentation::new(
        "terminal.zoomOut",
        "缩小终端字号",
        "Zoom terminal text out",
        "临时减小当前窗口的终端字体大小。",
        "Temporarily decrease terminal font size in this window.",
    ),
    MainShortcutPresentation::new(
        "terminal.zoomReset",
        "还原终端字号",
        "Reset terminal text size",
        "恢复设置中配置的默认终端字体大小。",
        "Restore the configured default terminal font size.",
    ),
    MainShortcutPresentation::new(
        "terminal.focusPaneUp",
        "聚焦上方分屏",
        "Focus pane above",
        "将键盘焦点移动到上方的终端分屏。",
        "Move keyboard focus to the terminal pane above.",
    ),
    MainShortcutPresentation::new(
        "terminal.focusPaneDown",
        "聚焦下方分屏",
        "Focus pane below",
        "将键盘焦点移动到下方的终端分屏。",
        "Move keyboard focus to the terminal pane below.",
    ),
    MainShortcutPresentation::new(
        "terminal.focusPaneLeft",
        "聚焦左侧分屏",
        "Focus pane left",
        "将键盘焦点移动到左侧的终端分屏。",
        "Move keyboard focus to the terminal pane to the left.",
    ),
    MainShortcutPresentation::new(
        "terminal.focusPaneRight",
        "聚焦右侧分屏",
        "Focus pane right",
        "将键盘焦点移动到右侧的终端分屏。",
        "Move keyboard focus to the terminal pane to the right.",
    ),
    MainShortcutPresentation::new(
        "terminal.togglePaneZoom",
        "放大或还原分屏",
        "Toggle pane zoom",
        "将当前分屏临时放大至全标签区域或还原布局。",
        "Temporarily expand the current pane or restore the split layout.",
    ),
    MainShortcutPresentation::new(
        "terminal.resizePaneUp",
        "向上调整分屏",
        "Resize pane up",
        "向上微调当前分屏的分隔线位置。",
        "Adjust the current pane split boundary upward.",
    ),
    MainShortcutPresentation::new(
        "terminal.resizePaneDown",
        "向下调整分屏",
        "Resize pane down",
        "向下微调当前分屏的分隔线位置。",
        "Adjust the current pane split boundary downward.",
    ),
    MainShortcutPresentation::new(
        "terminal.resizePaneLeft",
        "向左调整分屏",
        "Resize pane left",
        "向左微调当前分屏的分隔线位置。",
        "Adjust the current pane split boundary to the left.",
    ),
    MainShortcutPresentation::new(
        "terminal.resizePaneRight",
        "向右调整分屏",
        "Resize pane right",
        "向右微调当前分屏的分隔线位置。",
        "Adjust the current pane split boundary to the right.",
    ),
    MainShortcutPresentation::new(
        "terminal.selectTab1",
        "选择第 1 个标签",
        "Select tab 1",
        "切换到工作区中的第 1 个标签。",
        "Switch to workspace tab 1.",
    ),
    MainShortcutPresentation::new(
        "terminal.selectTab2",
        "选择第 2 个标签",
        "Select tab 2",
        "切换到工作区中的第 2 个标签。",
        "Switch to workspace tab 2.",
    ),
    MainShortcutPresentation::new(
        "terminal.selectTab3",
        "选择第 3 个标签",
        "Select tab 3",
        "切换到工作区中的第 3 个标签。",
        "Switch to workspace tab 3.",
    ),
    MainShortcutPresentation::new(
        "terminal.selectTab4",
        "选择第 4 个标签",
        "Select tab 4",
        "切换到工作区中的第 4 个标签。",
        "Switch to workspace tab 4.",
    ),
    MainShortcutPresentation::new(
        "terminal.selectTab5",
        "选择第 5 个标签",
        "Select tab 5",
        "切换到工作区中的第 5 个标签。",
        "Switch to workspace tab 5.",
    ),
    MainShortcutPresentation::new(
        "terminal.selectTab6",
        "选择第 6 个标签",
        "Select tab 6",
        "切换到工作区中的第 6 个标签。",
        "Switch to workspace tab 6.",
    ),
    MainShortcutPresentation::new(
        "terminal.selectTab7",
        "选择第 7 个标签",
        "Select tab 7",
        "切换到工作区中的第 7 个标签。",
        "Switch to workspace tab 7.",
    ),
    MainShortcutPresentation::new(
        "terminal.selectTab8",
        "选择第 8 个标签",
        "Select tab 8",
        "切换到工作区中的第 8 个标签。",
        "Switch to workspace tab 8.",
    ),
    MainShortcutPresentation::new(
        "terminal.selectTab9",
        "选择第 9 个标签",
        "Select tab 9",
        "切换到工作区中的第 9 个标签。",
        "Switch to workspace tab 9.",
    ),
    MainShortcutPresentation::new(
        "tool.tmux",
        "打开 tmux",
        "Open tmux",
        "打开 tmux 会话管理工具面板。",
        "Open the tmux session manager tool window.",
    ),
    MainShortcutPresentation::new(
        "tool.containers",
        "打开容器",
        "Open containers",
        "打开容器管理工具面板。",
        "Open the container management tool window.",
    ),
    MainShortcutPresentation::new(
        "application.quit",
        "退出 Kerminal",
        "Quit Kerminal",
        "退出应用。",
        "Quit the application.",
    ),
];

/// Return to the position of the action in the main default list. Unknown custom actions will be placed after stable-ranked actions.
pub(super) fn main_shortcut_order(action: &str) -> Option<usize> {
    MAIN_SHORTCUT_PRESENTATIONS
        .iter()
        .position(|presentation| presentation.action == action)
}

/// Keep the unknown configurations as is, and display all currently available actions. This ensures that any shortcut keys that are currently in use cannot be changed in the settings.
pub(super) fn main_settings_shortcut_visible(_action: &str) -> bool {
    true
}

/// Return the static description of the corresponding action in the main section. For user-defined actions, use their configured fields as needed.
pub(super) fn main_shortcut_presentation(
    action: &str,
) -> Option<&'static MainShortcutPresentation> {
    MAIN_SHORTCUT_PRESENTATIONS
        .iter()
        .chain(GPUI_SHORTCUT_PRESENTATIONS.iter())
        .find(|presentation| presentation.action == action)
}

/// It shows the actual scope of variables in the configuration, ensuring that the scope displayed on the interface matches the scope generated during runtime.
/// @author kongweiguang
pub(super) fn shortcut_display_scope(
    _action: &str,
    configured_scope: KeybindingScope,
) -> KeybindingScope {
    configured_scope
}

/// Keep the notification button’s stable position and rounded corners in the same group as the current projection settings. This prevents the row constructor from relying on multiple sets of position parameters.
///
/// @author kongweiguang
struct PolicyToggleConfig {
    id: SharedString,
    icon: IconName,
    label: SharedString,
    checked: bool,
    disabled: bool,
    divider: bool,
    first: bool,
    last: bool,
}

/// The rows share controlled callback mechanisms with the Switch component. They are represented as
/// single-layer, flat lines, with the first and last row having concentric rounded corners to
/// prevent the background color from bleeding out when hovered over. The Switch component prevents
/// repeated submissions by avoiding excessive polling per click. When disabled, row clicks are not
/// allowed, and it adheres to the default pointer conventions used on the desktop interface.
///
/// @author kongweiguang
fn policy_toggle(
    config: PolicyToggleConfig,
    theme: ThemeTokens,
    cx: &mut Context<PreferencesPanel>,
    on_change: impl Fn(&mut PreferencesPanel, bool, &mut Context<PreferencesPanel>) + 'static,
) -> impl IntoElement {
    let PolicyToggleConfig {
        id,
        icon,
        label,
        checked,
        disabled,
        divider,
        first,
        last,
    } = config;
    let entity = cx.entity().clone();
    settings_switch_row(
        SettingsSwitchRowSpec {
            row_id: format!("desktop-policy-row-{id}").into(),
            id,
            debug_selector: None,
            icon: Some(icon),
            label,
            description: None,
            checked,
            disabled,
            divider,
            first,
            last,
        },
        theme,
        move |enabled, _, cx| {
            entity.update(cx, |panel, cx| on_change(panel, enabled, cx));
        },
    )
}

impl PreferencesPanel {
    /// When advanced notification fields are found during the search, the corresponding collapsed sections will be expanded. The navigation will remain intact, and no other drafts will be lost.
    pub(super) fn reveal_desktop_advanced(&mut self, cx: &mut Context<Self>) {
        if !self.desktop_about.advanced_expanded {
            self.desktop_about.advanced_expanded = true;
            cx.notify();
        }
    }

    /// All input values are still converted to milliseconds. The summary information is displayed
    /// as whole seconds, following the main rules. The three policy switches are arranged in a
    /// single group, with flat lines used to separate them. The folding area uses uniform rounded
    /// corners and visual indicators to indicate errors in numerical fields, as well as any
    /// remaining validation issues at the end of the page. This ensures that the reasons for saving
    /// failures are always visible.
    ///
    /// @author kongweiguang
    pub(super) fn render_desktop_settings(
        &mut self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(settings) = self.settings.as_ref().map(|draft| draft.value().clone()) else {
            return self.render_settings_loading(theme);
        };
        let notifications = settings.desktop_notifications;
        let advanced_expanded = self.desktop_about.advanced_expanded;
        let controls_locked = self.settings_controls_locked();
        let summary_seconds = notifications.min_duration_ms.saturating_add(500) / 1000;
        let min_duration_error = self
            .settings_input_errors
            .get("notification_min_duration")
            .map(String::as_str);
        let throttle_error = self
            .settings_input_errors
            .get("notification_throttle")
            .map(String::as_str);
        let issue_rows = self
            .settings_issues
            .iter()
            .map(|issue| super::render_settings::settings_issue_row(issue, theme))
            .collect::<Vec<_>>();
        let remaining_input_errors = self
            .settings_input_errors
            .iter()
            .filter(|&(&key, _)| {
                !advanced_expanded
                    || !matches!(key, "notification_min_duration" | "notification_throttle")
            })
            .map(|(_, message)| super::render_settings::issue_row(message, theme))
            .collect::<Vec<_>>();
        let has_issues = !issue_rows.is_empty() || !remaining_input_errors.is_empty();

        type PolicySpec = (
            &'static str,
            IconName,
            SharedString,
            bool,
            fn(&mut kerminal_application::preferences::SettingsSnapshot, bool),
        );
        let policy_specs: [PolicySpec; 3] = [
            (
                "desktop-notifications-enabled",
                IconName::Bell,
                crate::locale::text("启用桌面通知", "Enable desktop notifications"),
                notifications.enabled,
                |s, v| s.desktop_notifications.enabled = v,
            ),
            (
                "desktop-notifications-background-only",
                IconName::Clock,
                crate::locale::text("仅在后台通知", "Notify only in the background"),
                notifications.background_only,
                |s, v| s.desktop_notifications.background_only = v,
            ),
            (
                "desktop-notifications-important-only",
                IconName::ShieldAlert,
                crate::locale::text("只通知重要事件", "Notify important events only"),
                notifications.important_only,
                |s, v| s.desktop_notifications.important_only = v,
            ),
        ];
        let mut notification_card = settings_group(theme)
            .id("settings-desktop-notifications")
            .overflow_hidden();
        for (idx, (id, icon, label, checked, apply)) in policy_specs.into_iter().enumerate() {
            notification_card = notification_card.child(policy_toggle(
                PolicyToggleConfig {
                    id: id.into(),
                    icon,
                    label,
                    checked,
                    disabled: controls_locked,
                    divider: idx > 0,
                    first: idx == 0,
                    last: idx == 2,
                },
                theme,
                cx,
                move |panel, value, cx| panel.edit_settings(|settings| apply(settings, value), cx),
            ));
        }

        let number_specs = [
            NotificationNumberFieldConfig {
                id: "desktop-duration-threshold",
                label: crate::locale::text("耗时阈值", "Duration threshold"),
                help: crate::locale::text(
                    "前台任务低于该时长不发通知。",
                    "Foreground tasks below this duration do not notify.",
                ),
                input: &self.settings_inputs.notification_min_duration,
                range: crate::locale::text("1–120", "1–120"),
                error: min_duration_error,
                disabled: controls_locked,
                theme,
            },
            NotificationNumberFieldConfig {
                id: "desktop-event-throttle",
                label: crate::locale::text("同类事件节流", "Same-event throttling"),
                help: crate::locale::text(
                    "同类事件在该时间内只发一次。",
                    "Send each event type at most once during this interval.",
                ),
                input: &self.settings_inputs.notification_throttle,
                range: crate::locale::text("0–600", "0–600"),
                error: throttle_error,
                disabled: controls_locked,
                theme,
            },
        ];
        let advanced_body = div()
            .w_full()
            .flex()
            .flex_wrap()
            .gap(theme.metrics.gap * 1.5)
            .children(number_specs.into_iter().map(notification_number_field));

        let advanced = settings_disclosure(
            super::layout::SettingsDisclosureSpec {
                button_id: "desktop-notifications-advanced-toggle".into(),
                title: crate::locale::text("高级通知设置", "Advanced notification settings"),
                summary: Some(crate::locale::text(
                    format!("{summary_seconds} 秒"),
                    format!("{summary_seconds} sec"),
                )),
                expanded: advanced_expanded,
                disabled: false,
            },
            cx.listener(|panel, _: &ClickEvent, _, cx| {
                panel.desktop_about.advanced_expanded = !panel.desktop_about.advanced_expanded;
                cx.notify();
            }),
            Some(advanced_body.into_any_element()),
            theme,
            cx,
        )
        .id("desktop-notifications-advanced")
        .overflow_hidden();

        settings_scroll_page("settings-desktop-page", &self.content_scroll, theme)
            .child(settings_block().child(settings_page_header(
                crate::locale::text("通知", "Notifications"),
                Some(crate::locale::text(
                    "控制后台任务与终端事件的系统桌面通知行为。",
                    "Control system desktop notifications for background tasks and terminal events.",
                )),
                None,
                theme,
            )))
            .child(settings_block().child(notification_card))
            .child(settings_block().child(advanced))
            .when(has_issues, |page| {
                page.child(
                    settings_block()
                        .gap(theme.metrics.gap / 2.)
                        .children(issue_rows)
                        .children(remaining_input_errors),
                )
            })
            .child(settings_block().child(self.render_save_notice(theme)))
    }

    /// Regarding the display of product details and detailed information rows on the page within the limited-width canvas, the operation buttons are only placed within the corresponding rows to avoid duplication of IDs.
    ///
    /// @author kongweiguang
    pub(super) fn render_about_settings(
        &mut self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (version, license) = about_identity();
        let auto_check_updates = self
            .settings
            .as_ref()
            .is_none_or(|draft| draft.value().auto_check_updates);
        let auto_check_locked = self.settings.is_none() || self.settings_controls_locked();
        let auto_check_switch = Switch::new("settings-about-auto-check-updates")
            .track_size(theme.metrics.icon_size * 2.5, theme.metrics.icon_size * 1.5)
            .checked(auto_check_updates)
            .disabled(auto_check_locked)
            .accessibility_label(crate::locale::text(
                "自动检查更新",
                "Check for updates automatically",
            ))
            .on_change(cx.listener(|panel, enabled: &bool, _, cx| {
                cx.stop_propagation();
                panel.edit_settings(|settings| settings.auto_check_updates = *enabled, cx);
            }));
        let update = self
            .inline_updates
            .as_ref()
            .map(|panel| panel.read(cx).settings_projection());
        let github_url = about_repository_url();
        let github_label = github_url.map(display_repository_url).unwrap_or_else(|| {
            crate::locale::text("仓库地址不可用", "Repository URL unavailable").to_string()
        });
        let github = Button::new("settings-about-github")
            .compact()
            .outline()
            .disabled(github_url.is_none())
            .label(crate::locale::text("打开", "Open"))
            .child(Icon::new(IconName::ExternalLink).size(theme.metrics.icon_size))
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                if let Some(url) = github_url {
                    cx.open_url(url);
                }
            }));

        let mut actions = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .max_w_full()
            .flex_shrink_0();
        if let Some(state) = &update {
            if state.can_retry_install || state.can_exit_app {
                if state.can_retry_install {
                    actions = actions.child(
                        Button::new("settings-about-retry-update")
                            .compact()
                            .primary()
                            .label(crate::locale::text("重试安装", "Retry install"))
                            .icon(IconName::RefreshCw)
                            .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                panel.run_inline_update_action(AboutUpdateAction::RetryInstall, cx)
                            })),
                    );
                }
                if state.can_exit_app {
                    actions = actions.child(
                        Button::new("settings-about-exit-after-update-failure")
                            .compact()
                            .outline()
                            .label(crate::locale::text("退出应用", "Exit app"))
                            .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                panel.run_inline_update_action(
                                    AboutUpdateAction::ExitAfterFailure,
                                    cx,
                                )
                            })),
                    );
                }
            } else {
                actions = actions.child(
                    Button::new("settings-about-check-updates")
                        .compact()
                        .outline()
                        .disabled(!state.can_check)
                        .loading(state.checking)
                        .label(crate::locale::text("检查", "Check"))
                        .icon(IconName::RefreshCw)
                        .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                            panel.run_inline_update_action(AboutUpdateAction::Check, cx)
                        })),
                );
                if state.can_install {
                    actions = actions.child(
                        Button::new("settings-about-install-update")
                            .compact()
                            .primary()
                            .label(crate::locale::text("安装", "Install"))
                            .icon(IconName::Download)
                            .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                panel.run_inline_update_action(AboutUpdateAction::Install, cx)
                            })),
                    );
                }
                if state.can_cancel {
                    actions = actions.child(
                        Button::new("settings-about-cancel-update")
                            .compact()
                            .outline()
                            .disabled(state.cancelling)
                            .loading(state.cancelling)
                            .label(crate::locale::text("取消", "Cancel"))
                            .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                panel.run_inline_update_action(AboutUpdateAction::Cancel, cx)
                            })),
                    );
                }
            }
        }

        let update_status = update.as_ref().map_or_else(
            || crate::locale::text("更新服务不可用。", "Update service is unavailable."),
            |state| state.detail.clone().into(),
        );
        let update_label = update.as_ref().map_or_else(
            || crate::locale::text("不可用", "Unavailable"),
            |state| state.status.clone().into(),
        );
        let update_tone = if update.as_ref().is_some_and(|state| state.failed) {
            theme.error
        } else if update
            .as_ref()
            .is_some_and(|state| state.restarting || state.available)
        {
            theme.accent
        } else if update.as_ref().is_some_and(|state| state.up_to_date) {
            theme.success
        } else {
            theme.muted
        };

        let identity_header = div()
            .w_full()
            .px(theme.metrics.panel_padding)
            .py(theme.metrics.panel_padding * 1.1)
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
                    .gap(theme.metrics.gap * 1.25)
                    .child(
                        div()
                            .w(rems(2.75))
                            .h(rems(2.75))
                            .rounded(theme.radius)
                            .bg(theme.surface_selected())
                            .border_1()
                            .border_color(theme.accent.opacity(0.28))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                Icon::new(IconName::Terminal)
                                    .size(rems(1.35))
                                    .text_color(theme.accent),
                            ),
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
                                            .text_size(theme.text_heading)
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.foreground)
                                            .child("Kerminal"),
                                    )
                                    .child(
                                        div()
                                            .px_2()
                                            .py(px(2.))
                                            .rounded_full()
                                            .border_1()
                                            .border_color(theme.border)
                                            .bg(theme.muted_surface())
                                            .font_family("monospace")
                                            .text_size(theme.text_xs)
                                            .text_color(theme.muted)
                                            .child(version.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(crate::locale::text(
                                        "原生桌面终端与远程工作台",
                                        "Native desktop terminal and remote workbench",
                                    )),
                            ),
                    ),
            );

        let mut auto_check_row = about_row(
            IconName::CircleArrowUp,
            crate::locale::text("自动检查更新", "Check for updates automatically"),
            crate::locale::text(
                "启动后及运行期间每 24 小时在后台静默检查新版本；发现更新时在顶栏右上角提示。",
                "Silently check for new versions after launch and every 24 hours, showing an indicator in the top-right bar when available.",
            ),
            None,
            Some(auto_check_switch.into_any_element()),
            true,
            theme,
        )
        .id("settings-about-auto-check-row")
        .rounded_b(settings_group_inner_radius(theme));
        if !auto_check_locked {
            let next_auto_check = !auto_check_updates;
            auto_check_row = auto_check_row
                .hover(move |style| style.bg(theme.surface_hover()))
                .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                    panel.edit_settings(
                        |settings| settings.auto_check_updates = next_auto_check,
                        cx,
                    );
                }));
        }

        let about_card = settings_group(theme)
            .id("settings-about-card")
            .overflow_hidden()
            .child(identity_header)
            .child(
                div()
                    .id("settings-about-list")
                    .w_full()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(about_row(
                        IconName::Hash,
                        crate::locale::text("版本", "Version"),
                        version,
                        None,
                        None,
                        false,
                        theme,
                    ))
                    .child(about_row(
                        IconName::Scale,
                        crate::locale::text("协议", "License"),
                        license,
                        None,
                        None,
                        true,
                        theme,
                    ))
                    .child(about_row(
                        IconName::GitBranch,
                        crate::locale::text("GitHub", "GitHub"),
                        github_label,
                        None,
                        Some(github.into_any_element()),
                        true,
                        theme,
                    ))
                    .child(about_row(
                        IconName::RotateCcw,
                        crate::locale::text("更新", "Updates"),
                        update_status,
                        Some(about_status_badge(update_label, update_tone, theme)),
                        update.as_ref().map(|_| actions.into_any_element()),
                        true,
                        theme,
                    ))
                    .child(auto_check_row),
            );

        settings_scroll_page("settings-about-page", &self.content_scroll, theme)
            .child(settings_block().child(settings_page_header(
                crate::locale::text("关于", "About"),
                Some(crate::locale::text(
                    "应用版本、开源许可与自动更新状态。",
                    "Application version, license, and update status.",
                )),
                None,
                theme,
            )))
            .child(settings_block().child(about_card))
            .child(settings_block().child(self.render_save_notice(theme)))
    }

    /// The three-platform selection function only affects the currently selected platform. When
    /// saving, only the fields related to that platform are modified. The root element does not
    /// have a border, and each scope is displayed with a separate title and a single-level layout.
    ///
    /// @author kongweiguang
    pub(super) fn render_keybindings_settings(
        &mut self,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(settings) = self.settings.as_ref().map(|draft| draft.value().clone()) else {
            return self.render_settings_loading(theme);
        };
        let platform = self.shortcut_platform;
        let disabled = self.settings_controls_locked();
        let platform_issues = if platform == keyboard_platform() {
            self.settings_issues.clone()
        } else {
            validate_settings(&settings, platform)
        };
        let defaults = SettingsSnapshot::default().keybindings;
        let missing_shortcut_count = missing_default_keybindings(&settings.keybindings).len();
        let groups = [
            KeybindingScope::Global,
            KeybindingScope::Terminal,
            KeybindingScope::Workspace,
        ];
        let visible_bindings = settings
            .keybindings
            .iter()
            .enumerate()
            .filter(|(_, binding)| main_settings_shortcut_visible(&binding.action))
            .collect::<Vec<_>>();

        let platform_picker = div()
            .id("settings-shortcut-platform")
            .flex()
            .items_center()
            .gap_1()
            .p(px(2.))
            .rounded(theme.control_radius)
            .border_1()
            .border_color(theme.border)
            .bg(theme.muted_surface())
            .flex_shrink_0()
            .child(platform_button(
                KeyboardPlatform::Windows,
                platform,
                disabled,
                theme,
                cx,
            ))
            .child(platform_button(
                KeyboardPlatform::Linux,
                platform,
                disabled,
                theme,
                cx,
            ))
            .child(platform_button(
                KeyboardPlatform::Mac,
                platform,
                disabled,
                theme,
                cx,
            ));

        let mut body = settings_scroll_page("settings-shortcuts-page", &self.content_scroll, theme)
            .child(
                settings_block()
                    .id("settings-shortcut-header")
                    .child(settings_page_header(
                        crate::locale::text("快捷键", "Keyboard shortcuts"),
                        Some(crate::locale::text(
                            "按平台查看与录制快捷键；点击铅笔录制组合键，按 Escape 取消。",
                            "View and record shortcuts by platform. Click the pencil to record, or press Escape to cancel.",
                        )),
                        Some(platform_picker.into_any_element()),
                        theme,
                    )),
            );

        for scope in groups {
            let mut bindings = visible_bindings
                .iter()
                .filter(|(_, binding)| {
                    shortcut_display_scope(&binding.action, binding.scope) == scope
                })
                .copied()
                .collect::<Vec<_>>();
            bindings.sort_by_key(|(source_index, binding)| {
                (
                    main_shortcut_order(&binding.action).unwrap_or(usize::MAX),
                    *source_index,
                )
            });
            if bindings.is_empty() {
                continue;
            }
            let mut rows = settings_group(theme).overflow_hidden();
            for (row_index, (_, binding)) in bindings.iter().enumerate() {
                let binding = *binding;
                let capture = self
                    .shortcut_capture
                    .as_ref()
                    .filter(|capture| capture.action == binding.action)
                    .map(|capture| ShortcutCaptureProjection {
                        field: capture.field,
                        focus: capture.focus.clone(),
                        strokes: capture.strokes.clone(),
                        recording: capture.recording,
                        error: capture.error.clone(),
                    });
                let field = ShortcutBindingField::from_editor_platform(platform);
                let default_binding = defaults
                    .iter()
                    .find(|candidate| candidate.action == binding.action);
                let customized = default_binding
                    .is_some_and(|default| binding_is_customized(binding, default, platform));
                let mut issues = platform_issues
                    .iter()
                    .filter(|issue| issue.actions.iter().any(|action| action == &binding.action))
                    .map(|issue| issue.message.clone())
                    .collect::<Vec<_>>();
                if let Some(message) =
                    self.shortcut_field_errors
                        .get(&format!("{}:{}", binding.action, field.key()))
                {
                    issues.push(message.clone());
                }
                let (label, description, display_scope) =
                    main_shortcut_presentation(&binding.action)
                        .map(|presentation| {
                            (
                                crate::locale::text(presentation.label_zh, presentation.label_en),
                                if binding.description.is_empty() {
                                    crate::locale::text(
                                        presentation.description_zh,
                                        presentation.description_en,
                                    )
                                } else {
                                    binding.description.clone().into()
                                },
                                shortcut_display_scope(&binding.action, binding.scope),
                            )
                        })
                        .unwrap_or_else(|| {
                            (
                                binding.label.clone().into(),
                                binding.description.clone().into(),
                                binding.scope,
                            )
                        });
                rows = rows.child(shortcut_row(
                    ShortcutRowConfig {
                        binding,
                        label,
                        description,
                        scope: display_scope,
                        capture,
                        platform,
                        customized,
                        disabled,
                        divider: row_index > 0,
                        theme,
                        issues,
                    },
                    cx,
                ));
            }
            let group = settings_block()
                .id(format!("settings-shortcut-group-{}", scope_key(scope)))
                .gap(theme.metrics.gap)
                .child(settings_section_heading(
                    scope_heading(scope),
                    Some(count_badge(bindings.len(), theme).into_any_element()),
                    theme,
                ))
                .child(rows);
            body = body.child(group);
        }

        let footer_hint = if missing_shortcut_count > 0 {
            crate::locale::text(
                "选择平台后点击铅笔录制；恢复默认只影响当前平台。新增默认快捷键已在运行期自动生效；如需在设置中查看或自定义可点「恢复缺失动作」写入配置。",
                "Pick a platform, then use the pencil to record. Restore affects only that platform. New default shortcuts are already active at runtime; click \"Restore missing actions\" to write them into settings for viewing or customization.",
            )
        } else {
            crate::locale::text(
                "选择平台后点击铅笔录制；恢复默认只影响当前平台。",
                "Pick a platform, then use the pencil to record. Restore affects only that platform.",
            )
        };
        body.child(
            settings_block().child(
                div()
                    .w_full()
                    .border_t_1()
                    .border_color(theme.border)
                    .pt(theme.metrics.gap * 1.25)
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(theme.metrics.gap)
                    .child(
                        div()
                            .flex_1()
                            .min_w(rems(12.))
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(footer_hint),
                    )
                    .when(missing_shortcut_count > 0, |footer| {
                        footer.child(
                            Button::new("settings-shortcut-restore-missing")
                                .compact()
                                .outline()
                                .icon(IconName::RotateCcw)
                                .label(crate::locale::text(
                                    "恢复缺失动作",
                                    "Restore missing actions",
                                ))
                                .tooltip(crate::locale::text(
                                    "新增默认快捷键已在运行期自动生效；点击将缺失动作写入配置以便查看或自定义，保留已有自定义行",
                                    "New default shortcuts are already active at runtime; click to write missing actions into settings while keeping existing rows.",
                                ))
                                .accessibility_label(crate::locale::text(
                                    "恢复缺失动作",
                                    "Restore missing actions",
                                ))
                                .disabled(disabled)
                                .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                                    panel.restore_missing_shortcuts(cx)
                                })),
                        )
                    }),
            ),
        )
        .child(settings_block().child(self.render_save_notice(theme)))
    }
}

/// For the desktop notification system, it’s important to use clear labels, define appropriate ranges for input values, and avoid long lists of parameters. This helps prevent errors during validation processes.
///
/// @author kongweiguang
struct NotificationNumberFieldConfig<'a> {
    id: &'static str,
    label: SharedString,
    help: SharedString,
    input: &'a Entity<InputState>,
    range: SharedString,
    error: Option<&'a str>,
    disabled: bool,
    theme: ThemeTokens,
}

/// Provide prompts in seconds as units, along with feedback on nearby parsing errors. The parsing and error handling mechanisms used for input entities follow the unified standards set by the configuration form.
///
/// @author kongweiguang
fn notification_number_field(config: NotificationNumberFieldConfig<'_>) -> impl IntoElement {
    let NotificationNumberFieldConfig {
        id,
        label,
        help,
        input,
        range,
        error,
        disabled,
        theme,
    } = config;
    let error_text = error.map(str::to_owned);
    div()
        .id(id)
        .flex_1()
        .min_w(rems(13.))
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .text_size(theme.text_xs)
                .font_weight(theme.settings_medium_font_weight())
                .text_color(theme.field_label)
                .child(label),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    super::render_settings::settings_input(input, theme)
                        .disabled(disabled)
                        .when(error_text.is_some(), |field| {
                            field.border_color(theme.error)
                        })
                        .w(rems(7.5)),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(crate::locale::text("秒", "sec")),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(range),
                ),
        )
        .child(
            div()
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(help),
        )
        .when_some(error_text, |col, message| {
            col.child(
                div()
                    .id(format!("{id}-error"))
                    .text_size(theme.text_xs)
                    .text_color(theme.error)
                    .child(message),
            )
        })
}

/// Place the icon and title in the same row, to avoid misalignment caused by changes in the
/// alignment of status icons or multi-line descriptions. Use a 1-pixel thin border at the top,
/// along with the same spacing as other grouped elements throughout the website.
///
/// @author kongweiguang
fn about_row(
    icon: IconName,
    label: impl Into<SharedString>,
    detail: impl Into<SharedString>,
    status: Option<Div>,
    actions: Option<AnyElement>,
    divider: bool,
    theme: ThemeTokens,
) -> Div {
    let icon_size = theme.metrics.icon_size;
    let gap = theme.metrics.gap;
    div()
        .w_full()
        .min_w(px(0.))
        .when(divider, |row| row.border_t_1().border_color(theme.border))
        .px(theme.metrics.panel_padding)
        .py(gap * 1.25)
        .flex()
        .flex_wrap()
        .items_center()
        .gap(gap)
        .child(
            div()
                .flex_1()
                .min_w(relative(0.5))
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(gap)
                        .child(
                            div()
                                .flex_shrink_0()
                                .child(Icon::new(icon).size(icon_size).text_color(theme.muted)),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .min_w(px(0.))
                                .gap_2()
                                .child(
                                    div()
                                        .text_size(theme.text_sm)
                                        .font_weight(theme.settings_medium_font_weight())
                                        .text_color(theme.foreground)
                                        .child(label.into()),
                                )
                                .children(status),
                        ),
                )
                .child(
                    div()
                        .ml(icon_size + gap)
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(detail.into()),
                ),
        )
        .children(
            actions.map(|actions| div().ml_auto().max_w_full().flex_shrink_0().child(actions)),
        )
}

/// The logo is only responsible for conveying status semantics. The positions of icons, titles, and buttons are determined by the shared row layout.
fn about_status_badge(status: SharedString, tone: gpui_kit::Hsla, theme: ThemeTokens) -> Div {
    settings_badge(status, Some(tone), false, theme)
}

/// The platform buttons continue to use the selected tokens. Clicking these buttons will only update the local projection state, without modifying any configurations.
/// @author kongweiguang
fn platform_button(
    platform: KeyboardPlatform,
    selected: KeyboardPlatform,
    disabled: bool,
    theme: ThemeTokens,
    cx: &mut Context<PreferencesPanel>,
) -> impl IntoElement {
    let mut button = Button::new(format!(
        "settings-shortcut-platform-{}",
        platform_key(platform)
    ))
    .compact()
    .label(platform_label(platform))
    .selected(platform == selected)
    .disabled(disabled);
    if platform == selected {
        button = button.custom(
            ButtonCustomVariant::new(cx)
                // The “Custom” button will mix 20% transparency into the base color. This step is necessary to ensure that the static state of the control remains consistent with other segmented controls.
                .color(super::render_settings::settings_choice_variant_fill(
                    theme.surface_selected(),
                ))
                .foreground(theme.settings_choice_foreground(true))
                .hover(theme.surface_selected())
                .active(theme.surface_selected()),
        );
    } else {
        button = button.custom(super::render_settings::settings_ghost_variant(theme, cx));
    }
    button.on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
        panel.cancel_shortcut_capture(cx);
        panel.shortcut_platform = platform;
        cx.notify();
    }))
}

/// Render the recorded entities as read-only values, preventing the need to re-read the panel entities during rendering.
///
/// @author kongweiguang
struct ShortcutCaptureProjection {
    field: ShortcutBindingField,
    focus: FocusHandle,
    strokes: Vec<String>,
    recording: bool,
    error: Option<String>,
}

/// The three platforms share the same recording interface. There is no need to return text input for other platforms anymore.
///
/// @author kongweiguang
struct ShortcutControlConfig<'a> {
    action: &'a str,
    field: ShortcutBindingField,
    value: String,
    editable: bool,
    capture: Option<&'a ShortcutCaptureProjection>,
    theme: ThemeTokens,
}

/// The recording value exists only as a temporary draft until it is confirmed. The displayed value
/// comes from the valid bindings on the selected platform. For longer bindings, you can hover over
/// them to view the full value, thereby avoiding the situation where multiple shortcut keys might
/// cause the settings list to become too complex to read.
///
/// @author kongweiguang
fn shortcut_control(
    config: ShortcutControlConfig<'_>,
    cx: &mut Context<PreferencesPanel>,
) -> gpui_kit::AnyElement {
    let ShortcutControlConfig {
        action,
        field,
        value,
        editable,
        capture,
        theme,
    } = config;
    let suffix = format!("{action}-{}", field.key());
    let platform = field.editor_platform();
    if let Some(capture) = capture {
        let recorded = capture
            .strokes
            .iter()
            .map(|stroke| display_shortcut(stroke, platform))
            .collect::<Vec<_>>()
            .join(" ");
        let preview = if capture.recording {
            if recorded.is_empty() {
                crate::locale::text("按下组合键", "Press a shortcut").to_string()
            } else {
                format!("{recorded} …")
            }
        } else {
            recorded
        };
        let mut control = div()
            .id(format!("shortcut-capture-{suffix}"))
            .track_focus(&capture.focus)
            .aria_label(crate::locale::text("快捷键录制", "Shortcut recording"))
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap_1()
            .rounded(theme.radius_sm)
            .border_1()
            .border_color(theme.accent)
            .px_2()
            .py_1()
            .child(
                div()
                    .min_w(px(0.))
                    .text_size(theme.text_xs)
                    .font_family("monospace")
                    .child(preview),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .child(
                        Button::new(format!("shortcut-add-stroke-{suffix}"))
                            .compact()
                            .custom(super::render_settings::settings_ghost_variant(theme, cx))
                            .icon(IconName::Plus)
                            .tooltip(crate::locale::text("添加下一段", "Add next stroke"))
                            .accessibility_label(crate::locale::text(
                                "添加下一段",
                                "Add next stroke",
                            ))
                            .disabled(capture.recording || capture.strokes.is_empty())
                            .on_click(cx.listener(|panel, _: &ClickEvent, window, cx| {
                                panel.add_shortcut_stroke(window, cx)
                            })),
                    )
                    .child(
                        Button::new(format!("shortcut-confirm-{suffix}"))
                            .compact()
                            .custom(super::render_settings::settings_ghost_variant(theme, cx))
                            .icon(IconName::Check)
                            .tooltip(crate::locale::text("确认快捷键", "Confirm shortcut"))
                            .accessibility_label(crate::locale::text(
                                "确认快捷键",
                                "Confirm shortcut",
                            ))
                            .disabled(capture.recording || capture.strokes.is_empty())
                            .on_click(cx.listener(|panel, _: &ClickEvent, window, cx| {
                                panel.confirm_shortcut_capture(window, cx)
                            })),
                    )
                    .child(
                        Button::new(format!("shortcut-cancel-{suffix}"))
                            .compact()
                            .custom(super::render_settings::settings_ghost_variant(theme, cx))
                            .icon(IconName::X)
                            .tooltip(crate::locale::text("取消录制", "Cancel recording"))
                            .accessibility_label(crate::locale::text(
                                "取消录制",
                                "Cancel recording",
                            ))
                            .on_click(cx.listener(|panel, _: &ClickEvent, window, cx| {
                                panel.finish_shortcut_capture(window, cx)
                            })),
                    ),
            );
        if let Some(error) = &capture.error {
            control = control.child(
                div()
                    .text_size(theme.text_xs)
                    .text_color(theme.error)
                    .child(error.clone()),
            );
        }
        return control.into_any_element();
    }

    let action_for_capture = action.to_owned();
    let unassigned = value.is_empty();
    let display_value = if unassigned {
        crate::locale::text("未设置", "Unassigned").to_string()
    } else {
        display_shortcut(&value, platform)
    };
    let tooltip_value = display_value.clone();
    div()
        .id(format!("shortcut-value-{suffix}"))
        .w_full()
        .min_w(px(0.))
        .flex()
        .items_center()
        .gap_1()
        .child(
            div()
                .id(format!("shortcut-value-text-{suffix}"))
                .tooltip(move |window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(tooltip_value.clone())
                        .build(window, cx)
                })
                .flex_1()
                .min_w(px(0.))
                .truncate()
                .px_2()
                .py_1()
                .rounded(theme.control_radius)
                .border_1()
                .border_color(theme.border)
                .bg(theme.field_surface())
                .text_size(theme.text_xs)
                .text_color(if unassigned {
                    theme.muted
                } else {
                    theme.foreground
                })
                .font_family("monospace")
                .child(display_value),
        )
        .child(
            Button::new(format!("shortcut-record-{suffix}"))
                .compact()
                .custom(super::render_settings::settings_ghost_variant(theme, cx))
                .icon(IconName::Pencil)
                .tooltip(crate::locale::text("录制快捷键", "Record shortcut"))
                .accessibility_label(crate::locale::text("录制快捷键", "Record shortcut"))
                .disabled(!editable)
                .on_click(cx.listener(move |panel, _: &ClickEvent, window, cx| {
                    panel.start_shortcut_capture(action_for_capture.clone(), field, window, cx);
                })),
        )
        .into_any_element()
}

/// The display layer is uniformly set to `Ctrl+Shift+F12`; the storage mechanism remains consistent with the GPUI specification, ensuring that the display format is not altered due to incorrect configuration.
///
/// @author kongweiguang
pub(super) fn display_shortcut(binding: &str, platform: KeyboardPlatform) -> String {
    binding
        .split_whitespace()
        .map(|stroke| display_shortcut_stroke(stroke, platform))
        .collect::<Vec<_>>()
        .join(" ")
}

/// For each key press, the name of the modifier key is displayed on the target platform. If the parsing fails, the original input will be retained.
fn display_shortcut_stroke(stroke: &str, platform: KeyboardPlatform) -> String {
    let normalized = crate::keybindings::normalize_legacy_binding(stroke);
    let os = match platform {
        KeyboardPlatform::Windows => gpui_kit::OperatingSystem::Windows,
        KeyboardPlatform::Linux => gpui_kit::OperatingSystem::Linux,
        KeyboardPlatform::Mac => gpui_kit::OperatingSystem::Mac,
    };
    let Ok(keystroke) = Keystroke::parse_with_os(&normalized, os) else {
        return stroke.to_owned();
    };
    let modifiers = keystroke.modifiers;
    let mut parts = Vec::with_capacity(5);
    if modifiers.function {
        parts.push("Fn".to_owned());
    }
    if modifiers.control {
        parts.push("Ctrl".to_owned());
    }
    if modifiers.alt {
        parts.push(
            if platform == KeyboardPlatform::Mac {
                "Option"
            } else {
                "Alt"
            }
            .to_owned(),
        );
    }
    if modifiers.platform {
        parts.push(
            match platform {
                KeyboardPlatform::Mac => "Cmd",
                KeyboardPlatform::Windows => "Win",
                KeyboardPlatform::Linux => "Super",
            }
            .to_owned(),
        );
    }
    if modifiers.shift {
        parts.push("Shift".to_owned());
    }
    parts.push(display_shortcut_key(&keystroke.key));
    parts.join("+")
}

/// All single-letter keys and function keys should be written in capital letters. Navigation and editing keys should use names that are easy to understand.
fn display_shortcut_key(key: &str) -> String {
    let key = key.to_ascii_lowercase();
    let named = match key.as_str() {
        "left" => Some("Left"),
        "right" => Some("Right"),
        "up" => Some("Up"),
        "down" => Some("Down"),
        "pageup" => Some("PageUp"),
        "pagedown" => Some("PageDown"),
        "home" => Some("Home"),
        "end" => Some("End"),
        "tab" => Some("Tab"),
        "enter" => Some("Enter"),
        "escape" | "esc" => Some("Esc"),
        "space" => Some("Space"),
        "backspace" => Some("Backspace"),
        "delete" => Some("Delete"),
        "insert" => Some("Insert"),
        _ => None,
    };
    if let Some(name) = named {
        return name.to_owned();
    }
    if key.len() == 1 {
        return key.to_ascii_uppercase();
    }
    if key
        .strip_prefix('f')
        .is_some_and(|digits| digits.chars().all(|digit| digit.is_ascii_digit()))
        && key.len() > 1
    {
        return key.to_ascii_uppercase();
    }
    key
}

/// A single shortcut key is used to maintain the projection of the main text, scope settings, and line separations. This approach also continues to facilitate the binding process between various elements.
///
/// @author kongweiguang
struct ShortcutRowConfig<'a> {
    binding: &'a KeybindingPreference,
    label: SharedString,
    description: SharedString,
    scope: KeybindingScope,
    capture: Option<ShortcutCaptureProjection>,
    platform: KeyboardPlatform,
    customized: bool,
    disabled: bool,
    divider: bool,
    theme: ThemeTokens,
    issues: Vec<String>,
}

/// The row configuration only displays the context in a combined manner. The only source of the bound values remains the draft settings.
///
/// @author kongweiguang
fn shortcut_row(
    config: ShortcutRowConfig<'_>,
    cx: &mut Context<PreferencesPanel>,
) -> impl IntoElement {
    let ShortcutRowConfig {
        binding,
        label,
        description,
        scope,
        capture,
        platform,
        customized,
        disabled,
        divider,
        theme,
        issues,
    } = config;
    let action = binding.action.clone();
    let editable = binding.editable
        && !disabled
        && crate::keybindings::KeybindingAction::from_id(&binding.action).is_some();
    let reset = Button::new(format!("shortcut-reset-{}", binding.action))
        .compact()
        .custom(super::render_settings::settings_ghost_variant(theme, cx))
        .icon(IconName::RotateCcw)
        .disabled(!editable || !customized)
        .tooltip(crate::locale::text("恢复默认", "Restore default"))
        .accessibility_label(crate::locale::text("恢复默认", "Restore default"))
        .on_click(cx.listener(move |panel, _: &ClickEvent, window, cx| {
            panel.finish_shortcut_capture(window, cx);
            panel.reset_shortcut(&action, platform, cx);
        }));
    let field = ShortcutBindingField::from_editor_platform(platform);
    let binding_control = shortcut_control(
        ShortcutControlConfig {
            action: &binding.action,
            field,
            value: binding_for_platform(binding, platform),
            editable,
            capture: capture.as_ref().filter(|capture| capture.field == field),
            theme,
        },
        cx,
    );
    let mut row = div()
        .id(format!("shortcut-row-{}", binding.action))
        .w_full()
        .min_w(px(0.))
        .when(divider, |row| row.border_t_1().border_color(theme.border))
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.gap * 1.25)
        .flex()
        .flex_wrap()
        .items_start()
        .gap(theme.metrics.gap)
        .child(
            div()
                .flex_1()
                .min_w(rems(14.))
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .font_weight(theme.settings_medium_font_weight())
                        .text_color(theme.foreground)
                        .child(label),
                )
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(description),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(shortcut_metadata_badge(scope_label(scope), false, theme))
                        .child(shortcut_metadata_badge(binding.action.clone(), true, theme)),
                )
                .children(issues.into_iter().map(|message| {
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.error)
                        .child(message)
                })),
        )
        .child(
            div()
                .w(rems(13.))
                .max_w(rems(20.))
                .min_w(rems(10.))
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .font_weight(theme.settings_medium_font_weight())
                        .text_color(theme.muted)
                        .child(platform_label(platform)),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().flex_1().min_w(px(0.)).child(binding_control))
                        .child(reset),
                ),
        );
    if !binding.editable {
        row = row.text_color(theme.muted);
    }
    row
}

/// The page retains the full HTTPS address, with only the suffix used for Git cloning being removed.
///
/// @author kongweiguang
pub(super) fn display_repository_url(url: &str) -> String {
    url.strip_suffix(".git").unwrap_or(url).to_owned()
}

/// Tags and action IDs remain stable, without relying on localized strings to serve as persistent identifiers.
fn scope_label(scope: KeybindingScope) -> SharedString {
    crate::locale::text(
        match scope {
            KeybindingScope::Global => "全局",
            KeybindingScope::Terminal => "终端",
            KeybindingScope::Workspace => "工作区",
        },
        match scope {
            KeybindingScope::Global => "Global",
            KeybindingScope::Terminal => "Terminal",
            KeybindingScope::Workspace => "Workspace",
        },
    )
}

/// Section title remains separate from its count badge as in main's grouped list.
fn scope_heading(scope: KeybindingScope) -> SharedString {
    crate::locale::text(
        match scope {
            KeybindingScope::Global => "全局快捷键",
            KeybindingScope::Terminal => "终端快捷键",
            KeybindingScope::Workspace => "工作区快捷键",
        },
        match scope {
            KeybindingScope::Global => "Global shortcuts",
            KeybindingScope::Terminal => "Terminal shortcuts",
            KeybindingScope::Workspace => "Workspace shortcuts",
        },
    )
}

/// The counting icon continues to use the rounded corners and neutral border of the main element. Empty groups are still hidden according to the rules of the main page.
fn count_badge(count: usize, theme: ThemeTokens) -> impl IntoElement {
    settings_badge(
        crate::locale::text(format!("{count} 项"), format!("{count} items")),
        None,
        false,
        theme,
    )
}

/// The scope of application for keyboard shortcuts, along with the identification of actions, follows the neutral tracing icon used in the main interface, allowing for quick scanning.
fn shortcut_metadata_badge(
    label: impl Into<SharedString>,
    monospace: bool,
    theme: ThemeTokens,
) -> impl IntoElement {
    settings_badge(label, None, monospace, theme)
}

/// Group IDs remain stable across localization for tests, disclosure search, and UI identities.
fn scope_key(scope: KeybindingScope) -> &'static str {
    match scope {
        KeybindingScope::Global => "global",
        KeybindingScope::Terminal => "terminal",
        KeybindingScope::Workspace => "workspace",
    }
}

/// The three desktop platforms use stable configuration field names to identify controls.
fn platform_key(platform: KeyboardPlatform) -> &'static str {
    match platform {
        KeyboardPlatform::Windows => "windows",
        KeyboardPlatform::Mac => "macos",
        KeyboardPlatform::Linux => "linux",
    }
}

/// The name of this platform is only displayed in tags and accompanying descriptions. It does not contribute to the persistence of identities.
fn platform_label(platform: KeyboardPlatform) -> SharedString {
    match platform {
        KeyboardPlatform::Windows => crate::locale::text("Windows", "Windows"),
        KeyboardPlatform::Mac => crate::locale::text("macOS", "macOS"),
        KeyboardPlatform::Linux => crate::locale::text("Linux", "Linux"),
    }
}
