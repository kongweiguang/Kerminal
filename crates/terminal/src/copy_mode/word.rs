//! Cross-viewport scanning and cell mapping for Vi word motion.
//!
//! @author kongweiguang

use std::sync::Arc;

use super::{CopyModeState, RenderSnapshot, TerminalPoint, TerminalRowWitness, row_witness};

/// Keeps the scan phase when word motion crosses the viewport, waiting for the caller to provide a new snapshot after scrolling.
#[derive(Clone)]
pub(super) struct PendingWord {
    pub(super) phase: WordPhase,
    pub(super) last_match: Option<TerminalPoint>,
    pub(super) last_witness: Option<Arc<TerminalRowWitness>>,
}

impl PendingWord {
    /// Word scanning may cross screens; saves the raw evidence of candidate lines so overwrite is rejected when the target is visible again.
    ///
    /// @author kongweiguang
    fn remember(&mut self, snapshot: &RenderSnapshot, point: TerminalPoint) {
        if self.last_match.is_none_or(|last| last.line != point.line) {
            self.last_witness = row_witness(snapshot, point.line);
        }
        self.last_match = Some(point);
    }
}

/// Forward, backward, and word-end search need to preserve their respective whitespace and word-class boundaries.
#[derive(Clone, Copy)]
pub(super) enum WordPhase {
    ForwardRun(u8),
    ForwardSpace,
    BackwardSpace,
    BackwardRun(u8),
    EndSpace,
    EndRun(u8),
}

impl WordPhase {
    /// Scan direction determines the viewport boundary and the starting cell of the new snapshot.
    ///
    /// @author kongweiguang
    pub(super) fn backwards(self) -> bool {
        matches!(self, Self::BackwardSpace | Self::BackwardRun(_))
    }
}

impl CopyModeState {
    /// Initializes a word scan and skips the current cell; an unfinished scan can continue across multiple snapshots.
    ///
    /// @author kongweiguang
    pub(super) fn start_word(&mut self, snapshot: &RenderSnapshot, direction: char) {
        let cells = visible_cells(snapshot);
        let backwards = direction == 'b';
        let Some(index) = self.word_cursor_index(&cells, backwards) else {
            return;
        };
        let class = word_class(cells[index].1);
        let phase = match direction {
            'w' if class != 0 => WordPhase::ForwardRun(class),
            'w' => WordPhase::ForwardSpace,
            'b' => WordPhase::BackwardSpace,
            'e' => WordPhase::EndSpace,
            _ => return,
        };
        let next = if backwards {
            index.checked_sub(1)
        } else {
            index.checked_add(1).filter(|next| *next < cells.len())
        };
        self.scan_word(
            snapshot,
            &cells,
            next,
            PendingWord {
                phase,
                last_match: None,
                last_witness: None,
            },
        );
    }

    /// Locates the cursor using cells rather than byte columns; wide characters and empty lines do not produce illegal indices.
    ///
    /// @author kongweiguang
    pub(super) fn word_cursor_index(
        &self,
        cells: &[(TerminalPoint, char)],
        backwards: bool,
    ) -> Option<usize> {
        if backwards {
            cells.iter().rposition(|(point, _)| {
                point.line == self.cursor.line && point.column <= self.cursor.column
            })
        } else {
            cells.iter().position(|(point, _)| {
                point.line == self.cursor.line && point.column >= self.cursor.column
            })
        }
    }

