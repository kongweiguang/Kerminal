//! 子 planner 的统一非阻断规划结果：编辑、隔离计划与提示问题一次收口。
//!
//! 迁移核心只消费该结构，损坏文件不再以业务错误形式中断整根迁移；每个问题都带固定
//! 受控路径与稳定 reason code，后续由恢复引擎先复制校验再清理原项。
//!
//! @author kongweiguang

use std::{ops::Range, path::PathBuf};

use kerminal_application::data_migration::{
    DataMigrationIssue, DataMigrationNotice, DataMigrationSubsystem, RecoveryAction, RecoveryImpact,
};

use super::super::{FileEdit, recovery::QuarantineItemPlan};

/// 规划完成度独立于文件编辑数量：预算分批和暂时性不可读都不能被标记成已收敛。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum PlannerCompletion {
    #[default]
    Complete,
    /// 当前批次可以提交，但仍有旧会话等待下一轮扫描。
    BatchRequired,
    /// 存在暂时不可读或受保护输入，最终 marker 必须继续保持旧契约。
    Deferred,
}

/// 一个 Agent 会话的关联编辑范围；空范围也代表已成功检查、需要持久化的会话。
#[derive(Clone, Debug)]
pub(crate) struct AgentBatch {
    pub session_id: String,
    pub edit_range: Range<usize>,
}

/// 单个子系统在一次只读规划中的完整结论；所有字段都保持确定性顺序。
#[derive(Default)]
pub(crate) struct PlannerOutcome {
    pub edits: Vec<FileEdit>,
    pub quarantine: Vec<QuarantineItemPlan>,
    pub issues: Vec<DataMigrationIssue>,
    pub notices: Vec<DataMigrationNotice>,
    pub completion: PlannerCompletion,
    /// 范围始终指向当前 `edits`，合并 planner 时同步偏移，避免关联编辑被拆散。
    pub agent_batches: Vec<AgentBatch>,
}

impl PlannerOutcome {
    /// 构造空结果，供没有旧数据或无需改写的子 planner 直接返回。
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 追加一条需要核心事务 CAS 提交的编辑；重复路径由调用层统一校验。
    pub(crate) fn push_edit(&mut self, edit: FileEdit) {
        self.edits.push(edit);
    }

    /// 记录一个待隔离条目；`remove_after_backup` 决定是否在验证备份后移出活动根。
    ///
    /// reason code 只保留稳定 ASCII 标识，detail 不携带用户正文或宿主机绝对路径。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push_quarantine(
        &mut self,
        subsystem: DataMigrationSubsystem,
        relative_path: impl Into<PathBuf>,
        reason_code: &str,
        impact: RecoveryImpact,
        detail: Option<String>,
        remove_after_backup: bool,
    ) {
        self.quarantine.push(QuarantineItemPlan {
            subsystem,
            relative_path: relative_path.into(),
            reason_code: reason_code.to_owned(),
            impact,
            detail,
            remove_after_backup,
        });
    }

    /// 记录不绑定具体隔离条目（例如跳过损坏旧窗口源）的结构化提示问题。
    pub(crate) fn push_issue(
        &mut self,
        code: &str,
        subsystem: DataMigrationSubsystem,
        impact: RecoveryImpact,
        relative_path: Option<String>,
        detail: Option<String>,
    ) {
        self.issues.push(DataMigrationIssue {
            code: code.to_owned(),
            subsystem,
            impact,
            relative_path,
            auto_recoverable: true,
            detail,
            suggested_actions: vec![RecoveryAction::Retry, RecoveryAction::OpenDataDirectory],
        });
    }

    /// 保留预检范围的兼容提示，例如 WAL 存在。
    pub(crate) fn push_notice(&mut self, notice: DataMigrationNotice) {
        if !self.notices.contains(&notice) {
            self.notices.push(notice);
        }
    }

    /// 合并另一个子 planner 的结果，并在当前结果内按相对路径去重隔离计划。
    pub(crate) fn extend(&mut self, mut other: PlannerOutcome) {
        let edit_offset = self.edits.len();
        self.edits.append(&mut other.edits);
        self.agent_batches
            .extend(other.agent_batches.drain(..).map(|batch| AgentBatch {
                session_id: batch.session_id,
                edit_range: batch.edit_range.start + edit_offset
                    ..batch.edit_range.end + edit_offset,
            }));
        self.completion = self.completion.max(other.completion);
        self.issues.append(&mut other.issues);
        for notice in other.notices.drain(..) {
            self.push_notice(notice);
        }
        for plan in other.quarantine.drain(..) {
            self.push_quarantine_plan(plan);
        }
    }

    /// 隔离计划按规范化路径去重；同一文件被多个 planner 判定损坏时只保留首个分类。
    pub(crate) fn push_quarantine_plan(&mut self, plan: QuarantineItemPlan) {
        let key = plan.relative_path.to_string_lossy().replace('\\', "/");
        if self
            .quarantine
            .iter()
            .any(|existing| existing.relative_path.to_string_lossy().replace('\\', "/") == key)
        {
            return;
        }
        self.quarantine.push(plan);
    }

    /// 记录一轮扫描的未收敛原因，绝不让后续 `extend` 意外降低已有的保护级别。
    pub(crate) fn require_completion(&mut self, completion: PlannerCompletion) {
        self.completion = self.completion.max(completion);
    }

    /// 登记一个会话的完整编辑范围；空范围用于记录无需改写的会话也已检查完成。
    pub(crate) fn push_agent_batch(&mut self, session_id: String, edit_range: Range<usize>) {
        self.agent_batches.push(AgentBatch {
            session_id,
            edit_range,
        });
    }

    /// 某轮规划是否包含必须先执行的隔离项；核心据此在提交前先完成自愈循环。
    pub(crate) fn has_quarantine(&self) -> bool {
        !self.quarantine.is_empty()
    }

    /// 合并到预检状态时按同一路径规则去重全部隔离计划。
    pub(crate) fn dedup_quarantine(&mut self) {
        let mut unique = Vec::with_capacity(self.quarantine.len());
        for plan in self.quarantine.drain(..) {
            let key = plan.relative_path.to_string_lossy().replace('\\', "/");
            if unique.iter().all(|existing: &QuarantineItemPlan| {
                existing.relative_path.to_string_lossy().replace('\\', "/") != key
            }) {
                unique.push(plan);
            }
        }
        self.quarantine = unique;
    }
}
