//! Before closing the workspace source, read the real queue owner and restore orphaned objects to avoid the UI cache from taking on lifecycle decisions.
//!
//! @author kongweiguang

use std::collections::HashSet;

use kerminal_domain::files::{TransferFailureKind, TransferSummary};
use tokio_util::sync::CancellationToken;

use super::{TransferRecord, TransferService, is_terminal};
use crate::{
    AppError, AppResult,
    transfers::{TransferOrigin, TransferQueryScope},
};

impl TransferService {
    /// It is compatible with single-source closed access points. It is recommended to reuse the unified range of gateways to avoid different lifecycle rules for aliases after migration and old pages.
    ///
    /// @author kongweiguang
    pub async fn origin_has_close_blockers(
        &self,
        origin: &TransferOrigin,
        cancellation: CancellationToken,
    ) -> AppResult<bool> {
        self.scope_has_close_blockers(&TransferQueryScope::origins([origin.clone()]), cancellation)
            .await
    }

    /// Cancel all checks to verify the actual owners of all sources and restore orphaned items. No errors in any queries or cancellations can be allowed to lead to the closure of these items.
    ///
    /// @author kongweiguang
    pub async fn scope_has_close_blockers(
        &self,
        scope: &TransferQueryScope,
        cancellation: CancellationToken,
    ) -> AppResult<bool> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("传输关闭状态核对已取消"));
        }
        let recovery = self
            .list_recovery_for_scope(scope, cancellation.clone())
            .await?;
        let records = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                return Err(AppError::cancelled("传输关闭状态核对已取消"));
            }
            records = self.inner.records.lock() => records,
        };
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("传输关闭状态核对已取消"));
        }
        let live_records = records
            .values()
            .filter(|record| scope.matches_origin(record.origin.as_ref()))
            .collect::<Vec<_>>();
        let live_ids = live_records
            .iter()
            .map(|record| record.summary().id)
            .collect::<HashSet<_>>();
        if live_records
            .iter()
            .any(|record| live_transfer_blocks_close(record, self))
        {
            return Ok(true);
        }

        Ok(recovery
            .iter()
            .any(|record| recovery_orphan_blocks_close(record, &live_ids)))
    }
}

/// Merge the actual end state of the queue owner with the pending status visible in the panel, to prevent the final snapshot from being earlier than the worker joins.
///
/// @author kongweiguang
fn live_transfer_blocks_close(record: &TransferRecord, service: &TransferService) -> bool {
    let summary = record.summary();
    let worker_finished = record.attempt_finished
        && !record.worker_join_pending
        && record
            .worker
            .as_ref()
            .is_none_or(|worker| worker.is_finished());
    transfer_summary_blocks_close(
        &summary,
        worker_finished,
        service.is_drag_staging_pending_delivery(&summary.id),
    )
}

/// Only summaries that still require user intervention can be canceled. Continued transmission, unknown submissions, and cleanup operations are synonymous with the concepts of “owner” and “transfer panel”.
///
/// @author kongweiguang
fn transfer_summary_blocks_close(
    summary: &TransferSummary,
    worker_finished: bool,
    pending_delivery: bool,
) -> bool {
    !worker_finished
        || !is_terminal(summary.status)
        || summary.cleanup_pending
        || summary.failure_kind == Some(TransferFailureKind::CommitUnknown)
        || summary.resumable
        || pending_delivery
}

/// When recording live events and IDs, it is necessary to refer to the state in which the system is currently operating. This helps prevent misjudgments—such as mistakenly considering a successful transaction as still pending—when actual pending transactions have already been cleared from the system.
///
/// @author kongweiguang
fn recovery_orphan_blocks_close(
    record: &super::super::TransferRecoveryRecord,
    live_ids: &HashSet<kerminal_domain::identity::TransferId>,
) -> bool {
    !live_ids.contains(&record.id)
        && (!record.archived
            || record.cleanup_pending
            || record.checkpoint.is_some()
            || !record.staging_ownership.is_empty()
            || record.drag_staging)
}

#[cfg(test)]
#[path = "../../../tests/unit/transfer_close_guard.rs"]
mod tests;
