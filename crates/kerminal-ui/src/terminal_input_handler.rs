//! The local buttons on the terminal are located at the boundary between the text displayed on the platform. All other input capabilities are handled by the GPUI handler.
//!
//! @author kongweiguang

use std::ops::Range;

use gpui_kit::{
    App, Bounds, ClipboardItem, InputHandler, KeyBinding, NoAction, Pixels, Point,
    TextInputConfiguration, UTF16Selection, Window,
};

pub(crate) const TERMINAL_INPUT_CONTEXT: &str = "KerminalTerminalInput";

/// It focuses on the Tab navigation and root-level copy actions within the terminal canvas,
/// ensuring that terminals always receive Tab, Shift+Tab, and Ctrl+C/Cmd+C actions before the Kit
/// Root does. The search bar and floating buttons, as sibling nodes of the canvas, do not follow
/// this context; they continue to use the normal focus and copy semantics provided by the Kit.
///
/// @author kongweiguang
pub(crate) fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("tab", NoAction, Some(TERMINAL_INPUT_CONTEXT)),
        KeyBinding::new("shift-tab", NoAction, Some(TERMINAL_INPUT_CONTEXT)),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-c", NoAction, Some(TERMINAL_INPUT_CONTEXT)),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-c", NoAction, Some(TERMINAL_INPUT_CONTEXT)),
    ]);
}

/// Determine whether the current key should be skipped, allowing the terminal to handle the Option key as a meta-key instead of being processed by the IME.
///
/// The platform’s decision-making process is made purely based on functions, allowing for
/// independent verification on non-MacOS build machines. In production environments, the decision
/// still relies on GPUI window-based modifications, without relying on application event states
/// that may be queried later than native IMEs.
///
/// @author kongweiguang
fn should_bypass_ime_for_option_as_meta(
    is_macos: bool,
    meta_enabled: bool,
    option_pressed: bool,
) -> bool {
    is_macos && meta_enabled && option_pressed
}

/// Retains all the behaviors of the original input processor. The IME’s priority routing is only disabled when the “Option-as-Meta” condition is met.
///
/// `accepts_text_input` and the focus state are still managed by the inner handler. This prevents
/// the GPUI from mistakenly assuming that the text input has become blurred when holding down the
/// Option key, thereby canceling the ongoing input method combination.
pub(crate) struct TerminalImePreferenceHandler<H> {
    inner: H,
    mac_option_is_meta: bool,
}

impl<H> TerminalImePreferenceHandler<H> {
    /// It serves as the handler for packaging purposes, and ensures that the currently effective “Option-as-Meta” settings remain intact within this panel.
    ///
    /// @author kongweiguang
    pub(crate) const fn new(inner: H, mac_option_is_meta: bool) -> Self {
        Self {
            inner,
            mac_option_is_meta,
        }
    }

    /// Only return the override value to the platform when the setting is enabled and the current key is indeed a “Option” key. Otherwise, continue to delegate the task to the original handler.
    ///
    /// The covering rules are kept within the actually registered wrappers. This ensures that cross-platform tests can verify that the same policies are applied to the production input chains.
    ///
    /// @author kongweiguang
    fn ime_override_for_option(&self, is_macos: bool, option_pressed: bool) -> Option<bool> {
        should_bypass_ime_for_option_as_meta(is_macos, self.mac_option_is_meta, option_pressed)
            .then_some(false)
    }
}

impl<H: InputHandler> InputHandler for TerminalImePreferenceHandler<H> {
    /// Requesting an UTF-16 character set query, maintaining the IME buffer semantics of the original handler.
    ///
    /// @author kongweiguang
    fn selected_text_range(
        &mut self,
        ignore_disabled_input: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<UTF16Selection> {
        self.inner
            .selected_text_range(ignore_disabled_input, window, cx)
    }

    /// Perform a marked range query. The system’s behavior should still be determined by the original handler.
    ///
    /// @author kongweiguang
    fn marked_text_range(&mut self, window: &mut Window, cx: &mut App) -> Option<Range<usize>> {
        self.inner.marked_text_range(window, cx)
    }

    /// Delegate the reading task to the combined buffer, thereby avoiding the need for the wrapping layer to reconstruct or truncate UTF-16 text.
    ///
    /// @author kongweiguang
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<String> {
        self.inner
            .text_for_range(range_utf16, adjusted_range, window, cx)
    }

    /// Commit to the IME. Keep the original text submission and duplicate key detection logic intact.
    ///
    /// @author kongweiguang
    fn replace_text_in_range(
        &mut self,
        replacement_range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.inner
            .replace_text_in_range(replacement_range, text, window, cx);
    }

    /// Please arrange for pre-editing and updates to be performed, so that both the composition buffer and the selected regions remain under the control of the original handler.
    ///
    /// @author kongweiguang
    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.inner.replace_and_mark_text_in_range(
            range_utf16,
            new_text,
            new_selected_range,
            window,
            cx,
        );
    }

