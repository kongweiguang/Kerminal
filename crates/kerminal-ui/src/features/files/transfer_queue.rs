//! 文件工作区的传输策略、刷新与历史清理状态。
//!
//! @author kongweiguang

use std::collections::BTreeSet;

use gpui_kit::Context;
use kerminal_application::AppResult;
use kerminal_application::transfers::TransferOrigin;
use kerminal_domain::{
    files::{ConflictPolicy, TransferFailureKind, TransferStatus, TransferSummary},
    identity::TransferId,
};
use tokio_util::sync::CancellationToken;

use super::FilesPane;
use crate::locale;

/// 清理入口同时承接终态资源重试；未知提交和可信暂停继续保留，不能因简化卡片而丢失证据。
///
/// @author kongweiguang
pub(super) fn is_clearable_history(summary: &TransferSummary) -> bool {
    matches!(
        summary.status,
        TransferStatus::Succeeded
            | TransferStatus::Skipped
            | TransferStatus::Unchanged
            | TransferStatus::Failed
            | TransferStatus::Cancelled
    ) && summary.failure_kind != Some(TransferFailureKind::CommitUnknown)
        && !(summary.status == TransferStatus::Cancelled && summary.resumable)
}

/// 只持有界面实际展示的队列状态；恢复证据与资源所有权仍由应用服务维护。
pub(super) struct TransferQueueUi {
    pub(super) conflict_policy: ConflictPolicy,
    pub(super) history_expanded: bool,
    pub(super) list_scroll: gpui_kit::ScrollHandle,
    clear_completed_cancellation: Option<CancellationToken>,
    clear_completed_origin: Option<TransferOrigin>,
    pending_retries: BTreeSet<TransferId>,
    /// 取消中的本地防重入集合，在服务端返回 `Cancelling` 或终态前立即锁定按钮。
    pending_cancels: BTreeSet<TransferId>,
    /// 放弃暂停任务的本地防重入集合，与续传及历史清理互斥，直至断点归档回执完成。
    pending_discards: BTreeSet<TransferId>,
    /// 单条恢复记录的删除只能提交一次；结果回执前禁用该行入口，其他行仍可独立操作。
    pending_recovery_dismissals: BTreeSet<TransferId>,
    pub(super) recovery_list_loading: bool,
    pub(super) recovery_list_error: Option<String>,
    refresh_gate: crate::primitives::RequestGate,
    uncertain_refresh_pending: bool,
}

impl Default for TransferQueueUi {
    /// 默认展开当前队列以便观察进度；Rename 避免未经明确选择覆盖目标。
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            conflict_policy: ConflictPolicy::Rename,
            history_expanded: true,
            list_scroll: gpui_kit::ScrollHandle::new(),
            clear_completed_cancellation: None,
            clear_completed_origin: None,
            pending_retries: BTreeSet::new(),
            pending_cancels: BTreeSet::new(),
            pending_discards: BTreeSet::new(),
            pending_recovery_dismissals: BTreeSet::new(),
            recovery_list_loading: false,
            recovery_list_error: None,
            refresh_gate: crate::primitives::RequestGate::new(),
            uncertain_refresh_pending: false,
        }
    }
}

impl TransferQueueUi {
    /// 删除事实跨快照代次保留，由最终接受的读取统一回读目录，避免迟到结果丢失补偿。
    ///
    /// @author kongweiguang
    pub(super) fn mark_uncertain_transfer_change(&mut self) {
        self.uncertain_refresh_pending = true;
    }

    /// 消费一次合并后的删除事实；失败路径也可取走并执行保守回读。
    ///
    /// @author kongweiguang
    pub(super) fn take_uncertain_transfer_change(&mut self) -> bool {
        std::mem::take(&mut self.uncertain_refresh_pending)
    }

    /// 手动刷新和队列事件共用共享 `RequestGate` 代次，新读取使旧活任务与恢复材料回执同时失效。
    /// @author kongweiguang
    pub(super) fn begin_transfer_refresh(&mut self) -> u64 {
        let ticket = self.refresh_gate.begin();
        self.recovery_list_loading = true;
        ticket.generation()
    }

    /// 一次读取的活队列、恢复材料及错误提示共用同一道门禁，不能分开接受旧快照。
    /// @author kongweiguang
    pub(super) fn accepts_transfer_refresh(&self, generation: u64) -> bool {
        self.refresh_gate.matches(generation)
    }

    /// 恢复列表错误独立于文件目录状态；只接受当前读取回执，成功后才清除旧错误。
    /// @author kongweiguang
    pub(super) fn finish_recovery_refresh(
        &mut self,
        generation: u64,
        result: AppResult<()>,
    ) -> bool {
        if !self.accepts_transfer_refresh(generation) {
            return false;
        }
        self.recovery_list_loading = false;
        match result {
            Ok(()) => self.recovery_list_error = None,
            Err(error) => self.recovery_list_error = Some(super::localized_error(&error)),
        }
        true
    }

