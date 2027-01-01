//! The transfer strategy, refresh, and historical cleanup status of the file workspace.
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

/// Clean up the entry points while continuing to handle retries for resources in the final state. Unknown submissions and trusted pauses should still be retained. Do not lose any evidence due to simplified card management practices.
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

/// It only holds the queue status as displayed on the interface. The restoration of evidence and resource ownership remains under the maintenance of the application service.
pub(super) struct TransferQueueUi {
    pub(super) conflict_policy: ConflictPolicy,
    pub(super) history_expanded: bool,
    pub(super) list_scroll: gpui_kit::ScrollHandle,
    clear_completed_cancellation: Option<CancellationToken>,
    clear_completed_origin: Option<TransferOrigin>,
    pending_retries: BTreeSet<TransferId>,
    /// The local reentrancy guard in the cancel operation will lock the button immediately when the server returns `Cancelling` or before reaching the final state.
    pending_cancels: BTreeSet<TransferId>,
    /// Abandon the local reentrancy guard for paused tasks, which is mutually exclusive with resumption and historical cleanup operations, until the checkpoint archiving receipt is completed.
    pending_discards: BTreeSet<TransferId>,
    /// The deletion of a single recovery record can only be performed once. Once the deletion is completed, the corresponding row will be marked as invalid. Other rows can still be operated on independently.
    pending_recovery_dismissals: BTreeSet<TransferId>,
    pub(super) recovery_list_loading: bool,
    pub(super) recovery_list_error: Option<String>,
    refresh_gate: crate::primitives::RequestGate,
    uncertain_refresh_pending: bool,
}

impl Default for TransferQueueUi {
    /// The current queue is expanded by default to allow for progress monitoring. The “Rename” option prevents any unintended overwriting of the target.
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
    /// Deleting facts across snapshot generations allows for retention, and the final accepted reads are used to read-back the directory, thereby avoiding the loss of late-found results due to compensation.
    ///
    /// @author kongweiguang
    pub(super) fn mark_uncertain_transfer_change(&mut self) {
        self.uncertain_refresh_pending = true;
    }

    /// Read-back the deleted facts after merging them once; the failed paths can also be removed and conservative read-back can be performed.
    ///
    /// @author kongweiguang
    pub(super) fn take_uncertain_transfer_change(&mut self) -> bool {
        std::mem::take(&mut self.uncertain_refresh_pending)
    }

    /// Manual refresh and queue events share the same generation `RequestGate`. Therefore, any new reads will cause both the old active tasks and the recovered materials to become invalid at the same time.
    /// @author kongweiguang
    pub(super) fn begin_transfer_refresh(&mut self) -> u64 {
        let ticket = self.refresh_gate.begin();
        self.recovery_list_loading = true;
        ticket.generation()
    }

    /// The live queue, recovery materials, and error messages that are read at once share the same gate. Old snapshots cannot be processed separately.
    /// @author kongweiguang
    pub(super) fn accepts_transfer_refresh(&self, generation: u64) -> bool {
        self.refresh_gate.matches(generation)
    }

    /// The error in the recovery list is independent of the file directory status. Only the currently read receipts are accepted; old errors will only be cleared after successful recovery.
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

    /// Continuing transmission, historical cleanup, and abandonment actions are mutually exclusive. Resource cleanup and re-enqueue share the busy state. The gate is not released until the actual acknowledgment is received.
    ///
    /// @author kongweiguang
    pub(super) fn begin_transfer_retry(&mut self, id: TransferId) -> bool {
        self.clear_completed_cancellation.is_none()
            && !self.pending_discards.contains(&id)
            && self.pending_retries.insert(id)
    }

    /// Even if the user has switched to a different source, it is still necessary to release the original task’s gate to prevent buttons from becoming permanently disabled after returning to the original page.
    ///
    /// @author kongweiguang
    pub(super) fn finish_transfer_retry(&mut self, id: &TransferId) {
        self.pending_retries.remove(id);
    }

