//! Dedicated, recoverable bulk-import repository for legacy JSON v1 user snippets.
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

use kerminal_application::{
    AppError, AppResult,
    commands::{
        MAX_SNIPPET_TRANSFER_BYTES, MAX_SNIPPET_TRANSFER_ITEMS, SnippetImportBatchRequest,
        SnippetImportBatchState, SnippetImportReceipt,
    },
};
use kerminal_domain::commands::SnippetDefinition;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use kerminal_storage::storage::{
    AtomicCommitError, CommitMode, commit_staged_file, remove_file_with_parent_sync,
};

use super::{
    builtin_snippets::builtin_snippet_catalog,
    catalog::{FileCommandCatalogRepository, io_failure},
    snippets::serialize_new_snippet,
};

const TRANSACTION_DIRECTORY: &str = ".storage-transactions/snippet-import";
const STAGING_DIRECTORY: &str = "staging";
const RECEIPTS_DIRECTORY: &str = "receipts";
const ACTIVE_JOURNAL_FILE: &str = "active.json";
const JOURNAL_SCHEMA_VERSION: u32 = 1;
const MAX_JOURNAL_BYTES: u64 = 1024 * 1024;
const MAX_RECEIPT_BYTES: u64 = 256 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SnippetImportJournal {
    schema_version: u32,
    batch_id: String,
    payload_sha256: String,
    imported_ids: Vec<String>,
    entries: Vec<SnippetImportJournalEntry>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SnippetImportJournalEntry {
    id: String,
    staging_file: String,
    content_sha256: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SnippetImportReceiptFile {
    schema_version: u32,
    payload_sha256: String,
    receipt: SnippetImportReceiptDocument,
}

/// Recovery files use a dedicated DTO, so application receipts do not carry the JSON storage contract.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SnippetImportReceiptDocument {
    batch_id: String,
    imported_ids: Vec<String>,
}

impl SnippetImportReceiptDocument {
    /// Project persistence-boundary data into use-case receipts, keeping domain/API DTOs decoupled from the storage format.
    fn into_application(self) -> SnippetImportReceipt {
        SnippetImportReceipt {
            batch_id: self.batch_id,
            imported_ids: self.imported_ids,
        }
    }
}

enum StoredRecord<T> {
    Missing,
    Valid(T),
    Invalid,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileState {
    Missing,
    Matches,
    Different,
}

struct ActiveRecovery {
    batch_id: String,
    payload_sha256: String,
    state: SnippetImportBatchState,
}

impl FileCommandCatalogRepository {
    /// Under the shared lock, first read back prior results, then commit the whole creation batch; unknown results are never replayed automatically.
    pub(super) fn commit_import_batch_sync(
        &self,
        request: SnippetImportBatchRequest,
    ) -> AppResult<SnippetImportBatchState> {
        self.ensure_writable()?;
        validate_request(&request)?;
        let _lock = self.lock()?;
        self.ensure_writable()?;
        let payload_sha256 = payload_fingerprint(&request.definitions)?;

        match read_receipt(self.storage.root(), &request.batch_id)? {
            StoredRecord::Valid(record) => {
                return receipt_state(record, &request.batch_id, &payload_sha256);
            }
            StoredRecord::Invalid => return Ok(SnippetImportBatchState::OutcomeUnknown),
            StoredRecord::Missing => {}
        }

        if let Some(active) = recover_active_journal(self, true)? {
            if active.batch_id == request.batch_id {
                if active.payload_sha256 != payload_sha256 {
                    return Err(AppError::conflict(
                        "片段导入批次标识已用于不同内容，请使用新的批次标识",
                    ));
                }
                return Ok(active.state);
            }
            if active.state == SnippetImportBatchState::OutcomeUnknown {
                return Ok(SnippetImportBatchState::OutcomeUnknown);
            }
            if active_journal_exists(self.storage.root())? {
                return Ok(SnippetImportBatchState::OutcomeUnknown);
            }
        }

        match read_receipt(self.storage.root(), &request.batch_id)? {
            StoredRecord::Valid(record) => {
                return receipt_state(record, &request.batch_id, &payload_sha256);
            }
            StoredRecord::Invalid => return Ok(SnippetImportBatchState::OutcomeUnknown),
            StoredRecord::Missing => {}
        }

        let prepared = prepare_batch(self, &request, &payload_sha256)?;
        match persist_active_journal(self.storage.root(), &prepared.journal)? {
            RecordCommit::Committed => {}
            RecordCommit::NotCommitted(source) => {
                cleanup_staging(self.storage.root(), &prepared.journal.entries);
                return Err(io_failure("写入片段导入恢复记录失败", source));
            }
            RecordCommit::Unknown => return Ok(SnippetImportBatchState::OutcomeUnknown),
        }

        for (index, entry) in prepared.journal.entries.iter().enumerate() {
            let source = staging_path(self.storage.root(), &entry.staging_file);
            let destination = self.document_path("snippets", &entry.id)?;
            match commit_staged_file(&source, &destination, CommitMode::MoveStagedNoReplace) {
                Ok(()) => {}
                Err(AtomicCommitError::NotCommitted(error)) if index == 0 => {
                    if cleanup_uncommitted(self.storage.root(), &prepared.journal).is_ok() {
                        if error.kind() == io::ErrorKind::AlreadyExists {
                            return Err(AppError::conflict(
                                "片段导入期间目标已变化，未覆盖现有文件",
                            ));
                        }
                        return Err(io_failure("原子创建导入片段失败", error));
                    }
                    return Ok(SnippetImportBatchState::OutcomeUnknown);
                }
                Err(AtomicCommitError::NotCommitted(_))
                | Err(AtomicCommitError::CommitUnknown(_)) => {
                    return Ok(recover_active_journal(self, true)?
                        .map_or(SnippetImportBatchState::OutcomeUnknown, |active| {
                            active.state
                        }));
                }
            }
        }

        match commit_receipt(self.storage.root(), &prepared.journal)? {
            RecordCommit::Committed => {}
            RecordCommit::NotCommitted(_) | RecordCommit::Unknown => {
                return Ok(SnippetImportBatchState::OutcomeUnknown);
            }
        }
        if cleanup_staging(self.storage.root(), &prepared.journal.entries) {
            cleanup_active_journal(self.storage.root());
        }
        Ok(SnippetImportBatchState::Committed(SnippetImportReceipt {
            batch_id: request.batch_id,
            imported_ids: prepared.journal.imported_ids,
        }))
    }

    /// Query the durable receipt or dedicated journal; this path only re-reads and recovers known transactions, never creates new imports.
    pub(super) fn import_batch_status_sync(
        &self,
        batch_id: String,
    ) -> AppResult<SnippetImportBatchState> {
        validate_batch_id(&batch_id)?;
        let _lock = self.lock()?;
        if let Some(active) = recover_active_journal(self, self.writable)? {
            if active.batch_id == batch_id {
                return Ok(active.state);
            }
            if active.state == SnippetImportBatchState::OutcomeUnknown {
                return Ok(SnippetImportBatchState::OutcomeUnknown);
            }
        }
        match read_receipt(self.storage.root(), &batch_id)? {
            StoredRecord::Missing => Ok(SnippetImportBatchState::NotCommitted),
            StoredRecord::Invalid => Ok(SnippetImportBatchState::OutcomeUnknown),
            StoredRecord::Valid(record) => Ok(SnippetImportBatchState::Committed(
                record.receipt.into_application(),
            )),
        }
    }

    /// Ordinary user-directory operations must first take the same storage lock, so they never observe intermediate states of bulk creation.
    pub(super) fn ensure_import_journal_resolved(&self) -> AppResult<()> {
        let active = recover_active_journal(self, self.writable)?;
        if active.is_some_and(|active| active.state == SnippetImportBatchState::OutcomeUnknown)
            || active_journal_exists(self.storage.root())?
        {
            return Err(AppError::outcome_unknown(
                "片段导入恢复记录仍存在，目录操作已暂停并保留事务状态",
            ));
        }
        Ok(())
    }
}

enum RecordCommit {
    Committed,
    NotCommitted(io::Error),
    Unknown,
}

struct PreparedBatch {
    journal: SnippetImportJournal,
}

/// Precompute full journal and receipt byte sizes, so the metadata cap takes effect before any staging is written.
fn validate_metadata_budget(journal: &SnippetImportJournal) -> AppResult<()> {
    let journal_bytes = serde_json::to_vec(journal)
        .map_err(|_| AppError::infrastructure("序列化片段导入恢复记录失败"))?;
    if journal_bytes.len() as u64 > MAX_JOURNAL_BYTES {
        return Err(AppError::invalid("片段导入恢复记录超过 1 MiB 元数据预算"));
    }
    let receipt_bytes = serialize_receipt(journal)?;
    if receipt_bytes.len() as u64 > MAX_RECEIPT_BYTES {
        return Err(AppError::invalid("片段导入回执超过 256 KiB 元数据预算"));
    }
    Ok(())
}

/// Serialize the journal's terminal projection into a dedicated persistence DTO, shared by the budget check and the commit.
fn serialize_receipt(journal: &SnippetImportJournal) -> AppResult<Vec<u8>> {
    let receipt = SnippetImportReceiptFile {
        schema_version: JOURNAL_SCHEMA_VERSION,
        payload_sha256: journal.payload_sha256.clone(),
        receipt: SnippetImportReceiptDocument {
            batch_id: journal.batch_id.clone(),
            imported_ids: journal.imported_ids.clone(),
        },
    };
    serde_json::to_vec(&receipt).map_err(|_| AppError::infrastructure("序列化片段导入回执失败"))
}

/// Staging is created only after full preflight and serialization, so later validation failures cannot leave half a batch.
fn prepare_batch(
    repository: &FileCommandCatalogRepository,
    request: &SnippetImportBatchRequest,
    payload_sha256: &str,
) -> AppResult<PreparedBatch> {
    let root = repository.storage.root();
    if !existing_directory(root)? {
        return Err(AppError::conflict("配置目录不存在，无法准备片段导入"));
    }
    let snippets_directory = root.join("snippets");
    let known_paths = repository.list_paths("snippets")?;
    let mut existing = builtin_snippet_catalog()?
        .into_iter()
        .map(|item| item.id)
        .collect::<HashSet<_>>();
    let mut max_order = None::<i64>;
    for path in known_paths {
        let id = super::catalog::document_id(&path)?;
        existing.insert(id);
        let (_, document, _) = repository
            .read_snippet(&path)?
            .ok_or_else(|| AppError::conflict("片段目录在导入准备期间发生变化"))?;
        let sort_order = document.sort_order();
        max_order = Some(max_order.map_or(sort_order, |current| current.max(sort_order)));
    }

    let mut next_order = max_order
        .map(|order| order.checked_add(1))
        .unwrap_or(Some(0))
        .ok_or_else(|| AppError::conflict("片段目录排序值已达到上限"))?;
    let mut request_ids = HashSet::with_capacity(request.definitions.len());
    let mut prepared_files = Vec::with_capacity(request.definitions.len());
    let mut total_bytes = 0usize;
    let tx_id = Uuid::new_v4().simple().to_string();

    for (index, original) in request.definitions.iter().enumerate() {
        original
            .validate()
            .map_err(|_| AppError::invalid("导入片段未通过定义校验"))?;
        repository.document_path("snippets", &original.id)?;
        if !request_ids.insert(original.id.as_str()) || existing.contains(&original.id) {
            return Err(AppError::conflict(
                "片段标识已存在或在本批中重复，未覆盖任何现有文件",
            ));
        }

        let mut definition = original.clone();
        definition.sort_order = next_order;
        next_order = next_order
            .checked_add(1)
            .ok_or_else(|| AppError::conflict("导入批次的排序值已达到上限"))?;
        let source = serialize_new_snippet(definition)?;
        total_bytes = total_bytes.saturating_add(source.len());
        if total_bytes > MAX_SNIPPET_TRANSFER_BYTES {
            return Err(AppError::invalid("导入批次超过 32 MiB 限制"));
        }

        prepared_files.push((
            original.id.clone(),
            format!("{tx_id}-{index:03}.toml.stage"),
            source.into_bytes(),
        ));
    }

    let entries = prepared_files
        .iter()
        .map(|(id, staging_file, bytes)| SnippetImportJournalEntry {
            id: id.clone(),
            staging_file: staging_file.clone(),
            content_sha256: sha256_hex(bytes),
        })
        .collect::<Vec<_>>();
    let journal = SnippetImportJournal {
        schema_version: JOURNAL_SCHEMA_VERSION,
        batch_id: request.batch_id.clone(),
        payload_sha256: payload_sha256.to_owned(),
        imported_ids: request
            .definitions
            .iter()
            .map(|definition| definition.id.clone())
            .collect(),
        entries,
    };
    validate_metadata_budget(&journal)?;

    preflight_batch_directories(root)?;
    ensure_plain_directory(&snippets_directory)?;
    ensure_transaction_layout(root)?;
    let staging_directory = transaction_path(root).join(STAGING_DIRECTORY);
    let mut written_entries = Vec::with_capacity(prepared_files.len());
    for (entry, (_, staging_file, bytes)) in journal.entries.iter().zip(prepared_files) {
        if let Err(error) = write_staging_file(root, &staging_file, &bytes) {
            cleanup_staging(root, &written_entries);
            return Err(error);
        }
        written_entries.push(entry.clone());
    }
    if let Err(source) = sync_directory(&staging_directory) {
        cleanup_staging(root, &written_entries);
        return Err(AppError::infrastructure_with_source(
            "同步片段导入暂存目录失败",
            source,
        ));
    }
    Ok(PreparedBatch { journal })
}

fn validate_request(request: &SnippetImportBatchRequest) -> AppResult<()> {
    validate_batch_id(&request.batch_id)?;
    if request.definitions.is_empty() || request.definitions.len() > MAX_SNIPPET_TRANSFER_ITEMS {
        return Err(AppError::invalid("导入片段数量无效"));
    }
    let mut ids = HashSet::with_capacity(request.definitions.len());
    for definition in &request.definitions {
        definition
            .validate()
            .map_err(|_| AppError::invalid("导入片段未通过定义校验"))?;
        if !ids.insert(definition.id.as_str()) {
            return Err(AppError::invalid("导入片段标识重复"));
        }
    }
    Ok(())
}

/// The batch ID is used only for idempotency comparison; all paths derive from its SHA-256 instead of concatenating user input.
fn validate_batch_id(batch_id: &str) -> AppResult<()> {
    if batch_id.is_empty()
        || batch_id.chars().count() > 160
        || batch_id
            .chars()
            .any(|value| value.is_control() || matches!(value, '/' | '\\'))
    {
        return Err(AppError::invalid("片段导入批次标识无效"));
    }
    Ok(())
}

/// Compute the request fingerprint using stable field sequences of structured DTOs; the bounded writer prevents forged callers from exhausting memory.
fn payload_fingerprint(definitions: &[SnippetDefinition]) -> AppResult<String> {
    let mut writer = BoundedWriter::new(MAX_SNIPPET_TRANSFER_BYTES);
    if serde_json::to_writer(&mut writer, definitions).is_err() {
        return Err(AppError::invalid("导入批次超过 32 MiB 限制或无法序列化"));
    }
    Ok(sha256_hex(&writer.bytes))
}

struct BoundedWriter {
    bytes: Vec<u8>,
    limit: usize,
}

impl BoundedWriter {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
        }
    }
}

