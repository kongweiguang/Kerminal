//! Local configuration of read-only snapshot scanning, conflict replica generation, and transactional implementers with recovery logs.
//!
//! Both scanning and application operations are performed within a very short `StorageCoordinator`
//! critical period. There is no need to hold locks or wait for the network; before persisting to
//! disk, a backup is created and `.storage-transactions/sync-apply.json` is written to ensure
//! automatic rolling back in case of a crash.
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use chrono::{DateTime, Utc};
use kerminal_application::{
    AppError, AppResult,
    configuration_sync::{SyncEntityKind, SyncScopeSettings},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use toml_edit::DocumentMut;
use uuid::Uuid;

use crate::{
    configuration::ConfigurationStore,
    storage::{
        AtomicCommitError, CommitMode, StorageCoordinator, commit_staged_file,
        remove_file_with_parent_sync,
    },
    vault::{VaultStore, sync_bridge::SyncedVaultEntry},
};

use super::{
    crypto::sha256_hex,
    manifest::sync_dir,
    merge::{LocalEntitySnapshot, apply_syncable_settings_onto_local, extract_syncable_settings},
};

const SYNC_APPLY_JOURNAL_REL: &str = ".storage-transactions/sync-apply.json";
const SYNC_APPLY_JOURNAL_SCHEMA_VERSION: u32 = 1;
const MAX_ENTITY_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// Isolated recovery/migration of working directories: These directories are neither synchronized entities, nor are they allowed to be scanned, uploaded, or deleted.
const EXCLUDED_SYNC_DIRECTORIES: [&str; 2] = [".kerminal-recovery", ".kerminal-migration"];
/// It serves as a file for marking the current configuration format. The file is read-only; it cannot be overwritten or deleted through synchronization processes.
const CONFIG_FORMAT_MARKER_FILE: &str = ".kerminal-format.toml";

/// A complete snapshot obtained through a short lock local scan, used for merging with external parties and verifying drift before persisting to disk.
#[derive(Clone)]
pub(crate) struct LocalWorkspaceSnapshot {
    pub entities: BTreeMap<String, LocalEntitySnapshot>,
    pub raw_settings_toml: Option<Vec<u8>>,
    pub settings_json: Option<Value>,
    pub host_groups_json: Option<Value>,
    pub vault_entries: BTreeMap<String, SyncedVaultEntry>,
    /// Scan each managed configuration's relative path to the corresponding disk bytes in SHA-256 format, to detect concurrent local editing before persisting to disk.
    pub disk_file_hashes: BTreeMap<String, String>,
    /// During scanning, the original bytes of `secrets/vault.toml` are hashed using SHA-256 (if not present, it is represented as `None`). This ensures that concurrent credential updates cannot overwrite the existing data.
    pub raw_vault_sha256: Option<String>,
}

/// Local transaction results: It is necessary to clearly distinguish between normal completion, local concurrency issues that occur during scanning, and other errors.
pub(crate) enum LocalApplyOutcome {
    Applied,
    LocalDrift,
}

/// Atoms within the short lock period are committed to the local disk’s change set.
#[derive(Clone, Default)]
pub(crate) struct LocalApplyPlan {
    /// Common configuration files that need to be written to/overwritten (relative to the root directory path, in the final complete byte format).
    pub file_writes: BTreeMap<String, Vec<u8>>,
    /// The relative path of the ordinary configuration file that needs to be deleted.
    pub file_deletes: BTreeSet<String>,
    /// If there are any additions, deletions, or modifications to the credentials entries, provide the updated complete `SyncedVaultEntry` collection.
    pub merged_vault_entries: Option<Vec<SyncedVaultEntry>>,
}

impl LocalApplyPlan {
    /// Determine whether there have been any changes to the local disk.
    pub(crate) fn is_empty(&self) -> bool {
        self.file_writes.is_empty()
            && self.file_deletes.is_empty()
            && self.merged_vault_entries.is_none()
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyncApplyJournal {
    schema_version: u32,
    operation_id: String,
    #[serde(default)]
    writes: Vec<JournalWriteEntry>,
    #[serde(default)]
    deletes: Vec<JournalDeleteEntry>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JournalWriteEntry {
    relative_path: String,
    staged_relative_path: String,
    /// The expected write summary must be recorded and verified in the logs. Old logs will refuse any unverified forward rolls by default.
    #[serde(default)]
    expected_sha256: Option<String>,
    /// Target state before writing: The summary string indicates whether the original file exists.
    /// If the original file does not exist, it should be represented as “null”. In cases where old
    /// log fields are missing, the value will be parsed as `Unrecorded`. This value must never be
    /// misinterpreted as indicating that the original file does not exist at all.
    #[serde(default)]
    before_sha256: JournalWriteBefore,
}

/// The `before` state in log writing explicitly distinguishes between cases where the field is not recorded at all, and those where the record is marked as “not found in the original file”.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
enum JournalWriteBefore {
    #[default]
    Unrecorded,
    ExpectedAbsent,
    Digest(String),
}

impl Serialize for JournalWriteBefore {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::ExpectedAbsent => serializer.serialize_none(),
            Self::Digest(digest) => serializer.serialize_str(digest),
            // New logs must never contain states that have not been recorded, to prevent the creation of logs that appear to be verified, but are actually not so.
            Self::Unrecorded => Err(serde::ser::Error::custom(
                "未记录的写入前状态不能写入同步恢复日志",
            )),
        }
    }
}

impl<'de> Deserialize<'de> for JournalWriteBefore {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let digest = Option::<String>::deserialize(deserializer)?;
        Ok(match digest {
            Some(digest) => Self::Digest(digest),
            None => Self::ExpectedAbsent,
        })
    }
}

/// The results of the target state determination for pre-writing are provided for use during pre-checking and re-examination before submission.
enum WriteReplayState {
    AlreadyApplied,
    SafeToApply { replace_existing: bool },
}

/// Log entries can be deleted while retaining structured verification summaries. The system can also identify old versions in pure string format, and refuse to delete entries without a CAS identifier.
#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum JournalDeleteEntry {
    Verified(JournalDeleteRecord),
    LegacyPath(String),
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JournalDeleteRecord {
    relative_path: String,
    /// Deletes the original file summary. If it is missing, the deletion will be rejected as long as the target file still exists, to prevent accidental deletion of files that users may have recently edited.
    #[serde(default)]
    before_sha256: Option<String>,
}

/// For items that have passed the pre-check, a current scrolling operation is performed. All items are verified first before any file is accessed.
enum PreparedWriteKind {
    AlreadyApplied,
    Commit {
        dest: PathBuf,
        staged: PathBuf,
        expected_sha256: String,
        before: JournalWriteBefore,
    },
}

struct PreparedWrite {
    relative_path: String,
    staged: PathBuf,
    kind: PreparedWriteKind,
}

struct PreparedDelete {
    relative_path: String,
    target: PathBuf,
    /// The summary recorded during the pre-approval process, which must be used to revalidate the live status before proceeding with the deletion.
    before_sha256: Option<String>,
}

/// Resumed the `.storage-transactions/sync-apply.json` rollback logs left after the process terminated due to an exception.
///
/// First, perform a comprehensive verification of the operation identifier, all managed paths, the
/// summary of the temporary file, and the CAS value before deletion. Only after successful
/// verification can the operation be carried out. Any verification failures should result in an
/// explicit error message before the file is accessed, thereby preventing any potential overwriting
/// or interference with user data during playback.
///
/// @author kongweiguang
pub(crate) fn recover_pending_sync_apply_locked(root: &Path) -> AppResult<Vec<String>> {
    recover_pending_sync_apply_locked_with_delete_barrier(root, || {})
}

/// The internal implementation of the formal recovery process has been completed. Deleting the previous barrier allows for precise simulation of the external editing events that occur between the completion of writing and the start of deletion.
///
/// @author kongweiguang
fn recover_pending_sync_apply_locked_with_delete_barrier(
    root: &Path,
    before_deletes: impl FnOnce(),
) -> AppResult<Vec<String>> {
    let journal_path = safe_join_internal_path(root, SYNC_APPLY_JOURNAL_REL)?;
    let bytes = match fs::symlink_metadata(&journal_path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return Err(AppError::conflict("同步应用恢复日志路径不安全"));
        }
        Ok(meta) => {
            if meta.len() > MAX_ENTITY_FILE_BYTES {
                return Err(AppError::conflict("同步应用恢复日志超出安全大小限制"));
            }
            fs::read(&journal_path).map_err(|source| {
                AppError::infrastructure_with_source("读取同步应用恢复日志失败", source)
            })?
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(AppError::infrastructure_with_source(
                "检查同步应用恢复日志失败",
                source,
            ));
        }
    };
    let journal: SyncApplyJournal = serde_json::from_slice(&bytes)
        .map_err(|_| AppError::conflict("同步应用恢复日志已损坏，请检查配置目录"))?;
    if journal.schema_version != SYNC_APPLY_JOURNAL_SCHEMA_VERSION {
        return Err(AppError::conflict("不支持的同步应用恢复日志版本"));
    }
    validate_journal_operation_id(&journal.operation_id)?;

    // In the first round, only simple checks and pre-verifications are performed. No files are created, overwritten, or deleted during this stage.
    let mut write_paths = BTreeSet::new();
    let mut prepared_writes = Vec::with_capacity(journal.writes.len());
    for entry in &journal.writes {
        let dest_rel = validate_managed_sync_relative_path(&entry.relative_path)?;
        if !write_paths.insert(dest_rel.clone()) {
            return Err(AppError::conflict("同步恢复日志包含重复写入路径"));
        }
        let staged_rel =
            validate_journal_staged_relative_path(&dest_rel, &entry.staged_relative_path)?;
        let expected = entry.expected_sha256.as_deref().ok_or_else(|| {
            AppError::conflict("同步恢复日志缺少写入期望摘要，拒绝未经验证的前滚")
        })?;
        if !is_sha256_hex(expected) {
            return Err(AppError::conflict("同步恢复日志写入期望摘要格式非法"));
        }
        ensure_no_symlink_ancestors(root, &dest_rel)?;
        ensure_no_symlink_ancestors(root, &staged_rel)?;
        let dest = safe_join_root(root, &dest_rel)?;
        let staged = safe_join_root(root, &staged_rel)?;
        let existing_dest = read_regular_file_bytes(&dest, "读取同步目标文件失败")?;
        let replay_state =
            classify_write_replay(existing_dest.as_deref(), expected, &entry.before_sha256)?;
        let kind = match replay_state {
            WriteReplayState::AlreadyApplied => PreparedWriteKind::AlreadyApplied,
            WriteReplayState::SafeToApply { .. } => {
                let staged_bytes = read_regular_file_bytes(&staged, "读取同步暂存文件失败")?
                    .ok_or_else(|| AppError::conflict("同步恢复暂存文件缺失，无法自动继续前滚"))?;
                let staged_hash = sha256_hex(&staged_bytes);
                if !staged_hash.eq_ignore_ascii_case(expected) {
                    return Err(AppError::conflict(
                        "同步恢复暂存文件摘要校验失败，拒绝未经验证的前滚覆盖",
                    ));
                }
                PreparedWriteKind::Commit {
                    dest,
                    staged: staged.clone(),
                    expected_sha256: expected.to_owned(),
                    before: entry.before_sha256.clone(),
                }
            }
        };
        prepared_writes.push(PreparedWrite {
            relative_path: dest_rel,
            staged,
            kind,
        });
    }

    let mut delete_paths = BTreeSet::new();
    let mut prepared_deletes = Vec::with_capacity(journal.deletes.len());
    for entry in &journal.deletes {
        let (raw_path, before_sha256) = match entry {
            JournalDeleteEntry::Verified(record) => (
                record.relative_path.as_str(),
                record.before_sha256.as_deref(),
            ),
            JournalDeleteEntry::LegacyPath(path) => (path.as_str(), None),
        };
        let rel = validate_managed_sync_relative_path(raw_path)?;
        if write_paths.contains(&rel) || !delete_paths.insert(rel.clone()) {
            return Err(AppError::conflict("同步恢复日志包含冲突或重复的删除路径"));
        }
        ensure_no_symlink_ancestors(root, &rel)?;
        let target = safe_join_root(root, &rel)?;
        let existing = read_regular_file_bytes(&target, "读取待删除同步配置文件失败")?;
        classify_delete_replay(existing.as_deref(), before_sha256)?;
        prepared_deletes.push(PreparedDelete {
            relative_path: rel,
            target,
            before_sha256: before_sha256.map(str::to_owned),
        });
    }

    // After all pre-checks in the second round are successful, each entry will be processed individually. Entries that have been written to or deleted will be treated as idempotent successes.
    let mut touched = Vec::new();
    for prepared in prepared_writes {
        match prepared.kind {
            PreparedWriteKind::AlreadyApplied => {
                remove_staged_file_if_safe(&prepared.staged)?;
            }
            PreparedWriteKind::Commit {
                dest,
                staged,
                expected_sha256,
                before,
            } => {
                // Between pre-check and submission, there may be an external editing window. It is necessary to read the live status again before submitting, so that the same verification process can be carried out once more.
                let live = read_regular_file_bytes(&dest, "复核同步写入前状态失败")?;
                match classify_write_replay(live.as_deref(), &expected_sha256, &before)? {
                    WriteReplayState::AlreadyApplied => {}
                    WriteReplayState::SafeToApply { replace_existing } => {
                        let mode = if replace_existing {
                            CommitMode::ReplaceExisting
                        } else {
                            CommitMode::CreateNew
                        };
                        match commit_staged_file(&staged, &dest, mode) {
                            Ok(()) => {}
                            Err(AtomicCommitError::CommitUnknown(_)) => {
                                let matched =
                                    read_regular_file_bytes(&dest, "复核同步写入结果失败")?
                                        .is_some_and(|actual| {
                                            sha256_hex(&actual)
                                                .eq_ignore_ascii_case(&expected_sha256)
                                        });
                                if !matched {
                                    return Err(AppError::outcome_unknown(
                                        "前滚同步写入文件结果未知，请核对配置后重试",
                                    ));
                                }
                            }
                            Err(AtomicCommitError::NotCommitted(source)) => {
                                return Err(AppError::infrastructure_with_source(
                                    "前滚同步写入文件失败",
                                    source,
                                ));
                            }
                        }
                    }
                }
                remove_staged_file_if_safe(&staged)?;
            }
        }
        touched.push(prepared.relative_path);
    }
    // There may be an external editing interface between the write and delete operations. In the actual process, this barrier represents an empty operation, and editing can be performed during testing.
    before_deletes();
    for prepared in prepared_deletes {
        // Unable to reuse pre-check results: The live summary must be reread immediately after deletion, or it must be confirmed that the object no longer exists.
        let live = read_regular_file_bytes(&prepared.target, "复核同步删除前状态失败")?;
        let should_delete =
            classify_delete_replay(live.as_deref(), prepared.before_sha256.as_deref())?;
        if should_delete {
            match remove_file_with_parent_sync(&prepared.target) {
                Ok(()) => {}
                Err(AtomicCommitError::NotCommitted(source)) => {
                    match fs::symlink_metadata(&prepared.target) {
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Ok(_) | Err(_) => {
                            return Err(AppError::infrastructure_with_source(
                                "前滚删除已移除配置文件失败",
                                source,
                            ));
                        }
                    }
                }
                Err(AtomicCommitError::CommitUnknown(source)) => {
                    match fs::symlink_metadata(&prepared.target) {
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Ok(_) | Err(_) => {
                            return Err(AppError::outcome_unknown_with_source(
                                "前滚删除配置文件结果未知",
                                source,
                            ));
                        }
                    }
                }
            }
        }
        touched.push(prepared.relative_path);
    }

    // Only when the operation_id passes the single-stage security verification, can it be used to create derived instances and clean up the synchronization temporary directory.
    let staging_rel = format!("sync/staging/{}", journal.operation_id);
    ensure_no_symlink_ancestors(root, &staging_rel)?;
    let staging_dir = sync_dir(root).join("staging").join(&journal.operation_id);
    match fs::symlink_metadata(&staging_dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(AppError::conflict("同步恢复暂存目录路径不安全"));
        }
        Ok(_) => {
            fs::remove_dir_all(&staging_dir).map_err(|source| {
                AppError::infrastructure_with_source("清理同步恢复暂存目录失败", source)
            })?;
        }
        Err(source) => {
            return Err(AppError::infrastructure_with_source(
                "检查同步恢复暂存目录失败",
                source,
            ));
        }
    }
    match remove_file_with_parent_sync(&journal_path) {
        Ok(()) => {}
        Err(AtomicCommitError::NotCommitted(source)) => match fs::symlink_metadata(&journal_path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Ok(_) | Err(_) => {
                return Err(AppError::infrastructure_with_source(
                    "移除同步恢复日志失败",
                    source,
                ));
            }
        },
        Err(AtomicCommitError::CommitUnknown(source)) => {
            match fs::symlink_metadata(&journal_path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Ok(_) | Err(_) => {
                    return Err(AppError::outcome_unknown_with_source(
                        "移除同步恢复日志结果未知",
                        source,
                    ));
                }
            }
        }
    }
    Ok(touched)
}

