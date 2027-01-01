//! Local input method boundary of the RDP canvas.
//!
//! @author kongweiguang

use std::ops::Range;

use gpui_kit::{Bounds, Context, EntityInputHandler, Pixels, Point, UTF16Selection, Window};

use super::{RdpKeyboardEncoder, RdpSessionView, command};

impl EntityInputHandler for RdpSessionView {
    /// The remote desktop exposes no queryable local text buffer, avoiding masquerading sensitive desktop content as editor text.
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        None
    }
    /// The platform IME needs a stable empty selection as the candidate window anchor.
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }
    /// Only marks the local preedit state; uncommitted text is never sent to the remote side.
    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.ime_marked.then_some(0..0)
    }
    /// Cancelling preedit only clears local state and generates no remote keystrokes.
    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.ime_marked = false;
    }
    /// Only committed text enters the remote Unicode input stream.
    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let composed = std::mem::take(&mut self.ime_marked);
        let duplicate = self.skip_text.take().is_some_and(|(previous, at)| {
            !composed
                && at.elapsed() <= std::time::Duration::from_millis(150)
                && previous.as_str() == text
        });
        if self.is_connected() && !duplicate {
            for encoded in RdpKeyboardEncoder::encode_ime_text(text) {
                self.send_input(command(encoded), cx);
            }
        }
    }
    /// In-progress composition stays in the platform IME, so the remote side never receives every candidate update.
    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        _: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        self.skip_text = None;
        self.ime_marked = true;
    }
    /// The remote caret position cannot be derived from local text, so the canvas is used as the candidate window anchor.
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(bounds)
    }
    /// Remote content has no local text indices and cannot be guessed from the mouse.
    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}