impl Write for BoundedWriter {
    /// Only accept data still within transfer limits, avoiding copying arbitrarily large bodies while computing the fingerprint.
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.bytes.len().saturating_add(bytes.len()) > self.limit {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "limit exceeded"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    /// This writer appends each serialized fragment into the same bounded buffer.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Atomically persist the full transaction manifest before any target TOML may appear.
fn persist_active_journal(root: &Path, journal: &SnippetImportJournal) -> AppResult<RecordCommit> {
    let bytes = serde_json::to_vec(journal)
        .map_err(|_| AppError::infrastructure("序列化片段导入恢复记录失败"))?;
    if bytes.len() as u64 > MAX_JOURNAL_BYTES {
        return Err(AppError::invalid("片段导入恢复记录超过 1 MiB 元数据预算"));
    }
    let path = active_journal_path(root);
    write_new_record(&path, &bytes, MAX_JOURNAL_BYTES)
}

/// After all target files are confirmed, persist the immutable receipt for idempotent re-reads of the same batch.
fn commit_receipt(root: &Path, journal: &SnippetImportJournal) -> AppResult<RecordCommit> {
    let bytes = serialize_receipt(journal)?;
    if bytes.len() as u64 > MAX_RECEIPT_BYTES {
        return Err(AppError::invalid("片段导入回执超过 256 KiB 元数据预算"));
    }
    write_new_record(
        &receipt_path(root, &journal.batch_id),
        &bytes,
        MAX_RECEIPT_BYTES,
    )
}

/// Recovery metadata is committed with CreateNew; unknown persistence is classified by re-reading exact bytes.
fn write_new_record(path: &Path, bytes: &[u8], max_bytes: u64) -> AppResult<RecordCommit> {
    let parent = path
        .parent()
        .ok_or_else(|| AppError::invalid("片段导入恢复路径无效"))?;
    ensure_plain_directory(parent)?;
    let staging = parent.join(format!(".record-{}.tmp", Uuid::new_v4().simple()));
    let mut file = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staging)
    {
        Ok(file) => file,
        Err(source) => return Ok(RecordCommit::NotCommitted(source)),
    };
    if let Err(source) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&staging);
        return Ok(RecordCommit::NotCommitted(source));
    }
    drop(file);

    match commit_staged_file(&staging, path, CommitMode::CreateNew) {
        Ok(()) => Ok(RecordCommit::Committed),
        Err(AtomicCommitError::NotCommitted(source)) => {
            let _ = fs::remove_file(&staging);
            if file_matches(path, bytes, max_bytes) {
                Ok(RecordCommit::Committed)
            } else {
                Ok(RecordCommit::NotCommitted(source))
            }
        }
        Err(AtomicCommitError::CommitUnknown(_)) => Ok(if file_matches(path, bytes, max_bytes) {
            RecordCommit::Committed
        } else {
            RecordCommit::Unknown
        }),
    }
}