    /// 续传与历史清理及放弃动作互斥；资源清理与再次入队共用忙态，真实回执前不解除门禁。
    ///
    /// @author kongweiguang
    pub(super) fn begin_transfer_retry(&mut self, id: TransferId) -> bool {
        self.clear_completed_cancellation.is_none()
            && !self.pending_discards.contains(&id)
            && self.pending_retries.insert(id)
    }

    /// 即使用户已切换来源也必须释放原任务门禁，避免返回原页面后按钮永久禁用。
    ///
    /// @author kongweiguang
    pub(super) fn finish_transfer_retry(&mut self, id: &TransferId) {
        self.pending_retries.remove(id);
    }

    /// 请求启动与真实队列进度分开管理，等待锁或原 worker 收尾时也能立即反馈。
    ///
    /// @author kongweiguang
    pub(super) fn is_retrying_transfer(&self, id: &TransferId) -> bool {
        self.pending_retries.contains(id)
    }

    /// 取消请求发出后立即锁定原按钮，防止连点重复派发取消用例。
    ///
    /// @author kongweiguang
    pub(super) fn begin_transfer_cancel(&mut self, id: TransferId) -> bool {
        self.pending_cancels.insert(id)
    }

    /// 无论取消成功或失败都释放本地门禁，后续状态以队列权威快照为准。
    ///
    /// @author kongweiguang
    pub(super) fn finish_transfer_cancel(&mut self, id: &TransferId) {
        self.pending_cancels.remove(id);
    }

    /// 结合本地在途集合与服务端 `Cancelling` 状态，使取消按钮立刻进入加载禁用态。
    ///
    /// @author kongweiguang
    pub(super) fn is_cancelling_transfer(&self, id: &TransferId) -> bool {
        self.pending_cancels.contains(id)
    }

    /// 放弃暂停任务会归档断点并移除原任务，因此与续传和历史清理保持互斥直到回执完成。
    ///
    /// @author kongweiguang
    pub(super) fn begin_transfer_discard(&mut self, id: TransferId) -> bool {
        self.clear_completed_cancellation.is_none()
            && !self.pending_retries.contains(&id)
            && self.pending_discards.insert(id)
    }

    /// 放弃回执到达后释放门禁，失败时保留原暂停项与错误原因供用户复核或重试。
    ///
    /// @author kongweiguang
    pub(super) fn finish_transfer_discard(&mut self, id: &TransferId) {
        self.pending_discards.remove(id);
    }

    /// 仅投影当前行的放弃忙态，避免影响同队列其它暂停项。
    ///
    /// @author kongweiguang
    pub(super) fn is_discarding_transfer(&self, id: &TransferId) -> bool {
        self.pending_discards.contains(id)
    }

    /// 任一暂停项正在放弃并归档断点时，阻止提前清理历史或销毁宿主回执 owner。
    ///
    /// @author kongweiguang
    pub(super) fn has_pending_discard(&self) -> bool {
        !self.pending_discards.is_empty()
    }

    /// 单条恢复记录的删除在回执前独占该记录；重复点击不能形成第二个归档请求。
    ///
    /// @author kongweiguang
    pub(super) fn begin_recovery_dismissal(&mut self, id: &TransferId) -> bool {
        self.pending_recovery_dismissals.insert(id.clone())
    }

    /// 无论成功、拒绝或取消都释放该行门禁，失败原因由状态栏保留。
    ///
    /// @author kongweiguang
    pub(super) fn finish_recovery_dismissal(&mut self, id: &TransferId) {
        self.pending_recovery_dismissals.remove(id);
    }

    /// 只投影当前行自己的等待状态，不能因另一条记录删除而禁用全部恢复入口。
    ///
    /// @author kongweiguang
    pub(super) fn is_dismissing_recovery(&self, id: &TransferId) -> bool {
        self.pending_recovery_dismissals.contains(id)
    }

    /// 归档回执属于原面板，即使来源切换或恢复行消失也不能提前销毁其 owner。
    ///
    /// @author kongweiguang
    pub(super) fn has_pending_recovery_dismissal(&self) -> bool {
        !self.pending_recovery_dismissals.is_empty()
    }

    /// 清理会移除原任务，因此任一续传等待回执时都禁用清理入口。
    ///
    /// @author kongweiguang
    pub(super) fn has_pending_retry(&self) -> bool {
        !self.pending_retries.is_empty()
    }

    /// 清理跨来源固定目标；按钮资格也遵守面板级互斥，避免切页后发起竞争操作。
    ///
    /// @author kongweiguang
    pub(super) fn is_clearing_history(&self) -> bool {
        self.clear_completed_cancellation.is_some()
    }

