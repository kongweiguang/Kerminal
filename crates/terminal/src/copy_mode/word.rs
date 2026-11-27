//! Vi 词运动的跨视口扫描及 cell 映射。
//!
//! @author kongweiguang

use std::sync::Arc;

use super::{CopyModeState, RenderSnapshot, TerminalPoint, TerminalRowWitness, row_witness};

/// 词运动跨视口时保留扫描阶段，等待调用方提供滚动后的新快照。
#[derive(Clone)]
pub(super) struct PendingWord {
    pub(super) phase: WordPhase,
    pub(super) last_match: Option<TerminalPoint>,
    pub(super) last_witness: Option<Arc<TerminalRowWitness>>,
}

impl PendingWord {
    /// 词扫描可能跨屏；保存候选行的原始证据，以便目标重新可见时拒绝覆盖。
    ///
    /// @author kongweiguang
    fn remember(&mut self, snapshot: &RenderSnapshot, point: TerminalPoint) {
        if self.last_match.is_none_or(|last| last.line != point.line) {
            self.last_witness = row_witness(snapshot, point.line);
        }
        self.last_match = Some(point);
    }
}

/// 前进、后退和词尾查找需要保留各自的空白与词类边界。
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
    /// 扫描方向决定视口边界和新快照的起始单元格。
    ///
    /// @author kongweiguang
    pub(super) fn backwards(self) -> bool {
        matches!(self, Self::BackwardSpace | Self::BackwardRun(_))
    }
}

impl CopyModeState {
    /// 初始化词扫描并跳过当前 cell；未完成的扫描可跨多个快照继续。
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

    /// 使用 cell 而非字节列定位光标，宽字符和空行不会生成非法索引。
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

    /// 按词类和空白推进；触及视口边界时保留阶段，由下一张真实快照决定后续字符。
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

/// 将可见 span 投影成字符首 cell；无效 span 直接跳过，组合字符不生成额外光标位置。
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

/// 空格、单词字符和标点分组，令中英文单词与符号边界可预测。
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
