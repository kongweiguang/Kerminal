//! The title bar uses shared dividing lines to avoid having different heights for the same level of elements.
//!
//! @author kongweiguang

use gpui_kit::{AnyElement, Hsla, IntoElement, Styled, div, px, rems};

/// The separator line only occupies a fixed narrow space; its height adjusts accordingly to the font size of the interface. The width remains unchanged, and the state does not affect the adjacent hit areas.
pub(crate) fn navigation_separator(color: Hsla) -> AnyElement {
    div()
        .w(px(1.))
        .h(rems(1.125))
        .flex_none()
        .bg(color)
        .into_any_element()
}
