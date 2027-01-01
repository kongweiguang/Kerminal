//! Prefer the shared layout metrics and stateless interface primitives on the Tab page.
//!
//! Unified layout for all high-score columns, form canvas with fixed width, rectangular grouping
//! containers, standard left/right layout for rows and fold areas. Eliminate duplicate card
//! templates and outdated popup messages across different pages. At the same time, maintain the
//! necessary direct sub-item structure required by `ScrollHandle::scroll_to_top_of_item`.
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, ClickEvent, Div, FontWeight, Hsla, IntoElement, ScrollHandle, SharedString,
    Stateful, Window,
    assets::IconName,
    base::Selectable,
    component::{
        Disableable as _, FocusableExt as _, Icon,
        button::{Button, ButtonCustomVariant, ButtonVariants as _},
    },
    div,
    prelude::*,
    px, rems,
};

use crate::theme::ThemeTokens;

use super::render_settings::{settings_choice_variant_fill, settings_ghost_variant};

/// The width of the left-side navigation bar is adjustable according to `rem`; it includes 14 categories, as well as search results in both Chinese and English.
pub(super) const SETTINGS_SIDEBAR_WIDTH_REMS: f32 = 13.75;
/// This setting determines the maximum width of the content that can be displayed on the form-related settings page. This helps prevent issues where wide monitors display the content as sparse, horizontal bars.
pub(crate) const SETTINGS_CONTENT_MAX_WIDTH_REMS: f32 = 56.0;
/// Horizontal padding on the body of form-based pages (on both sides).
pub(crate) const SETTINGS_PAGE_PAD_X_REMS: f32 = 2.0;
/// Vertical spacing on the text area of form-based pages (at the top and bottom).
pub(crate) const SETTINGS_PAGE_PAD_Y_REMS: f32 = 1.5;

/// Calculate the actual available width of the content area on the right side (in logical pixels).
/// Prioritize using the viewport width measured in the previous frame. If the first frame has not
/// been rendered yet, then the estimated width of the left-side navigation bar will be deducted.
/// This eliminates the need to rely on the outdated assumption of 1152px for modal pop-ups.
///
/// @author kongweiguang
pub(super) fn settings_content_width(scroll: &ScrollHandle, window: &Window) -> f32 {
    let measured = scroll.bounds().size.width.as_f32();
    if measured > 0.0 {
        return measured;
    }
    let rem = window.rem_size().as_f32().max(12.0);
    let viewport = window.viewport_size().width.as_f32();
    (viewport - rem * SETTINGS_SIDEBAR_WIDTH_REMS).max(rem * 20.0)
}

/// The effective width of readable columns within the form page, after deducting any left/right
/// margins and reaching a maximum limit set by `SETTINGS_CONTENT_MAX_WIDTH_REMS`. This value is
/// used to determine the appropriate placement of grid breakpoints for columns in both wide and
/// narrow windows.
///
/// @author kongweiguang
pub(super) fn settings_readable_width(scroll: &ScrollHandle, window: &Window) -> f32 {
    let rem = window.rem_size().as_f32().max(12.0);
    let inner = (settings_content_width(scroll, window) - rem * SETTINGS_PAGE_PAD_X_REMS * 2.0)
        .max(rem * 16.0);
    inner.min(rem * SETTINGS_CONTENT_MAX_WIDTH_REMS)
}

/// In the left-side navigation bar, opaque windows use sidebars with semantic colors to create a
/// hierarchical structure. Wallpapers or transparent windows function as lightweight backgrounds,
/// preventing solid color areas from covering up the underlying materials.
///
/// @author kongweiguang
pub(super) fn settings_sidebar_surface(theme: ThemeTokens) -> Hsla {
    if theme.materials.image_visible || !theme.materials.compositing_is_opaque {
        theme.content_surface()
    } else {
        theme.sidebar
    }
}