/// Scan all locally available configurations and credentials that allow participation in synchronization processes within the short `StorageCoordinator` lock period.
///
/// @author kongweiguang
pub(crate) fn scan_local_workspace(
    configuration: &ConfigurationStore,
    vault: &VaultStore,
    scope: &SyncScopeSettings,
) -> AppResult<LocalWorkspaceSnapshot> {
    let storage = configuration.storage_coordinator();
    let (snapshot, recovered) = {
        let _guard = storage
            .lock()
            .map_err(|_| AppError::infrastructure("无法锁定配置存储以扫描同步快照"))?;
        let root = configuration.root();
        let recovered = recover_pending_sync_apply_locked(root)?;

        let mut entities = BTreeMap::new();
        let mut raw_settings_toml = None;
        let mut settings_json = None;
        let mut host_groups_json = None;
        let mut vault_entries = BTreeMap::new();
        let mut disk_file_hashes = BTreeMap::new();

        // 1. settings.toml (only for cross-terminal field projection, excluding local-specific layout/background image/MCP fields)
        if let Some((bytes, updated_at)) = read_entity_file(&root.join("settings.toml"))? {
            disk_file_hashes.insert("settings.toml".to_owned(), sha256_hex(&bytes));
            if scope.settings {
                let syncable = extract_syncable_settings(&bytes)?;
                let payload_bytes = serde_json::to_vec(&syncable)
                    .map_err(|_| AppError::infrastructure("序列化跨端设置快照失败"))?;
                let content_hash = sha256_hex(&payload_bytes);
                entities.insert(
                    "settings".to_owned(),
                    LocalEntitySnapshot {
                        entity_id: "settings".to_owned(),
                        kind: SyncEntityKind::Settings,
                        display_name: "外观与终端设置".to_owned(),
                        payload_bytes,
                        content_hash,
                        updated_at,
                    },
                );
                settings_json = Some(syncable);
            }
            raw_settings_toml = Some(bytes);
        }

        // 2. hosts/groups.toml and hosts/*.toml files
        if scope.hosts_and_credentials
            && let Some((bytes, updated_at)) = read_entity_file(&root.join("hosts/groups.toml"))?
        {
            disk_file_hashes.insert("hosts/groups.toml".to_owned(), sha256_hex(&bytes));
            let json_val = toml_bytes_to_json(&bytes, "hosts/groups.toml")?;
            let payload_bytes = serde_json::to_vec(&json_val)
                .map_err(|_| AppError::infrastructure("序列化主机分组快照失败"))?;
            let content_hash = sha256_hex(&payload_bytes);
            entities.insert(
                "host_groups".to_owned(),
                LocalEntitySnapshot {
                    entity_id: "host_groups".to_owned(),
                    kind: SyncEntityKind::HostGroups,
                    display_name: "主机分组".to_owned(),
                    payload_bytes,
                    content_hash,
                    updated_at,
                },
            );
            host_groups_json = Some(json_val);
        }

        if scope.hosts_and_credentials || scope.local_profiles_and_hosts {
            for (id, bytes, updated_at) in scan_toml_directory(&root.join("hosts"), &["groups"])? {
                let is_local = is_local_protocol_host(&bytes);
                if is_local && !scope.local_profiles_and_hosts {
                    continue;
                }
                if !is_local && !scope.hosts_and_credentials {
                    continue;
                }
                let (entity_id, kind) = if is_local {
                    (format!("local_host:{id}"), SyncEntityKind::LocalHost)
                } else {
                    (format!("host:{id}"), SyncEntityKind::Host)
                };
                let display_name = extract_toml_display_name(&bytes, &id);
                let content_hash = sha256_hex(&bytes);
                disk_file_hashes.insert(format!("hosts/{id}.toml"), content_hash.clone());
                entities.insert(
                    entity_id.clone(),
                    LocalEntitySnapshot {
                        entity_id,
                        kind,
                        display_name,
                        payload_bytes: bytes,
                        content_hash,
                        updated_at,
                    },
                );
            }
        }

        // 3. profiles/*.toml (optional)
        if scope.local_profiles_and_hosts {
            for (id, bytes, updated_at) in scan_toml_directory(&root.join("profiles"), &[])? {
                let entity_id = format!("profile:{id}");
                let display_name = extract_toml_display_name(&bytes, &id);
                let content_hash = sha256_hex(&bytes);
                disk_file_hashes.insert(format!("profiles/{id}.toml"), content_hash.clone());
                entities.insert(
                    entity_id.clone(),
                    LocalEntitySnapshot {
                        entity_id,
                        kind: SyncEntityKind::Profile,
                        display_name,
                        payload_bytes: bytes,
                        content_hash,
                        updated_at,
                    },
                );
            }
        }

        // 4. snippets/*.toml and workflows/*.toml
        if scope.snippets_and_workflows {
            for (id, bytes, updated_at) in scan_toml_directory(&root.join("snippets"), &[])? {
                let entity_id = format!("snippet:{id}");
                let display_name = extract_toml_display_name(&bytes, &id);
                let content_hash = sha256_hex(&bytes);
                disk_file_hashes.insert(format!("snippets/{id}.toml"), content_hash.clone());
                entities.insert(
                    entity_id.clone(),
                    LocalEntitySnapshot {
                        entity_id,
                        kind: SyncEntityKind::Snippet,
                        display_name,
                        payload_bytes: bytes,
                        content_hash,
                        updated_at,
                    },
                );
            }
            for (id, bytes, updated_at) in scan_toml_directory(&root.join("workflows"), &[])? {
                let entity_id = format!("workflow:{id}");
                let display_name = extract_toml_display_name(&bytes, &id);
                let content_hash = sha256_hex(&bytes);
                disk_file_hashes.insert(format!("workflows/{id}.toml"), content_hash.clone());
                entities.insert(
                    entity_id.clone(),
                    LocalEntitySnapshot {
                        entity_id,
                        kind: SyncEntityKind::Workflow,
                        display_name,
                        payload_bytes: bytes,
                        content_hash,
                        updated_at,
                    },
                );
            }
        }

        // 5. secrets/vault.toml (Synchronization is performed based on individual VaultEntry IDs. In case of conflicts with existing credentials, new credentials are added in both machines.)
        let raw_vault_sha256 = read_entity_file(&root.join("secrets/vault.toml"))?
            .map(|(bytes, _)| sha256_hex(&bytes));
        if scope.hosts_and_credentials {
            let entries = vault.read_entries_for_sync_locked()?;
            for entry in entries {
                let entity_id = format!("vault_entry:{}", entry.id);
                let payload_bytes = serde_json::to_vec(&entry)
                    .map_err(|_| AppError::infrastructure("序列化 Vault 凭据条目失败"))?;
                let content_hash = sha256_hex(&payload_bytes);
                let updated_at = normalize_vault_timestamp(&entry.updated_at);
                entities.insert(
                    entity_id.clone(),
                    LocalEntitySnapshot {
                        entity_id,
                        kind: SyncEntityKind::Credential,
                        display_name: format!("凭据 ({})", entry.kind),
                        payload_bytes,
                        content_hash,
                        updated_at,
                    },
                );
                vault_entries.insert(entry.id.clone(), entry);
            }
        }

        (
            LocalWorkspaceSnapshot {
                entities,
                raw_settings_toml,
                settings_json,
                host_groups_json,
                vault_entries,
                disk_file_hashes,
                raw_vault_sha256,
            },
            recovered,
        )
    };

    // It is necessary to release the StorageCoordinator lock before calling refresh_external_changes, to avoid reentrancy and deadlock within the same thread.
    if !recovered.is_empty() {
        let _ = configuration.refresh_external_changes(recovered, false);
    }

    Ok(snapshot)
}

