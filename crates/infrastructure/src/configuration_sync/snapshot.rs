//! 本地配置实体只读快照扫描、冲突副本生成与带恢复日志的事务性落地器。
//!
//! 扫描与应用均只在极短的 `StorageCoordinator` 临界区内执行，绝不持有锁等待网络；
//! 本地落盘前先留备份并写 `.storage-transactions/sync-apply.json`，确保崩溃后可自动前滚。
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
/// 隔离恢复/迁移工作目录：既不是同步实体，也绝不允许进入扫描、上传或删除计划。
const EXCLUDED_SYNC_DIRECTORIES: [&str; 2] = [".kerminal-recovery", ".kerminal-migration"];
/// 当前配置格式标记文件，只读识别，绝不由同步覆盖或删除。
const CONFIG_FORMAT_MARKER_FILE: &str = ".kerminal-format.toml";

/// 一次短锁本地扫描得到的完整快照，供锁外三方合并及落盘前漂移校验使用。
#[derive(Clone)]
pub(crate) struct LocalWorkspaceSnapshot {
    pub entities: BTreeMap<String, LocalEntitySnapshot>,
    pub raw_settings_toml: Option<Vec<u8>>,
    pub settings_json: Option<Value>,
    pub host_groups_json: Option<Value>,
    pub vault_entries: BTreeMap<String, SyncedVaultEntry>,
    /// 扫描瞬间各受管配置相对路径对应的磁盘字节 SHA-256，用于落盘前检测并发本地编辑。
    pub disk_file_hashes: BTreeMap<String, String>,
    /// 扫描瞬间 `secrets/vault.toml` 原始字节 SHA-256（不存在为 `None`），防止覆盖并发凭据写入。
    pub raw_vault_sha256: Option<String>,
}

/// 本地事务应用结果：明确区分正常完成、扫描后发生本地并发漂移与其他错误。
pub(crate) enum LocalApplyOutcome {
    Applied,
    LocalDrift,
}

/// 待在短锁内原子提交到本地磁盘的变更集合。
#[derive(Clone, Default)]
pub(crate) struct LocalApplyPlan {
    /// 需要写入/替换的普通配置文件（相对根目录路径 -> 最终完整字节）。
    pub file_writes: BTreeMap<String, Vec<u8>>,
    /// 需要删除的普通配置文件相对路径。
    pub file_deletes: BTreeSet<String>,
    /// 若凭据条目有增删改，给出合并后的完整 `SyncedVaultEntry` 集合。
    pub merged_vault_entries: Option<Vec<SyncedVaultEntry>>,
}

impl LocalApplyPlan {
    /// 判断是否存在任何本地磁盘改动。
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
    /// 必须在日志中记录并校验的期望写入摘要；旧日志缺省时拒绝未经验证的前滚。
    #[serde(default)]
    expected_sha256: Option<String>,
    /// 写入前目标状态：摘要字符串表示原文件 A，null 表示原文件应不存在。
    /// 旧日志字段缺失时解析为 `Unrecorded`，绝不能被误当成“原文件应不存在”。
    #[serde(default)]
    before_sha256: JournalWriteBefore,
}

/// 写日志的 before 状态显式区分“字段未记录”和“记录为原文件不存在”。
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
            // 新日志绝不允许序列化未记录状态，避免把旧格式伪装成已校验日志。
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

/// 写前滚的目标状态判定结果，供预检和提交前复核共用。
enum WriteReplayState {
    AlreadyApplied,
    SafeToApply { replace_existing: bool },
}

/// 删除日志条目保留结构化校验摘要，同时能识别旧版纯字符串格式并拒绝无 CAS 的删除。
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
    /// 删除前原文件摘要；缺失时只要目标仍存在就拒绝删除，避免误删用户后续编辑。
    #[serde(default)]
    before_sha256: Option<String>,
}

/// 预检通过的写条目前滚动作，先把所有条目校验完再触碰任何文件。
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
    /// 预检时记录的删除前摘要，提交删除前必须据此重新验证 live 状态。
    before_sha256: Option<String>,
}

/// 恢复可能因进程异常退出遗留的 `.storage-transactions/sync-apply.json` 前滚日志。
///
/// 先完整校验操作标识、全部受管路径、暂存文件摘要与删除前 CAS，再统一应用；
/// 任何校验失败都在触碰文件前返回明确冲突，避免半回放或覆盖用户数据。
///
/// @author kongweiguang
pub(crate) fn recover_pending_sync_apply_locked(root: &Path) -> AppResult<Vec<String>> {
    recover_pending_sync_apply_locked_with_delete_barrier(root, || {})
}

