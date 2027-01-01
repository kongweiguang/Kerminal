//! The host editor supports sharing dimensions and responsive fields. By focusing on scaling and narrow window rules, it’s possible to avoid the need for separate fixes for each protocol, thereby saving time and effort.
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, App, Bounds, Context, FocusHandle, IntoElement, Pixels, RenderOnce, ScrollHandle,
    SharedString, Size, Subscription, Window, div, point, prelude::*, px, rems, size,
};

use crate::theme::ThemeTokens;

const EDITOR_WIDTH_REM: f32 = 54.0;
// At a default window size of 1280×800, regular partitions can be fully displayed, with enough space left at the bottom of the remarks box and along the sides. For smaller windows, the viewport mechanism is used to constrain the window’s size and prevent it from scrolling vertically.
const EDITOR_HEIGHT_REM: f32 = 42.0;
const COMPACT_WINDOW_WIDTH_REM: f32 = 54.0;
const STACKED_FIELD_WINDOW_WIDTH_REM: f32 = 36.0;

/// Eight characters are reserved for labels, to prevent Chinese-label text like “Default Directory (optional)” from breaking across multiple lines in fixed-width columns.
pub(super) const FORM_FIELD_LABEL_WIDTH_REM: f32 = 8.0;
/// The control columns, sidebar columns, label columns, and validation fields together determine the width of the pop-up window. Single-line and multi-line fields share the right-side margin.
pub(super) const FORM_FIELD_CONTROL_MAX_WIDTH_REM: f32 = 30.0;
/// Spacing between labels and controls. This value is used for the reminder cards, ensuring that both the right edge of the text and the right edge of the input fields lie on the same line.
pub(super) const FORM_FIELD_GAP_REM: f32 = 0.75;

/// The maximum width of a form row is determined by the label spacing, padding, and the maximum size of controls. Non-field elements share the same ending line based on these parameters.
pub(super) fn form_field_row_max_width_rems() -> f32 {
    FORM_FIELD_LABEL_WIDTH_REM + FORM_FIELD_GAP_REM + FORM_FIELD_CONTROL_MAX_WIDTH_REM
}

/// The margin and pop-up windows scale proportionally with the parent element. When the window is small, the text content is adjusted so that the footer remains within the visible range.
pub(crate) fn host_editor_size(window: &Window) -> Size<Pixels> {
    host_editor_dimensions(window.viewport_size(), window.rem_size())
}

/// The size of the pop-up window is constrained by the upper limit of the same group. When switching between different partitions, the outer border remains fixed. For long forms, any overflowing content is handled by the text scrolling mechanism.
fn host_editor_dimensions(viewport: Size<Pixels>, base: Pixels) -> Size<Pixels> {
    size(
        (viewport.width - base * 2.0)
            .max(px(0.0))
            .min(base * EDITOR_WIDTH_REM),
        (viewport.height - base * 2.0)
            .max(px(0.0))
            .min(base * EDITOR_HEIGHT_REM),
    )
}

#[cfg(test)]
#[path = "../../../tests/unit/connections_layout.rs"]
mod tests;

/// The form’s layout is determined based on the available window size and the desired zoom level. This ensures that fields are not compressed when used with large fonts, as would be the case if the decision is made solely based on the physical width of the interface.
pub(super) fn compact_editor(window: &Window) -> bool {
    window.viewport_size().width < window.rem_size() * COMPACT_WINDOW_WIDTH_REM
}

/// The field value is rendered in a retained manner, with the direction of the label determined solely by the window. The input entities remain owned by the original editor.
#[derive(IntoElement)]
pub(super) struct EditorField {
    label: SharedString,
    input: AnyElement,
    theme: ThemeTokens,
    multiline: bool,
    reveal: Option<(ScrollHandle, SharedString)>,
}