/// Within the short `StorageCoordinator` lock period, first verify that there is no concurrent modification of local files. Then, commit the local changes in a transactional manner.
///
/// If the user modifies the configuration files that are about to be overwritten or deleted during
/// network transmission, `LocalApplyOutcome::LocalDrift` will be returned immediately, without
/// affecting any files. This prevents silent overwriting of locally edited files.
///
/// @author kongweiguang
pub(crate) fn apply_local_plan(
    configuration: &ConfigurationStore,
    vault: &VaultStore,
    plan: &LocalApplyPlan,
    expected_snapshot: Option<&LocalWorkspaceSnapshot>,
) -> AppResult<LocalApplyOutcome> {
    if plan.is_empty() {
        return Ok(LocalApplyOutcome::Applied);
    }
    let storage: StorageCoordinator = configuration.storage_coordinator();
    let _guard = storage
        .lock()
        .map_err(|_| AppError::infrastructure("无法锁定配置存储以应用远端变更"))?;
    let root = configuration.root();

    // Before landing, all TOML configurations to be written undergo syntax validation. This ensures that no invalid data from the remote side can cause the local system to enter a read-only recovery state.
    for (rel_path, bytes) in &plan.file_writes {
        if rel_path.ends_with(".toml") {
            let text = std::str::from_utf8(bytes)
                .map_err(|_| AppError::invalid("待应用的远端配置文件不是有效 UTF-8"))?;
            let _: toml::Value = toml::from_str(text)
                .map_err(|_| AppError::invalid("待应用的远端配置文件 TOML 语法无效"))?;
        }
    }

    // Before actually writing the data to the disk, ensure that all files to be written/deleted are properly checked, and that no local concurrent modifications occur during the network transmission process.
    if let Some(snapshot) = expected_snapshot {
        for rel_path in plan.file_writes.keys().chain(plan.file_deletes.iter()) {
            let abs = safe_join_root(root, rel_path)?;
            let current_hash = read_entity_file(&abs)?.map(|(bytes, _)| sha256_hex(&bytes));
            let expected_hash = snapshot.disk_file_hashes.get(rel_path).cloned();
            if current_hash != expected_hash {
                return Ok(LocalApplyOutcome::LocalDrift);
            }
        }
        if plan.merged_vault_entries.is_some() {
            let current_vault_hash = read_entity_file(&root.join("secrets/vault.toml"))?
                .map(|(bytes, _)| sha256_hex(&bytes));
            if current_vault_hash != snapshot.raw_vault_sha256 {
                return Ok(LocalApplyOutcome::LocalDrift);
            }
        }
    }

    // First, ensure that all paths to be backed up belong to managed entities, and that there are no symbolic links in their ancestor chains. Only then can any backups or writes be performed.
    for rel_path in plan.file_writes.keys().chain(plan.file_deletes.iter()) {
        validate_managed_sync_relative_path(rel_path)?;
        ensure_no_symlink_ancestors(root, rel_path)?;
    }

    let op_id = Uuid::new_v4().to_string();
    validate_journal_operation_id(&op_id)?;
    let backup_rel = format!("sync/backups/{op_id}");
    ensure_no_symlink_ancestors(root, &backup_rel)?;
    let backup_dir = sync_dir(root).join("backups").join(&op_id);
    let mut journal_writes = Vec::new();
    let mut created_staged_paths: Vec<PathBuf> = Vec::new();
    let mut touched_paths = Vec::new();
    let mut before_hashes: BTreeMap<String, Option<String>> = BTreeMap::new();

    if !plan.file_writes.is_empty() || !plan.file_deletes.is_empty() {
        fs::create_dir_all(&backup_dir).map_err(|source| {
            AppError::infrastructure_with_source("创建同步本地备份目录失败", source)
        })?;
        // Backup is a hard precondition before writing/deleting: Any failure in backup directory
        // creation, writing, read-back verification, or synchronization must be halted. No
        // temporary files should be created, recovery logs should not be written, and no online
        // configuration files should be modified until the backup is fully preserved.
        if let Err(error) = preserve_original_files(root, &backup_dir, plan, &mut before_hashes) {
            if fs::remove_dir_all(&backup_dir).is_err() {
                // Cleanup failed. No attempt was made to overwrite the original backups. Any remaining directories that are not referenced by any backups will not be included in the recovery process.
            }
            return Err(error);
        }
    }

    // Persist to disk all files in the same directory (meeting the requirements of atomic replacement for the same directory as specified in commit_staged_file), and first save them as a recovery journal.
    for (rel_path, bytes) in &plan.file_writes {
        let dest_rel = validate_managed_sync_relative_path(rel_path)?;
        let dest_abs = safe_join_root(root, &dest_rel)?;
        if let Some(parent) = dest_abs.parent()
            && let Err(source) = fs::create_dir_all(parent)
        {
            cleanup_staged_files(&created_staged_paths);
            return Err(AppError::infrastructure_with_source(
                "创建同步目标目录失败",
                source,
            ));
        }
        ensure_no_symlink_ancestors(root, &dest_rel)?;
        let staged_rel = format!("{dest_rel}.{}.tmp", Uuid::new_v4());
        let staged_abs = safe_join_root(root, &staged_rel)?;
        ensure_no_symlink_ancestors(root, &staged_rel)?;
        let write_result = (|| -> io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&staged_abs)?;
            io::Write::write_all(&mut file, bytes)?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(source) = write_result {
            if fs::remove_file(&staged_abs).is_err() {
                // Failed to clean the temporary files. The original corrupted files will not be overwritten. Any remaining temporary files will not be considered as part of the managed configuration scans.
            }
            cleanup_staged_files(&created_staged_paths);
            return Err(AppError::infrastructure_with_source(
                "写入同步应用暂存文件失败",
                source,
            ));
        }
        created_staged_paths.push(staged_abs);
        let before_sha256 = match before_hashes.get(&dest_rel).cloned() {
            Some(state) => state,
            None => {
                cleanup_staged_files(&created_staged_paths);
                return Err(AppError::infrastructure(
                    "同步写入前置状态摘要缺失，已中止应用",
                ));
            }
        };
        let before_state = match before_sha256 {
            Some(digest) => JournalWriteBefore::Digest(digest),
            None => JournalWriteBefore::ExpectedAbsent,
        };
        journal_writes.push(JournalWriteEntry {
            relative_path: dest_rel.clone(),
            staged_relative_path: staged_rel,
            expected_sha256: Some(sha256_hex(bytes)),
            before_sha256: before_state,
        });
    }

    if !journal_writes.is_empty() || !plan.file_deletes.is_empty() {
        let mut deletes = Vec::with_capacity(plan.file_deletes.len());
        for rel_path in &plan.file_deletes {
            let normalized = validate_managed_sync_relative_path(rel_path)?;
            let before_sha256 = match before_hashes.get(&normalized).cloned() {
                Some(state) => state,
                None => {
                    cleanup_staged_files(&created_staged_paths);
                    return Err(AppError::infrastructure(
                        "同步删除前置状态摘要缺失，已中止应用",
                    ));
                }
            };
            deletes.push(JournalDeleteEntry::Verified(JournalDeleteRecord {
                relative_path: normalized,
                before_sha256,
            }));
        }
        let journal = SyncApplyJournal {
            schema_version: SYNC_APPLY_JOURNAL_SCHEMA_VERSION,
            operation_id: op_id.clone(),
            writes: journal_writes,
            deletes,
        };
        let journal_bytes = serde_json::to_vec_pretty(&journal)
            .map_err(|_| AppError::infrastructure("序列化同步恢复日志失败"))?;
        if let Err(error) = write_journal_file(root, &journal_bytes) {
            cleanup_staged_files(&created_staged_paths);
            return Err(error);
        }
        touched_paths = recover_pending_sync_apply_locked(root)?;
    }

    // The merged credential entries are submitted via Vault’s own pair journal mechanism, along with decryption verification checks.
    if let Some(merged_entries) = plan.merged_vault_entries.clone() {
        vault.write_merged_entries_locked(merged_entries)?;
        touched_paths.push("secrets/vault.toml".to_owned());
    }

    // Clean up outdated backups (only keep the last 5 backups, to avoid excessive disk space usage).
    prune_old_sync_backups(root, 5);
    // First release the StorageCoordinator lock, then call refresh_external_changes to avoid deadlock caused by the same thread reentrancing the lock.
    drop(_guard);

    if !touched_paths.is_empty() {
        let _ = configuration.refresh_external_changes(touched_paths, false);
    }
    Ok(LocalApplyOutcome::Applied)
}

