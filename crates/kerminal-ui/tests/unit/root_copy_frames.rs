//! Both types of keyboard inputs use the same frame samples. They differ in how the engine and interface projections are rendered, thereby simulating different types of delayed outputs.
//!
//! @author kongweiguang

use kerminal_core::model::{identity::SessionId, sessions::TerminalSize};
use kerminal_terminal::snapshot::{
    RenderSnapshot, TerminalCursor, TerminalCursorShape, TerminalModes, TerminalPalette,
    TerminalRow,
};
use std::sync::Arc;

/// Explicitly create the first visible snapshot, which facilitates modifying only the viewport evidence that is relevant to this test.
pub(super) fn frame(session_id: SessionId, size: TerminalSize) -> RenderSnapshot {
    RenderSnapshot {
        session_id,
        revision: 1,
        size,
        scrollback_offset: 0,
        scroll_origin: 0,
        grid_epoch: 0,
        history_size: 0,
        title: None,
        current_working_directory: None,
        cursor: TerminalCursor {
            row: 0,
            column: 0,
            shape: TerminalCursorShape::Block,
            style_from_terminal: false,
            blink_from_terminal: false,
            blinking: false,
            visible: false,
        },
        cursor_cell: None,
        modes: TerminalModes::default(),
        palette: TerminalPalette::default(),
        rows: Arc::from(Vec::<TerminalRow>::new()),
        dirty_rows: Arc::from(Vec::<u16>::new()),
        selection: None,
        search_matches: Arc::from([]),
        prompt_markers: Default::default(),
    }
}
