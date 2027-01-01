//! Render-snapshot-only Vi copy state machine; scrolling and clipboard operations are performed by the caller.
//!
//! @author kongweiguang

use std::sync::Arc;

use kerminal_domain::identity::SessionId;

use crate::snapshot::{
    RenderSnapshot, TerminalPoint, TerminalRowWitness, TerminalSelection, TerminalSelectionKind,
};

mod word;
use word::{PendingWord, visible_cells};

/// Binds to no UI keyboard type; the caller converts actual keys into protocol values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CopyModeKey {
    Character(char),
    Control(char),
    Left,
    Right,
    Up,
    Down,
    Enter,
    Escape,
}

/// Selection type is independent of internal terminal state; switching re-fixes the current cursor as the anchor.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CopyModeSelectionMode {
    #[default]
    None,
    Character,
    Line,
    Block,
}

/// Main external effect of one key press; after scrolling the caller can sync the current selection via `selection()`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CopyModeAction {
    None,
    MoveCursor,
    ScrollTo(usize),
    UpdateSelection(Option<TerminalSelection>),
    CopyAndExit(TerminalSelection),
    Exit,
}

/// Exit reason lets the host distinguish user cancellation from invalidation evidence, and explain the latter to the user.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CopyModeExitReason {
    User,
    GridChanged,
    ContentChanged,
    UnverifiedPosition,
}

/// Cursor and anchor are bound to the same grid epoch and line evidence; ordinary scroll-up translates by origin, and overwrite or trim exits.
pub struct CopyModeState {
    session_id: SessionId,
    cursor: TerminalPoint,
    cursor_witness: Option<Arc<TerminalRowWitness>>,
    anchor: Option<TerminalPoint>,
    anchor_witness: Option<Arc<TerminalRowWitness>>,
    mode: CopyModeSelectionMode,
    grid_epoch: u64,
    scroll_origin: u64,
    pending_word: Option<PendingWord>,
    exit_reason: Option<CopyModeExitReason>,
    active: bool,
}

impl CopyModeState {
    /// Starts from the visible cursor position in the snapshot, without reading the grid or changing the user viewport.
    ///
    /// @author kongweiguang
    pub fn new(snapshot: &RenderSnapshot) -> Self {
        let cursor = TerminalPoint {
            line: i64::from(snapshot.cursor.row)
                - snapshot.scrollback_offset.min(i64::MAX as usize) as i64,
            column: snapshot
                .cursor
                .column
                .min(snapshot.size.columns().saturating_sub(1)),
        };
        Self {
            session_id: snapshot.session_id.clone(),
            cursor,
            cursor_witness: row_witness(snapshot, cursor.line),
            anchor: None,
            anchor_witness: None,
            mode: CopyModeSelectionMode::None,
            grid_epoch: snapshot.grid_epoch,
            scroll_origin: snapshot.scroll_origin,
            pending_word: None,
            exit_reason: None,
            active: true,
        }
    }

    /// Exposes the cursor in the state; the caller draws it after receiving MoveCursor or ScrollTo.
    ///
    /// @author kongweiguang
    pub fn cursor(&self) -> TerminalPoint {
        self.cursor
    }

    /// Provides the current selection mode so the UI need not infer switching state.
    ///
    /// @author kongweiguang
    pub fn selection_mode(&self) -> CopyModeSelectionMode {
        self.mode
    }

    /// Provides a displayable reason after an exit action, avoiding the host mistaking overwritten content for an ordinary cancel.
    ///
    /// @author kongweiguang
    pub fn exit_reason(&self) -> Option<CopyModeExitReason> {
        self.exit_reason
    }

    /// Endpoints are inclusive terminal coordinates, using the same contract as `TerminalEngine::set_selection`.
    ///
    /// @author kongweiguang
    pub fn selection(&self) -> Option<TerminalSelection> {
        let kind = match self.mode {
            CopyModeSelectionMode::None => return None,
            CopyModeSelectionMode::Character => TerminalSelectionKind::Character,
            CopyModeSelectionMode::Line => TerminalSelectionKind::Line,
            CopyModeSelectionMode::Block => TerminalSelectionKind::Block,
        };
        Some(TerminalSelection {
            start: self.anchor?,
            end: self.cursor,
            kind,
        })
    }