impl EditorField {
    /// Tags and controls are grouped together in the layout, allowing different protocols to reuse the same alignment axes and narrow window degradation rules.
    pub(super) fn new(
        label: impl Into<SharedString>,
        input: impl IntoElement,
        theme: ThemeTokens,
        multiline: bool,
    ) -> Self {
        Self {
            label: label.into(),
            input: input.into_any_element(),
            theme,
            multiline,
            reveal: None,
        }
    }

    /// Each row has its own focus range. This ensures that when the cursor moves to fields located outside the screen, only the text within those fields will be scrolled.
    /// @author kongweiguang
    pub(super) fn reveal_in(
        mut self,
        scroll: ScrollHandle,
        identity: impl Into<SharedString>,
    ) -> Self {
        self.reveal = Some((scroll, identity.into()));
        self
    }
}

impl RenderOnce for EditorField {
    /// Even after freeing up space in the sidebar, the horizontal labels are still retained. Fields are only stacked when there isn’t enough space to display both the address and port simultaneously.
    fn render(self, window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let compact = compact_editor(window);
        let stacked =
            window.viewport_size().width < window.rem_size() * STACKED_FIELD_WINDOW_WIDTH_REM;
        let label = div()
            .text_sm()
            .text_color(self.theme.muted)
            .when(!stacked, |label| {
                label.w(rems(FORM_FIELD_LABEL_WIDTH_REM)).flex_shrink_0()
            })
            .when(!stacked && self.multiline, |label| label.pt_2())
            .child(self.label);
        let content = div()
            .flex_1()
            .min_w_0()
            .when(!compact, |content| {
                content.max_w(rems(FORM_FIELD_CONTROL_MAX_WIDTH_REM))
            })
            .child(self.input);
        let row = div()
            .w_full()
            .min_w_0()
            .flex()
            .when(stacked, |row| row.flex_col().items_stretch().gap_1())
            .when(!stacked, |row| {
                row.gap(rems(FORM_FIELD_GAP_REM)).min_h(rems(2.25))
            })
            .when(!stacked && self.multiline, |row| row.items_start())
            .when(!stacked && !self.multiline, |row| row.items_center())
            .child(label)
            .child(content);
        match self.reveal {
            Some((scroll, identity)) => {
                EditorFocusReveal::new(row, scroll, identity).into_any_element()
            }
            None => row.into_any_element(),
        }
    }
}

/// Use the same focus-range mechanism to enclose buttons that do not have labels. For example, buttons related to transmission switches and serial port devices should be enclosed in this manner.
/// @author kongweiguang
#[derive(IntoElement)]
pub(super) struct EditorFocusReveal {
    content: AnyElement,
    scroll: ScrollHandle,
    identity: SharedString,
    debug_selector: Option<SharedString>,
}

impl EditorFocusReveal {
    /// Explicitly receive the handle of the text scrolling and maintain a stable identity, avoiding cross-editor reuse of focus subscriptions.
    /// @author kongweiguang
    pub(super) fn new(
        content: impl IntoElement,
        scroll: ScrollHandle,
        identity: impl Into<SharedString>,
    ) -> Self {
        Self {
            content: content.into_any_element(),
            scroll,
            identity: identity.into(),
            debug_selector: None,
        }
    }

    /// Provide stable and observable row identifiers. No separate state interfaces are required for testing purposes in the production architecture.
    /// @author kongweiguang
    pub(super) fn debug_selector(mut self, selector: impl Into<SharedString>) -> Self {
        self.debug_selector = Some(selector.into());
        self
    }
}

/// The editor's scope explicitly carries the text handle, and the field key is further supplemented with protocol items or a stable identity for redirection.
/// @author kongweiguang
#[derive(Clone)]
pub(super) struct EditorFieldScope {
    scroll: ScrollHandle,
    prefix: SharedString,
}

impl EditorFieldScope {
    /// Each editor instance uses a unique prefix, ensuring that the keyed focus state is not reused across different windows or proxies.
    /// @author kongweiguang
    pub(super) fn new(scroll: ScrollHandle, prefix: impl Into<SharedString>) -> Self {
        Self {
            scroll,
            prefix: prefix.into(),
        }
    }