/// 正式恢复流程的内部实现；删除前屏障让测试能确定性模拟写入完成与删除开始之间的外部编辑。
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

    // 第一轮只做纯校验和预检，不创建、不覆盖、不删除任何文件。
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

    // 第二轮全部预检通过后再逐条前滚；已完成写入或已删除条目按幂等成功处理。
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
                // 预检和提交之间可能有外部编辑窗口，提交前必须重新读取 live 状态做同一 CAS。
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
    // 写入和删除之间可能存在外部编辑窗口；屏障在正式流程中为空操作，测试可在此注入编辑。
    before_deletes();
    for prepared in prepared_deletes {
        // 不能复用预检结果：紧贴删除前重新读取 live 摘要或确认仍不存在。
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

    // operation_id 已通过单段安全标识校验，才允许派生并清理同步暂存目录。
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

/// 在短 `StorageCoordinator` 锁内扫描本机全部允许参与同步的配置与凭据实体。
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

        // 1. settings.toml（仅跨端字段投影，屏蔽本机专属布局/背景图/MCP 字段）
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

        // 2. hosts/groups.toml 与 hosts/*.toml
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

        // 3. profiles/*.toml（可选）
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

        // 4. snippets/*.toml 与 workflows/*.toml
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

        // 5. secrets/vault.toml（按单条 VaultEntry ID 拆分同步，双机新增凭据 0 冲突）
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

    // 必须在释放 StorageCoordinator 锁后再调用 refresh_external_changes，避免同线程重入锁死锁。
    if !recovered.is_empty() {
        let _ = configuration.refresh_external_changes(recovered, false);
    }

    Ok(snapshot)
}

/// 在短 `StorageCoordinator` 锁内先核对本地文件未发生并发漂移，再校验并事务性提交本地变更。
///
/// 若在网络传输期间用户在本地修改了即将被覆盖或删除的配置文件，则直接返回
/// `LocalApplyOutcome::LocalDrift` 且不触碰任何文件，防止静默覆盖本机编辑。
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

    // 落地前对全部待写 TOML 做语法解析校验，杜绝非法远端载荷让本机进入只读恢复态。
    for (rel_path, bytes) in &plan.file_writes {
        if rel_path.ends_with(".toml") {
            let text = std::str::from_utf8(bytes)
                .map_err(|_| AppError::invalid("待应用的远端配置文件不是有效 UTF-8"))?;
            let _: toml::Value = toml::from_str(text)
                .map_err(|_| AppError::invalid("待应用的远端配置文件 TOML 语法无效"))?;
        }
    }

    // 在真正写盘之前，核对所有待写/待删文件及 Vault 在网络传输期间未发生本地并发修改。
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

    // 先确认全部待落地路径都属于受管实体且祖先链无符号链接，再开始任何备份或写入。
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
        // 备份是写入/删除前的硬前置条件：备份目录、写入、回读校验或同步任一步失败都必须中止，
        // 且在备份完整保留前不创建暂存文件、不写恢复日志、不触碰任何线上配置文件。
        if let Err(error) = preserve_original_files(root, &backup_dir, plan, &mut before_hashes) {
            if fs::remove_dir_all(&backup_dir).is_err() {
                // 清理失败不覆盖原始备份错误，残留目录仅为未引用备份，不会参与恢复。
            }
            return Err(error);
        }
    }

    // 写出全部同目录暂存文件（满足 commit_staged_file 的同目录原子替换要求）并先落盘 recovery journal。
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
                // 暂存文件清理失败不覆盖原始写入错误，残留临时文件不会被当作受管配置扫描。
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

    // 合并后的凭据条目通过 Vault 自身的 pair journal + 解密校验原子提交。
    if let Some(merged_entries) = plan.merged_vault_entries.clone() {
        vault.write_merged_entries_locked(merged_entries)?;
        touched_paths.push("secrets/vault.toml".to_owned());
    }

    // 清理过旧备份（仅保留最近 5 份，避免长期占用磁盘）。
    prune_old_sync_backups(root, 5);
    // 先释放 StorageCoordinator 锁，再调用 refresh_external_changes，避免同线程重入锁死锁。
    drop(_guard);

    if !touched_paths.is_empty() {
        let _ = configuration.refresh_external_changes(touched_paths, false);
    }
    Ok(LocalApplyOutcome::Applied)
}

/// 在写入或删除线上配置前，把原文件完整复制到本次操作备份目录并回读校验摘要与长度。
///
/// 同时为每个待写入/删除路径记录原始摘要或明确的原不存在状态，供恢复日志做写前与删除前 CAS；
/// 任何读取、建目录、写入、同步、回读校验失败都立即返回错误，调用方在触碰线上文件前中止。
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

/// 清理本轮预检失败后自行创建的暂存文件；失败仅保留临时文件，不影响未修改的线上配置。
fn cleanup_staged_files(paths: &[PathBuf]) {
    for path in paths {
        if fs::remove_file(path).is_err() {
            // 残留暂存文件不匹配受管实体路径，后续恢复日志也不会引用未写日志的暂存文件。
        }
    }
}

