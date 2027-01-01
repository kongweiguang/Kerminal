//! List of keyword highlighting rules and individual rule editors.
//!
//! @author kongweiguang

use std::{cell::Cell, rc::Rc};

use gpui_kit::{
    App, AppContext as _, ClickEvent, Context, IntoElement, Pixels, Render, ScrollEvent,
    ScrollHandle, Window,
    base::ElementExt as _,
    component::{
        ActiveTheme, Disableable,
        button::{Button, ButtonVariants},
        input::Textarea,
        menu::{DropdownMenu as _, PopupMenuItem},
        scroll::ScrollableElement,
        switch::Switch,
    },
    div,
    prelude::*,
    px, rems,
};
use kerminal_application::preferences::{
    KeywordHighlightPresetGroupId, TerminalKeywordHighlightMatchMode, TerminalKeywordHighlightRule,
    TerminalKeywordHighlightStyle, keyword_highlight_preset_groups,
    settings::TerminalKeywordTriggerAction,
};

use crate::theme::ThemeTokens;

use super::{
    DraftStatus,
    layout::{
        settings_content_width, settings_field, settings_field_label, settings_inline_notice,
    },
    panel::PreferencesPanel,
    panel::terminal::{KEYWORD_RULE_LIMIT, KeywordPresetNotice, parse_hex_color},
};

/// When the keyword highlighting in the content area exceeds the `rem` threshold, dual-column display will be enabled for both the left and right sides. In cases where the window width is narrow or the zoom level is high, the keywords will automatically stack together.
const KEYWORD_WIDE_BREAKPOINT_REMS: f32 = 52.0;
/// The minimum width of the summary group before each rule entry is set this way, ensuring that even narrow lists won’t compress the rule details and comments into extremely narrow vertical lines.
const KEYWORD_ROW_LEADING_MIN_WIDTH_REMS: f32 = 10.0;

/// The eight color values of the “main” palette provide preview images for light and dark themes. The order of these values corresponds to the order of the persistent rules.
///
/// @author kongweiguang
const PRESET_STYLES: [TerminalKeywordHighlightStyle; 8] = [
    TerminalKeywordHighlightStyle::Red,
    TerminalKeywordHighlightStyle::Orange,
    TerminalKeywordHighlightStyle::Yellow,
    TerminalKeywordHighlightStyle::Green,
    TerminalKeywordHighlightStyle::Cyan,
    TerminalKeywordHighlightStyle::Blue,
    TerminalKeywordHighlightStyle::Purple,
    TerminalKeywordHighlightStyle::Pink,
];

#[derive(Clone)]
struct KeywordRuleDrag {
    id: String,
    pattern: String,
}

/// Editor status flags travel together because they jointly control mutability and validation feedback.
struct KeywordRuleEditorState {
    is_new: bool,
    pending: bool,
    error: Option<String>,
    locked: bool,
}

struct KeywordRuleDragPreview {
    pattern: String,
}

/// In GPUI, the sub-area offset is updated first, and then the listener is distributed. The row
/// height used for drawing in the sub-area must be restored to the original offset. Outer
/// synchronization scrolling is only prevented when the sub-area can still scroll in that
/// direction. In a fractional layout, the f32 offset has rounding errors, and a margin of
/// one-thousandth of a logical pixel is reserved at the boundaries. When the boundary is reached,
/// the wheel gesture is allowed to directly affect the main content, avoiding the need for users to
/// move the pointer out of the list or editing area to continue browsing.
///
/// @author kongweiguang
fn route_keyword_scroll(
    event: &ScrollEvent,
    scroll: &ScrollHandle,
    line_height: Pixels,
    cx: &mut App,
) {
    let delta = event.delta.pixel_delta(line_height);
    let vertical = if delta.y != px(0.) { delta.y } else { delta.x };
    let before = scroll.offset().y - vertical;
    let max = scroll.max_offset().y;
    let edge_tolerance = px(0.001);
    if (vertical < px(0.) && before > -max + edge_tolerance)
        || (vertical > px(0.) && before < -edge_tolerance)
    {
        cx.stop_propagation();
    }
}

impl Render for KeywordRuleDragPreview {
    /// When dragging, the text of the rule that is being moved will be displayed. This reuse of semantic floating tokens helps to avoid situations where there are only empty placeholder boxes or when the design does not match the wallpaper/theme.
    ///
    /// @author kongweiguang
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        div()
            .px(theme.metrics.panel_padding)
            .py(theme.metrics.gap)
            .bg(theme.floating_surface)
            .text_color(theme.foreground)
            .text_size(theme.text_sm)
            .border_1()
            .border_color(theme.border)
            .rounded(theme.control_radius)
            .child(self.pattern.clone())
    }
}

/// Container for the rule-based counting of characters at the top right corner. It maintains the same tag hierarchy and structure as the standard `settings_field` format.
///
/// @author kongweiguang
fn keyword_counter_field(
    label: gpui_kit::SharedString,
    counter: String,
    control: impl IntoElement,
    theme: ThemeTokens,
) -> gpui_kit::Div {
    div()
        .w_full()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .text_size(theme.text_xs)
                .child(
                    div()
                        .font_weight(theme.settings_medium_font_weight())
                        .text_color(theme.field_label)
                        .child(label),
                )
                .child(div().text_color(theme.muted).child(counter)),
        )
        .child(control)
}

/// The order of action options is fixed, and the displayed text is separated from the persistent enumeration.
/// @author kongweiguang
fn trigger_options() -> [TerminalKeywordTriggerAction; 3] {
    [
        TerminalKeywordTriggerAction::None,
        TerminalKeywordTriggerAction::Notify,
        TerminalKeywordTriggerAction::TabBadge,
    ]
}

/// Ensure that the action names in the list are consistent with those in the editor.
/// @author kongweiguang
fn trigger_label(action: TerminalKeywordTriggerAction) -> gpui_kit::SharedString {
    match action {
        TerminalKeywordTriggerAction::None => crate::locale::text("仅高亮", "Highlight"),
        TerminalKeywordTriggerAction::Notify => crate::locale::text("桌面通知", "Notification"),
        TerminalKeywordTriggerAction::TabBadge => crate::locale::text("标签徽标", "Tab badge"),
    }
}

/// The bilingual names of preset groups are only used in menus/information texts, and are not stored in persistent rules.
///
/// @author kongweiguang
fn preset_group_names(id: KeywordHighlightPresetGroupId) -> (&'static str, &'static str) {
    match id {
        KeywordHighlightPresetGroupId::LogLevels => ("日志级别", "Log levels"),
        KeywordHighlightPresetGroupId::FailureMessages => ("故障信息", "Failure messages"),
        KeywordHighlightPresetGroupId::HttpErrors => ("HTTP 异常", "HTTP errors"),
    }
}

/// A pre-calculated set of states before the menu is displayed; during the render phase, only three lightweight values are copied, without cloning the rule set or strings.
///
/// @author kongweiguang
#[derive(Clone, Copy)]
struct PresetMenuState {
    id: KeywordHighlightPresetGroupId,
    missing: usize,
}