/// Before writing or deleting online configurations, fully copy the original file to the backup directory for this operation, and read-back the checksum and length to verify the integrity of the file.
///
/// At the same time, record the original status or clear existence for each path that is about to
/// be written/deleted, so that pre-write and pre-delete CAS operations can be performed for
/// restoring logs. Any failures in reading, creating directories, writing, syncing, or read-back
/// verification will immediately return an error, causing the caller to abort before accessing the
/// online files.
///
/// @author kongweiguang
fn preserve_original_files(
    root: &Path,
    backup_dir: &Path,
    plan: &LocalApplyPlan,
    before_hashes: &mut BTreeMap<String, Option<String>>,
) -> AppResult<()> {
    let mut targets: BTreeSet<String> = BTreeSet::new();
    targets.extend(plan.file_writes.keys().cloned());
    targets.extend(plan.file_deletes.iter().cloned());
    for rel_path in targets {
        let normalized = validate_managed_sync_relative_path(&rel_path)?;
        ensure_no_symlink_ancestors(root, &normalized)?;
        let src = safe_join_root(root, &normalized)?;
        let meta = match fs::symlink_metadata(&src) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                before_hashes.insert(normalized, None);
                continue;
            }
            Err(source) => {
                return Err(AppError::infrastructure_with_source(
                    "读取待备份配置文件元数据失败",
                    source,
                ));
            }
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(AppError::conflict(
                "待同步配置路径不是普通文件，拒绝备份后修改",
            ));
        }
        if meta.len() > MAX_ENTITY_FILE_BYTES {
            return Err(AppError::invalid("待同步配置文件超出备份安全体积限制"));
        }
        let original_bytes = fs::read(&src).map_err(|source| {
            AppError::infrastructure_with_source("读取待备份配置原文件失败", source)
        })?;
        let digest = sha256_hex(&original_bytes);
        let backup_dst = safe_join_root(backup_dir, &normalized)?;
        if let Some(parent) = backup_dst.parent() {
            fs::create_dir_all(parent).map_err(|source| {
                AppError::infrastructure_with_source("创建同步本地备份子目录失败", source)
            })?;
        }
        let write_result = (|| -> io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&backup_dst)?;
            io::Write::write_all(&mut file, &original_bytes)?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(source) = write_result {
            return Err(AppError::infrastructure_with_source(
                "写入同步本地备份文件失败",
                source,
            ));
        }
        let written = fs::read(&backup_dst).map_err(|source| {
            AppError::infrastructure_with_source("回读同步本地备份文件失败", source)
        })?;
        if written.len() != original_bytes.len() || sha256_hex(&written) != digest {
            return Err(AppError::infrastructure(
                "同步本地备份文件校验失败，已中止修改线上配置",
            ));
        }
        before_hashes.insert(normalized, Some(digest));
    }
    Ok(())
}

