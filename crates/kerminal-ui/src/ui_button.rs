//! The lightweight representation of general tool actions is maintained, while the business status and execution details are still stored in the original view.
//!
//! @author kongweiguang

use gpui_kit::{
    ElementId, SharedString,
    component::{
        Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    prelude::*,
};

/// Only the size and accessible names of the actions are standardized; the original Button is
/// returned to avoid copying events, being busy, or having focus states. The prompts are attached
/// to the object by the caller, and triggers that are unmounted immediately can still use the
/// element lifecycle prompts.
pub(crate) fn icon_button(
    id: impl Into<ElementId>,
    icon: impl Into<Icon>,
    label: impl Into<SharedString>,
) -> Button {
    let icon: Icon = icon.into();
    Button::new(id)
        .small()
        .ghost()
        .icon(icon)
        .flex_shrink_0()
        .accessibility_label(label)
        .tab_stop(true)
}