    /// Handles a key with the latest snapshot; word motion crossing the viewport returns a scroll request and continues via `resume`.
    ///
    /// @author kongweiguang
    pub fn handle_key(&mut self, key: CopyModeKey, snapshot: &RenderSnapshot) -> CopyModeAction {
        if !self.active {
            return CopyModeAction::Exit;
        }
        if let Err(reason) = self.rebase(snapshot) {
            return self.exit(reason);
        }
        self.pending_word = None;
        let old = self.cursor;
        let top = -(snapshot.history_size.min(i64::MAX as usize) as i64);
        let bottom = i64::from(snapshot.size.rows().saturating_sub(1));
        let right = snapshot.size.columns().saturating_sub(1);
        match key {
            CopyModeKey::Escape | CopyModeKey::Character('q') => {
                return self.exit(CopyModeExitReason::User);
            }
            CopyModeKey::Enter | CopyModeKey::Character('y') => {
                if self.cursor_witness.is_none()
                    || (self.anchor.is_some() && self.anchor_witness.is_none())
                {
                    return self.exit(CopyModeExitReason::UnverifiedPosition);
                }
                self.active = false;
                return CopyModeAction::CopyAndExit(self.selection().unwrap_or(
                    TerminalSelection {
                        start: self.cursor,
                        end: self.cursor,
                        kind: TerminalSelectionKind::Character,
                    },
                ));
            }
            CopyModeKey::Character('v') => return self.toggle(CopyModeSelectionMode::Character),
            CopyModeKey::Character('V') => return self.toggle(CopyModeSelectionMode::Line),
            CopyModeKey::Control('v' | 'V') => return self.toggle(CopyModeSelectionMode::Block),
            CopyModeKey::Left | CopyModeKey::Character('h') => {
                self.cursor.column = self.cursor.column.saturating_sub(1)
            }
            CopyModeKey::Right | CopyModeKey::Character('l') => {
                self.cursor.column = self.cursor.column.saturating_add(1).min(right)
            }
            CopyModeKey::Up | CopyModeKey::Character('k') => {
                self.cursor.line = self.cursor.line.saturating_sub(1).max(top)
            }
            CopyModeKey::Down | CopyModeKey::Character('j') => {
                self.cursor.line = self.cursor.line.saturating_add(1).min(bottom)
            }
            CopyModeKey::Character('0') => self.cursor.column = 0,
            CopyModeKey::Character('^') => {
                self.cursor.column = first_nonblank(snapshot, self.cursor.line)
            }
            CopyModeKey::Character('$') => {
                self.cursor.column = last_nonblank(snapshot, self.cursor.line).min(right)
            }
            CopyModeKey::Character('g') => self.cursor.line = top,
            CopyModeKey::Character('G') => self.cursor.line = bottom,
            CopyModeKey::Control('u' | 'U') => {
                self.cursor.line = self
                    .cursor
                    .line
                    .saturating_sub(i64::from(snapshot.size.rows().max(2) / 2))
                    .max(top)
            }
            CopyModeKey::Control('d' | 'D') => {
                self.cursor.line = self
                    .cursor
                    .line
                    .saturating_add(i64::from(snapshot.size.rows().max(2) / 2))
                    .min(bottom)
            }
            CopyModeKey::Character(direction @ ('w' | 'b' | 'e')) => {
                self.start_word(snapshot, direction)
            }
            _ => return CopyModeAction::None,
        }
        if self.cursor.line != old.line && !matches!(key, CopyModeKey::Character('w' | 'b' | 'e')) {
            self.cursor_witness = row_witness(snapshot, self.cursor.line);
        }
        self.movement_action(old, snapshot)
    }

    /// Continues an unfinished word motion on the new snapshot after scrolling; returns None for ordinary scrolling or no pending action.
    ///
    /// @author kongweiguang
    pub fn resume(&mut self, snapshot: &RenderSnapshot) -> CopyModeAction {
        if !self.active {
            return CopyModeAction::Exit;
        }
        if let Err(reason) = self.rebase(snapshot) {
            return self.exit(reason);
        }
        let Some(pending) = self.pending_word.take() else {
            return CopyModeAction::None;
        };
        let old = self.cursor;
        let top = -(snapshot.scrollback_offset.min(i64::MAX as usize) as i64);
        let bottom = top + i64::from(snapshot.size.rows().saturating_sub(1));
        if self.cursor.line < top || self.cursor.line > bottom {
            self.pending_word = Some(pending);
            return self.movement_action(old, snapshot);
        }
        let cells = visible_cells(snapshot);
        let index = self.word_cursor_index(&cells, pending.phase.backwards());
        self.scan_word(snapshot, &cells, index, pending);
        self.movement_action(old, snapshot)
    }

    /// Reports required absolute scrolls first, then visible cursor or selection changes, avoiding one action carrying multiple side effects.
    ///
    /// @author kongweiguang
    fn movement_action(&self, old: TerminalPoint, snapshot: &RenderSnapshot) -> CopyModeAction {
        let viewport_top = -(snapshot.scrollback_offset.min(i64::MAX as usize) as i64);
        let viewport_bottom = viewport_top + i64::from(snapshot.size.rows().saturating_sub(1));
        if self.cursor.line < viewport_top {
            return CopyModeAction::ScrollTo(
                (-i128::from(self.cursor.line))
                    .max(0)
                    .min(snapshot.history_size as i128) as usize,
            );
        }
        if self.cursor.line > viewport_bottom {
            let target = i64::from(snapshot.size.rows().saturating_sub(1)) - self.cursor.line;
            return CopyModeAction::ScrollTo(target.max(0) as usize);
        }
        if old == self.cursor {
            return CopyModeAction::None;
        }
        if self.mode == CopyModeSelectionMode::None {
            CopyModeAction::MoveCursor
        } else {
            CopyModeAction::UpdateSelection(self.selection())
        }
    }