/// A missing marker means no transaction; corrupt or future-format markers are preserved and block directory writes as unknown state.
fn recover_active_journal(
    repository: &FileCommandCatalogRepository,
    allow_recovery_writes: bool,
) -> AppResult<Option<ActiveRecovery>> {
    let root = repository.storage.root();
    if !existing_transaction_directory(root, &[])? {
        return Ok(None);
    }
    let path = active_journal_path(root);
    let journal = match read_json_record::<SnippetImportJournal>(&path, MAX_JOURNAL_BYTES)? {
        StoredRecord::Missing => return Ok(None),
        StoredRecord::Invalid => {
            return Ok(Some(ActiveRecovery {
                batch_id: String::new(),
                payload_sha256: String::new(),
                state: SnippetImportBatchState::OutcomeUnknown,
            }));
        }
        StoredRecord::Valid(journal) => journal,
    };
    if !valid_journal(repository, &journal) {
        return Ok(Some(ActiveRecovery {
            batch_id: journal.batch_id,
            payload_sha256: journal.payload_sha256,
            state: SnippetImportBatchState::OutcomeUnknown,
        }));
    }

    let recovery = recover_journal(repository, &journal, allow_recovery_writes)?;
    Ok(Some(ActiveRecovery {
        batch_id: journal.batch_id,
        payload_sha256: journal.payload_sha256,
        state: recovery,
    }))
}

