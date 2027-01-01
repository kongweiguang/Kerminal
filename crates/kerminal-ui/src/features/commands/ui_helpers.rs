//! Semantic constants, dropdown options, and lightweight surface builders that are shared among commands, segments, workflows, and history views.
//!
//! All colors, rounded corners, font sizes, and spacing are derived from `ThemeTokens` and
//! `UiMetrics`. Once `primitives::FormBuilder` / `ConfirmHost` / `VirtualCollectionView` are ready,
//! they can be smoothly replaced without any issues.
//!
//! @author kongweiguang

use gpui_kit::{
    Div, ElementId, FontWeight, IntoElement, Pixels, SharedString, Stateful,
    component::searchable_list::SearchableListItem, div, prelude::*, px,
};

use crate::theme::ThemeTokens;

/// The names, semantics, and dimensions of pop-ups and panels are defined using constants. This allows for centralized management of those budgets that are not derived from `UiMetrics`.
pub(super) const HEADER_TARGET_MAX_WIDTH_COMPACT: Pixels = px(150.);
pub(super) const HEADER_TARGET_MAX_WIDTH_WIDE: Pixels = px(340.);
pub(super) const COMPOSER_ACTION_WIDTH: Pixels = px(88.);
pub(super) const SNIPPET_RUN_DIALOG_WIDTH: Pixels = px(480.);
pub(super) const SNIPPET_RUN_PREVIEW_MAX_HEIGHT: Pixels = px(160.);
pub(super) const SNIPPET_PREVIEW_MAX_HEIGHT: Pixels = px(180.);
pub(super) const SNIPPET_PREVIEW_SCROLL_MAX_HEIGHT: Pixels = px(96.);
pub(super) const SNIPPET_IMPORT_LIST_MAX_HEIGHT: Pixels = px(288.);
pub(super) const SNIPPET_EDITOR_COMMAND_HEIGHT: Pixels = px(128.);
pub(super) const SNIPPET_EDITOR_META_WIDTH_COMPACT: Pixels = px(144.);
pub(super) const SNIPPET_EDITOR_META_WIDTH_WIDE: Pixels = px(180.);
pub(super) const SNIPPET_DIALOG_FIELD_MIN_WIDTH: Pixels = px(220.);
pub(super) const SNIPPET_ADVANCED_FIELD_MIN_WIDTH: Pixels = px(180.);
pub(super) const SNIPPET_ADVANCED_WIDE_MIN_WIDTH: Pixels = px(250.);
pub(super) const SNIPPET_ADVANCED_WIDE_MAX_WIDTH: Pixels = px(310.);
pub(super) const WORKFLOW_STEP_EDITOR_HEIGHT: Pixels = px(120.);
pub(super) const WORKFLOW_LIST_WIDTH: Pixels = px(260.);
pub(super) const WORKFLOW_PREVIEW_MAX_HEIGHT: Pixels = px(200.);
pub(super) const STATUS_DOT_SIZE: Pixels = px(6.);
pub(super) const POPUP_OFFSET_Y: Pixels = px(6.);
pub(super) const SEGMENT_INSET: Pixels = px(4.);

/// Unifies the Select option, which combines localized titles with strongly typed domain enumeration values, thereby eliminating the need for duplicate `SearchableListItem` packaging types.
///
/// @author kongweiguang
#[derive(Clone)]
pub(in crate::features) struct LabeledOption<T: Clone + PartialEq + 'static> {
    value: T,
    label: SharedString,
}

impl<T: Clone + PartialEq + 'static> LabeledOption<T> {
    /// Construct stable domain values and localized display texts. It is recommended to choose the callback method, so that the interface text will not be re parsed from the backend data.
    ///
    /// @author kongweiguang
    pub(in crate::features) fn new(value: T, label: SharedString) -> Self {
        Self { value, label }
    }
}

impl<T: Clone + PartialEq + 'static> SearchableListItem for LabeledOption<T> {
    type Value = T;

    /// The title clearly indicates the meaning of each option, allowing it to be used together with dropdown lists and other auxiliary technologies.
    ///
    /// @author kongweiguang
    fn title(&self) -> SharedString {
        self.label.clone()
    }

    /// Return a strongly typed domain value, ensuring that cross-language switching does not affect the selected state.
    ///
    /// @author kongweiguang
    fn value(&self) -> &Self::Value {
        &self.value
    }
}

/// Determines the semantic color tone of the command and segment status bar. It prevents any custom stroke or background colors from appearing randomly across different views.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum NoticeTone {
    Warning,
    Error,
}

