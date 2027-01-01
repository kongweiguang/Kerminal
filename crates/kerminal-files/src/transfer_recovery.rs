//! The atomic storage of the currently transmitted recovery material; running leases, authentication, and process handles do not enter the disk model.
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    transfers::{
        MAX_TRANSFER_ARCHIVE_PAGE_SIZE, TransferCheckpoint, TransferOrigin,
        TransferRecoveryInspection, TransferRecoveryPage, TransferRecoveryRecord,
        TransferRecoveryRepository, TransferStagingOwnership,
    },
};
use kerminal_domain::{
    files::{
        ConflictPolicy, ContainerRuntime, FileEndpoint, FileRevision, RemotePath, TransferKind,
        TransferRequest,
    },
    identity::{HostId, PaneId, TabId, TransferId},
};
use kerminal_storage::storage::{
    AtomicCommitError, CommitMode, StorageCoordinator, commit_staged_file,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const MAX_DOCUMENT_BYTES: u64 = 8 * 1024 * 1024;
const MAX_RECORDS: usize = 5_000;

/// Only parsed isolated or formally configured roots are accepted; all instances share the cross-process gate of the storage coordinator.
#[derive(Clone)]
pub struct JsonTransferRecoveryRepository {
    storage: Arc<StorageCoordinator>,
    lock: Arc<Mutex<()>>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RecoveryDocument {
    schema_version: u32,
    records: Vec<StoredRecord>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredRecord {
    id: TransferId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<StoredOrigin>,
    #[serde(default, skip_serializing_if = "is_false")]
    drag_staging: bool,
    source: StoredEndpoint,
    destination: StoredEndpoint,
    kind: String,
    conflict_policy: String,
    idle_timeout_seconds: Option<u16>,
    actual_destination: Option<StoredEndpoint>,
    checkpoint: Option<StoredCheckpoint>,
    staging_ownership: Vec<StoredStagingOwnership>,
    cleanup_pending: bool,
    commit_unknown: bool,
    inspection: String,
    archived: bool,
}

/// The persistence source is independent of the application model. When old documents lack this field, it remains unassigned.
#[derive(Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum StoredOrigin {
    TerminalPane { pane_id: PaneId },
    SftpWorkspace { tab_id: TabId },
    WorkspaceFile { tab_id: TabId },
    SharedWorkbench,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum StoredEndpoint {
    Local {
        path: PathBuf,
    },
    Remote {
        host_id: HostId,
        path: String,
    },
    Container {
        host_id: Option<HostId>,
        runtime: ContainerRuntime,
        container_id: String,
        path: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredCheckpoint {
    source_size: u64,
    source_modified: Option<String>,
    source_permissions: Option<u32>,
    source_content_digest: Option<String>,
    confirmed_bytes: u64,
    confirmed_prefix_sha256: String,
    staging_owner: TransferId,
    staging_destination: StoredEndpoint,
    staging_token: String,
    actual_destination: StoredEndpoint,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredStagingOwnership {
    staging_destination: StoredEndpoint,
    actual_destination: StoredEndpoint,
    staging_owner: TransferId,
    staging_token: String,
}

impl JsonTransferRecoveryRepository {
    /// When used independently, the construction does not access the file system. The desktop combination root should inject a shared coordinator to avoid conflicts with locks within the same process.
    ///
    /// @author kongweiguang
    pub fn new(config_root: impl Into<PathBuf>) -> Self {
        Self::with_storage_coordinator(StorageCoordinator::new(config_root))
    }

    /// Share the same process lock and root directory lock with adapters such as configuration and
    /// known_hosts, to avoid misclassification of concurrent operations as external deadlocks. Do
    /// not create a new coordinator within the repository: independent Mutexes will ensure that
    /// legitimate concurrent operations are treated as “locked” immediately.
    ///
    /// @author kongweiguang
    pub fn with_storage_coordinator(storage: StorageCoordinator) -> Self {
        Self {
            storage: Arc::new(storage),
            lock: Arc::new(Mutex::new(())),
        }
    }

    /// Both active mode and cold mode use the cross-process root lock. Reading data does not
    /// involve implicit relocation; only explicit write operations will be executed, with archiving
    /// occurring before removal. The specific source of root lock errors is left to the caller to
    /// handle explicitly. Lock contention is not disguised as an empty list, nor is it handled
    /// through implicit retries.
    /// @author kongweiguang
    async fn transact<T: Send + 'static>(
        &self,
        cancellation: CancellationToken,
        update: impl FnOnce(
            &Path,
            &mut Vec<TransferRecoveryRecord>,
            &CancellationToken,
        ) -> AppResult<(T, bool)>
        + Send
        + 'static,
    ) -> AppResult<T> {
        let _guard = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(AppError::cancelled("恢复材料操作已取消")),
            guard = self.lock.lock() => guard,
        };
        let storage = self.storage.clone();
        tokio::task::spawn_blocking(move || {
            if cancellation.is_cancelled() {
                return Err(AppError::cancelled("恢复材料操作已取消"));
            }
            let _storage_guard = storage.lock().map_err(|source| {
                AppError::infrastructure_with_source("无法取得恢复材料存储锁", source)
            })?;
            let path = storage.root().join("data").join("transfer-recovery.json");
            let mut records = read_records(&path)?;
            let (result, changed) = update(&path, &mut records, &cancellation)?;
            if changed {
                write_records(&path, records, &cancellation)?;
            }
            Ok(result)
        })
        .await
        .map_err(|error| {
            AppError::outcome_unknown_with_source("恢复材料操作回执未知，请重新读取确认", error)
        })?
    }
}

#[async_trait]
impl TransferRecoveryRepository for JsonTransferRecoveryRepository {
    /// The items to be restored are read-only. Cold backup should be prioritized, and they must strictly match the dual-active states. The files cannot be automatically modified during startup.
    /// @author kongweiguang
    async fn list(
        &self,
        cancellation: CancellationToken,
    ) -> AppResult<Vec<TransferRecoveryRecord>> {
        self.transact(cancellation, |path, records, token| {
            let mut active = Vec::new();
            for record in records.iter() {
                ensure_not_cancelled(token)?;
                match read_archive(path, &record.id)? {
                    Some(archived) => compare_archived_record(record, &archived)?,
                    None if !record.archived => active.push(record.clone()),
                    None => {}
                }
            }
            Ok((active, false))
        })
        .await
    }

    /// Perform an idempotent operation before writing to free up the original capacity of the old archive. Cold archived IDs cannot be overwritten by late progress or regular upserts.
    /// @author kongweiguang
    async fn upsert(
        &self,
        record: TransferRecoveryRecord,
        cancellation: CancellationToken,
    ) -> AppResult<()> {
        self.transact(cancellation, move |path, records, token| {
            migrate_archived_records(path, records, token)?;
            if record.archived || read_archive(path, &record.id)?.is_some() {
                return Err(AppError::conflict("已归档证据不能由传输更新覆盖"));
            }
            if let Some(current) = records.iter_mut().find(|current| current.id == record.id) {
                *current = record;
            } else {
                records.push(record);
            }
            Ok(((), true))
        })
        .await
    }

    /// Only the active archives are deleted; cold archives are not removed. When moving old archives, all relevant evidence must be saved first, after which the original storage space can be released.
    /// @author kongweiguang
    async fn remove(&self, id: &TransferId, cancellation: CancellationToken) -> AppResult<()> {
        let id = id.clone();
        self.transact(cancellation, move |path, records, token| {
            let before = records.len();
            migrate_archived_records(path, records, token)?;
            records.retain(|record| record.id != id);
            Ok(((), records.len() != before))
        })
        .await
    }

    /// Only after the cold submission confirmation can the atoms be removed from the active state; the duplicate copies left by interruptions can only converge under identical conditions.
    /// @author kongweiguang
    async fn archive(&self, id: &TransferId, cancellation: CancellationToken) -> AppResult<()> {
        let id = id.clone();
        self.transact(cancellation, move |path, records, token| {
            let before = records.len();
            migrate_archived_records(path, records, token)?;
            if let Some(record) = records.iter().find(|record| record.id == id) {
                store_archive(path, record, token)?;
                records.retain(|record| record.id != id);
            } else if read_archive(path, &id)?.is_none() {
                return Err(AppError::not_found("传输恢复记录不存在"));
            }
            Ok(((), records.len() != before))
        })
        .await
    }

    /// When scanning the directory, only the first limit+1 keys are retained. Only the pages returned during deserialization are considered. All previously active entries are also included in this stable pagination mechanism.
    /// @author kongweiguang
    async fn list_archived(
        &self,
        cursor: Option<TransferId>,
        limit: usize,
        cancellation: CancellationToken,
    ) -> AppResult<TransferRecoveryPage> {
        if !(1..=MAX_TRANSFER_ARCHIVE_PAGE_SIZE).contains(&limit) {
            return Err(AppError::invalid("归档分页数量必须在 1–100 之间"));
        }
        self.transact(cancellation, move |path, records, token| {
            Ok((
                read_archive_page(path, records, cursor.as_ref(), limit, token)?,
                false,
            ))
        })
        .await
    }
}

/// The path uses fixed SHA256-based keys for identification, ensuring compatibility with older, opaque IDs without the need for path injection or overly long file names.
/// @author kongweiguang
fn archive_key(id: &TransferId) -> String {
    kerminal_storage::encode_lower_hex(&Sha256::digest(id.as_str().as_bytes()))
}

/// Both “cold storage” and “active state” belong to the same configuration category. Directory links or other objects cannot serve as new targets for restoration purposes.
/// @author kongweiguang
fn archive_directory(active_path: &Path) -> AppResult<PathBuf> {
    let directory = active_path
        .parent()
        .ok_or_else(corrupt)?
        .join("transfer-recovery-archive");
    match fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(error)),
        Ok(_) => return Err(corrupt()),
    }
    Ok(directory)
}

/// The single file must use the original schema and validation tools. The file name, record ID, and archiving flag must all be consistent. Half-files or files with incorrect timestamps will not be accepted.
/// @author kongweiguang
fn read_archive(active_path: &Path, id: &TransferId) -> AppResult<Option<TransferRecoveryRecord>> {
    read_archive_key(active_path, &archive_key(id)).and_then(|record| {
        if record.as_ref().is_some_and(|record| &record.id != id) {
            Err(corrupt())
        } else {
            Ok(record)
        }
    })
}

/// Paging reads a copy of the cold storage file using the fixed-file key. Files that do not match the specified content ID will be rejected. Additionally, evidence cannot be overwritten if there is a hash collision.
/// @author kongweiguang
fn read_archive_key(active_path: &Path, key: &str) -> AppResult<Option<TransferRecoveryRecord>> {
    let path = archive_directory(active_path)?.join(format!("{key}.json"));
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(error)),
        Ok(_) => {}
    }
    let mut records = read_records(&path)?;
    if records.len() != 1 || !records[0].archived || archive_key(&records[0].id) != key {
        return Err(corrupt());
    }
    Ok(records.pop())
}