/// Check whether the active marker is still present, ensuring writes stay blocked when the terminal state is known but cleanup is unfinished.
fn active_journal_exists(root: &Path) -> AppResult<bool> {
    if !existing_transaction_directory(root, &[])? {
        return Ok(false);
    }
    match fs::symlink_metadata(active_journal_path(root)) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_failure("检查片段导入恢复标记失败", error)),
    }
}

/// Distinguish committed, uncommitted and unprovable mixed states via per-item hashes of targets and staging.
fn recover_journal(
    repository: &FileCommandCatalogRepository,
    journal: &SnippetImportJournal,
    allow_recovery_writes: bool,
) -> AppResult<SnippetImportBatchState> {
    let root = repository.storage.root();
    match read_receipt(root, &journal.batch_id)? {
        StoredRecord::Valid(receipt) => {
            if receipt.payload_sha256 != journal.payload_sha256
                || receipt.receipt.imported_ids != journal.imported_ids
            {
                return Ok(SnippetImportBatchState::OutcomeUnknown);
            }
            if allow_recovery_writes && cleanup_staging(root, &journal.entries) {
                cleanup_active_journal(root);
            }
            return Ok(SnippetImportBatchState::Committed(
                receipt.receipt.into_application(),
            ));
        }
        StoredRecord::Invalid => return Ok(SnippetImportBatchState::OutcomeUnknown),
        StoredRecord::Missing => {}
    }

    let snippets_directory_exists = existing_directory(&root.join("snippets"))?;
    let staging_directory_exists = existing_transaction_directory(root, &[STAGING_DIRECTORY])?;
    let mut all_targets_missing = true;
    let mut all_targets_match = true;
    let mut all_stages_missing = true;
    let mut all_stages_unmodified = true;
    for entry in &journal.entries {
        let target = match repository.document_path("snippets", &entry.id) {
            Ok(path) => path,
            Err(_) => return Ok(SnippetImportBatchState::OutcomeUnknown),
        };
        let target_state = if snippets_directory_exists {
            file_state(&target, &entry.content_sha256)
        } else {
            FileState::Missing
        };
        match target_state {
            FileState::Missing => all_targets_match = false,
            FileState::Matches => all_targets_missing = false,
            FileState::Different => {
                return Ok(SnippetImportBatchState::OutcomeUnknown);
            }
        }

        let stage = staging_path(root, &entry.staging_file);
        let stage_state = if staging_directory_exists {
            file_state(&stage, &entry.content_sha256)
        } else {
            FileState::Missing
        };
        match stage_state {
            FileState::Missing => all_stages_unmodified = false,
            FileState::Matches => {
                all_stages_missing = false;
            }
            FileState::Different => {
                all_stages_missing = false;
                all_stages_unmodified = false;
            }
        }
    }

    if all_targets_missing && all_stages_unmodified {
        if allow_recovery_writes && cleanup_staging(root, &journal.entries) {
            cleanup_active_journal(root);
        }
        return Ok(SnippetImportBatchState::NotCommitted);
    }
    if all_targets_match && all_stages_missing {
        if allow_recovery_writes {
            if !matches!(commit_receipt(root, journal)?, RecordCommit::Committed) {
                return Ok(SnippetImportBatchState::OutcomeUnknown);
            }
            cleanup_active_journal(root);
        }
        return Ok(SnippetImportBatchState::Committed(SnippetImportReceipt {
            batch_id: journal.batch_id.clone(),
            imported_ids: journal.imported_ids.clone(),
        }));
    }
    Ok(SnippetImportBatchState::OutcomeUnknown)
}