    /// Switching to the same mode clears the selection; switching to a different mode establishes a new anchor at the current cursor.
    ///
    /// @author kongweiguang
    fn toggle(&mut self, mode: CopyModeSelectionMode) -> CopyModeAction {
        self.mode = if self.mode == mode {
            CopyModeSelectionMode::None
        } else {
            mode
        };
        self.anchor = (self.mode != CopyModeSelectionMode::None).then_some(self.cursor);
        self.anchor_witness = self.anchor.and(self.cursor_witness.clone());
        CopyModeAction::UpdateSelection(self.selection())
    }

    /// On exit, cancels the unfinished selection and word scan while preserving the invalidation reason for the UI hint.
    ///
    /// @author kongweiguang
    fn exit(&mut self, reason: CopyModeExitReason) -> CopyModeAction {
        self.active = false;
        self.exit_reason = Some(reason);
        self.mode = CopyModeSelectionMode::None;
        self.anchor = None;
        self.anchor_witness = None;
        self.cursor_witness = None;
        self.pending_word = None;
        CopyModeAction::Exit
    }

    /// After mapping by origin, verifies visible line evidence, rejecting stale endpoints caused by in-place overwrite in the same grid.
    ///
    /// @author kongweiguang
    fn rebase(&mut self, snapshot: &RenderSnapshot) -> Result<(), CopyModeExitReason> {
        if self.session_id != snapshot.session_id || self.grid_epoch != snapshot.grid_epoch {
            return Err(CopyModeExitReason::GridChanged);
        }
        let delta = i128::from(self.scroll_origin) - i128::from(snapshot.scroll_origin);
        let top = -(snapshot.history_size as i128);
        let bottom = i128::from(snapshot.size.rows().saturating_sub(1));
        let map = |point: &mut TerminalPoint| {
            let line = i128::from(point.line) + delta;
            if line < top || line > bottom {
                return false;
            }
            let Ok(line) = i64::try_from(line) else {
                return false;
            };
            point.line = line;
            true
        };
        if !map(&mut self.cursor)
            || self.anchor.as_mut().is_some_and(|anchor| !map(anchor))
            || self
                .pending_word
                .as_mut()
                .and_then(|pending| pending.last_match.as_mut())
                .is_some_and(|point| !map(point))
        {
            return Err(CopyModeExitReason::GridChanged);
        }
        check_witness(snapshot, self.cursor.line, &mut self.cursor_witness)?;
        if let Some(anchor) = self.anchor {
            check_witness(snapshot, anchor.line, &mut self.anchor_witness)?;
        }
        if let Some(pending) = self.pending_word.as_mut()
            && let Some(point) = pending.last_match
        {
            check_witness(snapshot, point.line, &mut pending.last_witness)?;
        }
        self.scroll_origin = snapshot.scroll_origin;
        Ok(())
    }
}

/// Builds line evidence only for visible endpoints; keeps the original evidence while off-screen and re-verifies once visible again.
///
/// Reuses the snapshot O(1) viewport offset index, avoiding a linear scan of the whole screen row table on every key press.
///
/// @author kongweiguang
fn row_witness(snapshot: &RenderSnapshot, line: i64) -> Option<Arc<TerminalRowWitness>> {
    crate::snapshot::snapshot_row_for_absolute_line(snapshot, line).map(|row| row.witness())
}

/// Existing evidence must exactly match the new line's text, column width, and soft wrap; invisible lines cannot fake new evidence.
///
/// @author kongweiguang
fn check_witness(
    snapshot: &RenderSnapshot,
    line: i64,
    witness: &mut Option<Arc<TerminalRowWitness>>,
) -> Result<(), CopyModeExitReason> {
    if let Some(current) = row_witness(snapshot, line) {
        if witness
            .as_ref()
            .is_some_and(|previous| **previous != *current)
        {
            return Err(CopyModeExitReason::ContentChanged);
        }
        *witness = Some(current);
    } else {
        let top = -(snapshot.scrollback_offset as i128);
        let bottom = top + i128::from(snapshot.size.rows().saturating_sub(1));
        if (top..=bottom).contains(&i128::from(line)) {
            return Err(CopyModeExitReason::UnverifiedPosition);
        }
    }
    Ok(())
}

/// Finds the first non-empty cell at line start; falls back to column zero safely for invisible or empty lines.
///
/// @author kongweiguang
fn first_nonblank(snapshot: &RenderSnapshot, line: i64) -> u16 {
    visible_cells(snapshot)
        .into_iter()
        .find(|(point, character)| point.line == line && !character.is_whitespace())
        .map_or(0, |(point, _)| point.column)
}

/// Finds the last non-empty cell at line end; falls back to column zero safely for invisible or empty lines.
///
/// @author kongweiguang
fn last_nonblank(snapshot: &RenderSnapshot, line: i64) -> u16 {
    visible_cells(snapshot)
        .into_iter()
        .rev()
        .find(|(point, character)| point.line == line && !character.is_whitespace())
        .map_or(0, |(point, _)| point.column)
}