/// Clean up the temporary files created after the pre-check failed. Only the temporary files are deleted; the unmodified online configurations remain intact.
fn cleanup_staged_files(paths: &[PathBuf]) {
    for path in paths {
        if fs::remove_file(path).is_err() {
            // The remaining temporary files do not match the specified path of the managed entity. As a result, subsequent recovery logs will not reference these temporary files.
        }
    }
}

/// Map the entity ID to a relative path in the local configuration root directory (`vault_entry:*` returns `None`, using Vault transactions for processing).
pub(crate) fn entity_id_to_relative_path(entity_id: &str) -> AppResult<Option<String>> {
    if entity_id == "settings" {
        return Ok(Some("settings.toml".to_owned()));
    }
    if entity_id == "host_groups" {
        return Ok(Some("hosts/groups.toml".to_owned()));
    }
    if entity_id.starts_with("vault_entry:") {
        return Ok(None);
    }
    let Some((prefix, id)) = entity_id.split_once(':') else {
        return Err(AppError::invalid("无效的同步实体标识"));
    };
    if !is_safe_sync_entity_segment(id) || id.contains("..") {
        return Err(AppError::invalid("同步实体标识包含非法路径字符"));
    }
    let rel = match prefix {
        "host" | "local_host" => {
            if id == "groups" {
                return Err(AppError::invalid("主机实体标识与分组配置路径冲突"));
            }
            format!("hosts/{id}.toml")
        }
        "profile" => format!("profiles/{id}.toml"),
        "snippet" => format!("snippets/{id}.toml"),
        "workflow" => format!("workflows/{id}.toml"),
        _ => return Err(AppError::invalid("不支持的同步实体前缀")),
    };
    let rel = validate_managed_sync_relative_path(&rel)?;
    Ok(Some(rel))
}

