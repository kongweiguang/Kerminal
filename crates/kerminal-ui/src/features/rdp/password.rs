//! One-time authentication input: the window only holds a bounded, zeroizable password buffer.
//!
//! @author kongweiguang

use std::ops::Range;

use gpui_kit::base::TestSupportExt as _;
use gpui_kit::{
    Bounds, Context, ElementInputHandler, EntityInputHandler, EventEmitter, FocusHandle,
    IntoElement, KeyDownEvent, Pixels, Point, Render, UTF16Selection, Window, canvas,
    component::ActiveTheme as _, div, prelude::*, rems,
};
use zeroize::{Zeroize, Zeroizing};

const MAX_PASSWORD_BYTES: usize = 4096;

#[cfg(test)]
#[path = "../../../tests/unit/rdp_password.rs"]
mod tests;

/// An explicit submit event lets the parent view reuse the button's retry flow without holding the session inside the input control.
#[derive(Clone, Copy)]
pub(super) struct RdpPasswordSubmit;

impl EventEmitter<RdpPasswordSubmit> for RdpPasswordInput {}

/// Avoids generic input components that keep undo history or non-zeroized string copies.
pub(super) struct RdpPasswordInput {
    bytes: Zeroizing<Vec<u8>>,
    focus: FocusHandle,
    marked: bool,
}

impl RdpPasswordInput {
    /// Allocates enough space once, so growing the password never frees the old allocation directly.
    pub(super) fn new(cx: &mut Context<Self>) -> Self {
        Self {
            bytes: Zeroizing::new(Vec::with_capacity(MAX_PASSWORD_BYTES)),
            focus: cx.focus_handle().tab_stop(true),
            marked: false,
        }
    }

    /// Overwrites every byte in the buffer before clearing; cancel and close never retain the previous password.
    pub(super) fn clear(&mut self) {
        self.bytes.as_mut_slice().zeroize();
        self.bytes.clear();
        self.marked = false;
    }

    /// Transfers the unique allocation into the zeroizing string; empty input means continue using the saved credential.
    pub(super) fn take(&mut self) -> Option<Zeroizing<String>> {
        self.marked = false;
        if self.bytes.is_empty() {
            return None;
        }
        let bytes = std::mem::replace(&mut *self.bytes, Vec::with_capacity(MAX_PASSWORD_BYTES));
        match String::from_utf8(bytes) {
            Ok(text) => Some(Zeroizing::new(text)),
            Err(error) => {
                let mut bytes = error.into_bytes();
                bytes.zeroize();
                None
            }
        }
    }

    /// Paste truncates per UTF-8 character and filters control characters, avoiding extra plaintext strings or exceeding preallocated capacity.
    fn paste(&mut self, text: &str) {
        self.marked = false;
        for ch in text.chars().filter(|ch| !ch.is_control()) {
            if self.bytes.len() + ch.len_utf8() > MAX_PASSWORD_BYTES {
                break;
            }
            let mut buffer = [0; 4];
            self.bytes
                .extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
            buffer.zeroize();
        }
    }

    /// When deleting the trailing complete UTF-8 character, its bytes are overwritten first so truncation leaves no plaintext residue.
    fn backspace(&mut self) {
        let Some(index) = std::str::from_utf8(&self.bytes)
            .ok()
            .and_then(|s| s.char_indices().last().map(|(i, _)| i))
        else {
            return;
        };
        self.bytes[index..].zeroize();
        self.bytes.truncate(index);
    }
}

impl Render for RdpPasswordInput {
    /// Mask, placeholder, and focus use different theme states; the IME only takes effect while the password control has focus.
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = std::str::from_utf8(&self.bytes).map_or(0, |s| s.chars().count());
        let label = if count == 0 {
            crate::locale::text("一次性密码", "One-time password").to_string()
        } else {
            "•".repeat(count)
        };
        let focus = self.focus.clone();
        let entity = cx.entity().clone();
        let painter = canvas(
            |_, _, _| (),
            move |bounds, (), window, app| {
                window.handle_input(&focus, ElementInputHandler::new(bounds, entity), app);
            },
        )
        .absolute()
        .inset_0();
        div()
            .id("rdp-password-input")
            .test_support()
            .role(gpui_kit::Role::PasswordInput)
            .aria_label(crate::locale::text("一次性密码", "One-time password"))
            .key_context("KerminalTextInput")
            .track_focus(&self.focus)
            .relative()
            .w_full()
            .min_w_0()
            .h(rems(2.0))
            .flex()
            .items_center()
            .px_2()
            .rounded_sm()
            .border_1()
            .border_color(if self.focus.is_focused(window) {
                cx.theme().ring
            } else {
                cx.theme().border
            })
            .text_color(if count == 0 {
                cx.theme().muted_foreground
            } else {
                cx.theme().foreground
            })
            .child(label)
            .child(painter)
            .on_mouse_down(
                gpui_kit::MouseButton::Left,
                cx.listener(|input, _, window, cx| {
                    window.focus(&input.focus, cx);
                    cx.stop_propagation();
                }),
            )
            .on_key_down(cx.listener(|input, event: &KeyDownEvent, _, cx| {
                let key = event.keystroke.key.as_str();
                if key.eq_ignore_ascii_case("backspace") {
                    input.backspace();
                    cx.notify();
                    cx.stop_propagation();
                } else if key.eq_ignore_ascii_case("escape") {
                    input.clear();
                    cx.notify();
                    cx.stop_propagation();
                } else if key.eq_ignore_ascii_case("enter") {
                    cx.emit(RdpPasswordSubmit);
                    cx.stop_propagation();
                } else if key.eq_ignore_ascii_case("v")
                    && (event.keystroke.modifiers.control || event.keystroke.modifiers.platform)
                {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        let text = Zeroizing::new(text);
                        input.paste(&text);
                        cx.notify();
                    }
                    cx.stop_propagation();
                }
            }))
    }
}

impl EntityInputHandler for RdpPasswordInput {
    /// Neither the password body nor cached copies are exported to the platform.
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        None
    }
    /// Input always appends at the end; only positions are reported here, never secret content.
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let end = std::str::from_utf8(&self.bytes).map_or(0, |s| s.encode_utf16().count());
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }
    /// In-progress composition never enters the buffer; only the final commit may be used.
    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked.then_some(0..0)
    }
    /// Platform composition cancellation generates no password characters.
    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.marked = false;
    }
    /// Only bounded UTF-8 text is accepted; no implicit copies beyond preallocated capacity are triggered.
    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked = false;
        if self.bytes.len().saturating_add(text.len()) <= MAX_PASSWORD_BYTES
            && !text.chars().any(char::is_control)
        {
            self.bytes.extend_from_slice(text.as_bytes());
            cx.notify();
        }
    }
    /// IME candidates are never cached; the platform's final commit is awaited.
    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        _: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        self.marked = true;
    }
    /// The control bounds are used as the IME candidate anchor without exposing password character positions.
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(bounds)
    }
    /// This control only supports appending at the end and provides no password index hit-testing.
    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}