    /// 同一面板只允许一个清理且不与续传或放弃并行，避免原任务先被移除后才尝试创建后继。
    ///
    /// @author kongweiguang
    pub(super) fn begin_clear_completed_history(&mut self) -> Option<CancellationToken> {
        if self.is_clearing_history() || self.has_pending_retry() || self.has_pending_discard() {
            return None;
        }
        let cancellation = CancellationToken::new();
        self.clear_completed_cancellation = Some(cancellation.clone());
        Some(cancellation)
    }

    /// 保持 busy 状态直到服务端确认结束，取消只通知用例，不提前释放重入门闩。
    ///
    /// @author kongweiguang
    pub(super) fn finish_clear_completed_history(&mut self) -> bool {
        self.clear_completed_origin = None;
        self.clear_completed_cancellation.take().is_some()
    }

    /// 用户取消只触发当前用例 token；应用层在删除线性化点前停止并保留记录。
    ///
    /// @author kongweiguang
    pub(super) fn cancel_clear_completed_history(&self) -> bool {
        let Some(cancellation) = self.clear_completed_cancellation.as_ref() else {
            return false;
        };
        cancellation.cancel();
        true
    }

    /// 其他来源的清理不得在当前面板显示为可取消的动作。
    ///
    /// @author kongweiguang
    pub(super) fn is_clearing_for_origin(&self, origin: Option<&TransferOrigin>) -> bool {
        self.clear_completed_cancellation.is_some()
            && self.clear_completed_origin.as_ref() == origin
    }
}

impl Drop for TransferQueueUi {
    /// 面板关闭时取消尚未越过删除线性化点的历史清理请求。
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        if let Some(cancellation) = self.clear_completed_cancellation.as_ref() {
            cancellation.cancel();
        }
    }
}

impl FilesPane {
    /// 后续传输按钮读取该值并写进 TransferRequest，入队后不会被 UI 更改影响。
    ///
    /// @author kongweiguang
    pub(super) fn set_conflict_policy(&mut self, policy: ConflictPolicy, cx: &mut Context<Self>) {
        self.queue.conflict_policy = policy;
        cx.notify();
    }

    /// 仅切换当前任务列表的展开状态，不为已经移除的维护界面读取冷档。
    ///
    /// @author kongweiguang
    pub(super) fn toggle_transfer_history(&mut self, cx: &mut Context<Self>) {
        self.queue.history_expanded = !self.queue.history_expanded;
        cx.notify();
    }

    /// 阻止来源页关闭后遗失待办入口；展开后回读服务快照，使定位展示不依赖面板缓存。
    ///
    /// @author kongweiguang
    pub(crate) fn reveal_transfer_queue(&mut self, cx: &mut Context<Self>) {
        self.queue.history_expanded = true;
        self.reload_transfers(cx);
        cx.notify();
    }