/// Only the archive flag can change from false to true. Ownership, checkpoint, unknown flags, and other related information will remain intact, field by field.
/// @author kongweiguang
fn compare_archived_record(
    active: &TransferRecoveryRecord,
    archived: &TransferRecoveryRecord,
) -> AppResult<()> {
    let mut expected = active.clone();
    expected.archived = true;
    if &expected == archived {
        Ok(())
    } else {
        Err(AppError::conflict(
            "冷归档与待恢复材料事实不一致；原证据均已保留",
        ))
    }
}

/// For cold archives, the existing data is used to submit and preserve complete evidence. Existing archives are only compared without being updated. Unknown receipts are retained in an active state for read-back purposes.
/// @author kongweiguang
fn store_archive(
    active_path: &Path,
    record: &TransferRecoveryRecord,
    cancellation: &CancellationToken,
) -> AppResult<()> {
    ensure_not_cancelled(cancellation)?;
    if let Some(archived) = read_archive(active_path, &record.id)? {
        compare_archived_record(record, &archived)?;
    } else {
        let mut archived = record.clone();
        archived.archived = true;
        let path =
            archive_directory(active_path)?.join(format!("{}.json", archive_key(&record.id)));
        write_document(&path, vec![archived], cancellation, true)?;
    }
    let path = archive_directory(active_path)?.join(format!("{}.json", archive_key(&record.id)));
    // Reading back to the cold state does not mean that the previously unknown submissions have been confirmed as valid. Only after synchronization again can the only old receipt of the active state be deleted.
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .and_then(|file| file.sync_all())
        .map_err(|error| {
            AppError::outcome_unknown_with_source("归档耐久性尚未确认；原待恢复材料保留", error)
        })?;
    #[cfg(unix)]
    for directory in [path.parent(), path.parent().and_then(Path::parent)]
        .into_iter()
        .flatten()
    {
        fs::File::open(directory)
            .and_then(|file| file.sync_all())
            .map_err(|error| {
                AppError::outcome_unknown_with_source(
                    "归档目录耐久性尚未确认；原待恢复材料保留",
                    error,
                )
            })?;
    }
    Ok(())
}