/// Scrollable layout on the standard form settings page: The scroll bar is positioned close to the
/// edge of the right-side panel. Sub-items are centered using `settings_block`, ensuring
/// readability on wide screens. Additionally, the scroll bar is placed at the edge of the panel,
/// and `scroll_to_top_of_item(index)`-based search functionality is also included.
///
/// @author kongweiguang
pub(super) fn settings_scroll_page(
    id: impl Into<gpui_kit::ElementId>,
    scroll: &ScrollHandle,
    theme: ThemeTokens,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex_1()
        .w_full()
        .min_w(px(0.))
        .min_h(px(0.))
        .overflow_y_scroll()
        .track_scroll(scroll)
        .px(rems(SETTINGS_PAGE_PAD_X_REMS))
        .py(rems(SETTINGS_PAGE_PAD_Y_REMS))
        .flex()
        .flex_col()
        .items_center()
        .gap(theme.metrics.section_gap)
}

/// In the form page scrolling animation, each individual segment wrapper uses `primitives::SETTINGS_CONTENT_MAX_WIDTH` to define the maximum readable width.
///
/// @author kongweiguang
pub(crate) fn settings_block() -> Div {
    div()
        .w_full()
        .max_w(crate::primitives::SETTINGS_CONTENT_MAX_WIDTH)
        .min_w(px(0.))
        .flex()
        .flex_col()
}

/// Unified settings page header: The page title and optional brief descriptions are displayed on the left side. On the right side, you can choose to perform local operations on the mount page (such as restoring defaults or switching between platforms).
///
/// @author kongweiguang
pub(crate) fn settings_page_header(
    title: impl Into<SharedString>,
    description: Option<SharedString>,
    actions: Option<AnyElement>,
    theme: ThemeTokens,
) -> Div {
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
                .gap_1()
                .child(
                    div()
                        .text_size(theme.text_heading)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(title.into()),
                )
                .when_some(description, |col, description| {
                    col.child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(description),
                    )
                }),
        )
        .when_some(actions, |row, actions| {
            row.child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(theme.metrics.gap / 2.)
                    .child(actions),
            )
        })
}

/// The group block title row (located above the flat-divided blocks) helps to clearly separate different sections of content on the same page. This prevents the situation where titles and text are crammed into double-layer cards.
///
/// @author kongweiguang
pub(super) fn settings_section_heading(
    title: impl Into<SharedString>,
    trailing: Option<AnyElement>,
    theme: ThemeTokens,
) -> Div {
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
                .text_size(theme.text_sm)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(title.into()),
        )
        .when_some(trailing, |row, trailing| {
            row.child(div().flex_shrink_0().child(trailing))
        })
}

/// Computes the concentric corner radius (`outer_radius - 1px border`) for hovered rows or collapse triggers inside a group container,
/// preventing GPUI square clipping from bleeding hover fills outside the rounded frame or leaving gaps at expanded bottom corners.
///
/// @author kongweiguang
pub(super) fn settings_group_inner_radius(theme: ThemeTokens) -> gpui_kit::Pixels {
    (theme.radius_panel - px(1.)).max(px(0.))
}

/// Single-layer flat partition containers: These containers allow for the separation of multiple lines or forms by aligning their grids together. No card-packing or card-replacing mechanisms are required.
///
/// @author kongweiguang
pub(crate) fn settings_group(theme: ThemeTokens) -> Div {
    div()
        .w_full()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .bg(theme.content_surface())
        .border_1()
        .border_color(theme.border)
        .rounded(theme.radius_panel)
}

/// The flat grouping structure includes form areas with uniform internal margins, making it suitable for multi-column input/selection grids.
///
/// @author kongweiguang
pub(super) fn settings_group_body(theme: ThemeTokens) -> Div {
    div()
        .w_full()
        .min_w(px(0.))
        .p(theme.metrics.panel_padding)
        .flex()
        .flex_col()
        .gap(theme.metrics.gap * 1.5)
}

/// Standard layout for rows within a group: On the left side, you can choose icons, titles, and
/// brief descriptions. On the right side, you can place switches, buttons, or other control
/// elements. The `divider` symbol serves as a 1-pixel thin line at the top, ensuring that the first
/// row has a consistent border, while the remaining rows are perfectly aligned.
///
/// @author kongweiguang
pub(crate) fn settings_row(
    icon: Option<IconName>,
    label: impl Into<SharedString>,
    description: Option<SharedString>,
    control: impl IntoElement,
    divider: bool,
    theme: ThemeTokens,
) -> Div {
    div()
        .w_full()
        .min_w(px(0.))
        .when(divider, |row| row.border_t_1().border_color(theme.border))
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
                .when_some(icon, |row, icon| {
                    row.child(
                        Icon::new(icon)
                            .size(theme.metrics.icon_size)
                            .text_color(theme.muted)
                            .flex_shrink_0(),
                    )
                })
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
                                .child(label.into()),
                        )
                        .when_some(description, |col, description| {
                            col.child(
                                div()
                                    .text_size(theme.text_xs)
                                    .text_color(theme.muted)
                                    .child(description),
                            )
                        }),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .max_w_full()
                .min_w(px(0.))
                .child(control),
        )
}

