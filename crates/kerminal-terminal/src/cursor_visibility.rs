//! Recognizes DEC private cursor visibility (`?25h/l` and RIS) state before and after each input segment.
//!
//! After ordinary input, ConPTY first sends `ESC[?25l`, then the redraw and `ESC[?25h`; the two reads are only a dozen milliseconds apart.
//! Batching only cares whether the end of the segment is visible and whether a new hidden cycle was left. Tracking real transitions distinguishes `show->hide`
//! and repeated hide within the same segment, avoiding repeated waits on continuously hidden output.
//!
//! @author kongweiguang

use vte::{Params, Perform};

use crate::osc_filter::OscInputFilter;

/// Visibility result after processing one segment of input.
///
/// `newly_hidden` is produced only by a real visible->hidden transition and guarantees the segment ends hidden; a repeated `?25l`
/// does not trigger it. Therefore, after a hide timeout releases, `show->hide` within the same segment is still recognized as a new cycle,
/// while pure repeated hide does not restart the wait. `after_visible` is used to determine whether a waiting hide has been closed by
/// show or RIS, releasing immediately.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CursorVisibilityChange {
    pub after_visible: bool,
    pub newly_hidden: bool,
}

/// Keeps the vte state machine and visibility state across chunks; split positions do not affect the result.
///
/// Uses real CSI parsing rather than byte search, so the same text in OSC/DCS/APC strings is not misjudged;
/// an unfinished escape sequence is kept for the next `advance`.
pub struct CursorVisibilityTracker {
    osc_filter: OscInputFilter,
    parser: vte::Parser,
    visible: bool,
}

impl Default for CursorVisibilityTracker {
    /// The terminal shows the cursor by default; the first `?25l` forms a real hide.
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            osc_filter: OscInputFilter::default(),
            parser: vte::Parser::new(),
            visible: true,
        }
    }
}

impl CursorVisibilityTracker {
    /// Isolates overlong OSC before parsing, avoiding the batching tracker bypassing the main engine memory boundary.
    ///
    /// @author kongweiguang
    pub fn advance(&mut self, bytes: &[u8]) -> CursorVisibilityChange {
        let filtered = self.osc_filter.advance(bytes);
        let Self {
            parser, visible, ..
        } = self;
        let mut performer = VisibilityPerformer {
            visible,
            hid: false,
        };
        parser.advance(&mut performer, &filtered);
        CursorVisibilityChange {
            after_visible: *performer.visible,
            newly_hidden: performer.hid && !*performer.visible,
        }
    }
}

/// Only cares about CSI private mode 25 and RIS vte callbacks; other control sequences are normally skipped by the parser.
struct VisibilityPerformer<'a> {
    visible: &'a mut bool,
    hid: bool,
}

impl Perform for VisibilityPerformer<'_> {
    /// `?25` may be written in the same CSI as other private modes; consistent with vte ansi DECSET/DECRST
    /// handling, recognizes 25 per parameter, so `?25;1049h` also correctly closes a hide.
    ///
    /// @author kongweiguang
    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: char) {
        if ignore
            || intermediates.len() != 1
            || intermediates[0] != b'?'
            || !matches!(action, 'h' | 'l')
            || !params.iter().any(|param| param.first() == Some(&25))
        {
            return;
        }
        self.set_visible(action == 'h');
    }

    /// ESC c is RIS; it restores the terminal to default state, in which the cursor is visible.
    ///
    /// RIS during hiding must be recognized as a restore, otherwise an already-closed wait cannot end.
    ///
    /// @author kongweiguang
    fn esc_dispatch(&mut self, intermediates: &[u8], ignore: bool, byte: u8) {
        if !ignore && intermediates.is_empty() && byte == b'c' {
            self.set_visible(true);
        }
    }
}

impl VisibilityPerformer<'_> {
    /// Records real transitions; only the hidden direction counts as a new cycle, and repeated sequences stay idempotent.
    ///
    /// @author kongweiguang
    fn set_visible(&mut self, visible: bool) {
        if *self.visible == visible {
            return;
        }
        if !visible {
            self.hid = true;
        }
        *self.visible = visible;
    }
}