    /// 清理只针对点击时的来源，先释放终态资源并归档恢复副本；失败保留原 owner 供同一入口重试。
    /// 所有资源关闭共用绝对期限，未知提交、可信暂停和系统仍持有的暂存不参与清理。
    /// 成功由队列回读直接表达，不额外留下结果提示；取消和失败仍保留可查看的反馈。
    ///
    /// @author kongweiguang
    pub(super) fn clear_completed_transfer_history(&mut self, cx: &mut Context<Self>) {
        let kerminal_application::transfers::TransferQueryScope::Origins(origins) =
            self.current_source_scope.clone()
        else {
            return;
        };
        if origins.is_empty()
            || matches!(
                self.transfer_query_scope,
                kerminal_application::transfers::TransferQueryScope::All
            )
        {
            return;
        }
        let result_origin = self.transfer_origin.clone();
        let origin = self.transfer_origin.clone();
        let Some(cancellation) = self.queue.begin_clear_completed_history() else {
            self.status = Some(
                locale::text(
                    "传输历史正在清理。",
                    "Transfer history is already being cleared.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };
        self.queue.clear_completed_origin = origin;
        let transfers = self.transfers.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |task_cancellation| async move {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
                    let cleanup = async {
                        for summary in transfers.list_for_scope(&kerminal_application::transfers::TransferQueryScope::origins(origins.clone())).await {
                            if summary.cleanup_pending
                                && is_clearable_history(&summary)
                                && !transfers.is_drag_staging_pending_delivery(&summary.id)
                            {
                                transfers.retry_cleanup_until(&summary.id, deadline.into()).await?;
                            }
                        }
                        Ok::<(), kerminal_application::AppError>(())
                    };
                    task_cancellation.run_until_cancelled(cleanup).await
                        .ok_or_else(|| kerminal_application::AppError::cancelled("传输历史清理已取消"))??;
                    for origin in origins {
                        transfers.dismiss_completed_for_origin(&origin, task_cancellation.clone()).await?;
                    }
                    Ok(())
                })
                .await;
            cx.update(|app| {
                let _ = this.update(app, |pane, cx| {
                    pane.queue.finish_clear_completed_history();
                    if pane.transfer_origin != result_origin {
                        pane.reload_transfers(cx);
                        return;
                    }
                    pane.status = match result {
                        Ok(_) => {
                            pane.status_details_expanded = false;
                            None
                        }
                        Err(error)
                            if error.public_code()
                                == kerminal_application::PublicErrorCode::Cancelled =>
                        {
                            Some(locale::text(
                                "已取消历史清理；需要核对或仍待清理的任务继续保留。",
                                "History cleanup was cancelled; tasks needing review or resource cleanup remain.",
                            )
                            .to_string())
                        }
                        Err(error) => Some(crate::features::files::localized_error(&error)),
                    };
                    pane.reload_transfers(cx);
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// 取消当前清理尝试但保留 busy 状态，直到队列返回权威完成或取消结果。
    ///
    /// @author kongweiguang
    pub(super) fn cancel_completed_transfer_history(&mut self, cx: &mut Context<Self>) {
        if self
            .queue
            .is_clearing_for_origin(self.transfer_origin.as_ref())
            && self.queue.cancel_clear_completed_history()
        {
            self.status = Some(
                locale::text(
                    "已请求取消历史清理；正在确认任务状态。",
                    "History cleanup cancellation requested; confirming queue state.",
                )
                .to_string(),
            );
            cx.notify();
        }
    }

    /// 显式放弃已暂停任务：先确认待清理资源已释放，再归档断点记录并从活队列移除，避免暂停项变成僵尸项。
    /// 遵循与续传相同的来源/代次防串页门禁，失败保留原项并展示真实错误原因。
    ///
    /// @author kongweiguang
    pub(super) fn discard_paused_transfer(&mut self, id: TransferId, cx: &mut Context<Self>) {
        if !self.queue.begin_transfer_discard(id.clone()) {
            return;
        }
        let scope = self.transfer_query_scope.clone();
        let result_scope = scope.clone();
        let result_origin = self.transfer_origin.clone();
        let result_generation = self.transfer_query_generation;
        let transfers = self.transfers.clone();
        let executor = self.executor.clone();
        let discard_id = id.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancellation| async move {
                    let summary = transfers.get_for_scope(&discard_id, &scope).await?;
                    if summary.status != TransferStatus::Cancelled || !summary.resumable {
                        return Err(kerminal_application::AppError::conflict(
                            "该传输已不在可放弃的暂停状态",
                        ));
                    }
                    if summary.cleanup_pending {
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(30);
                        cancellation
                            .run_until_cancelled(
                                transfers.retry_cleanup_until(&discard_id, deadline.into()),
                            )
                            .await
                            .ok_or_else(|| {
                                kerminal_application::AppError::cancelled("放弃暂停传输已取消")
                            })??;
                    }
                    transfers.archive_recovery(&discard_id, cancellation).await
                })
                .await;
            cx.update(|app| {
                let _ = this.update(app, |pane, cx| {
                    pane.queue.finish_transfer_discard(&id);
                    if pane.transfer_query_scope != result_scope
                        || pane.transfer_origin != result_origin
                        || pane.transfer_query_generation != result_generation
                    {
                        pane.reload_transfers(cx);
                        cx.notify();
                        return;
                    }
                    pane.status = match result {
                        Ok(()) => None,
                        Err(error) => Some(crate::features::files::localized_error(&error)),
                    };
                    pane.reload_transfers(cx);
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// 单条恢复记录的人工删除先耐久归档证据再移出待处理列表；运行中 owner 由应用层拒绝。
    /// 侧栏与传输台共用同一入口；成功由行消失表达，失败保留原记录并回显原因。
    ///
    /// @author kongweiguang
    pub(super) fn dismiss_transfer_recovery(&mut self, id: TransferId, cx: &mut Context<Self>) {
        if !self.queue.begin_recovery_dismissal(&id) {
            return;
        }
        let result_origin = self.transfer_origin.clone();
        let transfers = self.transfers.clone();
        let executor = self.executor.clone();
        let dismiss_id = id.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancellation| async move {
                    transfers.archive_recovery(&dismiss_id, cancellation).await
                })
                .await;
            cx.update(|app| {
                let _ = this.update(app, |pane, cx| {
                    pane.queue.finish_recovery_dismissal(&id);
                    if pane.transfer_origin != result_origin {
                        pane.reload_transfers(cx);
                        cx.notify();
                        return;
                    }
                    pane.status = match result {
                        Ok(()) => None,
                        Err(error) => Some(crate::features::files::localized_error(&error)),
                    };
                    pane.reload_transfers(cx);
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/files_transfer_queue_state.rs"]
mod tests;