/// Based on the existing rules, three groups of remaining items to be added are calculated at once. These values are then used for menu display, along with indicating that all items have been added.
///
/// @author kongweiguang
fn preset_menu_states(existing: &[TerminalKeywordHighlightRule]) -> [PresetMenuState; 3] {
    std::array::from_fn(|index| {
        let group = &keyword_highlight_preset_groups()[index];
        PresetMenuState {
            id: group.id,
            missing: group.missing_rule_count(existing),
        }
    })
}

/// The menu label now displays both “Log Level (Recommended)” and the remaining quantities of items available. All items that have been selected are marked with a checkmark to indicate they have been added to the list.
///
/// @author kongweiguang
fn preset_import_menu_label(state: PresetMenuState) -> gpui_kit::SharedString {
    let (name_zh, name_en) = preset_group_names(state.id);
    let recommended = matches!(state.id, KeywordHighlightPresetGroupId::LogLevels);
    let base_zh = if recommended {
        format!("{name_zh}（推荐）")
    } else {
        name_zh.to_owned()
    };
    let base_en = if recommended {
        format!("{name_en} (Recommended)")
    } else {
        name_en.to_owned()
    };
    if state.missing == 0 {
        crate::locale::text(base_zh, base_en)
    } else {
        crate::locale::text(
            format!("{base_zh} · 待添加 {} 条", state.missing),
            format!("{base_en} · {} to add", state.missing),
        )
    }
}

/// The shared dropdown menu is structured into three groups for easy access. The import operation includes a window to facilitate the unmount process when the system is in an empty state.
///
/// @author kongweiguang
fn preset_import_menu_button(
    id: &'static str,
    label: gpui_kit::SharedString,
    states: [PresetMenuState; 3],
    disabled: bool,
    theme: ThemeTokens,
    cx: &mut Context<PreferencesPanel>,
) -> gpui_kit::AnyElement {
    let owner = cx.entity();
    Button::new(id)
        .compact()
        .outline()
        .icon(gpui_kit::assets::IconName::ListPlus)
        .dropdown_caret(true)
        .label(label)
        .disabled(disabled)
        .dropdown_menu(move |mut menu, _, _| {
            menu = crate::ui_popup::dropdown_menu(menu, theme);
            for state in states {
                let group_id = state.id;
                let owner = owner.clone();
                menu = menu.item(
                    PopupMenuItem::new(preset_import_menu_label(state))
                        .checked(state.missing == 0)
                        .on_click(move |_, window, app| {
                            owner.update(app, |panel, cx| {
                                panel.import_keyword_highlight_preset(group_id, window, cx);
                            });
                        }),
                );
            }
            menu
        })
        .into_any_element()
}

/// The new rule does not have any list entries yet. The actions must be submitted or canceled along with the draft editing.
///
/// @author kongweiguang
fn trigger_draft_picker(
    current: TerminalKeywordTriggerAction,
    disabled: bool,
    theme: ThemeTokens,
    cx: &mut Context<PreferencesPanel>,
) -> impl IntoElement {
    let owner = cx.entity();
    div()
        .w_full()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .gap_1()
        .child(settings_field_label(
            crate::locale::text("命中动作", "Trigger action"),
            theme,
        ))
        .child(
            Button::new("keyword-trigger-draft")
                .compact()
                .outline()
                .dropdown_caret(true)
                .label(trigger_label(current))
                .disabled(disabled)
                .dropdown_menu(move |mut menu, _, _| {
                    for action in trigger_options() {
                        let owner = owner.clone();
                        menu = menu.item(
                            PopupMenuItem::new(trigger_label(action))
                                .checked(action == current)
                                .on_click(move |_, _, app| {
                                    owner.update(app, |panel, cx| {
                                        panel.update_keyword_rule_draft(
                                            |rule| rule.trigger_action = action,
                                            cx,
                                        )
                                    });
                                }),
                        );
                    }
                    menu
                }),
        )
}