/// Validate every path-affecting field in the journal, preventing recovery records from constructing arbitrary file paths.
fn valid_journal(
    repository: &FileCommandCatalogRepository,
    journal: &SnippetImportJournal,
) -> bool {
    if journal.schema_version != JOURNAL_SCHEMA_VERSION
        || validate_batch_id(&journal.batch_id).is_err()
        || !valid_sha256(&journal.payload_sha256)
        || journal.entries.is_empty()
        || journal.entries.len() > MAX_SNIPPET_TRANSFER_ITEMS
        || journal.entries.len() != journal.imported_ids.len()
    {
        return false;
    }
    let mut ids = HashSet::with_capacity(journal.entries.len());
    let mut staging_files = HashSet::with_capacity(journal.entries.len());
    for (entry, imported_id) in journal.entries.iter().zip(&journal.imported_ids) {
        if entry.id != *imported_id
            || !safe_document_id(&entry.id)
            || !valid_sha256(&entry.content_sha256)
            || !valid_stage_name(&entry.staging_file)
            || repository.document_path("snippets", &entry.id).is_err()
            || !ids.insert(entry.id.as_str())
            || !staging_files.insert(entry.staging_file.as_str())
        {
            return false;
        }
    }
    true
}

/// A missing receipt directory is equivalent to not-yet-committed; unsafe directories and corrupt records are never treated as empty state to overwrite.
fn read_receipt(root: &Path, batch_id: &str) -> AppResult<StoredRecord<SnippetImportReceiptFile>> {
    if !existing_transaction_directory(root, &[RECEIPTS_DIRECTORY])? {
        return Ok(StoredRecord::Missing);
    }
    let record = read_json_record::<SnippetImportReceiptFile>(
        &receipt_path(root, batch_id),
        MAX_RECEIPT_BYTES,
    )?;
    Ok(match record {
        StoredRecord::Valid(receipt)
            if receipt.schema_version == JOURNAL_SCHEMA_VERSION
                && receipt.receipt.batch_id == batch_id
                && valid_sha256(&receipt.payload_sha256)
                && !receipt.receipt.imported_ids.is_empty()
                && receipt.receipt.imported_ids.len() <= MAX_SNIPPET_TRANSFER_ITEMS
                && receipt
                    .receipt
                    .imported_ids
                    .iter()
                    .all(|id| safe_document_id(id)) =>
        {
            StoredRecord::Valid(receipt)
        }
        StoredRecord::Missing => StoredRecord::Missing,
        _ => StoredRecord::Invalid,
    })
}