    /// Advances by word class and whitespace; on reaching the viewport boundary, keeps the phase for the next real snapshot to decide subsequent characters.
    ///
    /// @author kongweiguang
    pub(super) fn scan_word(
        &mut self,
        snapshot: &RenderSnapshot,
        cells: &[(TerminalPoint, char)],
        mut index: Option<usize>,
        mut pending: PendingWord,
    ) {
        while let Some(current) = index {
            let Some(&(point, character)) = cells.get(current) else {
                break;
            };
            let class = word_class(character);
            let target = match pending.phase {
                WordPhase::ForwardRun(expected) if class == expected => None,
                WordPhase::ForwardRun(_) if class == 0 => {
                    pending.phase = WordPhase::ForwardSpace;
                    None
                }
                WordPhase::ForwardRun(_) => Some(point),
                WordPhase::ForwardSpace if class == 0 => None,
                WordPhase::ForwardSpace => Some(point),
                WordPhase::BackwardSpace if class == 0 => None,
                WordPhase::BackwardSpace => {
                    pending.phase = WordPhase::BackwardRun(class);
                    pending.remember(snapshot, point);
                    None
                }
                WordPhase::BackwardRun(expected) if class == expected => {
                    pending.remember(snapshot, point);
                    None
                }
                WordPhase::BackwardRun(_) => pending.last_match,
                WordPhase::EndSpace if class == 0 => None,
                WordPhase::EndSpace => {
                    pending.phase = WordPhase::EndRun(class);
                    pending.remember(snapshot, point);
                    None
                }
                WordPhase::EndRun(expected) if class == expected => {
                    pending.remember(snapshot, point);
                    None
                }
                WordPhase::EndRun(_) => pending.last_match,
            };
            if let Some(target) = target {
                self.cursor = target;
                self.cursor_witness = if pending.last_match == Some(target) {
                    pending.last_witness.clone()
                } else {
                    row_witness(snapshot, target.line)
                };
                return;
            }
            index = if pending.phase.backwards() {
                current.checked_sub(1)
            } else {
                current.checked_add(1).filter(|next| *next < cells.len())
            };
        }
        let viewport_top = -(snapshot.scrollback_offset.min(i64::MAX as usize) as i64);
        let viewport_bottom = viewport_top + i64::from(snapshot.size.rows().saturating_sub(1));
        let grid_top = -(snapshot.history_size.min(i64::MAX as usize) as i64);
        let grid_bottom = i64::from(snapshot.size.rows().saturating_sub(1));
        let backwards = pending.phase.backwards();
        if backwards && viewport_top > grid_top {
            self.cursor = TerminalPoint {
                line: viewport_top - 1,
                column: snapshot.size.columns().saturating_sub(1),
            };
            self.cursor_witness = None;
            self.pending_word = Some(pending);
        } else if !backwards && viewport_bottom < grid_bottom {
            self.cursor = TerminalPoint {
                line: viewport_bottom + 1,
                column: 0,
            };
            self.cursor_witness = None;
            self.pending_word = Some(pending);
        } else if let Some(target) = pending.last_match {
            self.cursor = target;
            self.cursor_witness = pending.last_witness;
        } else {
            let target = if backwards {
                cells
                    .iter()
                    .find(|(_, character)| !character.is_whitespace())
            } else {
                cells
                    .iter()
                    .rev()
                    .find(|(_, character)| !character.is_whitespace())
            };
            if let Some((point, _)) = target {
                self.cursor = *point;
                self.cursor_witness = row_witness(snapshot, point.line);
            }
        }
    }
}

/// Projects a visible span to the character first cell; invalid spans are skipped and combining characters generate no extra cursor position.
///
/// @author kongweiguang
pub(super) fn visible_cells(snapshot: &RenderSnapshot) -> Vec<(TerminalPoint, char)> {
    let mut cells = Vec::new();
    for row in snapshot.rows.iter() {
        for run in row.runs.iter() {
            for span in run.cell_spans.iter() {
                if let Some(character) = run
                    .text
                    .get(span.byte_range.clone())
                    .and_then(|text| text.chars().next())
                {
                    cells.push((
                        TerminalPoint {
                            line: row.absolute_line,
                            column: span.column_range.start,
                        },
                        character,
                    ));
                }
            }
        }
        if !row.wrapped {
            cells.push((
                TerminalPoint {
                    line: row.absolute_line,
                    column: snapshot.size.columns().saturating_sub(1),
                },
                ' ',
            ));
        }
    }
    cells
}

/// Groups whitespace, word characters, and punctuation so CJK and English word and symbol boundaries are predictable.
///
/// @author kongweiguang
fn word_class(character: char) -> u8 {
    if character.is_whitespace() {
        0
    } else if character.is_alphanumeric() || character == '_' {
        1
    } else {
        2
    }
}
