//! Bounded line index for OSC 133 command blocks; line numbers are stored relative to the cumulative scroll origin.
//!
//! @author kongweiguang

use std::collections::VecDeque;

use crate::shell_integration::ShellIntegrationMarker;
use crate::snapshot::TerminalPromptMarker;

/// Each prompt keeps the command start/end positions; the engine clears the whole index on grid reordering.
struct PromptRecord {
    prompt_line: i128,
    command_line: Option<i128>,
    finish_line: Option<i128>,
    exit_code: Option<i32>,
}

/// Prompt index in the same epoch as the engine active grid; both count and valid line range are bounded.
#[derive(Default)]
pub(crate) struct PromptHistory {
    records: VecDeque<PromptRecord>,
}

impl PromptHistory {
    /// Records the lifecycle at real marker positions; does not guess command association when a prompt or command start is missing.
    ///
    /// @author kongweiguang
    pub(crate) fn record(&mut self, marker: ShellIntegrationMarker, line: i64, origin: u64) {
        let line = i128::from(line) + i128::from(origin);
        match marker {
            ShellIntegrationMarker::PromptStart => {
                if self.records.len() == 256 {
                    self.records.pop_front();
                }
                self.records.push_back(PromptRecord {
                    prompt_line: line,
                    command_line: None,
                    finish_line: None,
                    exit_code: None,
                });
            }
            ShellIntegrationMarker::CommandStart => {
                if let Some(record) = self.records.back_mut()
                    && record.command_line.is_none()
                    && record.finish_line.is_none()
                {
                    record.command_line = Some(line);
                }
            }
            ShellIntegrationMarker::CommandFinished { exit_code } => {
                if let Some(record) = self.records.back_mut()
                    && record.command_line.is_some()
                    && record.finish_line.is_none()
                {
                    record.finish_line = Some(line);
                    record.exit_code = exit_code;
                }
            }
            ShellIntegrationMarker::PromptEnd => {}
        }
    }

    /// Origin keeps increasing after history is full, so stale prompts are evicted by the real grid upper/lower bounds.
    ///
    /// @author kongweiguang
    pub(crate) fn prune(&mut self, origin: u64, top: i64, bottom: i64) {
        let oldest = i128::from(origin) + i128::from(top);
        let newest = i128::from(origin) + i128::from(bottom);
        self.records
            .retain(|record| record.prompt_line >= oldest && record.prompt_line <= newest);
    }

    /// Translates stable lines to the current grid; trimmed or unrepresentable coordinates do not enter the public snapshot.
    ///
    /// @author kongweiguang
    pub(crate) fn markers(&self, origin: u64, top: i64, bottom: i64) -> Vec<TerminalPromptMarker> {
        self.records
            .iter()
            .filter_map(|record| {
                let line = record.prompt_line - i128::from(origin);
                if line < i128::from(top) || line > i128::from(bottom) {
                    return None;
                }
                Some(TerminalPromptMarker {
                    absolute_line: i64::try_from(line).ok()?,
                    exit_code: record.exit_code,
                })
            })
            .collect()
    }

    /// After a grid topology change old lines cannot be translated; all command blocks must be abandoned at once.
    ///
    /// @author kongweiguang
    pub(crate) fn clear(&mut self) {
        self.records.clear();
    }

    /// Lets the engine skip unnecessary boundary-trim calls when there are no prompt markers.
    ///
    /// @author kongweiguang
    pub(crate) fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}
