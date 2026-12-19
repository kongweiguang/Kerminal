//! 子 planner 的统一非阻断规划结果：编辑、隔离计划、提示问题与降级子系统一次收口。
//!
//! 迁移核心只消费该结构，损坏文件不再以业务错误形式中断整根迁移；每个问题都带固定
//! 受控路径与稳定 reason code，后续由恢复引擎先复制校验再清理原项。
//!
//! @author kongweiguang

use std::path::PathBuf;

use kerminal_application::data_migration::{
    DataMigrationIssue, DataMigrationNotice, DataMigrationSubsystem, RecoveryAction, RecoveryImpact,
};

use super::super::{FileEdit, recovery::QuarantineItemPlan};

/// 单个子系统在一次只读规划中的完整结论；所有字段都保持确定性顺序。
#[derive(Default)]
pub(crate) struct PlannerOutcome {
    pub edits: Vec<FileEdit>,
    pub quarantine: Vec<QuarantineItemPlan>,
    pub issues: Vec<DataMigrationIssue>,
    pub degraded_subsystems: Vec<DataMigrationSubsystem>,
    pub notices: Vec<DataMigrationNotice>,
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

    /// 标记功能级降级；与隔离计划重复的子系统会在汇总时去重。
    pub(crate) fn degrade(&mut self, subsystem: DataMigrationSubsystem) {
        if !self.degraded_subsystems.contains(&subsystem) {
            self.degraded_subsystems.push(subsystem);
        }
    }

    /// 保留预检范围的兼容提示，例如 WAL 存在。
    pub(crate) fn push_notice(&mut self, notice: DataMigrationNotice) {
        if !self.notices.contains(&notice) {
            self.notices.push(notice);
        }
    }

    /// 合并另一个子 planner 的结果，并在当前结果内按相对路径去重隔离计划。
    pub(crate) fn extend(&mut self, mut other: PlannerOutcome) {
        self.edits.append(&mut other.edits);
        self.issues.append(&mut other.issues);
        for subsystem in other.degraded_subsystems.drain(..) {
            self.degrade(subsystem);
        }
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