    /// The request startup is managed separately from the actual queue progress. Feedback can be provided immediately even when waiting for a lock or when the original worker is still in the process of finishing its tasks.
    ///
    /// @author kongweiguang
    pub(super) fn is_retrying_transfer(&self, id: &TransferId) -> bool {
        self.pending_retries.contains(id)
    }

    /// After the cancel request is sent, the original button should be locked to prevent repeated cancellation attempts due to multiple clicks.
    ///
    /// @author kongweiguang
    pub(super) fn begin_transfer_cancel(&mut self, id: TransferId) -> bool {
        self.pending_cancels.insert(id)
    }

    /// Whether the cancel operation is successful or not, the local gate will be released. The subsequent status will be based on the queue snapshot.
    ///
    /// @author kongweiguang
    pub(super) fn finish_transfer_cancel(&mut self, id: &TransferId) {
        self.pending_cancels.remove(id);
    }

    /// Combining the local in-transit collection with the status of the server `Cancelling`, the cancel button immediately enters a disabled state.
    ///
    /// @author kongweiguang
    pub(super) fn is_cancelling_transfer(&self, id: &TransferId) -> bool {
        self.pending_cancels.contains(id)
    }

    /// Abandoning a paused task will cause the checkpoint to be archived and the original task to be removed. Therefore, this action must be used in conjunction with retransmission and historical cleanup processes, until the confirmation message is completed.
    ///
    /// @author kongweiguang
    pub(super) fn begin_transfer_discard(&mut self, id: TransferId) -> bool {
        self.clear_completed_cancellation.is_none()
            && !self.pending_retries.contains(&id)
            && self.pending_discards.insert(id)
    }

    /// After the return receipt is received, the gate is released. If there is a failure, the original suspension item and error reasons are retained for the user to review or try again.
    ///
    /// @author kongweiguang
    pub(super) fn finish_transfer_discard(&mut self, id: &TransferId) {
        self.pending_discards.remove(id);
    }

    /// Only the abandoned tasks of the current row are projected, thereby avoiding affecting other paused tasks in the same queue.
    ///
    /// @author kongweiguang
    pub(super) fn is_discarding_transfer(&self, id: &TransferId) -> bool {
        self.pending_discards.contains(id)
    }

    /// When any paused item is being abandoned and archived at a breakpoint, it prevents the early cleanup of history or the termination of the host receipt owner.
    ///
    /// @author kongweiguang
    pub(super) fn has_pending_discard(&self) -> bool {
        !self.pending_discards.is_empty()
    }

    /// Deleting a single recovery record will keep that record exclusive to the receipt list. Repeated clicks will not create another archiving request.
    ///
    /// @author kongweiguang
    pub(super) fn begin_recovery_dismissal(&mut self, id: &TransferId) -> bool {
        self.pending_recovery_dismissals.insert(id.clone())
    }

    /// Whether it is successful, rejected, or canceled, the gate will be released. The reason for the failure will be retained in the status bar.
    ///
    /// @author kongweiguang
    pub(super) fn finish_recovery_dismissal(&mut self, id: &TransferId) {
        self.pending_recovery_dismissals.remove(id);
    }

    /// It only reflects the waiting status of the current row. It is not possible to disable all recovery entries due to the deletion of another record.
    ///
    /// @author kongweiguang
    pub(super) fn is_dismissing_recovery(&self, id: &TransferId) -> bool {
        self.pending_recovery_dismissals.contains(id)
    }

    /// The archive receipt belongs to the original panel. Even if the source is changed or the row is removed, its owner cannot be destroyed prematurely.
    ///
    /// @author kongweiguang
    pub(super) fn has_pending_recovery_dismissal(&self) -> bool {
        !self.pending_recovery_dismissals.is_empty()
    }

    /// Cleanup will remove the original task. Therefore, any attempt to use the cleanup mechanism while the task is still waiting for a response from the recipient will fail.
    ///
    /// @author kongweiguang
    pub(super) fn has_pending_retry(&self) -> bool {
        !self.pending_retries.is_empty()
    }