    /// Cancel the pre-editing process to avoid leaving any expired marked texts in the packaging layer.
    ///
    /// @author kongweiguang
    fn unmark_text(&mut self, window: &mut Window, cx: &mut App) {
        self.inner.unmark_text(window, cx);
    }

    /// Please use the clipboard function of the platform for input. This will preserve the original bracketed paste behavior used in terminals.
    ///
    /// @author kongweiguang
    fn paste(&mut self, item: ClipboardItem, window: &mut Window, cx: &mut App) {
        self.inner.paste(item, window, cx);
    }

    /// This function allows for querying the position of candidate entries, ensuring that these entries remain located near the current terminal cursor.
    ///
    /// @author kongweiguang
    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Bounds<Pixels>> {
        self.inner.bounds_for_range(range_utf16, window, cx)
    }

    /// Allow tapping on the screen to query text indexes, maintaining the native input positioning strategy of GPUI.
    ///
    /// @author kongweiguang
    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<usize> {
        self.inner.character_index_for_point(point, window, cx)
    }

    /// The system is configured to detect changes in text selection areas. The IME’s selection areas are not mapped to the terminal’s grid-based selection mechanism.
    ///
    /// @author kongweiguang
    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.inner.set_selected_text_range(range_utf16, window, cx);
    }

    /// Delegate the element boundary query task, ensuring that the GPUI maintains its original position relative to the focused text area.
    ///
    /// @author kongweiguang
    fn element_bounds(&mut self, window: &mut Window, cx: &mut App) -> Option<Bounds<Pixels>> {
        self.inner.element_bounds(window, cx)
    }

    /// Requesting the UTF-16 text length query, maintaining the original range of the input method’s visible buffer.
    ///
    /// @author kongweiguang
    fn text_length_utf16(&mut self, window: &mut Window, cx: &mut App) -> Option<usize> {
        self.inner.text_length_utf16(window, cx)
    }

    /// For the terminal canvas, disable the popover that appears when you hold down the accent
    /// character on macOS. This ensures that the movement in direction/Vim is continuous and
    /// repeatable when held down using regular keys. For standard input fields and editors,
    /// continue to use the default policies set by GPUI.
    ///
    /// @author kongweiguang
    fn apple_press_and_hold_enabled(&mut self) -> bool {
        false
    }

    /// Handle the state of text input properly, to avoid switching between different IMEs when the modifier changes.
    ///
    /// @author kongweiguang
    fn accepts_text_input(&mut self, window: &mut Window, cx: &mut App) -> bool {
        self.inner.accepts_text_input(window, cx)
    }

    /// The input method can be set to an editable range, ensuring that the boundaries of platform text accessibility remain unchanged.
    ///
    /// @author kongweiguang
    fn text_input_editable_range(
        &mut self,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Range<usize>> {
        self.inner.text_input_editable_range(window, cx)
    }

    /// In the “Option-as-Meta” mode, it is recommended to use the key handler for button encoding. Other input sources will continue to follow the original IME strategy.
    ///
    /// This feature is only applied when “Option-as-Meta” is enabled in macOS, and the current GPUI
    /// window reports that Alt key is used. This prevents reliance on the timing of modifier key
    /// events sent by the Root process.
    ///
    /// @author kongweiguang
    fn prefers_ime_for_printable_keys(&mut self, window: &mut Window, cx: &mut App) -> bool {
        if let Some(prefers_ime) =
            self.ime_override_for_option(cfg!(target_os = "macos"), window.modifiers().alt)
        {
            prefers_ime
        } else {
            self.inner.prefers_ime_for_printable_keys(window, cx)
        }
    }

    /// Leave the platform’s text-based configuration settings unchanged. Keep the automatic corrections, suggestions, and input behaviors as they are.
    ///
    /// @author kongweiguang
    fn text_input_configuration(
        &mut self,
        window: &mut Window,
        cx: &mut App,
    ) -> TextInputConfiguration {
        self.inner.text_input_configuration(window, cx)
    }
}

#[cfg(test)]
#[path = "../tests/unit/terminal_input_handler.rs"]
mod tests;