/// The same batch only allows replaying identical payloads; different payloads are rejected as explicit conflicts.
fn receipt_state(
    record: SnippetImportReceiptFile,
    batch_id: &str,
    payload_sha256: &str,
) -> AppResult<SnippetImportBatchState> {
    if record.receipt.batch_id != batch_id {
        return Ok(SnippetImportBatchState::OutcomeUnknown);
    }
    if record.payload_sha256 != payload_sha256 {
        return Err(AppError::conflict(
            "片段导入批次标识已用于不同内容，请使用新的批次标识",
        ));
    }
    Ok(SnippetImportBatchState::Committed(
        record.receipt.into_application(),
    ))
}

/// Bounded read of private recovery JSON; future fields or corrupt data are uniformly preserved as uninterpretable records.
fn read_json_record<T: DeserializeOwned>(
    path: &Path,
    max_bytes: u64,
) -> AppResult<StoredRecord<T>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(StoredRecord::Missing),
        Err(error) => return Err(io_failure("读取片段导入恢复记录失败", error)),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > max_bytes {
        return Ok(StoredRecord::Invalid);
    }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(StoredRecord::Missing),
        Err(error) => return Err(io_failure("读取片段导入恢复记录失败", error)),
    };
    if bytes.len() as u64 > max_bytes {
        return Ok(StoredRecord::Invalid);
    }
    Ok(match serde_json::from_slice(&bytes) {
        Ok(record) => StoredRecord::Valid(record),
        Err(_) => StoredRecord::Invalid,
    })
}