    /// The “label” element is used solely for distinguishing between rows within the same scope. For repeated controls, the caller needs to provide a unique identifier as an additional scope parameter.
    /// @author kongweiguang
    pub(super) fn identity(&self, field: impl AsRef<str>) -> SharedString {
        format!("{}:{}", self.prefix, field.as_ref()).into()
    }

    /// Non-label controls can also maintain the same focus state. Button clusters, due to their independent identity, can be treated as part of a scrollable area.
    /// @author kongweiguang
    pub(super) fn wrap(
        &self,
        identity: impl AsRef<str>,
        content: impl IntoElement,
    ) -> EditorFocusReveal {
        EditorFocusReveal::new(content, self.scroll.clone(), self.identity(identity))
    }

    /// Assign a stable key to each form control row, along with the same text scroll handle.
    /// @author kongweiguang
    pub(super) fn scroll(&self) -> ScrollHandle {
        self.scroll.clone()
    }
}

impl RenderOnce for EditorFocusReveal {
    /// The keyed state uses the accompanying identity for reuse; only when the focus row exceeds the main text viewport, the actual bounds are used for minimal scrolling.
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state = window.use_keyed_state(self.identity, cx, |window, cx| {
            FieldRevealState::new(self.scroll, window, cx)
        });
        let focus_handle = state.read(cx).focus_handle.clone();
        let measured = state.clone();
        div()
            .track_focus(&focus_handle)
            .when_some(self.debug_selector, |row, selector| {
                row.debug_selector(move || selector.to_string())
            })
            .on_children_prepainted(move |children, _, cx| {
                if let Some(bounds) = children.first().copied() {
                    measured.update(cx, |state, _| state.bounds = Some(bounds));
                }
            })
            .child(self.content)
    }
}

/// Single-row subscriptions only record the bounds of the corresponding rows, eliminating the need to manually enter entities one by one to maintain duplicate lifecycle information and control lists.
/// @author kongweiguang
struct FieldRevealState {
    focus_handle: FocusHandle,
    scroll: ScrollHandle,
    bounds: Option<Bounds<Pixels>>,
    _focus_subscription: Subscription,
}

impl FieldRevealState {
    /// Skip the first frame if the bounds values are invalid before measurement begins. For subsequent frame updates, the actual row position from the most recent frame will be used.
    /// @author kongweiguang
    fn new(scroll: ScrollHandle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle().tab_stop(false);
        let subscription = cx.on_focus_in(&focus_handle, window, |state, window, _| {
            state.reveal_focused_row(window);
        });
        Self {
            focus_handle,
            scroll,
            bounds: None,
            _focus_subscription: subscription,
        }
    }

    /// The current visible position is retained. When the position exceeds the boundaries, the
    /// minimum movement distance is applied. Fields that are too high are aligned to the top of the
    /// screen, and the offset is always limited. The focus callback is triggered during the drawing
    /// process. Only when the offset actually changes will the refresh action be postponed to the
    /// next frame.
    /// @author kongweiguang
    fn reveal_focused_row(&mut self, window: &mut Window) {
        let Some(row) = self.bounds else { return };
        let viewport = self.scroll.bounds();
        if viewport.size.width <= px(0.) || viewport.size.height <= px(0.) {
            return;
        }
        let too_tall = row.size.height > viewport.size.height;
        let delta = if too_tall || row.top() < viewport.top() {
            viewport.top() - row.top()
        } else if row.bottom() > viewport.bottom() {
            viewport.bottom() - row.bottom()
        } else {
            return;
        };
        let offset = self.scroll.offset();
        let next_y = (offset.y + delta)
            .max(-self.scroll.max_offset().y)
            .min(px(0.));
        if next_y != offset.y {
            self.scroll.set_offset(point(offset.x, next_y));
            window.on_next_frame(|window, _| window.refresh());
        }
    }
}