/// Only when the operation is clearly specified will old files be migrated or duplicate files be consolidated. Any failure in cold storage process will prevent new I/O operations from proceeding, and the original active documents will remain intact.
/// @author kongweiguang
fn migrate_archived_records(
    path: &Path,
    records: &mut Vec<TransferRecoveryRecord>,
    cancellation: &CancellationToken,
) -> AppResult<()> {
    let mut archived_ids = HashSet::new();
    for record in records.iter() {
        ensure_not_cancelled(cancellation)?;
        if record.archived || read_archive(path, &record.id)?.is_some() {
            store_archive(path, record, cancellation)?;
            archived_ids.insert(record.id.clone());
        }
    }
    records.retain(|record| !archived_ids.contains(&record.id));
    Ok(())
}

/// The memory scan includes a single page along with a sentinel mechanism. No full historical index is created; exception-related entries are not considered to exist at all.
/// @author kongweiguang
fn read_archive_page(
    path: &Path,
    active: &[TransferRecoveryRecord],
    cursor: Option<&TransferId>,
    limit: usize,
    cancellation: &CancellationToken,
) -> AppResult<TransferRecoveryPage> {
    let after = cursor.map(archive_key);
    let mut keys = BTreeMap::<String, Option<TransferRecoveryRecord>>::new();
    for record in active.iter().filter(|record| record.archived) {
        let key = archive_key(&record.id);
        if after.as_ref().is_none_or(|after| &key > after) {
            keys.insert(key, Some(record.clone()));
            if keys.len() > limit + 1 {
                keys.pop_last();
            }
        }
    }
    let directory = archive_directory(path)?;
    match fs::read_dir(directory) {
        Ok(entries) => {
            for entry in entries {
                ensure_not_cancelled(cancellation)?;
                let entry = entry.map_err(io_error)?;
                let kind = entry.file_type().map_err(io_error)?;
                if !kind.is_file() || kind.is_symlink() {
                    return Err(corrupt());
                }
                let name = entry.file_name();
                let name = name.to_str().ok_or_else(corrupt)?;
                // It only recognizes the fixed random temporary storage names used in this warehouse. Any unknown directory items must be reported as damaged and retained.
                if name
                    .strip_prefix(".kr-")
                    .and_then(|nonce| nonce.strip_suffix(".tmp"))
                    .is_some_and(valid_staging_token)
                {
                    continue;
                }
                let key = name
                    .strip_suffix(".json")
                    .filter(|key| {
                        key.len() == 64
                            && key
                                .bytes()
                                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                    })
                    .ok_or_else(corrupt)?;
                if after.as_ref().is_none_or(|after| key > after.as_str()) {
                    keys.entry(key.to_owned()).or_insert(None);
                    if keys.len() > limit + 1 {
                        keys.pop_last();
                    }
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(error)),
    }
    let has_more = keys.len() > limit;
    let mut records = Vec::with_capacity(limit);
    for (key, legacy) in keys.into_iter().take(limit) {
        ensure_not_cancelled(cancellation)?;
        let record = match read_archive_key(path, &key)? {
            Some(archived) => {
                if let Some(original) = legacy.as_ref() {
                    compare_archived_record(original, &archived)?;
                }
                if let Some(original) = active.iter().find(|record| record.id == archived.id) {
                    compare_archived_record(original, &archived)?;
                }
                archived
            }
            None => legacy.ok_or_else(corrupt)?,
        };
        records.push(record);
    }
    let next_cursor = records
        .last()
        .filter(|_| has_more)
        .map(|record| record.id.clone());
    Ok(TransferRecoveryPage {
        records,
        next_cursor,
    })
}

/// The cancel operation only takes effect before the persistence linearization. Saved cold saves cannot be rolled back or discarded due to the cancel operation in the UI.
/// @author kongweiguang
fn ensure_not_cancelled(cancellation: &CancellationToken) -> AppResult<()> {
    if cancellation.is_cancelled() {
        Err(AppError::cancelled("恢复材料操作已取消"))
    } else {
        Ok(())
    }
}

/// Migrate data using the same parser. Only the current format is verified; no attempts are made to infer tasks from old PIDs, leases, or temporary files.
pub fn validate_transfer_recovery_document(source: &str) -> AppResult<()> {
    decode_records(source).map(|_| ())
}

/// Damage, future versions, and excessive data will all be prevented from being written. It cannot be set back to an empty storage.
fn decode_records(source: &str) -> AppResult<Vec<TransferRecoveryRecord>> {
    if source.len() as u64 > MAX_DOCUMENT_BYTES {
        return Err(corrupt());
    }
    let document: RecoveryDocument = serde_json::from_str(source).map_err(|_| corrupt())?;
    if !matches!(document.schema_version, 1..=3) || document.records.len() > MAX_RECORDS {
        return Err(corrupt());
    }
    let version = document.schema_version;
    let mut identities = HashSet::new();
    document
        .records
        .into_iter()
        .map(|stored| {
            if (version == 1 && stored.drag_staging) || (version < 3 && stored.origin.is_some()) {
                return Err(corrupt());
            }
            if !identities.insert(stored.id.clone()) {
                return Err(corrupt());
            }
            let record = stored.into_record()?;
            validate_record(&record)?;
            Ok(record)
        })
        .collect()
}

/// The target must be an ordinary file; symbolic links or directories are not considered reliable recovery sources, and will not be overwritten by subsequent atomic replacements.
fn read_records(path: &Path) -> AppResult<Vec<TransferRecoveryRecord>> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.is_file()
                && !metadata.file_type().is_symlink()
                && metadata.len() <= MAX_DOCUMENT_BYTES => {}
        Ok(_) => return Err(corrupt()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(io_error(error)),
    }
    decode_records(&fs::read_to_string(path).map_err(io_error)?)
}

/// Before writing, verify all facts thoroughly. Use random, temporary names for storage, and utilize existing atomic commits. Any unknown results should be recorded as evidence to prevent replay attacks.
/// @author kongweiguang
fn write_records(
    path: &Path,
    records: Vec<TransferRecoveryRecord>,
    cancellation: &CancellationToken,
) -> AppResult<()> {
    write_document(path, records, cancellation, false)
}

/// The "active" status allows for atomic replacements, while the "cold storage" mode only permits
/// exclusive new creations. Both modes use the same durability requirements and unknown response
/// categories. For cases with unknown results, the original system reasons are retained, while the
/// public documentation and temporary evidence remain unchanged.
/// @author kongweiguang
fn write_document(
    path: &Path,
    records: Vec<TransferRecoveryRecord>,
    cancellation: &CancellationToken,
    create_only: bool,
) -> AppResult<()> {
    if records.len() > MAX_RECORDS {
        return Err(AppError::conflict("传输恢复记录已达上限，请先核对归档"));
    }
    for record in &records {
        validate_record(record)?;
    }
    let document = RecoveryDocument {
        schema_version: if records.iter().any(|record| record.origin.is_some()) {
            3
        } else if records.iter().any(|record| record.drag_staging) {
            2
        } else {
            1
        },
        records: records.iter().map(StoredRecord::from_record).collect(),
    };
    let mut bytes = serde_json::to_vec_pretty(&document)
        .map_err(|_| AppError::infrastructure("恢复材料无法编码"))?;
    bytes.push(b'\n');
    if bytes.len() as u64 > MAX_DOCUMENT_BYTES {
        return Err(AppError::conflict("传输恢复材料过大，请先核对归档"));
    }
    let parent = path
        .parent()
        .ok_or_else(|| AppError::invalid("恢复材料路径无效"))?;
    if let Ok(metadata) = fs::symlink_metadata(parent)
        && (metadata.file_type().is_symlink() || !metadata.is_dir())
    {
        return Err(AppError::conflict("恢复材料目录不是普通目录"));
    }
    fs::create_dir_all(parent).map_err(io_error)?;
    if cancellation.is_cancelled() {
        return Err(AppError::cancelled("恢复材料保存已取消"));
    }
    let temporary = parent.join(format!(".kr-{}.tmp", Uuid::new_v4().simple()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary).map_err(io_error)?;
    let prepared = file.write_all(&bytes).and_then(|_| file.sync_all());
    drop(file);
    if let Err(error) = prepared {
        let _ = fs::remove_file(&temporary);
        return Err(io_error(error));
    }
    if cancellation.is_cancelled() {
        let _ = fs::remove_file(&temporary);
        return Err(AppError::cancelled("恢复材料保存已取消"));
    }
    let mode = match fs::symlink_metadata(path) {
        Ok(metadata)
            if !create_only && metadata.is_file() && !metadata.file_type().is_symlink() =>
        {
            CommitMode::ReplaceExisting
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => CommitMode::CreateNew,
        _ => {
            let _ = fs::remove_file(&temporary);
            return Err(corrupt());
        }
    };
    match commit_staged_file(&temporary, path, mode) {
        Ok(()) => Ok(()),
        Err(AtomicCommitError::CommitUnknown(error)) => Err(AppError::outcome_unknown_with_source(
            "恢复材料提交结果未知，请重新读取确认",
            error,
        )),
        Err(error) => {
            let _ = fs::remove_file(&temporary);
            Err(AppError::infrastructure_with_source(
                "恢复材料提交失败",
                error,
            ))
        }
    }
}

/// Only those actual targets within the original request range can be restored. Successive tasks
/// can retain the old owner, but the temporary storage name and token must still match those of the
/// original request. For streaming scenarios, some breakpoints may not have complete summaries;
/// however, the confirmed prefixes must remain valid. Those with complete summaries cannot accept
/// invalid values.
/// @author kongweiguang
fn validate_record(record: &TransferRecoveryRecord) -> AppResult<()> {
    if record.drag_staging && !matches!(&record.request.destination, FileEndpoint::Local { .. }) {
        return Err(corrupt());
    }
    if record.request.source == record.request.destination
        || record
            .request
            .idle_timeout_seconds
            .is_some_and(|value| !(30..=3600).contains(&value))
        || record
            .actual_destination
            .as_ref()
            .is_some_and(|actual| !permitted_root_destination(&record.request, actual))
    {
        return Err(corrupt());
    }
    if record.staging_ownership.len() > 512 {
        return Err(corrupt());
    }
    let mut staging_paths = HashSet::new();
    for ownership in &record.staging_ownership {
        if !staging_paths.insert(ownership.staging_destination.clone())
            || ownership.staging_destination == ownership.actual_destination
            || !permitted_owned_destination(record, &ownership.actual_destination)
            || !same_parent_directory(
                &ownership.staging_destination,
                &ownership.actual_destination,
            )
            || !valid_staging_token(&ownership.staging_token)
            || !staging_name_matches(
                &ownership.staging_destination,
                &ownership.staging_owner,
                record.request.kind == TransferKind::Directory
                    && record.actual_destination.as_ref() != Some(&ownership.actual_destination),
            )
        {
            return Err(corrupt());
        }
    }
    if let Some(checkpoint) = &record.checkpoint
        && (record.request.kind != TransferKind::File
            || checkpoint.confirmed_bytes > checkpoint.source_revision.size
            || checkpoint.confirmed_prefix_sha256.len() != 64
            || !checkpoint
                .confirmed_prefix_sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
            || checkpoint
                .source_revision
                .content_digest
                .as_deref()
                .is_some_and(|digest| {
                    digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
            || !valid_staging_token(&checkpoint.staging_token)
            || checkpoint.staging_destination == checkpoint.actual_destination
            || !same_parent_directory(
                &checkpoint.staging_destination,
                &checkpoint.actual_destination,
            )
            || !staging_name_matches(
                &checkpoint.staging_destination,
                &checkpoint.staging_owner,
                false,
            )
            || record.actual_destination.as_ref() != Some(&checkpoint.actual_destination)
            || record.staging_ownership.iter().any(|ownership| {
                ownership.staging_destination == checkpoint.staging_destination
                    && (ownership.staging_owner != checkpoint.staging_owner
                        || ownership.staging_token != checkpoint.staging_token
                        || ownership.actual_destination != checkpoint.actual_destination)
            }))
    {
        return Err(corrupt());
    }
    Ok(())
}

/// Conflicting name changes only allow selecting a name within the same directory as the original target. Overwriting or skipping this process will prevent any recovery of the original target.
/// @author kongweiguang
fn permitted_root_destination(request: &TransferRequest, actual: &FileEndpoint) -> bool {
    if request.conflict_policy == ConflictPolicy::Rename {
        same_parent_directory(&request.destination, actual)
    } else {
        request.destination.same_object(actual)
    }
}

/// Directory merging allows for the registration of sub-items under the root directory. File transfer, however, only accepts a fixed target location; it does not depend on the existence of files or follows any links.
/// @author kongweiguang
fn permitted_owned_destination(record: &TransferRecoveryRecord, actual: &FileEndpoint) -> bool {
    let Some(root) = record.actual_destination.as_ref() else {
        return false;
    };
    root.same_object(actual)
        || (record.request.kind == TransferKind::Directory && endpoint_is_descendant(root, actual))
}

/// Prefer using pure path components rather than string prefixes. Discourage the use of directory names that are similar to each other, as well as those that involve parent-level redirects.
/// @author kongweiguang
fn endpoint_is_descendant(root: &FileEndpoint, candidate: &FileEndpoint) -> bool {
    if !root.same_filesystem(candidate) {
        return false;
    }
    match (root, candidate) {
        (FileEndpoint::Local { path: root }, FileEndpoint::Local { path: candidate }) => {
            candidate.strip_prefix(root).is_ok_and(|relative| {
                let mut components = relative.components().peekable();
                components.peek().is_some()
                    && components
                        .all(|component| matches!(component, std::path::Component::Normal(_)))
            })
        }
        _ => {
            let Some(root) = root.remote_path() else {
                return false;
            };
            let Some(candidate) = candidate.remote_path() else {
                return false;
            };
            let root = root.as_str();
            let candidate = candidate.as_str();
            let suffix = if root == "." && !candidate.starts_with('/') {
                Some(candidate)
            } else if root == "/" {
                candidate.strip_prefix('/')
            } else {
                candidate
                    .strip_prefix(root)
                    .and_then(|suffix| suffix.strip_prefix('/'))
            };
            suffix.is_some_and(|suffix| {
                !suffix.is_empty()
                    && suffix
                        .split('/')
                        .all(|part| !part.is_empty() && part != "." && part != "..")
            })
        }
    }
}

/// The root storage name is bound to the original owner. Directory items use short, random names, but their actual owners are still determined by tokens/markers, rather than being inferred from the current task ID.
/// @author kongweiguang
fn staging_name_matches(endpoint: &FileEndpoint, owner: &TransferId, allow_child: bool) -> bool {
    let name = match endpoint {
        FileEndpoint::Local { path } => path.file_name().and_then(|name| name.to_str()),
        _ => endpoint
            .remote_path()
            .and_then(|path| path.as_str().rsplit('/').next()),
    };
    let Some(name) = name else {
        return false;
    };
    let owner: String = owner
        .as_str()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect();
    let prefix = format!(".kerminal-transfer-{owner}-");
    name.strip_prefix(&prefix)
        .or_else(|| {
            allow_child
                .then(|| name.strip_prefix(".kerminal-file-"))
                .flatten()
        })
        .and_then(|nonce| nonce.strip_suffix(".partial"))
        .is_some_and(valid_staging_token)
}

impl StoredRecord {
    /// The storage DTO only maps non-secret business facts, without revealing any information about backend or runtime types during the formatting process.
    fn from_record(record: &TransferRecoveryRecord) -> Self {
        Self {
            id: record.id.clone(),
            origin: record.origin.as_ref().map(StoredOrigin::from_origin),
            drag_staging: record.drag_staging,
            source: StoredEndpoint::from_endpoint(&record.request.source),
            destination: StoredEndpoint::from_endpoint(&record.request.destination),
            kind: match record.request.kind {
                TransferKind::File => "file",
                TransferKind::Directory => "directory",
            }
            .into(),
            conflict_policy: match record.request.conflict_policy {
                ConflictPolicy::Overwrite => "overwrite",
                ConflictPolicy::Skip => "skip",
                ConflictPolicy::Rename => "rename",
            }
            .into(),
            idle_timeout_seconds: record.request.idle_timeout_seconds,
            actual_destination: record
                .actual_destination
                .as_ref()
                .map(StoredEndpoint::from_endpoint),
            checkpoint: record
                .checkpoint
                .as_ref()
                .map(StoredCheckpoint::from_checkpoint),
            staging_ownership: record
                .staging_ownership
                .iter()
                .map(StoredStagingOwnership::from_ownership)
                .collect(),
            cleanup_pending: record.cleanup_pending,
            commit_unknown: record.commit_unknown,
            inspection: match record.inspection {
                TransferRecoveryInspection::DestinationMatches => "destinationMatches",
                TransferRecoveryInspection::DestinationMissing => "destinationMissing",
                TransferRecoveryInspection::DestinationDiffers => "destinationDiffers",
                TransferRecoveryInspection::Insufficient => "insufficient",
            }
            .into(),
            archived: record.archived,
        }
    }

    /// The unknown enumeration is not interpreted as a security status by default. This helps prevent future formats from being accidentally overwritten by older applications.
    fn into_record(self) -> AppResult<TransferRecoveryRecord> {
        Ok(TransferRecoveryRecord {
            id: self.id,
            origin: self.origin.map(StoredOrigin::into_origin),
            drag_staging: self.drag_staging,
            request: TransferRequest {
                source: self.source.into_endpoint()?,
                destination: self.destination.into_endpoint()?,
                kind: match self.kind.as_str() {
                    "file" => TransferKind::File,
                    "directory" => TransferKind::Directory,
                    _ => return Err(corrupt()),
                },
                conflict_policy: match self.conflict_policy.as_str() {
                    "overwrite" => ConflictPolicy::Overwrite,
                    "skip" => ConflictPolicy::Skip,
                    "rename" => ConflictPolicy::Rename,
                    _ => return Err(corrupt()),
                },
                idle_timeout_seconds: self.idle_timeout_seconds,
            },
            actual_destination: self
                .actual_destination
                .map(StoredEndpoint::into_endpoint)
                .transpose()?,
            checkpoint: self
                .checkpoint
                .map(StoredCheckpoint::into_checkpoint)
                .transpose()?,
            staging_ownership: self
                .staging_ownership
                .into_iter()
                .map(StoredStagingOwnership::into_ownership)
                .collect::<AppResult<Vec<_>>>()?,
            cleanup_pending: self.cleanup_pending,
            commit_unknown: self.commit_unknown,
            inspection: match self.inspection.as_str() {
                "destinationMatches" => TransferRecoveryInspection::DestinationMatches,
                "destinationMissing" => TransferRecoveryInspection::DestinationMissing,
                "destinationDiffers" => TransferRecoveryInspection::DestinationDiffers,
                "insufficient" => TransferRecoveryInspection::Insufficient,
                _ => return Err(corrupt()),
            },
            archived: self.archived,
        })
    }
}

impl StoredOrigin {
    /// Explicitly map the source to avoid making the internal representation of the application enumeration implicit in the persistent contract.
    ///
    /// @author kongweiguang
    fn from_origin(origin: &TransferOrigin) -> Self {
        match origin {
            TransferOrigin::TerminalPane(pane_id) => Self::TerminalPane {
                pane_id: pane_id.clone(),
            },
            TransferOrigin::SftpWorkspace(tab_id) => Self::SftpWorkspace {
                tab_id: tab_id.clone(),
            },
            TransferOrigin::WorkspaceFile(tab_id) => Self::WorkspaceFile {
                tab_id: tab_id.clone(),
            },
            TransferOrigin::SharedWorkbench => Self::SharedWorkbench,
        }
    }

    /// Strictly prevents deserialization of stable identities. It is forbidden to guess the source based on endpoints or hosts.
    ///
    /// @author kongweiguang
    fn into_origin(self) -> TransferOrigin {
        match self {
            Self::TerminalPane { pane_id } => TransferOrigin::TerminalPane(pane_id),
            Self::SftpWorkspace { tab_id } => TransferOrigin::SftpWorkspace(tab_id),
            Self::WorkspaceFile { tab_id } => TransferOrigin::WorkspaceFile(tab_id),
            Self::SharedWorkbench => TransferOrigin::SharedWorkbench,
        }
    }
}

/// Regular records will continue to use the old format. No new fields will be added for transactions that are not intended to be transferred out of the system.
///
/// @author kongweiguang
fn is_false(value: &bool) -> bool {
    !*value
}

impl StoredEndpoint {
    /// The path is encoded according to the original protocol. The remote POSIX path does not follow the host Windows path specification.
    fn from_endpoint(endpoint: &FileEndpoint) -> Self {
        match endpoint {
            FileEndpoint::Local { path } => Self::Local { path: path.clone() },
            FileEndpoint::Remote { host_id, path } => Self::Remote {
                host_id: host_id.clone(),
                path: path.as_str().into(),
            },
            FileEndpoint::Container {
                host_id,
                runtime,
                container_id,
                path,
            } => Self::Container {
                host_id: host_id.clone(),
                runtime: *runtime,
                container_id: container_id.clone(),
                path: path.as_str().into(),
            },
        }
    }

    /// The deserialization process includes verification of the reredo path’s immutability. However, no connection to the host is established, and the existence of the target is not checked.
    fn into_endpoint(self) -> AppResult<FileEndpoint> {
        Ok(match self {
            Self::Local { path } if path.as_os_str().is_empty() => return Err(corrupt()),
            Self::Local { path } => FileEndpoint::Local { path },
            Self::Remote { host_id, path } => {
                FileEndpoint::remote(host_id, &path).map_err(|_| corrupt())?
            }
            Self::Container {
                host_id,
                runtime,
                container_id,
                path,
            } => {
                if container_id.is_empty() || container_id.chars().any(char::is_control) {
                    return Err(corrupt());
                }
                FileEndpoint::Container {
                    host_id,
                    runtime,
                    container_id,
                    path: RemotePath::parse_container(&path).map_err(|_| corrupt())?,
                }
            }
        })
    }
}

impl StoredCheckpoint {
    /// Checkpoints retain the original stage owner and token. When restarted, no new owner is created; instead, the old checkpoint is used instead.
    fn from_checkpoint(value: &TransferCheckpoint) -> Self {
        Self {
            source_size: value.source_revision.size,
            source_modified: value.source_revision.modified.clone(),
            source_permissions: value.source_revision.permissions,
            source_content_digest: value.source_revision.content_digest.clone(),
            confirmed_bytes: value.confirmed_bytes,
            confirmed_prefix_sha256: value.confirmed_prefix_sha256.clone(),
            staging_owner: value.staging_owner.clone(),
            staging_destination: StoredEndpoint::from_endpoint(&value.staging_destination),
            staging_token: value.staging_token.clone(),
            actual_destination: StoredEndpoint::from_endpoint(&value.actual_destination),
        }
    }

    /// All stages and actual targets are restored from persistent materials, rather than inferring the location of temporary files based on the final file names.
    fn into_checkpoint(self) -> AppResult<TransferCheckpoint> {
        Ok(TransferCheckpoint {
            source_revision: FileRevision {
                size: self.source_size,
                modified: self.source_modified,
                permissions: self.source_permissions,
                content_digest: self.source_content_digest,
            },
            confirmed_bytes: self.confirmed_bytes,
            confirmed_prefix_sha256: self.confirmed_prefix_sha256,
            staging_owner: self.staging_owner,
            staging_destination: self.staging_destination.into_endpoint()?,
            staging_token: self.staging_token,
            actual_destination: self.actual_destination.into_endpoint()?,
        })
    }
}

impl StoredStagingOwnership {
    /// The creation intent is independent of the trusted byte breakpoints. Crashes can be detected even before the first block is written, allowing for the identification of random caches and the original owner of the data.
    fn from_ownership(ownership: &TransferStagingOwnership) -> Self {
        Self {
            staging_destination: StoredEndpoint::from_endpoint(&ownership.staging_destination),
            actual_destination: StoredEndpoint::from_endpoint(&ownership.actual_destination),
            staging_owner: ownership.staging_owner.clone(),
            staging_token: ownership.staging_token.clone(),
        }
    }

    /// Restoring only represents registered cleanup responsibility; it does not prove the marker or data object was actually created.
    fn into_ownership(self) -> AppResult<TransferStagingOwnership> {
        Ok(TransferStagingOwnership {
            staging_destination: self.staging_destination.into_endpoint()?,
            actual_destination: self.actual_destination.into_endpoint()?,
            staging_owner: self.staging_owner,
            staging_token: self.staging_token,
        })
    }
}

/// The randomly stored objects must be from the same directory. It is not allowed to use recovery files to extend the ownership of these objects to other directories or file systems.
fn same_parent_directory(left: &FileEndpoint, right: &FileEndpoint) -> bool {
    if !left.same_filesystem(right) {
        return false;
    }
    match (left, right) {
        (FileEndpoint::Local { path: left }, FileEndpoint::Local { path: right }) => {
            left.parent().is_some() && left.parent() == right.parent()
        }
        _ => {
            let parent = left.remote_path().and_then(RemotePath::parent);
            parent.is_some() && parent == right.remote_path().and_then(RemotePath::parent)
        }
    }
}

/// The marker token should be in lowercase hexadecimal format, and must match the format used by the queue and executor. No arbitrary paths or text should be used as the marker token.
fn valid_staging_token(token: &str) -> bool {
    token.len() == 32
        && token
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Only the name of the dataset is provided; sensitive directories or the actual JSON content are not included in the error description.
fn corrupt() -> AppError {
    AppError::configuration_corrupt("传输恢复材料")
}

/// IO-related issues are handled through structured diagnostics. For interfaces involving sensitive data, masking services are used to protect user information.
fn io_error(error: io::Error) -> AppError {
    AppError::infrastructure_with_source("传输恢复材料读写失败", error)
}