/// Only continue recovery on regular directories; symlinks or other file types cannot serve as the transaction data root.
fn existing_directory(path: &Path) -> AppResult<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => Err(
            AppError::outcome_unknown("片段目录路径不安全，保留文件并暂停恢复"),
        ),
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_failure("检查片段目录失败", error)),
    }
}

/// Identify transaction copies using regular files and content fingerprints, without following symlinks or files exceeding the import limit.
fn file_state(path: &Path, expected_sha256: &str) -> FileState {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return FileState::Missing,
        Err(_) => return FileState::Different,
    };
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.len() > MAX_SNIPPET_TRANSFER_BYTES as u64
    {
        return FileState::Different;
    }
    match fs::read(path) {
        Ok(bytes) if sha256_hex(&bytes) == expected_sha256 => FileState::Matches,
        _ => FileState::Different,
    }
}

/// Compare exact bytes of confined metadata files only when the atomic commit result is unknown.
fn file_matches(path: &Path, expected: &[u8], max_bytes: u64) -> bool {
    read_json_record::<serde_json::Value>(path, max_bytes)
        .ok()
        .is_some_and(|record| match record {
            StoredRecord::Valid(_) => fs::read(path).is_ok_and(|actual| actual == expected),
            StoredRecord::Missing | StoredRecord::Invalid => false,
        })
}

/// Create the batch-unique staging file and sync its body; parent directories are synced once after the whole batch is written.
fn write_staging_file(root: &Path, name: &str, bytes: &[u8]) -> AppResult<()> {
    if !valid_stage_name(name) {
        return Err(AppError::invalid("片段导入暂存文件标识无效"));
    }
    let directory = transaction_path(root).join(STAGING_DIRECTORY);
    let path = directory.join(name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|source| io_failure("创建片段导入暂存文件失败", source))?;
    if let Err(source) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = remove_file_with_parent_sync(&path);
        return Err(io_failure("写入片段导入暂存文件失败", source));
    }
    Ok(())
}

/// Confirm level by level that transaction parent directories are regular directories; any missing level proves the corresponding file does not exist.
fn existing_transaction_directory(root: &Path, tail: &[&str]) -> AppResult<bool> {
    if !existing_directory(root)? {
        return Ok(false);
    }
    let mut components = vec![root.join(".storage-transactions"), transaction_path(root)];
    components.extend(
        tail.iter()
            .map(|component| transaction_path(root).join(component)),
    );
    for directory in components {
        match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(AppError::outcome_unknown(
                    "片段导入恢复目录不安全，保留原文件并暂停操作",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(io_failure("检查片段导入恢复目录失败", error)),
        }
    }
    Ok(true)
}

/// Create the import-dedicated directory only after the entire request passes validation, syncing each parent level.
fn ensure_transaction_layout(root: &Path) -> AppResult<()> {
    if !existing_directory(root)? {
        return Err(AppError::conflict(
            "配置目录不存在，无法创建片段导入事务目录",
        ));
    }
    ensure_plain_directory(&root.join(".storage-transactions"))?;
    ensure_plain_directory(&transaction_path(root))?;
    ensure_plain_directory(&transaction_path(root).join(STAGING_DIRECTORY))?;
    ensure_plain_directory(&transaction_path(root).join(RECEIPTS_DIRECTORY))
}

/// Check all affected paths before the batch creates any directory, avoiding half a layout when a bad parent is discovered.
fn preflight_batch_directories(root: &Path) -> AppResult<()> {
    if !existing_directory(root)? {
        return Err(AppError::conflict("配置目录不存在，无法准备片段导入"));
    }
    let transaction = transaction_path(root);
    for directory in [
        root.join("snippets"),
        root.join(".storage-transactions"),
        transaction.clone(),
        transaction.join(STAGING_DIRECTORY),
        transaction.join(RECEIPTS_DIRECTORY),
    ] {
        match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(AppError::outcome_unknown(
                    "片段导入目录状态不安全，保留现有路径并暂停写入",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_failure("检查片段导入目录失败", error)),
        }
    }
    Ok(())
}

/// Refuse to overwrite existing links or regular files when creating transaction directories.
fn ensure_plain_directory(path: &Path) -> AppResult<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => Err(
            AppError::outcome_unknown("片段导入恢复目录状态不安全，保留原路径并暂停写入"),
        ),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir(path)
                .map_err(|source| io_failure("创建片段导入恢复目录失败", source))?;
            if let Some(parent) = path.parent() {
                sync_directory(parent).map_err(|source| {
                    AppError::infrastructure_with_source("同步片段导入恢复目录失败", source)
                })?;
            }
            Ok(())
        }
        Err(error) => Err(io_failure("检查片段导入恢复目录失败", error)),
    }
}

