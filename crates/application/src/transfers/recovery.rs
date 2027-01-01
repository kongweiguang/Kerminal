//! After a transmission interruption, only verifiable facts are saved. Connections, credentials, and runtime cleanup objects are not serialized.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, sync::Arc};

use async_trait::async_trait;
use kerminal_domain::{
    files::{FileEndpoint, TransferRequest},
    identity::TransferId,
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::TransferCheckpoint;
use crate::{AppError, AppResult};

/// The “Verification” step only involves reviewing the evidence that has been retrieved. “Matches” are not considered to indicate successful completion of the transaction, and automatic retries are not allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferRecoveryInspection {
    DestinationMatches,
    DestinationMissing,
    DestinationDiffers,
    Insufficient,
}

/// Temporary storage of registrations is a necessary step before creation. It does not indicate that the object has actually been created. Any cleanup operations require reverification of the token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferStagingOwnership {
    pub staging_destination: FileEndpoint,
    pub actual_destination: FileEndpoint,
    pub staging_owner: TransferId,
    pub staging_token: String,
}

/// The recovery process now separates records from active tasks. Restarting the system will not create new workers, nor will it restore any expired external target leases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferRecoveryRecord {
    pub id: TransferId,
    /// Old records and non-workplace calls remain unallocated, without inferring the ownership of hosts or directories.
    pub origin: Option<super::TransferOrigin>,
    pub request: TransferRequest,
    /// This record only describes the temporary storage process on the local machine before the data is transferred out. It cannot be interpreted as a confirmation that the replication operation has been successfully completed by the system.
    pub drag_staging: bool,
    pub actual_destination: Option<FileEndpoint>,
    pub checkpoint: Option<TransferCheckpoint>,
    pub staging_ownership: Vec<TransferStagingOwnership>,
    pub cleanup_pending: bool,
    pub commit_unknown: bool,
    pub inspection: TransferRecoveryInspection,
    /// Artificial archiving does not modify the conclusions drawn from the evidence; unknown results and ownership information can still be viewed in the archive history.
    pub archived: bool,
}

impl TransferRecoveryRecord {
    /// When there are no active tasks available, only those records with no pending items can be deleted. Breakpoints, temporary saves, and submissions that are unknown in nature cannot be cleared simply by interacting with the interface.
    ///
    /// @author kongweiguang
    pub fn can_dismiss_without_live_task(&self) -> bool {
        !self.archived
            && !self.drag_staging
            && !self.cleanup_pending
            && !self.commit_unknown
            && self.checkpoint.is_none()
            && self.staging_ownership.is_empty()
    }
}

/// Cold archives are organized in pages, with the order of pages being based on storage stability. Infinite amounts of historical data are not loaded into memory at once, and it’s not claimed that IDs follow a chronological order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferRecoveryPage {
    pub records: Vec<TransferRecoveryRecord>,
    pub next_cursor: Option<TransferId>,
}

/// The upper limit of single-page usage is determined by both use cases and storage resources, thereby preventing the caller from bypassing the UI to increase historical read budgets.
pub const MAX_TRANSFER_ARCHIVE_PAGE_SIZE: usize = 100;

/// The storage uses typed snapshot data; each upsert operation must be completed atomically. If it fails, granting write permissions is prohibited.
#[async_trait]
pub trait TransferRecoveryRepository: Send + Sync + 'static {
    /// Only items that need to be restored are listed; missing files indicate that this is the first time the program has been run. Damaged documents cannot be restored, and empty records can be overwritten.
    async fn list(&self, cancellation: CancellationToken)
    -> AppResult<Vec<TransferRecoveryRecord>>;

    /// The atomic storage mechanism ensures that only the latest information associated with a single “owner” is retained; all other records must not be lost.
    async fn upsert(
        &self,
        record: TransferRecoveryRecord,
        cancellation: CancellationToken,
    ) -> AppResult<()>;

    /// The recovery materials can only be deleted after the application has reached a complete final state, and all resources have been released and confirmed.
    async fn remove(&self, id: &TransferId, cancellation: CancellationToken) -> AppResult<()>;

    /// First, preserve the complete archived evidence with idempotence, and then remove the capacity that needs to be restored. Repeated calls must be idempotent and must not overwrite the archived facts.
    async fn archive(&self, id: &TransferId, cancellation: CancellationToken) -> AppResult<()>;

    /// The cursor represents the original ID returned last. Reading continues in a stable order based on the storage structure. Archived items cannot be re-entered into the transmission or verification process.
    async fn list_archived(
        &self,
        cursor: Option<TransferId>,
        limit: usize,
        cancellation: CancellationToken,
    ) -> AppResult<TransferRecoveryPage>;
}