/// Convert the merged entity's plaintext payload into final bytes that can be directly written into the corresponding TOML file.
pub(crate) fn render_entity_to_disk_bytes(
    entity_id: &str,
    payload_bytes: &[u8],
    local_raw_settings: Option<&[u8]>,
) -> AppResult<Vec<u8>> {
    if entity_id == "settings" {
        let json_val: Value = serde_json::from_slice(payload_bytes)
            .map_err(|_| AppError::invalid("远端设置载荷不是有效 JSON"))?;
        return apply_syncable_settings_onto_local(local_raw_settings, &json_val);
    }
    if entity_id == "host_groups" {
        let json_val: Value = serde_json::from_slice(payload_bytes)
            .map_err(|_| AppError::invalid("远端主机分组载荷不是有效 JSON"))?;
        let toml_val: toml::Value = serde_json::from_value(json_val)
            .map_err(|_| AppError::invalid("远端主机分组字段无法转为 TOML"))?;
        let text = toml::to_string_pretty(&toml_val)
            .map_err(|_| AppError::infrastructure("序列化主机分组 TOML 失败"))?;
        return Ok(text.into_bytes());
    }
    Ok(payload_bytes.to_vec())
}

/// When the user chooses to keep a copy on conflict, generates a new UUID and a conflict-copy document for the remote TOML entity.
///
/// @author kongweiguang
pub(crate) fn build_conflict_copy_entity(
    kind: SyncEntityKind,
    source_toml_bytes: &[u8],
) -> AppResult<(String, String, Vec<u8>)> {
    let text = std::str::from_utf8(source_toml_bytes)
        .map_err(|_| AppError::invalid("冲突副本源文档不是有效 UTF-8"))?;
    let mut doc = text
        .parse::<DocumentMut>()
        .map_err(|_| AppError::invalid("冲突副本源文档 TOML 语法无效"))?;
    let new_id = Uuid::new_v4().to_string();
    doc["id"] = toml_edit::value(new_id.clone());
    for name_key in ["name", "title"] {
        if let Some(current) = doc.get(name_key).and_then(|item| item.as_str()) {
            let next_name = format!("{current} (冲突副本)");
            doc[name_key] = toml_edit::value(next_name);
            break;
        }
    }
    let (prefix, dir) = match kind {
        SyncEntityKind::Host => ("host", "hosts"),
        SyncEntityKind::LocalHost => ("local_host", "hosts"),
        SyncEntityKind::Profile => ("profile", "profiles"),
        SyncEntityKind::Snippet => ("snippet", "snippets"),
        SyncEntityKind::Workflow => ("workflow", "workflows"),
        _ => return Err(AppError::invalid("该实体类型不支持生成独立冲突副本")),
    };
    let new_entity_id = format!("{prefix}:{new_id}");
    let new_rel_path = validate_managed_sync_relative_path(&format!("{dir}/{new_id}.toml"))?;
    Ok((new_entity_id, new_rel_path, doc.to_string().into_bytes()))
}

/// Read-back the atomic write synchronization recovery log; reject symbolic link directories/targets, and read-back to confirm the submission result when it is unknown.
///
/// @author kongweiguang
fn write_journal_file(root: &Path, bytes: &[u8]) -> AppResult<()> {
    ensure_no_symlink_ancestors(root, SYNC_APPLY_JOURNAL_REL)?;
    let journal_abs = root.join(SYNC_APPLY_JOURNAL_REL);
    ensure_no_symlink_ancestors(root, SYNC_APPLY_JOURNAL_REL)?;
    crate::configuration::toml_store::atomic_write_simple(
        &journal_abs,
        bytes,
        true,
        true,
        "同步恢复日志",
    )
}

fn scan_toml_directory(
    dir: &Path,
    exclude_stems: &[&str],
) -> AppResult<Vec<(String, Vec<u8>, String)>> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(AppError::conflict("同步配置扫描目录不是安全目录"));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(AppError::infrastructure_with_source(
                "检查配置子目录失败",
                source,
            ));
        }
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(AppError::infrastructure_with_source(
                "扫描配置子目录失败",
                source,
            ));
        }
    };
    let mut results = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| {
            AppError::infrastructure_with_source("遍历配置子目录条目失败", source)
        })?;
        if let Some(name) = entry.file_name().to_str()
            && is_forbidden_sync_segment(name)
        {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if exclude_stems.contains(&stem) {
            continue;
        }
        if let Some((bytes, updated_at)) = read_entity_file(&path)? {
            results.push((stem.to_owned(), bytes, updated_at));
        }
    }
    results.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(results)
}

