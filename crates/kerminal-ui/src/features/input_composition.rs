//! The selector and command input share the same key boundary, ensuring that text-based actions do not trigger the popover layer simultaneously.
//!
//! @author kongweiguang

use gpui_kit::{
    App, Entity, EntityInputHandler as _, KeyBinding, NoAction, Window,
    component::input::InputState,
};

pub(crate) const PICKER_INPUT_CONTEXT: &str = "KerminalPickerInput";

/// Kit's Popover combines both Enter and Space keys into a single “Confirm” action. The text
/// displayed in the selector provides more detailed context, with only the parent-level
/// confirmation actions being disabled. This allows for the retention of the Enter key’s
/// functionality for deeper input operations, along with the usual spacebar-based text input
/// options.
pub(crate) fn init(cx: &mut App) {
    cx.bind_keys(picker_input_bindings());
}

/// Return to the scope bindings held by the application. The test will directly proceed through the actual Keymap sorting process, thereby avoiding the need to verify only the custom-written branches.
fn picker_input_bindings() -> [KeyBinding; 2] {
    [
        KeyBinding::new("enter", NoAction, Some(PICKER_INPUT_CONTEXT)),
        KeyBinding::new("space", NoAction, Some(PICKER_INPUT_CONTEXT)),
    ]
}

/// It must be called before the Input’s Escape action: Kit will first clear the combination and
/// then propagate it to the parent level. As a result, when the parent level checks later, it
/// becomes impossible to distinguish between “canceling the combination” and “closing the popover”.
/// The button is only consumed when there is actually a combination.
pub(crate) fn cancel_input_composition(
    input: &Entity<InputState>,
    window: &mut Window,
    cx: &mut App,
) {
    if input.read(cx).is_composing() {
        input.update(cx, |input, cx| input.unmark_text(window, cx));
        window.prevent_default();
        cx.stop_propagation();
    }
}

#[cfg(test)]
#[path = "../../tests/unit/input_composition.rs"]
mod tests;
