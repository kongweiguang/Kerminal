//! It only combines shared geometries and hierarchies together, without taking over control of business state, scrolling containers, or handling events.
//!
//! @author kongweiguang

use gpui_kit::{Div, SharedString, assets::IconName, component::Icon, div, prelude::*, px};

use crate::theme::ThemeTokens;

/// The panel header retains the natural height of the content. Long titles or multi-line text can still be displayed fully. The action slots are also kept expanded by the caller.
pub(crate) fn panel_header(theme: ThemeTokens) -> Div {
    div()
        .flex()
        .items_center()
        .min_w_0()
        .flex_shrink_0()
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.gap / 2.)
        .gap(theme.metrics.gap)
        .border_b_1()
        .border_color(theme.border)
        .text_size(theme.text_sm)
        .text_color(theme.foreground)
}

/// The text content only provides consistent margin settings. The minimum size allows the parent element to shrink slightly. Scroll bars and draft versions are still maintained within their respective modules.
pub(crate) fn panel_content(theme: ThemeTokens) -> Div {
    div()
        .flex()
        .flex_col()
        .min_w_0()
        .min_h_0()
        .p(theme.metrics.panel_padding)
        .gap(theme.metrics.gap)
        .text_size(theme.text_body)
        .text_color(theme.foreground)
}

/// The compact segmented tab slots shared by all right rails follow a concentric rounded corner
/// design (outer `control_radius` + `2px` optical inner distance + inner `radius_sm`). No static
/// shadows are added to prevent confusion between tools in different right rails. `.primary()` or
/// individually assembled rounded corners are not used.
///
/// @author kongweiguang
pub(crate) fn segmented_tab_bar(theme: ThemeTokens) -> Div {
    div()
        .flex()
        .items_center()
        .min_w_0()
        .flex_shrink_0()
        .p(px(2.))
        .gap(px(2.))
        .rounded(theme.control_radius)
        .bg(theme.secondary)
}

/// It represents a unified structured empty state/non-matching/error state container when there is
/// no data in the panel. The caller can add individual recovery actions as needed. It is only used
/// for the text area where no snapshot is available. Inserting or crowding the layout above the
/// existing data list is prohibited.
///
/// @author kongweiguang
pub(crate) fn panel_empty_state(
    theme: ThemeTokens,
    icon: IconName,
    title: SharedString,
    detail: Option<SharedString>,
) -> Div {
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(theme.metrics.gap)
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.section_gap)
        .text_center()
        .child(
            Icon::new(icon)
                .size(theme.metrics.icon_size)
                .text_color(theme.muted),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .text_size(theme.text_sm)
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(title),
        )
        .when_some(detail, |this, detail| {
            this.child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_size(theme.text_xs)
                    .text_color(theme.muted)
                    .child(detail),
            )
        })
}

/// Form actions are arranged from cancel to submit. When the window is narrow and text is enlarged, line breaking is allowed. The entry point is not hidden due to cropping.
pub(crate) fn dialog_actions(theme: ThemeTokens) -> Div {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_end()
        .min_w_0()
        .flex_shrink_0()
        .gap(theme.metrics.gap)
}

#[cfg(test)]
#[path = "../tests/unit/ui_surface.rs"]
mod tests;