/// A uniform format for field labels, ensuring that `design.md` is aligned with `text_xs` and `field_label`.
///
/// @author kongweiguang
pub(super) fn command_field_label(theme: ThemeTokens, label: impl Into<SharedString>) -> Div {
    div()
        .text_size(theme.text_xs)
        .text_color(theme.field_label)
        .child(label.into())
}

/// A unified vertical layout of "labels + input controls" eliminates the repetition of `field_label` in `snippet_dialog` and `snippet_advanced`.
///
/// @author kongweiguang
pub(super) fn command_labeled_control(
    label: SharedString,
    input: impl IntoElement,
    theme: ThemeTokens,
    compact_layout: bool,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(theme.metrics.gap / 2.)
        .child(
            command_field_label(theme, label).when(compact_layout, |label| {
                label.font_weight(FontWeight::NORMAL)
            }),
        )
        .child(input)
}

/// The code preview container is designed to maintain high-quality color rendering and consistent font sizes, ensuring that text readability remains intact even when displayed within transparent windows. This helps to prevent a decrease in text contrast due to the transparency of these windows.
///
/// @author kongweiguang
pub(super) fn command_code_box(
    id: impl Into<ElementId>,
    theme: ThemeTokens,
    mono_font: SharedString,
    max_height: Pixels,
) -> Stateful<Div> {
    div()
        .id(id)
        .w_full()
        .min_w_0()
        .max_h(max_height)
        .overflow_y_scroll()
        .rounded(theme.radius_sm)
        .bg(theme.code_surface())
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.gap)
        .font_family(mono_font)
        .text_size(theme.text_xs)
        .text_color(theme.foreground)
}

/// The title bar of the pop-up window has a unified layout. The `dialog_padding` and `panel_padding` elements are aligned accordingly.
///
/// @author kongweiguang
pub(super) fn command_dialog_header(
    id: impl Into<ElementId>,
    theme: ThemeTokens,
    title: impl Into<SharedString>,
) -> Stateful<Div> {
    div()
        .id(id)
        .w_full()
        .flex()
        .items_center()
        .gap(theme.metrics.gap)
        .px(theme.metrics.dialog_padding)
        .py(theme.metrics.panel_padding)
        .border_b_1()
        .border_color(theme.border)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(theme.text_heading)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(title.into()),
        )
}

/// The bottom action bar in unified pop-ups has a standardized design; the internal button rows directly use `ui_surface::dialog_actions` for identification.
///
/// @author kongweiguang
pub(super) fn command_dialog_footer(
    id: impl Into<ElementId>,
    theme: ThemeTokens,
    actions: impl IntoElement,
) -> Stateful<Div> {
    div()
        .id(id)
        .w_full()
        .px(theme.metrics.dialog_padding)
        .py(theme.metrics.panel_padding)
        .border_t_1()
        .border_color(theme.border)
        .bg(theme.materials.chrome)
        .child(actions)
}

/// A unified semantic prompt bar framework is provided; callers can simply click the retry or confirm button, without the need to redraw the outer border style.
///
/// @author kongweiguang
pub(super) fn command_notice_bar(
    id: impl Into<ElementId>,
    theme: ThemeTokens,
    tone: NoticeTone,
    message: impl Into<SharedString>,
) -> Stateful<Div> {
    let (border_color, bg_color, text_color) = match tone {
        NoticeTone::Warning => (
            theme.warning.opacity(0.45),
            theme.warning.opacity(0.08),
            theme.warning,
        ),
        NoticeTone::Error => (
            theme.error.opacity(0.45),
            theme.error.opacity(0.08),
            theme.error,
        ),
    };
    div()
        .id(id)
        .w_full()
        .min_w_0()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(theme.metrics.gap)
        .rounded(theme.control_radius)
        .border_1()
        .border_color(border_color)
        .bg(bg_color)
        .px(theme.metrics.panel_padding)
        .py(theme.metrics.gap)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(theme.text_xs)
                .text_color(text_color)
                .child(message.into()),
        )
}

/// A unified small dot status indicator, replacing the repeated handwritten notation `px(6.)` used as circular nodes throughout the interface.
///
/// @author kongweiguang
pub(super) fn status_dot(color: gpui_kit::Hsla) -> Div {
    div()
        .w(STATUS_DOT_SIZE)
        .h(STATUS_DOT_SIZE)
        .rounded_full()
        .bg(color)
        .flex_shrink_0()
}
