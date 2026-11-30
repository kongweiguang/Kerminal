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
    storage::{AtomicCommitError, CommitMode, StorageCoordinator, commit_staged_file},
    vault::{VaultStore, sync_bridge::SyncedVaultEntry},
};

use super::{
    crypto::sha256_hex,
    manifest::sync_dir,
    merge::{LocalEntitySnapshot, apply_syncable_settings_onto_local, extract_syncable_settings},
};

const SYNC_APPLY_JOURNAL_REL: &str = ".storage-transactions/sync-apply.json";
const MAX_ENTITY_FILE_BYTES: u64 = 4 * 1024 * 1024;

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
    writes: Vec<JournalWriteEntry>,
    deletes: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JournalWriteEntry {
    relative_path: String,
    staged_relative_path: String,
    expected_sha256: String,
}

/// 恢复可能因进程异常退出遗留的 `.storage-transactions/sync-apply.json` 前滚日志。
///
/// @author kongweiguang
pub(crate) fn recover_pending_sync_apply_locked(root: &Path) -> AppResult<Vec<String>> {
    let journal_path = root.join(SYNC_APPLY_JOURNAL_REL);
    let bytes = match fs::symlink_metadata(&journal_path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return Err(AppError::conflict("同步应用恢复日志路径不安全"));
        }
        Ok(_) => fs::read(&journal_path).map_err(|source| {
            AppError::infrastructure_with_source("读取同步应用恢复日志失败", source)
        })?,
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
    let mut touched = Vec::new();
    for entry in &journal.writes {
        let dest = safe_join_root(root, &entry.relative_path)?;
        let staged = safe_join_root(root, &entry.staged_relative_path)?;
        let already_applied = fs::read(&dest)
            .map(|actual| sha256_hex(&actual) == entry.expected_sha256)
            .unwrap_or(false);
        if !already_applied {
            if !staged.exists() {
                return Err(AppError::outcome_unknown(
                    "同步恢复暂存文件缺失，无法自动继续前滚",
                ));
            }
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(|source| {
                    AppError::infrastructure_with_source("创建同步目标目录失败", source)
                })?;
            }
            let mode = if dest.exists() {
                CommitMode::ReplaceExisting
            } else {
                CommitMode::CreateNew
            };
            match commit_staged_file(&staged, &dest, mode) {
                Ok(()) => {}
                Err(AtomicCommitError::CommitUnknown(_))
                    if fs::read(&dest)
                        .map(|actual| sha256_hex(&actual) == entry.expected_sha256)
                        .unwrap_or(false) => {}
                Err(error) => {
                    return Err(AppError::outcome_unknown_with_source(
                        "前滚同步写入文件失败",
                        io::Error::other(format!("{error:?}")),
                    ));
                }
            }
        }
        let _ = fs::remove_file(&staged);
        touched.push(entry.relative_path.clone());
    }
    for rel in &journal.deletes {
        let target = safe_join_root(root, rel)?;
        match fs::remove_file(&target) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(AppError::infrastructure_with_source(
                    "前滚删除已移除配置文件失败",
                    source,
                ));
            }
        }
        touched.push(rel.clone());
    }
    let _ = fs::remove_file(&journal_path);
    let _ = fs::remove_dir_all(sync_dir(root).join("staging").join(&journal.operation_id));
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

    let op_id = Uuid::new_v4().to_string();
    let backup_dir = sync_dir(root).join("backups").join(&op_id);
    let mut journal_writes = Vec::new();
    let mut created_staged_paths: Vec<PathBuf> = Vec::new();
    let mut touched_paths = Vec::new();

    if !plan.file_writes.is_empty() || !plan.file_deletes.is_empty() {
        fs::create_dir_all(&backup_dir).map_err(|source| {
            AppError::infrastructure_with_source("创建同步本地备份目录失败", source)
        })?;
    }

    // 备份即将覆盖或删除的原文件，便于异常追溯与恢复。
    for rel_path in plan.file_writes.keys().chain(plan.file_deletes.iter()) {
        let src = safe_join_root(root, rel_path)?;
        if src.is_file() {
            let dst = backup_dir.join(rel_path);
            if let Some(parent) = dst.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::copy(&src, &dst);
        }
    }

    // 写出全部同目录暂存文件（满足 commit_staged_file 的同目录原子替换要求）并先落盘 recovery journal。
    for (rel_path, bytes) in &plan.file_writes {
        let dest_abs = safe_join_root(root, rel_path)?;
        if let Some(parent) = dest_abs.parent()
            && let Err(source) = fs::create_dir_all(parent)
        {
            cleanup_staged_files(&created_staged_paths);
            return Err(AppError::infrastructure_with_source(
                "创建同步目标目录失败",
                source,
            ));
        }
        let staged_rel = format!("{rel_path}.{}.tmp", Uuid::new_v4());
        let staged_abs = safe_join_root(root, &staged_rel)?;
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
            let _ = fs::remove_file(&staged_abs);
            cleanup_staged_files(&created_staged_paths);
            return Err(AppError::infrastructure_with_source(
                "写入同步应用暂存文件失败",
                source,
            ));
        }
        created_staged_paths.push(staged_abs);
        journal_writes.push(JournalWriteEntry {
            relative_path: rel_path.clone(),
            staged_relative_path: staged_rel,
            expected_sha256: sha256_hex(bytes),
        });
    }

    if !journal_writes.is_empty() || !plan.file_deletes.is_empty() {
        let journal = SyncApplyJournal {
            schema_version: 1,
            operation_id: op_id.clone(),
            writes: journal_writes,
            deletes: plan.file_deletes.iter().cloned().collect(),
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

fn cleanup_staged_files(paths: &[PathBuf]) {
    for path in paths {
        let _ = fs::remove_file(path);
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
    if id.is_empty() || id.contains('/') || id.contains('\\') || id.contains("..") {
        return Err(AppError::invalid("同步实体标识包含非法路径字符"));
    }
    let rel = match prefix {
        "host" | "local_host" => format!("hosts/{id}.toml"),
        "profile" => format!("profiles/{id}.toml"),
        "snippet" => format!("snippets/{id}.toml"),
        "workflow" => format!("workflows/{id}.toml"),
        _ => return Err(AppError::invalid("不支持的同步实体前缀")),
    };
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
    let new_rel_path = format!("{dir}/{new_id}.toml");
    Ok((new_entity_id, new_rel_path, doc.to_string().into_bytes()))
}

fn write_journal_file(root: &Path, bytes: &[u8]) -> AppResult<()> {
    let journal_abs = root.join(SYNC_APPLY_JOURNAL_REL);
    if let Some(parent) = journal_abs.parent() {
        fs::create_dir_all(parent).map_err(|source| {
            AppError::infrastructure_with_source("创建事务日志目录失败", source)
        })?;
    }
    let staged = journal_abs.with_extension(format!("json.{}.tmp", Uuid::new_v4()));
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
        let _ = fs::remove_file(&staged);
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
    commit_staged_file(&staged, &journal_abs, mode).map_err(|_| {
        let _ = fs::remove_file(&staged);
        AppError::infrastructure("提交同步恢复日志失败")
    })
}

fn scan_toml_directory(
    dir: &Path,
    exclude_stems: &[&str],
) -> AppResult<Vec<(String, Vec<u8>, String)>> {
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

fn safe_join_root(root: &Path, relative_path: &str) -> AppResult<PathBuf> {
    let normalized = relative_path.replace('\\', "/");
    if normalized.starts_with('/') || normalized.contains('\0') {
        return Err(AppError::invalid("配置相对路径不合法"));
    }
    let mut joined = root.to_path_buf();
    for seg in normalized.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(AppError::invalid("配置相对路径包含非法穿越段"));
        }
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
            let modified = entry.metadata().ok()?.modified().ok()?;
            path.is_dir().then_some((modified, path))
        })
        .collect();
    dirs.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (_, old_path) in dirs.into_iter().skip(keep_latest) {
        let _ = fs::remove_dir_all(old_path);
    }
}