impl PreferencesPanel {
    /// Full bleeding master-slave layout: The top section features a thin-line header that houses
    /// the main switch, rule count, and new entry button. Below, columns are arranged left-to-right
    /// or stacked vertically depending on the content width. Both sides allow independent
    /// scrolling, while a fixed bottom toolbar remains intact. The list row scroll bar adjusts to
    /// the pre-drawn row height; when the sub-area does not reach the boundary, the outer scroll is
    /// not triggered.
    ///
    /// @author kongweiguang
    pub(in crate::features::preferences) fn render_keyword_highlights(
        &mut self,
        theme: ThemeTokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(settings) = self.settings.as_ref().map(|draft| draft.value().clone()) else {
            return self.render_settings_loading(theme);
        };

        // Directly reuse `settings_content_width` for synchronization to determine the break point, thereby avoiding the need to register `on_next_frame` callbacks for each frame, which could lead to jitter in the first frame and side effects during rendering.
        let wide = settings_content_width(&self.content_scroll, window)
            >= window.rem_size().as_f32() * KEYWORD_WIDE_BREAKPOINT_REMS;
        let keyword_settings = settings.terminal.keyword_highlights;
        let locked = self.settings_controls_locked();
        let query = self.keyword_editor.query.trim().to_lowercase();
        let session = self.keyword_editor.session.as_ref();
        let selected_rule_id = session.map(|session| session.draft.id.clone());
        let is_new = session.is_some_and(|session| session.is_new);
        let draft = session.map(|session| session.draft.clone());
        let pending = self.keyword_editor.save_pending.is_some();
        let preset_notice = self.keyword_preset_notice();
        let settings_saving = self
            .settings
            .as_ref()
            .is_some_and(|draft| draft.status() == DraftStatus::Saving);
        let preset_locked = locked || pending || settings_saving;
        let preset_states = preset_menu_states(&keyword_settings.rules);
        let error = self.keyword_editor.error.clone();
        let undo_receipt = self.keyword_editor.undo_receipt.as_ref().map(|receipt| {
            (
                receipt.rule.pattern.clone(),
                receipt.expires_at > std::time::Instant::now(),
            )
        });
        let rule_count = keyword_settings.rules.len();

        let visible_rules = keyword_settings
            .rules
            .iter()
            .enumerate()
            .filter(|(_, rule)| {
                query.is_empty()
                    || [
                        rule.pattern.as_str(),
                        rule.note.as_str(),
                        match_mode_label(rule.match_mode),
                    ]
                    .join(" ")
                    .to_lowercase()
                    .contains(&query)
            })
            .map(|(index, rule)| {
                self.render_keyword_rule_row(
                    rule,
                    index,
                    rule_count,
                    selected_rule_id.as_deref() == Some(rule.id.as_str()),
                    theme,
                    cx,
                )
                .into_any_element()
            })
            .collect::<Vec<_>>();

        let mut root = div()
            .id("settings-keyword-highlights-panel")
            .w_full()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .track_scroll(&self.content_scroll)
            .child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .flex_shrink_0()
                    .px(rems(1.5))
                    .py(theme.metrics.gap)
                    .border_b_1()
                    .border_color(theme.border)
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
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(theme.metrics.gap)
                                    .child(
                                        div()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_size(theme.text_heading)
                                            .text_color(theme.foreground)
                                            .child(crate::locale::text(
                                                "关键词高亮",
                                                "Keyword highlights",
                                            )),
                                    )
                                    .child(
                                        div()
                                            .px(px(6.))
                                            .py(px(1.))
                                            .rounded(theme.radius_sm)
                                            .border_1()
                                            .border_color(theme.border)
                                            .bg(theme.muted_surface())
                                            .text_size(theme.text_xs)
                                            .text_color(theme.muted)
                                            .child(format!("{rule_count} / {KEYWORD_RULE_LIMIT}")),
                                    )
                                    .when(!keyword_settings.enabled, |row| {
                                        row.child(
                                            div()
                                                .text_size(theme.text_xs)
                                                .text_color(theme.muted)
                                                .child(crate::locale::text(
                                                    "已全局暂停",
                                                    "Paused globally",
                                                )),
                                        )
                                    }),
                            )
                            .child({
                                let (message, color) = match preset_notice {
                                    Some(KeywordPresetNotice::Info(message)) => {
                                        (message, theme.muted)
                                    }
                                    Some(KeywordPresetNotice::Success(message)) => {
                                        (message, theme.success)
                                    }
                                    Some(KeywordPresetNotice::Warning(message)) => {
                                        (message, theme.warning)
                                    }
                                    Some(KeywordPresetNotice::Error(message)) => {
                                        (message, theme.error)
                                    }
                                    None => (
                                        crate::locale::text(
                                            "全局匹配普通终端可见文本；靠上的规则优先。",
                                            "Rules match visible text in regular terminals; earlier rules have priority.",
                                        )
                                        .to_string(),
                                        theme.muted,
                                    ),
                                };
                                div()
                                    .id("keyword-preset-feedback")
                                    .debug_selector(|| "keyword-preset-feedback".into())
                                    .w_full()
                                    .min_w(px(0.))
                                    .h(theme.text_xs * 1.5)
                                    .line_height(theme.text_xs * 1.5)
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(theme.text_xs)
                                    .text_color(color)
                                    .child(message)
                            }),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(theme.metrics.gap * 1.25)
                            .child(
                                Switch::new("keyword-highlights-enabled")
                                    .track_size(
                                        theme.metrics.icon_size * 2.5,
                                        theme.metrics.icon_size * 1.5,
                                    )
                                    .label_side(gpui_kit::component::Side::Left)
                                    .checked(keyword_settings.enabled)
                                    .disabled(locked)
                                    .label(crate::locale::text("功能总开关", "Enable highlights"))
                                    .on_change(cx.listener(|panel, enabled: &bool, _, cx| {
                                        // A change in the master switch is considered a new operation. Any
                                        // conflicting historical import success messages should be cleared. The
                                        // status of ongoing batches remains intact, and the actual number of items
                                        // persisted to disk is verified according to authoritative rules.
                                        panel.clear_keyword_preset_notice();
                                        panel.edit_settings(
                                            |settings| {
                                                settings.terminal.keyword_highlights.enabled =
                                                    *enabled;
                                            },
                                            cx,
                                        );
                                    })),
                            )
                            .child(preset_import_menu_button(
                                "keyword-preset-menu",
                                crate::locale::text("添加预设", "Add presets"),
                                preset_states,
                                preset_locked,
                                theme,
                                cx,
                            ))
                            .child(
                                Button::new("keyword-new")
                                    .compact()
                                    .outline()
                                    .icon(gpui_kit::assets::IconName::Plus)
                                    .label(if self.keyword_editor.has_parked_new() {
                                        crate::locale::text("继续新建", "Resume new rule")
                                    } else {
                                        crate::locale::text("新建规则", "New rule")
                                    })
                                    .disabled(
                                        locked
                                            || is_new
                                            || (rule_count >= KEYWORD_RULE_LIMIT
                                                && !self.keyword_editor.has_parked_new()),
                                    )
                                    .on_click(cx.listener(|panel, _: &ClickEvent, window, cx| {
                                        panel.start_keyword_rule(window, cx);
                                    })),
                            ),
                    ),
            );

        if let Some((pattern, _available)) = undo_receipt.filter(|(_, available)| *available) {
            root = root.child(
                div()
                    .id("keyword-delete-undo-status")
                    .w_full()
                    .flex_shrink_0()
                    .min_h(theme.metrics.toolbar_height)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(theme.metrics.gap)
                    .px(rems(1.5))
                    .py(theme.metrics.gap / 1.5)
                    .bg(theme.muted_surface())
                    .border_b_1()
                    .border_color(theme.border)
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(crate::locale::text(
                        format!("规则“{pattern}”已删除，可在 15 秒内撤销。"),
                        format!("Rule “{pattern}” was deleted. Undo is available for 15 seconds."),
                    ))
                    .child(
                        Button::new("keyword-undo-delete")
                            .compact()
                            .custom(super::render_settings::settings_ghost_variant(theme, cx))
                            .icon(gpui_kit::assets::IconName::Undo2)
                            .label(crate::locale::text("撤销", "Undo"))
                            .on_click(cx.listener(|panel, _: &ClickEvent, window, cx| {
                                panel.undo_keyword_rule_delete(window, cx);
                            })),
                    ),
            );
        }

        if keyword_settings.rules.is_empty() && !is_new {
            root = root.child(
                div()
                    .id("keyword-empty-state")
                    .w_full()
                    .flex_1()
                    .min_h(px(256.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(theme.metrics.gap)
                    .p(rems(2.))
                    .child(
                        div()
                            .size(px(48.))
                            .rounded_full()
                            .bg(theme.muted_surface())
                            .border_1()
                            .border_color(theme.border)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                gpui_kit::component::Icon::new(
                                    gpui_kit::assets::IconName::Highlighter,
                                )
                                .size(theme.metrics.icon_size * 1.25)
                                .text_color(theme.muted),
                            ),
                    )
                    .child(
                        div()
                            .text_size(theme.text_body)
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(crate::locale::text("还没有高亮规则", "No highlight rules yet")),
                    )
                    .child(
                        div()
                            .max_w(px(420.))
                            .text_align(gpui_kit::TextAlign::Center)
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(crate::locale::text(
                                "创建第一条规则后，当前和之后打开的普通终端都会自动应用。",
                                "Create a rule to apply it to current and future regular terminals.",
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_center()
                            .gap(theme.metrics.gap)
                            .child(
                                Button::new("keyword-empty-preset-recommended")
                                    .compact()
                                    .outline()
                                    .icon(gpui_kit::assets::IconName::Sparkles)
                                    .label(crate::locale::text(
                                        "添加推荐规则",
                                        "Add recommended rules",
                                    ))
                                    .disabled(preset_locked)
                                    .on_click(cx.listener(|panel, _: &ClickEvent, window, cx| {
                                        panel.import_keyword_highlight_preset(
                                            KeywordHighlightPresetGroupId::LogLevels,
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("keyword-empty-new")
                                    .compact()
                                    .outline()
                                    .icon(gpui_kit::assets::IconName::Plus)
                                    .label(crate::locale::text("新建规则", "New rule"))
                                    .disabled(locked)
                                    .on_click(cx.listener(
                                        |panel, _: &ClickEvent, window, cx| {
                                            panel.start_keyword_rule(window, cx);
                                        },
                                    )),
                            ),
                    ),
            );
        } else {
            let mut list = div()
                .id("keyword-rule-list")
                .min_h(px(0.))
                .flex()
                .flex_col()
                .gap(theme.metrics.gap)
                .p(theme.metrics.panel_padding)
                .bg(theme.content_surface())
                .child(
                    div()
                        .id("keyword-search-field")
                        .w_full()
                        .min_w(px(0.))
                        .child(
                            gpui_kit::Styled::h(
                                super::render_settings::settings_input(
                                    &self.keyword_editor.search_input,
                                    theme,
                                ),
                                theme.metrics.control_height,
                            )
                            .accessibility_id("keyword-search")
                            .disabled(locked)
                            .w_full(),
                        ),
                );
            let list_scroll = self.keyword_editor.list_scroll.clone();
            let list_line_height = Rc::new(Cell::new(px(0.)));
            let list_prepaint_line_height = list_line_height.clone();
            let mut list_content = div()
                .id("keyword-rule-list-scroll")
                .debug_selector(|| "keyword-rule-list-viewport".into())
                .flex_1()
                .w_full()
                .min_w(px(0.))
                .min_h(px(0.))
                .flex()
                .flex_col()
                .gap(px(4.))
                .overflow_y_scroll()
                .track_scroll(&self.keyword_editor.list_scroll)
                .on_prepaint(move |_, window, _| {
                    list_prepaint_line_height.set(window.line_height());
                })
                .on_scroll(move |event, _, cx| {
                    route_keyword_scroll(event, &list_scroll, list_line_height.get(), cx);
                })
                .vertical_scrollbar(&self.keyword_editor.list_scroll);
            let no_matches = !query.is_empty() && visible_rules.is_empty();
            for row in visible_rules {
                list_content = list_content.child(row);
            }
            if no_matches {
                list_content = list_content.child(
                    div()
                        .id("keyword-no-results")
                        .w_full()
                        .p_6()
                        .text_align(gpui_kit::TextAlign::Center)
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(crate::locale::text(
                            "没有匹配的规则。",
                            "No matching rules.",
                        )),
                );
            }
            list = list.child(list_content);

            root = root.child(
                div()
                    .w_full()
                    .flex_1()
                    .min_w(px(0.))
                    .min_h(px(0.))
                    .flex()
                    .when(!wide, |row| row.flex_col().min_h(px(480.)))
                    .items_stretch()
                    .child(
                        list.when(wide, |list| {
                            list.flex_1()
                                .flex_grow(0.82)
                                .flex_basis(px(0.))
                                .min_w(px(0.))
                                .h_full()
                                .border_r_1()
                                .border_color(theme.border)
                        })
                        .when(!wide, |list| {
                            list.w_full()
                                .h(px(220.))
                                .flex_shrink_0()
                                .min_w(px(0.))
                                .border_b_1()
                                .border_color(theme.border)
                        }),
                    )
                    .child(
                        div()
                            .when(wide, |editor| {
                                editor
                                    .flex_1()
                                    .flex_grow(1.18)
                                    .flex_basis(px(0.))
                                    .min_w(px(0.))
                                    .h_full()
                            })
                            .when(!wide, |editor| {
                                editor.w_full().flex_1().min_h(px(240.)).min_w(px(0.))
                            })
                            .child(self.render_keyword_rule_editor(
                                draft.as_ref(),
                                KeywordRuleEditorState {
                                    is_new,
                                    pending,
                                    error,
                                    locked,
                                },
                                theme,
                                cx,
                            )),
                    ),
            );
        }
        root.child(
            div()
                .w_full()
                .flex_shrink_0()
                .px(rems(1.5))
                .child(self.render_save_notice(theme)),
        )
    }

    /// List items only affect persistent rules. The editor’s draft section can only be submitted
    /// using the separate save button. Two-line summaries are indented according to their content;
    /// line spacing is not compressed during list scrolling. Additionally, line breaking is
    /// performed automatically through leading and trailing action groups, ensuring that summaries
    /// never get squeezed between action buttons when displayed in narrow lists.
    ///
    /// @author kongweiguang
    fn render_keyword_rule_row(
        &mut self,
        rule: &TerminalKeywordHighlightRule,
        index: usize,
        count: usize,
        selected: bool,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mutation_locked =
            self.settings_controls_locked() || self.keyword_editor.save_pending.is_some();
        let id = rule.id.clone();
        let selected_id = id.clone();
        let enabled_id = id.clone();
        let move_up_id = id.clone();
        let move_down_id = id.clone();
        let target_id = id.clone();
        let drag_target_id = target_id.clone();
        let drag_id = id.clone();
        let drag_pattern = rule.pattern.clone();
        let trigger_id = id.clone();
        let trigger = rule.trigger_action;
        let trigger_owner = cx.entity();
        let swatches = rule_swatch_colors(rule);
        let (swatch_fg, swatch_bg) = if cx.theme().is_dark() {
            swatches.1
        } else {
            swatches.0
        };
        let drag_payload = KeywordRuleDrag {
            id: drag_id,
            pattern: drag_pattern,
        };

        let leading = div()
            .flex_1()
            .min_w(rems(KEYWORD_ROW_LEADING_MIN_WIDTH_REMS))
            .flex()
            .items_center()
            .gap_1()
            .child(
                div()
                    .id(format!("keyword-rule-drag-{id}"))
                    .flex_none()
                    .px_1()
                    .text_color(theme.muted)
                    .when(!mutation_locked, |handle| {
                        handle.on_drag(drag_payload, move |dragged, _, _, cx| {
                            cx.new(|_| KeywordRuleDragPreview {
                                pattern: dragged.pattern.clone(),
                            })
                        })
                    })
                    .child("⋮⋮"),
            )
            .child(
                Button::new(format!("keyword-rule-{id}"))
                    .custom(super::render_settings::settings_ghost_variant(theme, cx))
                    .flex_1()
                    .min_w(px(0.))
                    .h_auto()
                    .py_2()
                    .tooltip(if rule.note.is_empty() {
                        rule.pattern.clone()
                    } else {
                        format!("{}\n{}", rule.pattern, rule.note)
                    })
                    .accessibility_label(crate::locale::text(
                        format!("编辑规则 {}", rule.pattern),
                        format!("Edit rule {}", rule.pattern),
                    ))
                    .child(
                        div()
                            .debug_selector({
                                let id = id.clone();
                                move || format!("keyword-rule-summary-{id}")
                            })
                            .w_full()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .items_start()
                            .gap_1()
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(color_pair_swatch(swatch_fg, swatch_bg))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .overflow_hidden()
                                            .text_ellipsis()
                                            .text_size(theme.text_sm)
                                            .child(rule.pattern.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(
                                        div()
                                            .px_1()
                                            .bg(theme.muted_surface())
                                            .rounded(theme.radius_sm)
                                            .child(match_mode_label(rule.match_mode)),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .overflow_hidden()
                                            .text_ellipsis()
                                            .child(if rule.note.is_empty() {
                                                crate::locale::text("无备注", "No note")
                                            } else {
                                                rule.note.clone().into()
                                            }),
                                    ),
                            ),
                    )
                    .on_click(cx.listener(move |panel, _: &ClickEvent, window, cx| {
                        panel.select_keyword_rule(&selected_id, window, cx);
                    })),
            );

        let actions = div()
            .flex_shrink_0()
            .max_w_full()
            .ml_auto()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .child(
                Button::new(format!("keyword-rule-trigger-{id}"))
                    .compact()
                    .outline()
                    .dropdown_caret(true)
                    .label(trigger_label(trigger))
                    .accessibility_label(crate::locale::text(
                        format!("规则 {} 的命中动作", rule.pattern),
                        format!("Trigger action for {}", rule.pattern),
                    ))
                    .disabled(mutation_locked)
                    .dropdown_menu(move |mut menu, _, _| {
                        for action in trigger_options() {
                            let owner = trigger_owner.clone();
                            let id = trigger_id.clone();
                            menu = menu.item(
                                PopupMenuItem::new(trigger_label(action))
                                    .checked(action == trigger)
                                    .on_click(move |_, _, app| {
                                        owner.update(app, |panel, cx| {
                                            panel.set_keyword_rule_trigger(&id, action, cx)
                                        });
                                    }),
                            );
                        }
                        menu
                    }),
            )
            .child(
                Button::new(format!("keyword-rule-up-{id}"))
                    .compact()
                    .custom(super::render_settings::settings_ghost_variant(theme, cx))
                    .label("↑")
                    .accessibility_label(crate::locale::text(
                        format!("上移规则 {}", rule.pattern),
                        format!("Move rule {} up", rule.pattern),
                    ))
                    .tooltip(crate::locale::text("上移", "Move up"))
                    .disabled(mutation_locked || index == 0)
                    .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                        panel.move_keyword_rule(&move_up_id, -1, cx);
                    })),
            )
            .child(
                Button::new(format!("keyword-rule-down-{id}"))
                    .compact()
                    .custom(super::render_settings::settings_ghost_variant(theme, cx))
                    .label("↓")
                    .accessibility_label(crate::locale::text(
                        format!("下移规则 {}", rule.pattern),
                        format!("Move rule {} down", rule.pattern),
                    ))
                    .tooltip(crate::locale::text("下移", "Move down"))
                    .disabled(mutation_locked || index + 1 >= count)
                    .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                        panel.move_keyword_rule(&move_down_id, 1, cx);
                    })),
            )
            .child(
                Switch::new(format!("keyword-rule-enabled-{id}"))
                    .track_size(theme.metrics.icon_size * 2.5, theme.metrics.icon_size * 1.5)
                    .checked(rule.enabled)
                    .disabled(mutation_locked)
                    .accessibility_label(crate::locale::text(
                        format!("启用规则 {}", rule.pattern),
                        format!("Enable rule {}", rule.pattern),
                    ))
                    .on_change(cx.listener(move |panel, enabled: &bool, _, cx| {
                        panel.toggle_keyword_rule(&enabled_id, *enabled, cx);
                    })),
            );

        div()
            .id(format!("keyword-rule-row-{id}"))
            .w_full()
            .min_w(px(0.))
            .min_h(px(64.))
            .flex_shrink_0()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_1()
            .p_1()
            .rounded(theme.control_radius)
            .when(selected, |row| row.bg(theme.surface_selected()))
            .border_1()
            .border_color(if selected {
                theme.active_connection_indicator().opacity(0.45)
            } else {
                theme.border.opacity(0.)
            })
            .child(leading)
            .child(actions)
            .drag_over::<KeywordRuleDrag>(move |style, dragged, _, _| {
                if dragged.id == drag_target_id {
                    style
                } else {
                    style.border_l_2().border_color(theme.accent)
                }
            })
            .on_drop(cx.listener(move |panel, dragged: &KeywordRuleDrag, _, cx| {
                panel.move_keyword_rule_before(&dragged.id, &target_id, cx);
            }))
    }

    /// The editing fields are displayed independently, with a fixed bottom area for operations,
    /// ensuring that they can still be saved when the narrow window and custom color palettes are
    /// expanded. The row scrollbar restores the true offset based on the pre-drawn row height,
    /// preventing incorrect boundary judgments due to style inheritance. The editing fields are
    /// locked during the CAS wait period, avoiding changes to the same submission session before
    /// confirmation.
    ///
    /// @author kongweiguang
    fn render_keyword_rule_editor(
        &mut self,
        draft: Option<&TerminalKeywordHighlightRule>,
        state: KeywordRuleEditorState,
        theme: ThemeTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let KeywordRuleEditorState {
            is_new,
            pending,
            error,
            locked,
        } = state;
        let Some(draft) = draft else {
            return div()
                .id("keyword-rule-editor-empty")
                .w_full()
                .h_full()
                .min_h(px(0.))
                .flex()
                .items_center()
                .justify_center()
                .p(rems(1.5))
                .text_size(theme.text_sm)
                .text_color(theme.muted)
                .child(crate::locale::text(
                    "选择一条规则进行编辑。",
                    "Select a rule to edit.",
                ));
        };

        let draft = draft.clone();
        let custom_enabled = draft.style == TerminalKeywordHighlightStyle::Custom;
        let dark = cx.theme().is_dark();
        let (foreground, background) = preview_colors(&draft, dark);
        let terminal = self
            .settings
            .as_ref()
            .map(|settings| settings.value().terminal.clone())
            .unwrap_or_default();
        let terminal_colors =
            super::render_terminal::terminal_preview_colors(terminal.color_scheme, dark);
        let preview_font = crate::terminal_metrics::TerminalMetrics::from_settings(
            &terminal,
            &cx.text_system().all_font_names(),
        )
        .font_family;
        let pattern_count = draft.pattern.chars().count();
        let note_count = draft.note.chars().count();

        let editor_scroll = self.keyword_editor.editor_scroll.clone();
        let editor_line_height = Rc::new(Cell::new(px(0.)));
        let editor_prepaint_line_height = editor_line_height.clone();
        let mut editor = div()
            .id("keyword-rule-editor-content")
            .debug_selector(|| "keyword-rule-editor-viewport".into())
            .w_full()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .flex()
            .flex_col()
            .gap(theme.metrics.gap * 1.5)
            .px(rems(1.5))
            .py(theme.metrics.panel_padding)
            .overflow_y_scroll()
            .track_scroll(&self.keyword_editor.editor_scroll)
            .on_prepaint(move |_, window, _| {
                editor_prepaint_line_height.set(window.line_height());
            })
            .on_scroll(move |event, _, cx| {
                route_keyword_scroll(event, &editor_scroll, editor_line_height.get(), cx);
            })
            .vertical_scrollbar(&self.keyword_editor.editor_scroll)
            .child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .flex()
                    .flex_wrap()
                    .items_start()
                    .justify_between()
                    .gap(theme.metrics.gap)
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(theme.text_body)
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child(if is_new {
                                        crate::locale::text("新建规则", "New rule")
                                    } else {
                                        crate::locale::text("编辑规则", "Edit rule")
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(crate::locale::text(
                                        "保存成功后立即应用到所有普通终端；使用备用屏幕的全屏应用不参与高亮。",
                                        "Saved rules apply to regular terminals; fullscreen apps using the alternate screen are excluded.",
                                    )),
                            ),
                    )
                    .child(
                        Switch::new("keyword-rule-enabled-draft")
                            .track_size(theme.metrics.icon_size * 2.5, theme.metrics.icon_size * 1.5)
                            .label_side(gpui_kit::component::Side::Left)
                            .flex_shrink_0()
                            .checked(draft.enabled)
                            .disabled(locked || pending)
                            .label(crate::locale::text("启用规则", "Enable rule"))
                            .on_change(cx.listener(|panel, enabled: &bool, _, cx| {
                                panel.update_keyword_rule_draft(|rule| rule.enabled = *enabled, cx);
                            })),
                    ),
            )
            .child(keyword_counter_field(
                crate::locale::text("关键词或表达式", "Keyword or expression"),
                format!("{pattern_count} / 256"),
                div()
                    .id("keyword-pattern-field")
                    .debug_selector(|| "keyword-pattern-field".into())
                    .w_full()
                    .min_w(px(0.))
                    .child(
                        gpui_kit::Styled::h(
                            super::render_settings::settings_input(
                                &self.keyword_editor.pattern_input,
                                theme,
                            ),
                            theme.metrics.control_height,
                        )
                        .accessibility_id("keyword-pattern")
                        .disabled(locked || pending)
                        .w_full(),
                    ),
                theme,
            ))
            .child(settings_field(
                crate::locale::text("匹配模式", "Match mode"),
                div()
                    .id("keyword-match-mode")
                    .w_full()
                    .flex()
                    .gap_1()
                    .p_1()
                    .bg(theme.muted_surface())
                    .border_1()
                    .border_color(theme.border)
                    .rounded(theme.control_radius)
                    .children([
                        mode_button(TerminalKeywordHighlightMatchMode::Literal, "keyword-mode-Literal", crate::locale::text("文本", "Literal"), draft.match_mode, locked || pending, theme, cx),
                        mode_button(TerminalKeywordHighlightMatchMode::WholeWord, "keyword-mode-WholeWord", crate::locale::text("整词", "Whole word"), draft.match_mode, locked || pending, theme, cx),
                        mode_button(TerminalKeywordHighlightMatchMode::Regex, "keyword-mode-Regex", crate::locale::text("正则", "Regex"), draft.match_mode, locked || pending, theme, cx),
                    ]),
                None,
                theme,
            ))
            .child(trigger_draft_picker(draft.trigger_action, locked || pending, theme, cx))
            .child(
                div()
                    .id("keyword-case-sensitive-row")
                    .w_full()
                    .min_h(theme.metrics.toolbar_height)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(theme.metrics.gap)
                    .px(theme.metrics.panel_padding)
                    .py(theme.metrics.gap)
                    .rounded(theme.control_radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.content_surface())
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(theme.text_sm)
                                    .font_weight(theme.settings_medium_font_weight())
                                    .text_color(theme.foreground)
                                    .child(crate::locale::text("区分大小写", "Case sensitive")),
                            )
                            .child(
                                div()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(crate::locale::text(
                                        "关闭时使用 Unicode 大小写匹配",
                                        "Use Unicode case matching when disabled",
                                    )),
                            ),
                    )
                    .child(Switch::new("keyword-case-sensitive")
                        .track_size(theme.metrics.icon_size * 2.5, theme.metrics.icon_size * 1.5)
                        .checked(draft.case_sensitive)
                        .disabled(locked || pending)
                        .accessibility_label(crate::locale::text("区分关键词大小写", "Case sensitive keyword matching"))
                        .on_change(cx.listener(|panel, enabled: &bool, _, cx| {
                            cx.stop_propagation();
                            panel.update_keyword_rule_draft(|rule| rule.case_sensitive = *enabled, cx);
                        })))
                    .when(!(locked || pending), |row| row.hover(|style| style.bg(theme.surface_hover())).on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                        panel.update_keyword_rule_draft(|rule| rule.case_sensitive = !rule.case_sensitive, cx);
                    }))),
            )
            .child(keyword_counter_field(
                crate::locale::text("备注", "Note"),
                format!("{note_count} / 160"),
                div()
                    .id("keyword-note-field")
                    .debug_selector(|| "keyword-note-field".into())
                    .w_full()
                    .min_w(px(0.))
                    .child(
                        Textarea::new(&self.keyword_editor.note_input)
                            .bg(theme.field_surface())
                            .border_color(theme.strong_border())
                            .rounded(theme.control_radius)
                            .accessibility_id("keyword-note")
                            .disabled(locked || pending)
                            .h(rems(3.5))
                            .w_full(),
                    ),
                theme,
            ))
            .child(settings_field(
                crate::locale::text("自适应色板", "Adaptive palette"),
                div()
                    .w_full()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .children(PRESET_STYLES.into_iter().map(|style| {
                        let selected = draft.style == style;
                        let (_, light_bg, _, dark_bg) = style_palette(style);
                        let background = if cx.theme().is_dark() { dark_bg } else { light_bg };
                        Button::new(format!("keyword-style-{style:?}"))
                            .compact()
                            .size(theme.metrics.control_height)
                            .p(theme.metrics.gap * 0.75)
                            .outline()
                            .rounded(theme.control_radius)
                            .border_color(if selected { theme.accent } else { theme.border })
                            .tooltip(style_label(style))
                                    .accessibility_label(crate::locale::text(
                                        format!("使用{}高亮色板", style_label(style)),
                                        format!("Use {} highlight palette", style_label(style)),
                                    ))
                                    .disabled(locked || pending)
                                    .on_click(cx.listener(move |panel, _: &ClickEvent, window, cx| {
                                        panel.set_keyword_rule_style(style, window, cx);
                                    }))
                                    .child(div().size_full().rounded(theme.radius_sm).border_1().border_color(theme.border).bg(parse_hex_color(background).unwrap_or_else(|| gpui_kit::rgb(0xFEF9C3).into())))
                            }))
                            .child(
                                Button::new("keyword-style-Custom")
                                    .compact()
                                    .h(theme.metrics.control_height)
                                    .outline()
                                    .rounded(theme.control_radius)
                                    .label(crate::locale::text("自定义", "Custom"))
                                    .disabled(locked || pending)
                                    .text_color(theme.settings_choice_foreground(custom_enabled))
                                    .when(custom_enabled, |button| button.border_color(theme.accent).bg(theme.surface_selected()))
                                    .on_click(cx.listener(|panel, _: &ClickEvent, window, cx| {
                                        panel.set_keyword_rule_style(TerminalKeywordHighlightStyle::Custom, window, cx);
                                    })),
                            ),
                None,
                theme,
            ));

        if custom_enabled {
            let groups = [true, false].into_iter().map(|light| {
                let title = if light {
                    crate::locale::text("浅色主题", "Light theme")
                } else {
                    crate::locale::text("深色主题", "Dark theme")
                };
                let rows = self
                    .keyword_editor
                    .colors
                    .iter()
                    .filter(|field| {
                        matches!(
                            field.target,
                            super::panel::terminal::KeywordColorTarget::LightForeground
                                | super::panel::terminal::KeywordColorTarget::LightBackground
                        ) == light
                    })
                    .map(|field| {
                        let target = field.target;
                        let id = target.id_part();
                        let foreground = matches!(
                            target,
                            super::panel::terminal::KeywordColorTarget::LightForeground
                                | super::panel::terminal::KeywordColorTarget::DarkForeground
                        );
                        let label = if foreground {
                            crate::locale::text("文字", "Text")
                        } else {
                            crate::locale::text("背景", "Background")
                        };
                        let color_label = crate::locale::text(
                            format!("{title}{label}颜色"),
                            format!("{title} {label} color"),
                        );
                        let picker_id = format!("keyword-color-picker-{id}");
                        let selector = picker_id.clone();
                        let input_id = format!("keyword-color-field-{id}");
                        let input_selector = input_id.clone();
                        let picker = if locked || pending {
                            Button::new(format!("keyword-color-disabled-{id}"))
                                .outline()
                                .disabled(true)
                                .size(theme.metrics.control_height)
                                .accessibility_label(color_label.clone())
                                .child(
                                    div()
                                        .size(theme.metrics.icon_size)
                                        .rounded(theme.radius_sm)
                                        .bg(field
                                            .picker
                                            .read(cx)
                                            .value()
                                            .unwrap_or(theme.foreground)),
                                )
                                .into_any_element()
                        } else {
                            field.picker_view.clone().into_any_element()
                        };
                        div()
                            .id(format!("keyword-color-row-{id}"))
                            .w_full()
                            .min_w(px(0.))
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .w(px(52.))
                                    .flex_shrink_0()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(label),
                            )
                            .child(
                                div()
                                    .id(picker_id)
                                    .debug_selector(move || selector.clone())
                                    .flex_shrink_0()
                                    .child(picker),
                            )
                            .child(
                                div()
                                    .id(input_id)
                                    .debug_selector(move || input_selector.clone())
                                    .min_w(px(0.))
                                    .flex_1()
                                    .child(
                                        super::render_settings::settings_input(&field.input, theme)
                                            .accessibility_id(format!("keyword-color-{id}"))
                                            .disabled(locked || pending)
                                            .text_size(theme.text_xs)
                                            .px_2()
                                            .w_full(),
                                    ),
                            )
                            .child(
                                Button::new(format!("keyword-color-reset-{id}"))
                                    .compact()
                                    .custom(super::render_settings::settings_ghost_variant(
                                        theme, cx,
                                    ))
                                    .size(theme.metrics.control_height)
                                    .icon(gpui_kit::assets::IconName::RotateCcw)
                                    .accessibility_label(crate::locale::text(
                                        format!("重置{color_label}"),
                                        format!("Reset {color_label}"),
                                    ))
                                    .tooltip(crate::locale::text(
                                        "跟随终端原色",
                                        "Use terminal default color",
                                    ))
                                    .disabled(
                                        locked || pending || target_color_is_unset(&draft, target),
                                    )
                                    .on_click(cx.listener(
                                        move |panel, _: &ClickEvent, window, cx| {
                                            panel.update_keyword_editor_color(
                                                target, None, window, cx,
                                            );
                                        },
                                    )),
                            )
                    });
                div()
                    .flex_1()
                    .flex_basis(px(180.))
                    .min_w(px(0.))
                    .bg(theme.content_surface())
                    .border_1()
                    .border_color(theme.border)
                    .rounded(theme.control_radius)
                    .p(theme.metrics.panel_padding)
                    .flex()
                    .flex_col()
                    .gap(theme.metrics.gap)
                    .child(
                        div()
                            .text_size(theme.text_xs)
                            .font_weight(theme.settings_medium_font_weight())
                            .text_color(theme.field_label)
                            .child(title.clone()),
                    )
                    .children(rows)
            });
            editor = editor.child(
                div()
                    .id("keyword-custom-colors")
                    .w_full()
                    .min_w(px(0.))
                    .flex()
                    .flex_wrap()
                    .gap(theme.metrics.gap)
                    .children(groups),
            );
        }
        editor = editor.child(
            div()
                .w_full()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(theme.text_xs)
                        .font_weight(theme.settings_medium_font_weight())
                        .text_color(theme.field_label)
                        .child(crate::locale::text("终端效果预览", "Terminal preview")),
                )
                .child(
                    div()
                        .id("keyword-terminal-preview")
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .p(theme.metrics.panel_padding)
                        .font_family(preview_font)
                        .text_size(px(13.))
                        .line_height(px(20.))
                        .bg(gpui_kit::rgb(terminal_colors.background))
                        .text_color(gpui_kit::rgb(terminal_colors.foreground))
                        .rounded(theme.control_radius)
                        .border_1()
                        .border_color(theme.border)
                        .child(
                            div()
                                .text_color(gpui_kit::rgb(terminal_colors.green))
                                .child("$ tail -f app.log"),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_1()
                                .child(
                                    div()
                                        .text_color(gpui_kit::rgb(terminal_colors.cyan))
                                        .child("[12:34:56]"),
                                )
                                .child(" service returned ")
                                .child(
                                    div()
                                        .px_1()
                                        .bg(background)
                                        .text_color(foreground)
                                        .rounded(theme.radius_sm)
                                        .child(if draft.pattern.is_empty() {
                                            "Highlight".to_owned()
                                        } else {
                                            draft.pattern.clone()
                                        }),
                                ),
                        ),
                ),
        );

        if let Some(error) = error {
            editor = editor.child(div().id("keyword-editor-error").w_full().child(
                settings_inline_notice(
                    gpui_kit::assets::IconName::TriangleAlert,
                    error,
                    theme.error,
                    theme,
                ),
            ));
        }

        let delete_button = if is_new {
            div().flex_1().into_any_element()
        } else {
            let delete_disabled = locked || pending;
            Button::new("keyword-delete")
                .compact()
                .danger()
                .icon(gpui_kit::assets::IconName::Trash)
                .label(crate::locale::text("删除规则", "Delete rule"))
                .disabled(delete_disabled)
                .on_click(cx.listener(|panel, _: &ClickEvent, window, cx| {
                    panel.delete_selected_keyword_rule(window, cx);
                }))
                .into_any_element()
        };
        div()
            .id("keyword-rule-editor")
            .w_full()
            .h_full()
            .min_w(px(0.))
            .min_h(px(0.))
            .flex()
            .flex_col()
            .child(editor)
            .child(
                div()
                    .id("keyword-rule-editor-footer")
                    .debug_selector(|| "keyword-rule-editor-footer".into())
                    .w_full()
                    .flex_shrink_0()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(theme.metrics.gap)
                    .px(rems(1.5))
                    .py(theme.metrics.gap)
                    .bg(theme.content_surface())
                    .border_t_1()
                    .border_color(theme.border)
                    .child(delete_button)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(theme.metrics.gap)
                            .child(
                                Button::new("keyword-cancel")
                                    .compact()
                                    .custom(super::render_settings::settings_ghost_variant(
                                        theme, cx,
                                    ))
                                    .icon(gpui_kit::assets::IconName::RotateCcw)
                                    .label(crate::locale::text("取消", "Cancel"))
                                    .disabled(locked || pending)
                                    .on_click(cx.listener(|panel, _: &ClickEvent, window, cx| {
                                        panel.cancel_keyword_rule(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("keyword-save")
                                    .compact()
                                    .primary()
                                    .icon(gpui_kit::assets::IconName::Check)
                                    .label(if pending {
                                        crate::locale::text("保存中…", "Saving…")
                                    } else {
                                        crate::locale::text("保存规则", "Save rule")
                                    })
                                    .disabled(locked || pending)
                                    .on_click(cx.listener(|panel, _: &ClickEvent, window, cx| {
                                        panel.save_keyword_rule(window, cx);
                                    })),
                            ),
                    ),
            )
    }
}

/// The matching mode utilizes the neutral selection state of the “main” segment. Both entities share the same draft entry point, without the need for separate save actions.
///
/// @author kongweiguang
fn mode_button(
    mode: TerminalKeywordHighlightMatchMode,
    id: &'static str,
    label: gpui_kit::SharedString,
    selected: TerminalKeywordHighlightMatchMode,
    disabled: bool,
    theme: ThemeTokens,
    cx: &mut Context<PreferencesPanel>,
) -> Button {
    Button::new(id)
        .compact()
        .custom(super::render_settings::settings_ghost_variant(theme, cx))
        .h(theme.metrics.control_height)
        .rounded(theme.control_radius)
        .label(label)
        .flex_1()
        .disabled(disabled)
        .text_color(theme.settings_choice_foreground(mode == selected))
        .when(mode == selected, |button| {
            button.bg(theme.surface_selected())
        })
        .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
            panel.update_keyword_rule_draft(|rule| rule.match_mode = mode, cx);
        }))
}