/// It consists of standard form field containers with secondary tags, along with optional proximity-based assistance/error reporting functions. These containers can be used uniformly in 1/2/3-column grids.
///
/// @author kongweiguang
pub(super) fn settings_field(
    label: impl Into<SharedString>,
    control: impl IntoElement,
    help: Option<SharedString>,
    theme: ThemeTokens,
) -> Div {
    div()
        .w_full()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .gap_1()
        .child(settings_field_label(label, theme))
        .child(div().w_full().min_w(px(0.)).child(control))
        .when_some(help, |col, help| {
            col.child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(help),
            )
        })
}

/// Standardized layout for displaying folded and unfolded cards, ensuring that high-parameter lists are properly positioned without any confusion.
///
/// @author kongweiguang
pub(super) struct SettingsDisclosureSpec {
    pub(super) button_id: gpui_kit::ElementId,
    pub(super) title: SharedString,
    pub(super) summary: Option<SharedString>,
    pub(super) expanded: bool,
    pub(super) disabled: bool,
}

/// Unified layout for folding and expanding cards (used for advanced parameters, configuration
/// directories, key restoration, etc.): Arrows are positioned on the left side of the title, while
/// the summary of current settings is placed on the right side. After expansion, a 1-pixel thin
/// line connects the text seamlessly with the rest of the content.
///
/// @author kongweiguang
pub(super) fn settings_disclosure(
    spec: SettingsDisclosureSpec,
    on_toggle: impl Fn(&ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
    body: Option<AnyElement>,
    theme: ThemeTokens,
    cx: &gpui_kit::App,
) -> Div {
    let SettingsDisclosureSpec {
        button_id,
        title,
        summary,
        expanded,
        disabled,
    } = spec;
    let inner_radius = settings_group_inner_radius(theme);
    let trigger = Button::new(button_id)
        .compact()
        .custom(settings_ghost_variant(theme, cx))
        .w_full()
        .min_h(theme.metrics.toolbar_height)
        .h_auto()
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.gap)
        .when(expanded, |button| {
            button.rounded_t(inner_radius).rounded_b(px(0.))
        })
        .when(!expanded, |button| button.rounded(inner_radius))
        .accessibility_label(title.clone())
        .disabled(disabled)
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
                        .flex()
                        .items_center()
                        .gap(theme.metrics.gap)
                        .child(
                            Icon::new(if expanded {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .size(theme.metrics.icon_size)
                            .text_color(theme.muted)
                            .flex_shrink_0(),
                        )
                        .child(
                            div()
                                .text_size(theme.text_sm)
                                .font_weight(theme.settings_medium_font_weight())
                                .text_color(theme.foreground)
                                .child(title),
                        ),
                )
                .when_some(summary, |row, summary| {
                    row.child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .text_right()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(summary),
                    )
                }),
        )
        .on_click(on_toggle);

    settings_group(theme)
        .child(trigger)
        .when(expanded, |container| {
            container.when_some(body, |container, body| {
                container.child(
                    div()
                        .w_full()
                        .min_w(px(0.))
                        .border_t_1()
                        .border_color(theme.border)
                        .p(theme.metrics.panel_padding)
                        .child(body),
                )
            })
        })
}

/// The parameter specifications for the compact lateral layout option cards are used to reuse mutually exclusive options such as appearance themes, density, and background patterns.
///
/// @author kongweiguang
pub(super) struct SettingsChoiceTileSpec {
    pub(super) id: &'static str,
    pub(super) icon: Option<IconName>,
    pub(super) label: SharedString,
    pub(super) description: Option<SharedString>,
    pub(super) accessibility_label: SharedString,
    pub(super) selected: bool,
    pub(super) disabled: bool,
}