/// 将实体 ID 映射到本地配置根目录相对路径（`vault_entry:*` 返回 `None`，走 Vault 事务）。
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

/// 将合并后的实体明文载荷转换为可直接写入对应 TOML 文件的最终字节。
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

/// 当用户对冲突选择“保留副本”时，为远端 TOML 实体生成新 UUID 与带 `(冲突副本)` 后缀的新文档。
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

/// 原子写入同步恢复日志；拒绝符号链接目录/目标，并在提交结果未知时回读确认。
///
/// @author kongweiguang
fn write_journal_file(root: &Path, bytes: &[u8]) -> AppResult<()> {
    ensure_no_symlink_ancestors(root, SYNC_APPLY_JOURNAL_REL)?;
    let journal_abs = root.join(SYNC_APPLY_JOURNAL_REL);
    if let Some(parent) = journal_abs.parent() {
        fs::create_dir_all(parent).map_err(|source| {
            AppError::infrastructure_with_source("创建事务日志目录失败", source)
        })?;
    }
    ensure_no_symlink_ancestors(root, SYNC_APPLY_JOURNAL_REL)?;
    let staged_rel = format!("{}.{}.tmp", SYNC_APPLY_JOURNAL_REL, Uuid::new_v4());
    let staged = root.join(&staged_rel);
    let write_res = (|| -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)?;
        io::Write::write_all(&mut file, bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(source) = write_res {
        if fs::remove_file(&staged).is_err() {
            // 临时日志文件可能未创建或已被清理，不覆盖原始写入错误。
        }
        return Err(AppError::infrastructure_with_source(
            "写入同步恢复日志失败",
            source,
        ));
    }
    let mode = if journal_abs.exists() {
        CommitMode::ReplaceExisting
    } else {
        CommitMode::CreateNew
    };
    match commit_staged_file(&staged, &journal_abs, mode) {
        Ok(()) => Ok(()),
        Err(AtomicCommitError::NotCommitted(source)) => {
            if fs::remove_file(&staged).is_err() {
                // 日志未提交，残留临时文件不参与恢复读取。
            }
            Err(AppError::infrastructure_with_source(
                "提交同步恢复日志失败",
                source,
            ))
        }
        Err(AtomicCommitError::CommitUnknown(source)) => match fs::read(&journal_abs) {
            Ok(written) if written == bytes => Ok(()),
            _ => Err(AppError::outcome_unknown_with_source(
                "提交同步恢复日志结果未知",
                source,
            )),
        },
    }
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

/// 校验受管同步实体相对路径，限定在 settings/hosts/profiles/snippets/workflows 白名单内。
///
/// 任何绝对路径、穿越段、符号链接目标目录、恢复/迁移隔离目录或 Vault/格式标记
/// 都不属于同步实体，必须在派生路径或应用变更前拒绝。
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

/// 判断文件名是否是安全单段 `<id>.toml`，拒绝隐藏文件、控制字符与 Windows 保留分隔符。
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

/// 规范化并拒绝穿越段、空段及受保护的恢复/迁移/内部目录段，返回正斜杠相对路径。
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

/// 恢复日志 operation_id 必须是单段严格安全标识，才可派生暂存/备份目录或清理目录。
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

/// 校验恢复日志暂存路径必须与目标同目录并符合 `<目标文件名>.<安全令牌>.tmp` 约定。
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

/// 判定路径段是否属于隔离恢复/迁移目录、同步内部目录或只读格式标记。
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

/// 按 live / before 判定删除前滚是否安全，供预检和紧贴删除前的复核共同使用。
///
/// 目标不存在时按幂等已完成处理；目标存在时必须仍匹配记录的 before 摘要，
/// 缺少摘要、摘要非法或内容分歧都返回冲突，绝不删除用户后续编辑。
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

/// 按 live / before / expected 三态判定写前滚是否安全。
///
/// live 已是 B 时幂等跳过；live 仍是 A（或明确记录的原不存在状态）时才允许写 B；
/// 任意第三状态 C、ExpectedPresent 但文件已消失、ExpectedAbsent 但文件已出现，
/// 以及旧日志缺少 before 字段且尚未应用，都返回冲突并保留日志与用户文件。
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

/// 读取同步路径上的普通文件，拒绝符号链接/目录/超限文件，不存在返回 `None`。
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

/// 逐段确认相对路径已存在前缀均非符号链接，防止通过链接把同步写入/删除重定向到目录外。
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

/// 内部日志路径安全拼接：允许内部目录段，但拒绝绝对路径/穿越段与已有符号链接前缀。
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

/// 清理已前滚写入后残留的暂存文件；路径必须是普通文件或已不存在，拒绝移除符号链接/目录。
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
            // 旧备份清理尽力而为，失败不影响已提交的同步结果，残留目录留待下次清理。
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/configuration_sync_recovery.rs"]
mod recovery_tests;