/// Only when both staging cleanup and marker deletion are confirmed can the transaction be classified as uncommitted.
fn cleanup_uncommitted(root: &Path, journal: &SnippetImportJournal) -> AppResult<()> {
    if !cleanup_staging(root, &journal.entries) {
        return Err(AppError::outcome_unknown(
            "片段导入暂存清理结果未知，恢复记录已保留",
        ));
    }
    if cleanup_active_journal(root) {
        Ok(())
    } else {
        Err(AppError::outcome_unknown(
            "片段导入恢复记录清理结果未知，原记录已保留",
        ))
    }
}

/// Only delete this batch's staging whose content still matches the journal fingerprint; differing content is preserved and blocks sync cleanup.
fn cleanup_staging(root: &Path, entries: &[SnippetImportJournalEntry]) -> bool {
    let mut complete = true;
    for entry in entries {
        let path = staging_path(root, &entry.staging_file);
        match file_state(&path, &entry.content_sha256) {
            FileState::Missing => {}
            FileState::Matches => match remove_file_with_parent_sync(&path) {
                Ok(()) => {}
                Err(AtomicCommitError::NotCommitted(error))
                    if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => complete = false,
            },
            FileState::Different => complete = false,
        }
    }
    complete
}

/// Only deletions whose file or parent sync is confirmed can end the journal; unknown results keep being judged by later reads.
fn cleanup_active_journal(root: &Path) -> bool {
    match remove_file_with_parent_sync(&active_journal_path(root)) {
        Ok(()) => true,
        Err(AtomicCommitError::NotCommitted(error)) if error.kind() == io::ErrorKind::NotFound => {
            true
        }
        Err(_) => false,
    }
}

/// Return the snippet-dedicated transaction directory explicitly protected from Git sync.
fn transaction_path(root: &Path) -> PathBuf {
    root.join(TRANSACTION_DIRECTORY)
}

/// Return the unique active batch marker path, containing no user-provided path components.
fn active_journal_path(root: &Path) -> PathBuf {
    transaction_path(root).join(ACTIVE_JOURNAL_FILE)
}

/// Stage file names pass internal format validation first; callers cannot build paths from batch input.
fn staging_path(root: &Path, name: &str) -> PathBuf {
    transaction_path(root).join(STAGING_DIRECTORY).join(name)
}

/// Receipt file names use only the batch ID hash, so user input cannot traverse directories.
fn receipt_path(root: &Path, batch_id: &str) -> PathBuf {
    transaction_path(root)
        .join(RECEIPTS_DIRECTORY)
        .join(format!("{}.json", sha256_hex(batch_id.as_bytes())))
}

/// Stage only accepts the ASCII file-name set generated by this repository.
fn valid_stage_name(value: &str) -> bool {
    value.ends_with(".toml.stage")
        && value.len() <= 96
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'))
}

/// Digests in the private journal must be complete lowercase hex SHA-256.
fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Receipt re-reads only accept stable ASCII IDs expressible by the file repository.
fn safe_document_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 160
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

#[cfg(test)]
#[path = "../../tests/unit/snippet_import.rs"]
mod unit_tests;

/// Uniformly use lowercase hex encoding, matching journal, receipt and file-name conventions.
fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

/// POSIX syncs directory-entry persistence; the Windows standard library has no corresponding directory fsync, so its existing commit semantics are kept.
fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::File::open(path).and_then(|directory| directory.sync_all())
    }
    #[cfg(windows)]
    {
        let _ = path;
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Ok(())
    }
}