/// In lists and searches, there are no notes, texts, or special characters. All items use the same human-readable label for identification.
///
/// @author kongweiguang
fn match_mode_label(mode: TerminalKeywordHighlightMatchMode) -> &'static str {
    match mode {
        TerminalKeywordHighlightMatchMode::Literal => "文本",
        TerminalKeywordHighlightMatchMode::WholeWord => "整词",
        TerminalKeywordHighlightMatchMode::Regex => "正则",
    }
}

/// The light and dark themes are displayed side by side within a stable square area. The rows remain intact, regardless of changes in color values.
///
/// @author kongweiguang
fn color_pair_swatch(foreground: gpui_kit::Hsla, background: gpui_kit::Hsla) -> impl IntoElement {
    div()
        .flex_none()
        .size(px(20.))
        .flex()
        .overflow_hidden()
        .rounded_sm()
        .border_1()
        .border_color(background)
        .child(
            div()
                .size(px(10.))
                .bg(background)
                .text_color(foreground)
                .child("A"),
        )
        .child(
            div()
                .size(px(10.))
                .bg(foreground)
                .text_color(background)
                .child("a"),
        )
}

/// Use the preset or custom color pairs specified by the current application’s lighting theme to ensure that the visual effects in the preview match those in the actual terminal.
///
/// @author kongweiguang
fn preview_colors(
    rule: &TerminalKeywordHighlightRule,
    dark: bool,
) -> (gpui_kit::Hsla, gpui_kit::Hsla) {
    let ((light_fg, light_bg), (dark_fg, dark_bg)) = rule_swatch_colors(rule);
    if dark {
        (dark_fg, dark_bg)
    } else {
        (light_fg, light_bg)
    }
}