/// Unit tests and non-persistent embedded components utilize memory repositories. For formal desktop applications, files must be explicitly assembled to achieve the desired functionality.
#[derive(Clone, Default)]
pub struct InMemoryTransferRecoveryRepository {
    records: Arc<Mutex<BTreeMap<TransferId, TransferRecoveryRecord>>>,
}

#[async_trait]
impl TransferRecoveryRepository for InMemoryTransferRecoveryRepository {
    /// Only those records that need to be restored are returned. This ensures that the memory implementation does not expose the archived data as valid transactions again.
    /// @author kongweiguang
    async fn list(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<Vec<TransferRecoveryRecord>> {
        ensure_not_cancelled(&cancellation)?;
        Ok(self
            .records
            .lock()
            .await
            .values()
            .filter(|record| !record.archived)
            .cloned()
            .collect())
    }

    /// Archiving is an irreversible process. Regular progress reports or late notifications cannot be reissued or overwritten using upserts.
    /// @author kongweiguang
    async fn upsert(
        &self,
        record: TransferRecoveryRecord,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        ensure_not_cancelled(&cancellation)?;
        let mut records = self.records.lock().await;
        if record.archived
            || records
                .get(&record.id)
                .is_some_and(|current| current.archived)
        {
            return Err(AppError::conflict("已归档证据不能由传输更新覆盖"));
        }
        records.insert(record.id.clone(), record);
        Ok(())
    }

    /// Deletion only applies to items that need to be restored. Evidence that has been manually archived cannot be removed by default.
    /// @author kongweiguang
    async fn remove(&self, id: &TransferId, cancellation: CancellationToken) -> AppResult<()> {
        ensure_not_cancelled(&cancellation)?;
        let mut records = self.records.lock().await;
        if records.get(id).is_some_and(|record| !record.archived) {
            records.remove(id);
        }
        Ok(())
    }

    /// Only the archiving flag is changed within the same lock. This ensures that complete evidence remains intact. Repeated archiving will not reset the verification results.
    /// @author kongweiguang
    async fn archive(&self, id: &TransferId, cancellation: CancellationToken) -> AppResult<()> {
        ensure_not_cancelled(&cancellation)?;
        let mut records = self.records.lock().await;
        let record = records
            .get_mut(id)
            .ok_or_else(|| AppError::not_found("传输恢复记录不存在"))?;
        record.archived = true;
        Ok(())
    }

    /// The memory test also follows the same page size and exclusive cursor constraints, ensuring that the test results are not affected by infinite reading operations.
    /// @author kongweiguang
    async fn list_archived(
        &self,
        cursor: Option<TransferId>,
        limit: usize,
        cancellation: CancellationToken,
    ) -> AppResult<TransferRecoveryPage> {
        ensure_not_cancelled(&cancellation)?;
        validate_archive_page_limit(limit)?;
        let records = self.records.lock().await;
        let mut page = records
            .values()
            .filter(|record| {
                record.archived && cursor.as_ref().is_none_or(|cursor| &record.id > cursor)
            })
            .take(limit + 1)
            .cloned()
            .collect::<Vec<_>>();
        let has_more = page.len() > limit;
        page.truncate(limit);
        let next_cursor = page
            .last()
            .filter(|_| has_more)
            .map(|record| record.id.clone());
        Ok(TransferRecoveryPage {
            records: page,
            next_cursor,
        })
    }
}

/// The upper limit is not a recommended value; all implementations and service calls must avoid reading data beyond the page limit or exceeding the budget allocated for such operations.
/// @author kongweiguang
pub(crate) fn validate_archive_page_limit(limit: usize) -> AppResult<()> {
    if (1..=MAX_TRANSFER_ARCHIVE_PAGE_SIZE).contains(&limit) {
        Ok(())
    } else {
        Err(AppError::invalid("归档分页数量必须在 1–100 之间"))
    }
}

/// The cancellation of storage and the cancellation of tasks are processed separately. Write operations that have already been atomically committed will be reported by the repository with authoritative results.
fn ensure_not_cancelled(cancellation: &CancellationToken) -> AppResult<()> {
    if cancellation.is_cancelled() {
        Err(AppError::cancelled("传输恢复记录操作已取消"))
    } else {
        Ok(())
    }
}