    /// Clean up fixed targets across various sources. The availability of these buttons also follows panel-level rules to prevent conflicting operations after switching between panels.
    ///
    /// @author kongweiguang
    pub(super) fn is_clearing_history(&self) -> bool {
        self.clear_completed_cancellation.is_some()
    }

    /// Only one cleanup operation is allowed per panel. This process should not be conducted simultaneously with any attempts to resume or abort the current task. This ensures that the original task is completed before attempting to create a successor task.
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

    /// Stay in the busy state until the server confirms completion. Cancel notifications for the use case, but do not release the reentrancy state in advance.
    ///
    /// @author kongweiguang
    pub(super) fn finish_clear_completed_history(&mut self) -> bool {
        self.clear_completed_origin = None;
        self.clear_completed_cancellation.take().is_some()
    }

    /// The user cancel operation only triggers the current use case token; the application layer stops before deleting the linearization point and retains the records.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_clear_completed_history(&self) -> bool {
        let Some(cancellation) = self.clear_completed_cancellation.as_ref() else {
            return false;
        };
        cancellation.cancel();
        true
    }

    /// Cleanup from other sources cannot be canceled in the current panel.
    ///
    /// @author kongweiguang
    pub(super) fn is_clearing_for_origin(&self, origin: Option<&TransferOrigin>) -> bool {
        self.clear_completed_cancellation.is_some()
            && self.clear_completed_origin.as_ref() == origin
    }
}

impl Drop for TransferQueueUi {
    /// Cancel any historical cleanup requests that have not yet crossed the deletion threshold when the panel is closed.
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        if let Some(cancellation) = self.clear_completed_cancellation.as_ref() {
            cancellation.cancel();
        }
    }
}

impl FilesPane {
    /// The subsequent transmission button reads this value and writes it into the TransferRequest object. After being added to the queue, this value remains unaltered by any changes made through the UI interface.
    ///
    /// @author kongweiguang
    pub(super) fn set_conflict_policy(&mut self, policy: ConflictPolicy, cx: &mut Context<Self>) {
        self.queue.conflict_policy = policy;
        cx.notify();
    }

    /// Only changes the display state of the current task list. It does not read any data from the already removed maintenance interfaces.
    ///
    /// @author kongweiguang
    pub(super) fn toggle_transfer_history(&mut self, cx: &mut Context<Self>) {
        self.queue.history_expanded = !self.queue.history_expanded;
        cx.notify();
    }

    /// Prevent the loss of the pending entry after the source page is closed; read-back the snapshot of the service after expansion, so that the positioning display does not depend on panel caching.
    ///
    /// @author kongweiguang
    pub(crate) fn reveal_transfer_queue(&mut self, cx: &mut Context<Self>) {
        self.queue.history_expanded = true;
        self.reload_transfers(cx);
        cx.notify();
    }

    /// The cleanup only targets the source during the read-back process. It first releases
    /// resources in the final state and archives the restored copies. For failures, the original
    /// owner is retained for retrying at the same entry. All resources have a fixed expiration
    /// time. Unknown submissions, trusted pauses, and temporarily held resources are not included
    /// in the cleanup process. Successes are directly indicated by the read-back from the queue,
    /// without additional result notifications. Cancelations and failures still provide feedback
    /// that can be viewed.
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

    /// Cancel the current cleanup attempt but keep the “busy” status until the queue returns an authoritative completion or cancellation result.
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

    /// Explicitly abandon the paused task: First, ensure that the resources to be cleaned up have
    /// been released. Then, archive the breakpoint records and remove them from the active queue,
    /// to prevent paused items from becoming zombie items. Follow the same source/generation-based
    /// anti-duplication rules as for resending. If there is a failure, retain the original item and
    /// display the actual error cause.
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

    /// For each individual recovery record, the process involves manually deleting it, then
    /// archiving the relevant evidence, and finally removing it from the pending list. During
    /// execution, the request from the “owner” is rejected by the application layer. The sidebar
    /// and the transmission interface share the same entry point. Successful cases are marked as
    /// “gone from the list”, while failed attempts are retained in the records, along with details
    /// regarding the reasons for failure.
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