/// The color markers in the rule list also support parsing of adaptive light/dark color palettes. Invalid hexadecimal values will safely fall back to the default yellow background without triggering a panic.
///
/// @author kongweiguang
fn rule_swatch_colors(
    rule: &TerminalKeywordHighlightRule,
) -> (
    (gpui_kit::Hsla, gpui_kit::Hsla),
    (gpui_kit::Hsla, gpui_kit::Hsla),
) {
    let (light_fg, light_bg, dark_fg, dark_bg) = match rule.style {
        TerminalKeywordHighlightStyle::Custom => {
            let colors = rule.custom_colors.as_ref();
            (
                colors
                    .and_then(|colors| colors.light.foreground.as_deref())
                    .unwrap_or("#854D0E"),
                colors
                    .and_then(|colors| colors.light.background.as_deref())
                    .unwrap_or("#FEF9C3"),
                colors
                    .and_then(|colors| colors.dark.foreground.as_deref())
                    .unwrap_or("#FDE047"),
                colors
                    .and_then(|colors| colors.dark.background.as_deref())
                    .unwrap_or("#422006"),
            )
        }
        style => style_palette(style),
    };
    (
        (
            parse_hex_color(light_fg).unwrap_or_else(|| gpui_kit::rgb(0x854D0E).into()),
            parse_hex_color(light_bg).unwrap_or_else(|| gpui_kit::rgb(0xFEF9C3).into()),
        ),
        (
            parse_hex_color(dark_fg).unwrap_or_else(|| gpui_kit::rgb(0xFDE047).into()),
            parse_hex_color(dark_bg).unwrap_or_else(|| gpui_kit::rgb(0x422006).into()),
        ),
    )
}