/// Compact horizontal selection card: The height of the card is determined by the content and
/// semantic margins (no fixed value of 80px/96px is used). When the card is selected,
/// `surface_selected()` is used for highlighting, and a subtle border is applied. Additionally,
/// `focus_ring` on the keyboard is explicitly enabled.
///
/// @author kongweiguang
pub(super) fn settings_choice_tile(
    spec: SettingsChoiceTileSpec,
    theme: ThemeTokens,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
    cx: &gpui_kit::App,
) -> Button {
    let SettingsChoiceTileSpec {
        id,
        icon,
        label,
        description,
        accessibility_label,
        selected,
        disabled,
    } = spec;
    let (border, fg, variant) = settings_choice_style(selected, theme, cx);

    Button::new(id)
        .flex_1()
        .flex_basis(px(0.))
        .min_w(px(0.))
        .h_auto()
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.gap * 1.1)
        .rounded(theme.control_radius)
        .outline()
        .border_1()
        .border_color(border)
        .selected(selected)
        .toggled(selected)
        .accessibility_label(accessibility_label)
        .tab_stop(true)
        .tab_index(0)
        .focus_ring(true)
        .disabled(disabled)
        .on_click(on_click)
        .custom(variant)
        .child(
            div()
                .w_full()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .items_start()
                .gap(px(2.))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(theme.metrics.gap)
                        .child(
                            div()
                                .min_w(px(0.))
                                .flex_1()
                                .flex()
                                .items_center()
                                .gap(theme.metrics.gap / 1.5)
                                .when_some(icon, |row, icon| {
                                    row.child(
                                        Icon::new(icon)
                                            .size(theme.metrics.icon_size)
                                            .text_color(if selected { theme.accent } else { fg })
                                            .flex_shrink_0(),
                                    )
                                })
                                .child(
                                    div()
                                        .min_w(px(0.))
                                        .text_left()
                                        .text_size(theme.text_sm)
                                        .font_weight(if selected {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            theme.settings_medium_font_weight()
                                        })
                                        .text_color(fg)
                                        .child(label),
                                ),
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
                .when_some(description, |col, description| {
                    col.child(
                        div()
                            .w_full()
                            .text_left()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(description),
                    )
                }),
        )
}

/// Controlled status/warning messages within pages (supporting warning, error, or neutral semantics). Replace the custom warning boxes that are scattered across various pages.
///
/// @author kongweiguang
pub(super) fn settings_inline_notice(
    icon: IconName,
    message: impl Into<SharedString>,
    tone: Hsla,
    theme: ThemeTokens,
) -> Div {
    div()
        .w_full()
        .min_w(px(0.))
        .rounded(theme.control_radius)
        .border_1()
        .border_color(tone.opacity(0.24))
        .bg(tone.opacity(0.08))
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.gap)
        .flex()
        .items_start()
        .gap(theme.metrics.gap)
        .child(
            Icon::new(icon)
                .size(theme.metrics.icon_size)
                .text_color(tone)
                .flex_shrink_0(),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .text_size(theme.text_xs)
                .text_color(tone)
                .child(message.into()),
        )
}

/// The field labels on the configuration page are set uniformly, ensuring that the font weight before each control element remains consistent with that of other elements.
///
/// @author kongweiguang
pub(super) fn settings_field_label(label: impl Into<SharedString>, theme: ThemeTokens) -> Div {
    div()
        .w_full()
        .min_w(px(0.))
        .text_size(theme.text_xs)
        .font_weight(theme.settings_medium_font_weight())
        .text_color(theme.field_label)
        .child(label.into())
}

/// The neutral and semantic status icons on the homepage are set uniformly, replacing the repeated rounded-bordering icons found on individual pages.
///
/// @author kongweiguang
pub(super) fn settings_badge(
    label: impl Into<SharedString>,
    tone: Option<Hsla>,
    monospace: bool,
    theme: ThemeTokens,
) -> Div {
    let mut badge = div()
        .px_2()
        .py(px(2.))
        .rounded_full()
        .border_1()
        .text_size(theme.text_xs);
    if let Some(tone) = tone {
        badge = badge
            .border_color(tone.opacity(0.25))
            .bg(tone.opacity(0.1))
            .text_color(tone);
    } else {
        badge = badge
            .border_color(theme.border)
            .bg(theme.muted_surface())
            .text_color(theme.muted);
    }
    if monospace {
        badge = badge.font_family("monospace");
    }
    badge.child(label.into())
}