fn read_entity_file(path: &Path) -> AppResult<Option<(Vec<u8>, String)>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(AppError::infrastructure_with_source(
                "读取配置文件元数据失败",
                source,
            ));
        }
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Ok(None);
    }
    if meta.len() > MAX_ENTITY_FILE_BYTES {
        return Err(AppError::invalid("单个配置文件超出同步体积限制"));
    }
    let bytes = fs::read(path)
        .map_err(|source| AppError::infrastructure_with_source("读取配置文件失败", source))?;
    let updated_at = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .and_then(|d| DateTime::<Utc>::from_timestamp(d.as_secs() as i64, d.subsec_nanos()))
        .unwrap_or_else(Utc::now)
        .to_rfc3339();
    Ok(Some((bytes, updated_at)))
}

fn toml_bytes_to_json(bytes: &[u8], _label: &str) -> AppResult<Value> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| AppError::invalid("配置文件不是有效的 UTF-8 文本"))?;
    let val: toml::Value =
        toml::from_str(text).map_err(|_| AppError::invalid("配置文件 TOML 语法无效"))?;
    serde_json::to_value(val).map_err(|_| AppError::infrastructure("转换 TOML 到 JSON 快照失败"))
}

fn is_local_protocol_host(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let Ok(val) = toml::from_str::<toml::Value>(text) else {
        return false;
    };
    val.get("protocol")
        .and_then(toml::Value::as_str)
        .is_some_and(|proto| proto.eq_ignore_ascii_case("local"))
}

fn extract_toml_display_name(bytes: &[u8], fallback: &str) -> String {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return fallback.to_owned();
    };
    let Ok(val) = toml::from_str::<toml::Value>(text) else {
        return fallback.to_owned();
    };
    for key in ["name", "title", "host"] {
        if let Some(name) = val.get(key).and_then(toml::Value::as_str)
            && !name.trim().is_empty()
        {
            return name.trim().to_owned();
        }
    }
    fallback.to_owned()
}

fn normalize_vault_timestamp(raw: &str) -> String {
    if DateTime::parse_from_rfc3339(raw).is_ok() {
        return raw.to_owned();
    }
    if let Ok(secs) = raw.trim().parse::<i64>()
        && let Some(dt) = DateTime::<Utc>::from_timestamp(secs, 0)
    {
        return dt.to_rfc3339();
    }
    Utc::now().to_rfc3339()
}

/// Verify the relative path of the managed synchronization entities, ensuring it is within the allowlist: settings/hosts/profiles/snippets/workflows.
///
/// Any absolute paths, cross-sections, symbolic link targets, recovery/migration isolation
/// directories, or Vault/format markers cannot be considered part of the synchronization entities.
/// They must be rejected before any derived paths or applications are applied.
///
/// @author kongweiguang
fn validate_managed_sync_relative_path(relative_path: &str) -> AppResult<String> {
    let normalized = normalize_safe_relative_path(relative_path)?;
    let segments: Vec<&str> = normalized.split('/').collect();
    let allowed = match segments.as_slice() {
        ["settings.toml"] => true,
        ["hosts", "groups.toml"] => true,
        ["hosts", file] => is_managed_toml_file_name(file) && *file != "groups.toml",
        ["profiles" | "snippets" | "workflows", file] => is_managed_toml_file_name(file),
        _ => false,
    };
    if !allowed {
        return Err(AppError::invalid("同步配置路径不在受管实体路径集合内"));
    }
    Ok(normalized)
}

/// Determine whether the file name is a safe single segment `<id>.toml`. Hidden files, control characters, and those characters reserved by Windows are not allowed.
fn is_managed_toml_file_name(file_name: &str) -> bool {
    let Some(stem) = file_name.strip_suffix(".toml") else {
        return false;
    };
    is_safe_sync_entity_segment(stem)
}

fn is_safe_sync_entity_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && !segment.starts_with('.')
        && !segment.ends_with('.')
        && !segment.ends_with(' ')
        && segment.chars().all(|ch| {
            !ch.is_control() && !matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
}

/// Standardize the paths and reject any segments that contain traversals, empty segments, or protected recovery/migration/internal directory segments. Only return absolute relative paths with forward slashes.
fn normalize_safe_relative_path(relative_path: &str) -> AppResult<String> {
    if relative_path.is_empty()
        || relative_path.contains('\0')
        || relative_path.starts_with('/')
        || relative_path.starts_with('\\')
    {
        return Err(AppError::invalid("同步配置相对路径不合法"));
    }
    let normalized = relative_path.replace('\\', "/");
    if normalized.split('/').any(|segment| {
        segment.is_empty()
            || segment == "."
            || segment == ".."
            || is_forbidden_sync_segment(segment)
    }) {
        return Err(AppError::invalid("同步配置相对路径包含非法或受保护目录段"));
    }
    Ok(normalized)
}

/// For the restore log operation_id to be valid, it must contain a unique, strictly secure identifier. Only such identifiers can be used to create temporary/storage directories or cleanup directories.
fn validate_journal_operation_id(operation_id: &str) -> AppResult<()> {
    let valid = !operation_id.is_empty()
        && operation_id.len() <= 128
        && operation_id != "."
        && operation_id != ".."
        && operation_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_');
    if valid {
        Ok(())
    } else {
        Err(AppError::conflict("同步恢复日志操作标识不安全"))
    }
}

/// Validates that the recovery log staging path sits in the target directory and follows `<target_filename>.<safe_token>.tmp`.
fn validate_journal_staged_relative_path(
    dest_relative_path: &str,
    staged_relative_path: &str,
) -> AppResult<String> {
    let dest_normalized = validate_managed_sync_relative_path(dest_relative_path)?;
    let staged_normalized = normalize_safe_relative_path(staged_relative_path)?;
    let dest_segments: Vec<&str> = dest_normalized.split('/').collect();
    let staged_segments: Vec<&str> = staged_normalized.split('/').collect();
    if dest_segments.len() != staged_segments.len()
        || dest_segments[..dest_segments.len() - 1] != staged_segments[..staged_segments.len() - 1]
    {
        return Err(AppError::conflict("同步恢复暂存路径与目标目录不一致"));
    }
    let dest_name = dest_segments[dest_segments.len() - 1];
    let staged_name = staged_segments[staged_segments.len() - 1];
    let expected_prefix = format!("{dest_name}.");
    let token = staged_name
        .strip_prefix(&expected_prefix)
        .and_then(|rest| rest.strip_suffix(".tmp"))
        .ok_or_else(|| AppError::conflict("同步恢复暂存文件名不符合约定"))?;
    if token.is_empty()
        || !token
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return Err(AppError::conflict("同步恢复暂存文件令牌不安全"));
    }
    Ok(staged_normalized)
}