/// The Color Reset button is available only for the individual field that has been selected. Other themes and color values remain unchanged.
///
/// @author kongweiguang
fn target_color_is_unset(
    rule: &TerminalKeywordHighlightRule,
    target: super::panel::terminal::KeywordColorTarget,
) -> bool {
    target.setting_value(rule.custom_colors.as_ref()).is_none()
}

/// The prompt for the color palette button uses the same Chinese name as in the main interface. This makes it easy to read even in English-speaking environments.
///
/// @author kongweiguang
fn style_label(style: TerminalKeywordHighlightStyle) -> &'static str {
    match style {
        TerminalKeywordHighlightStyle::Red => "红色",
        TerminalKeywordHighlightStyle::Orange => "橙色",
        TerminalKeywordHighlightStyle::Yellow => "黄色",
        TerminalKeywordHighlightStyle::Green => "绿色",
        TerminalKeywordHighlightStyle::Cyan => "青色",
        TerminalKeywordHighlightStyle::Blue => "蓝色",
        TerminalKeywordHighlightStyle::Purple => "紫色",
        TerminalKeywordHighlightStyle::Pink => "粉色",
        TerminalKeywordHighlightStyle::Custom => "自定义色",
    }
}

/// Return the dual-themed eight-color values for the main topic. Regular expression/text fields are not involved in the color parsing process.
///
/// @author kongweiguang
fn style_palette(
    style: TerminalKeywordHighlightStyle,
) -> (&'static str, &'static str, &'static str, &'static str) {
    use TerminalKeywordHighlightStyle as Style;
    match style {
        Style::Red => ("#991B1B", "#FEE2E2", "#FCA5A5", "#450A0A"),
        Style::Orange => ("#9A3412", "#FFEDD5", "#FDBA74", "#431407"),
        Style::Yellow | Style::Custom => ("#854D0E", "#FEF9C3", "#FDE047", "#422006"),
        Style::Green => ("#166534", "#DCFCE7", "#86EFAC", "#052E16"),
        Style::Cyan => ("#155E75", "#CFFAFE", "#67E8F9", "#083344"),
        Style::Blue => ("#1E40AF", "#DBEAFE", "#93C5FD", "#172554"),
        Style::Purple => ("#6B21A8", "#F3E8FF", "#D8B4FE", "#3B0764"),
        Style::Pink => ("#9D174D", "#FCE7F3", "#F9A8D4", "#500724"),
    }
}