/// Calculate the uniform filling, border colors, and foreground colors for mutually exclusive options/buttons. This helps prevent redundancy among different modules `opacity(0.45)`, as well as ensuring proper compensation logic is applied.
///
/// @author kongweiguang
pub(super) fn settings_choice_style(
    selected: bool,
    theme: ThemeTokens,
    cx: &gpui_kit::App,
) -> (Hsla, Hsla, ButtonCustomVariant) {
    let (fill, border, hover, active) = if selected {
        (
            theme.surface_selected(),
            theme.accent.opacity(0.45),
            theme.surface_selected(),
            theme.surface_selected(),
        )
    } else {
        (
            theme.muted_surface(),
            theme.border,
            theme.surface_hover(),
            theme.muted_surface(),
        )
    };
    let fg = theme.settings_choice_foreground(selected);
    let variant = ButtonCustomVariant::new(cx)
        .color(settings_choice_variant_fill(fill))
        .foreground(fg)
        .hover(hover)
        .active(active);
    (border, fg, variant)
}

/// The row-level switches within the unified panel grouping have standardized specifications. Optional front icons, description texts, debugging options, and rounded corners at both ends of the panel are also supported.
///
/// @author kongweiguang
pub(super) struct SettingsSwitchRowSpec {
    pub(super) id: SharedString,
    pub(super) row_id: SharedString,
    pub(super) debug_selector: Option<SharedString>,
    pub(super) icon: Option<IconName>,
    pub(super) label: SharedString,
    pub(super) description: Option<SharedString>,
    pub(super) checked: bool,
    pub(super) disabled: bool,
    pub(super) divider: bool,
    pub(super) first: bool,
    pub(super) last: bool,
}

/// Flat grouping for entire row selection: Enables the use of shared callbacks for entire rows,
/// thereby preventing unnecessary notifications. When this option is disabled, row selection events
/// are not registered, avoiding duplicate submissions and misalignment of focus.
///
/// @author kongweiguang
pub(super) fn settings_switch_row(
    spec: SettingsSwitchRowSpec,
    theme: ThemeTokens,
    on_change: impl Fn(bool, &mut Window, &mut gpui_kit::App) + 'static,
) -> Stateful<Div> {
    let SettingsSwitchRowSpec {
        id,
        row_id,
        debug_selector,
        icon,
        label,
        description,
        checked,
        disabled,
        divider,
        first,
        last,
    } = spec;
    let inner_radius = settings_group_inner_radius(theme);
    let switch_label = label.clone();
    let on_change = std::rc::Rc::new(on_change);
    let switch_cb = std::rc::Rc::clone(&on_change);
    let row = div()
        .id(row_id)
        .when_some(debug_selector, |row, sel| {
            row.debug_selector(move || sel.to_string())
        })
        .w_full()
        .min_w(px(0.))
        .min_h(theme.metrics.toolbar_height)
        .when(divider, |row| row.border_t_1().border_color(theme.border))
        .when(first, |row| row.rounded_t(inner_radius))
        .when(last, |row| row.rounded_b(inner_radius))
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.gap * 1.1)
        .flex()
        .items_center()
        .justify_between()
        .gap(theme.metrics.gap)
        .when_some(icon, |row, icon| {
            row.child(
                Icon::new(icon)
                    .size(theme.metrics.icon_size)
                    .text_color(theme.muted)
                    .flex_shrink_0(),
            )
        })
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
                        .whitespace_normal()
                        .text_left()
                        .text_color(theme.foreground)
                        .child(label),
                )
                .when_some(description, |col, description| {
                    col.child(
                        div()
                            .text_size(theme.text_xs)
                            .text_color(theme.muted)
                            .child(description),
                    )
                }),
        )
        .child(
            gpui_kit::component::switch::Switch::new(id)
                .track_size(theme.metrics.icon_size * 2.5, theme.metrics.icon_size * 1.5)
                .checked(checked)
                .disabled(disabled)
                .accessibility_label(switch_label)
                .flex_shrink_0()
                .on_change(move |next, window, cx| {
                    cx.stop_propagation();
                    switch_cb(*next, window, cx);
                }),
        );
    if disabled {
        row
    } else {
        row.hover(move |style| style.bg(theme.surface_hover()))
            .on_click(move |_, window, cx| on_change(!checked, window, cx))
    }
}
