//! OSC 133 命令块的受界行索引；行号以累计上滚 origin 为基准保存。
//!
//! @author kongweiguang

use std::collections::VecDeque;

use crate::shell_integration::ShellIntegrationMarker;
use crate::snapshot::TerminalPromptMarker;

/// 每个 prompt 保留命令起止位置；网格重排由引擎清除整个索引。
struct PromptRecord {
    prompt_line: i128,
    command_line: Option<i128>,
    finish_line: Option<i128>,
    exit_code: Option<i32>,
}

/// 与引擎活动网格同代的 prompt 索引，数量和有效行范围均受界。
#[derive(Default)]
pub(crate) struct PromptHistory {
    records: VecDeque<PromptRecord>,
}

impl PromptHistory {
    /// 在真实标记位置记录生命周期；缺少 prompt 或 command start 时不猜测命令关联。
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

    /// 历史满后 origin 继续递增，因此按真实网格上下界淘汰过期 prompt。
    ///
    /// @author kongweiguang
    pub(crate) fn prune(&mut self, origin: u64, top: i64, bottom: i64) {
        let oldest = i128::from(origin) + i128::from(top);
        let newest = i128::from(origin) + i128::from(bottom);
        self.records
            .retain(|record| record.prompt_line >= oldest && record.prompt_line <= newest);
    }

    /// 将稳定行平移到当前网格；被裁剪或无法表示的坐标不进入公开快照。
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

    /// 网格拓扑变化后不能平移旧行，必须一次性放弃全部命令块。
    ///
    /// @author kongweiguang
    pub(crate) fn clear(&mut self) {
        self.records.clear();
    }

    /// 供引擎在无 prompt 标记时跳过无谓的边界裁剪调用。
    ///
    /// @author kongweiguang
    pub(crate) fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}
