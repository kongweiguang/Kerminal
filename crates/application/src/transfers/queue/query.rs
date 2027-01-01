//! The source collection only changes the query projections, while neither the queue creation source nor the evidence retrieval is affected.
//!
//! @author kongweiguang

use std::collections::HashSet;

use kerminal_domain::{files::TransferSummary, identity::TransferId};
use tokio_util::sync::CancellationToken;

use super::TransferService;
use crate::{
    AppError, AppResult,
    transfers::{TransferQueryScope, TransferRecoveryRecord},
};

impl TransferService {
    /// All reused authoritative global snapshots are projected within the same record lock, maintaining global sequence sorting and unique IDs.
    ///
    /// @author kongweiguang
    pub async fn list_for_scope(&self, scope: &TransferQueryScope) -> Vec<TransferSummary> {
        if matches!(scope, TransferQueryScope::All) {
            return self.list().await;
        }
        let records = self.inner.records.lock().await;
        let mut ordered = records
            .values()
            .filter(|record| scope.matches_origin(record.origin.as_ref()))
            .collect::<Vec<_>>();
        ordered.sort_unstable_by_key(|record| std::cmp::Reverse(record.sequence));
        ordered.into_iter().map(|record| record.summary()).collect()
    }

    /// Only the current active records are authorized for this single action. The “All” option retains the ability to drag and drop items from the global list, but no sorting or processing is performed on those items.
    ///
    /// @author kongweiguang
    pub async fn get_for_scope(
        &self,
        id: &TransferId,
        scope: &TransferQueryScope,
    ) -> AppResult<TransferSummary> {
        let records = self.inner.records.lock().await;
        if matches!(scope, TransferQueryScope::All) {
            // Maintain the same locking order and cleanup mechanisms as used for the list. This helps prevent any remaining markers from interfering with subsequent task operations.
            self.inner
                .drag_staging_ids
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .retain(|id, _| records.contains_key(id));
        }
        records
            .get(id)
            .filter(|record| scope.matches_origin(record.origin.as_ref()))
            .map(|record| record.summary())
            .ok_or_else(|| AppError::not_found("传输任务不属于当前查询范围"))
    }

    /// Only those records with evidence of successful recovery queries will be selected for processing. Records with duplicate IDs will be removed. No attempt will be made to revive live records using aggregated aliases, nor will old, unbound items be discarded.
    ///
    /// @author kongweiguang
    pub async fn list_recovery_for_scope(
        &self,
        scope: &TransferQueryScope,
        cancellation: CancellationToken,
    ) -> AppResult<Vec<TransferRecoveryRecord>> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("传输恢复范围查询已取消"));
        }
        // Read-only queries can be canceled; cancellations cannot be masked by successful storage delays or queue lock waits.
        let mut records = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                return Err(AppError::cancelled("传输恢复范围查询已取消"));
            }
            records = self.list_recovery(cancellation.clone()) => records?,
        };
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("传输恢复范围查询已取消"));
        }
        let mut seen = HashSet::new();
        records.retain(|record| {
            scope.matches_origin(record.origin.as_ref()) && seen.insert(record.id.clone())
        });
        Ok(records)
    }
}