/// Determine whether a path segment belongs to the isolated recovery/migration directory, internal synchronization directory, or read-only format category.
pub(crate) fn is_forbidden_sync_segment(segment: &str) -> bool {
    EXCLUDED_SYNC_DIRECTORIES
        .iter()
        .any(|dir| segment.eq_ignore_ascii_case(dir))
        || segment.eq_ignore_ascii_case(CONFIG_FORMAT_MARKER_FILE)
        || segment.eq_ignore_ascii_case(".storage-transactions")
        || segment.eq_ignore_ascii_case("sync")
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The "live/before" criterion is used to determine whether the deletion process is safe. This criterion can be utilized both during preliminary checks and in additional verifications just before the actual deletion occurs.
///
/// When the target does not exist, the idempotent processing is completed. When the target exists,
/// it must still match the before summary of the record. If there is a missing summary, an invalid
/// summary, or content discrepancies, a conflict will be reported, and no user's subsequent edits
/// will be deleted.
///
/// @author kongweiguang
fn classify_delete_replay(live: Option<&[u8]>, before_sha256: Option<&str>) -> AppResult<bool> {
    let Some(bytes) = live else {
        return Ok(false);
    };
    let before = before_sha256
        .ok_or_else(|| AppError::conflict("同步恢复日志缺少删除前摘要，拒绝删除本地文件"))?;
    if !is_sha256_hex(before) {
        return Err(AppError::conflict("同步恢复日志删除前摘要格式非法"));
    }
    if !sha256_hex(bytes).eq_ignore_ascii_case(before) {
        return Err(AppError::conflict(
            "本地配置文件在同步中断后已变化，拒绝回放删除",
        ));
    }
    Ok(true)
}

/// Determine whether pre-write rolling is safe based on three conditions: live, before, and expected.
///
/// When live is already in the B state, idempotent skipping is performed; writing to B is only
/// allowed when live remains in the A state (or when it is clearly recorded that the file never
/// existed). Any third state C, where the file is expected to be present but has disappeared, or
/// the file is expected to be absent but has appeared, as well as logs that lack the before field
/// and have not been applied yet, will all result in conflicts. In such cases, the log and user
/// file will be retained.
///
/// @author kongweiguang
fn classify_write_replay(
    live: Option<&[u8]>,
    expected_sha256: &str,
    before: &JournalWriteBefore,
) -> AppResult<WriteReplayState> {
    if let JournalWriteBefore::Digest(digest) = before
        && !is_sha256_hex(digest)
    {
        return Err(AppError::conflict("同步恢复日志写入前摘要格式非法"));
    }
    let live_hash = live.map(sha256_hex);
    if live_hash
        .as_deref()
        .is_some_and(|hash| hash.eq_ignore_ascii_case(expected_sha256))
    {
        return Ok(WriteReplayState::AlreadyApplied);
    }
    match before {
        JournalWriteBefore::Unrecorded => Err(AppError::conflict(
            "同步恢复日志缺少写入前摘要，拒绝未经验证的前滚",
        )),
        JournalWriteBefore::ExpectedAbsent if live_hash.is_none() => {
            Ok(WriteReplayState::SafeToApply {
                replace_existing: false,
            })
        }
        JournalWriteBefore::ExpectedAbsent => Err(AppError::conflict(
            "同步写入前目标应不存在，但本地已出现新文件，拒绝覆盖",
        )),
        JournalWriteBefore::Digest(before_hash)
            if live_hash
                .as_deref()
                .is_some_and(|hash| hash.eq_ignore_ascii_case(before_hash)) =>
        {
            Ok(WriteReplayState::SafeToApply {
                replace_existing: true,
            })
        }
        JournalWriteBefore::Digest(_) => Err(AppError::conflict(
            "本地配置文件在同步中断后已变化，拒绝覆盖用户编辑",
        )),
    }
}

/// Reading ordinary files on the synchronization path. Symbolic links, directories, and files exceeding the allowed limit are not allowed. If such files exist, `None` will be returned.
fn read_regular_file_bytes(path: &Path, context: &'static str) -> AppResult<Option<Vec<u8>>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(AppError::infrastructure_with_source(context, source)),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(AppError::conflict("同步目标路径不是安全的普通文件"));
    }
    if meta.len() > MAX_ENTITY_FILE_BYTES {
        return Err(AppError::invalid("同步目标文件超出安全体积限制"));
    }
    fs::read(path)
        .map(Some)
        .map_err(|source| AppError::infrastructure_with_source(context, source))
}

/// Verifies step by step that the relative paths exist. Ensure that the prefixes of these paths are not symbolic links. This helps prevent synchronization operations from being redirected outside the directory through symbolic links.
fn ensure_no_symlink_ancestors(root: &Path, relative_path: &str) -> AppResult<()> {
    let normalized = relative_path.replace('\\', "/");
    if normalized.is_empty() || normalized.starts_with('/') || normalized.contains('\0') {
        return Err(AppError::invalid("配置相对路径不合法"));
    }
    let mut current = root.to_path_buf();
    for segment in normalized.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(AppError::invalid("配置相对路径包含非法穿越段"));
        }
        current.push(segment);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(AppError::conflict("配置路径包含符号链接，拒绝访问"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(source) => {
                return Err(AppError::infrastructure_with_source(
                    "检查配置路径安全属性失败",
                    source,
                ));
            }
        }
    }
    Ok(())
}

/// Secure concatenation of internal log paths: Internal directory segments are allowed, but absolute paths/transitional segments as well as existing symbolic link prefixes are rejected.
fn safe_join_internal_path(root: &Path, relative_path: &str) -> AppResult<PathBuf> {
    let normalized = relative_path.replace('\\', "/");
    if normalized.is_empty() || normalized.starts_with('/') || normalized.contains('\0') {
        return Err(AppError::invalid("内部配置相对路径不合法"));
    }
    let mut joined = root.to_path_buf();
    for segment in normalized.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(AppError::invalid("内部配置相对路径包含非法穿越段"));
        }
        joined.push(segment);
    }
    ensure_no_symlink_ancestors(root, &normalized)?;
    Ok(joined)
}

/// Clears any remaining temporary files that have been created after previous writes. The path must be a regular file or should no longer exist. Symbolic links/directories cannot be removed.
fn remove_staged_file_if_safe(path: &Path) -> AppResult<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            Err(AppError::conflict("同步恢复暂存文件路径不安全"))
        }
        Ok(_) => fs::remove_file(path).map_err(|source| {
            AppError::infrastructure_with_source("清理同步恢复暂存文件失败", source)
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(AppError::infrastructure_with_source(
            "检查同步恢复暂存文件失败",
            source,
        )),
    }
}

fn safe_join_root(root: &Path, relative_path: &str) -> AppResult<PathBuf> {
    let normalized = normalize_safe_relative_path(relative_path)?;
    let mut joined = root.to_path_buf();
    for seg in normalized.split('/') {
        joined.push(seg);
    }
    Ok(joined)
}

fn prune_old_sync_backups(root: &Path, keep_latest: usize) {
    let dir = sync_dir(root).join("backups");
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    let mut dirs: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).ok()?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return None;
            }
            let modified = meta.modified().ok()?;
            Some((modified, path))
        })
        .collect();
    dirs.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (_, old_path) in dirs.into_iter().skip(keep_latest) {
        if fs::remove_dir_all(old_path).is_err() {
            // The cleaning of old backups is done as best we can. If the cleaning fails, it won’t affect the already submitted synchronization results. Any remaining directories will be left for future cleaning.
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/configuration_sync_recovery.rs"]
mod recovery_tests;
