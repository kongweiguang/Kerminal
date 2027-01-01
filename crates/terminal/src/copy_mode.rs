//! 仅依赖渲染快照的 Vi 复制状态机；滚动和剪贴板操作由调用方执行。
//!
//! @author kongweiguang

use std::sync::Arc;

use kerminal_domain::identity::SessionId;

use crate::snapshot::{
    RenderSnapshot, TerminalPoint, TerminalRowWitness, TerminalSelection, TerminalSelectionKind,
};

mod word;
use word::{PendingWord, visible_cells};

/// 不绑定任何 UI 键盘类型，调用方负责将实际按键转换为协议值。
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

/// 选择类型独立于终端内部状态，切换时重新固定当前光标作为锚点。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CopyModeSelectionMode {
    #[default]
    None,
    Character,
    Line,
    Block,
}

/// 一次按键的主要外部效果；滚动后调用方可通过 `selection()` 同步当前选区。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CopyModeAction {
    None,
    MoveCursor,
    ScrollTo(usize),
    UpdateSelection(Option<TerminalSelection>),
    CopyAndExit(TerminalSelection),
    Exit,
}

/// 退出原因供宿主区分用户取消与失效证据，并在后者向用户说明。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CopyModeExitReason {
    User,
    GridChanged,
    ContentChanged,
    UnverifiedPosition,
}

/// 光标和锚点绑定同一网格代次及行证据；普通上滚按 origin 平移，覆盖或裁剪后退出。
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
    /// 从快照中可见的光标位置开始，不读取网格或改变用户的 viewport。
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

    /// 暴露状态中的光标，调用方在收到 MoveCursor 或 ScrollTo 后绘制它。
    ///
    /// @author kongweiguang
    pub fn cursor(&self) -> TerminalPoint {
        self.cursor
    }

    /// 提供当前选择模式，使界面无需自行推断切换状态。
    ///
    /// @author kongweiguang
    pub fn selection_mode(&self) -> CopyModeSelectionMode {
        self.mode
    }

    /// 退出动作后提供可显示的原因，避免宿主把内容被覆盖误认为普通取消。
    ///
    /// @author kongweiguang
    pub fn exit_reason(&self) -> Option<CopyModeExitReason> {
        self.exit_reason
    }

    /// 端点为包含式终端坐标，与 `TerminalEngine::set_selection` 使用相同契约。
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

    /// 使用最新快照处理按键；词运动跨视口时返回滚动请求并由 `resume` 继续。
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

    /// 对滚动后的新快照继续尚未完成的词运动；普通滚动或无待续动作时返回 None。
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

    /// 先报告必要的绝对滚动，再报告可见光标或选区变化，避免一个动作承载多个副作用。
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

    /// 切换相同模式时清除选择，切换不同模式时以当前光标建立新锚点。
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

    /// 退出时撤销未完成的选择及词扫描，同时保留可供界面提示的失效原因。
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

    /// 按 origin 映射后核对可见行证据，拒绝同一网格中原地覆盖导致的过期端点。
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

/// 只为可见端点构造行证据；离屏时保留原证据，待重新可见后再核验。
///
/// 复用快照的 O(1) viewport offset 索引，避免每次按键线性扫描整屏行表。
///
/// @author kongweiguang
fn row_witness(snapshot: &RenderSnapshot, line: i64) -> Option<Arc<TerminalRowWitness>> {
    crate::snapshot::snapshot_row_for_absolute_line(snapshot, line).map(|row| row.witness())
}

/// 已有证据必须与新行的文字、列宽及软换行完全一致；不可见行不能伪造新证据。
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

/// 查找行首非空 cell；不可见或空行安全退回列零。
///
/// @author kongweiguang
fn first_nonblank(snapshot: &RenderSnapshot, line: i64) -> u16 {
    visible_cells(snapshot)
        .into_iter()
        .find(|(point, character)| point.line == line && !character.is_whitespace())
        .map_or(0, |(point, _)| point.column)
}

/// 查找行尾非空 cell；不可见或空行安全退回列零。
///
/// @author kongweiguang
fn last_nonblank(snapshot: &RenderSnapshot, line: i64) -> u16 {
    visible_cells(snapshot)
        .into_iter()
        .rev()
        .find(|(point, character)| point.line == line && !character.is_whitespace())
        .map_or(0, |(point, _)| point.column)
}
