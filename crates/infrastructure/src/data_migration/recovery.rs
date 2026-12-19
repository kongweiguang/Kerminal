//! `.kerminal-recovery/` 隔离与整根备份引擎。
//!
//! 所有无法安全迁移的旧数据、损坏控制文件与未知残留都先原子移入恢复目录，
//! 或在跨卷时复制校验并逐项复核后移出活动根；备份失败时原文件绝不被删除或覆盖。
//! 用户显式确认的整根备份与隔离工作区也复用这里的私有目录与原子 JSON 写入约定。
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
};

use chrono::{NaiveDateTime, Utc};
use kerminal_application::{
    AppError, AppResult,
    data_migration::{
        BackupAndInitializeReport, DataMigrationReadiness, DataMigrationRepository,
        DataMigrationSubsystem, IsolatedWorkspaceReport, RecoveredItem, RecoveryImpact,
        StartupRecoverySummary,
    },
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::storage::{
    AtomicCommitError, CommitMode, RootLease, StorageLockError, acquire_root_lease_exclusive,
    commit_staged_file, remove_file_with_parent_sync,
};

use super::{FileDataMigrationRepository, journal};

pub(super) const RECOVERY_DIRECTORY: &str = ".kerminal-recovery";
const RECOVERY_SCHEMA: u32 = 1;
const MAX_QUARANTINE_ENTRIES: usize = 100_000;
const MAX_QUARANTINE_DEPTH: usize = 64;
const COPY_BUFFER_BYTES: usize = 64 * 1024;
const STAGING_INTENT_PREFIX: &str = "staging-intent-";
const STAGING_INTENT_SUFFIX: &str = ".json";
const STAGING_PATH_PREFIX: &str = ".kerminal-quarantine-";
const STAGING_PATH_SUFFIX: &str = ".staging";
const PENDING_BACKUP_RECEIPT_FILE: &str = "previous-root-backup.json";
const MAX_RECOVERY_METADATA_BYTES: u64 = 64 * 1024;

/// 单个待隔离条目；计划由只读预检产生，执行前仍会重新核对路径与链接边界。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct QuarantineItemPlan {
    pub subsystem: DataMigrationSubsystem,
    pub relative_path: PathBuf,
    pub reason_code: String,
    pub impact: RecoveryImpact,
    pub detail: Option<String>,
    /// `true`：优先原子 rename 到 `.kerminal-recovery/<op>/originals/<rel>`，跨卷时才复制后复核删除；
    /// `false`：只备份保留原件，用于仅需留证的场景。
    pub remove_after_backup: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RecoveryManifest {
    schema: u32,
    operation_id: String,
    created_at: String,
    entries: Vec<RecoveryManifestEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RecoveryManifestEntry {
    subsystem: DataMigrationSubsystem,
    original_relative_path: String,
    backup_relative_path: String,
    reason_code: String,
    sha256: String,
    size_bytes: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RecoveryReceiptRef<'a> {
    schema: u32,
    operation_id: &'a str,
    created_at: &'a str,
    recovery_directory: String,
    completed: bool,
    entries: &'a [RecoveryManifestEntry],
}

/// EXDEV detach 前持久化的最小意图；路径均相对数据根，operationId 绑定唯一操作目录。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StagingIntent {
    operation_id: String,
    original_relative_path: String,
    staging_relative_path: String,
    backup_relative_path: String,
}

#[derive(Clone)]
struct ResolvedStagingIntent {
    intent_path: PathBuf,
    operation_dir: PathBuf,
    operation_id: String,
    original_relative: PathBuf,
    staging_relative: PathBuf,
    backup_relative: PathBuf,
}

/// 整根 rename 成功但新根初始化尚未交付时保留的备份名回执。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PreviousRootBackupReceipt {
    backup_directory_name: String,
}

/// 已验证备份目标的摘要与完整条目清单，供 EXDEV 退化删除前逐项复核。
#[derive(Clone, Debug)]
struct VerifiedTarget {
    sha256: String,
    size_bytes: u64,
    entries: Vec<VerifiedEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct VerifiedEntry {
    relative_path: String,
    is_dir: bool,
    sha256: Option<String>,
}

/// 执行一次隔离操作：移除项优先原子 rename，跨卷退化时复制并逐项复核，最后写 manifest/receipt。
///
/// 备份或 manifest 任一失败都会直接返回错误；尚未发布 manifest 时尽量回滚已 rename 的原项，
/// 已发布 manifest 的恢复现场则完整保留，绝不把半完成备份误当作可删除依据。
///
/// @author kongweiguang
pub(super) fn execute_quarantine(
    root: &Path,
    plans: &[QuarantineItemPlan],
) -> AppResult<StartupRecoverySummary> {
    // 没有任何待隔离项时不创建空恢复目录。
    if plans.is_empty() {
        return Ok(StartupRecoverySummary::default());
    }
    ensure_real_directory(root, "隔离数据根不是安全目录")?;
    let now = Utc::now();
    let timestamp = now.format("%Y%m%dT%H%M%SZ").to_string();
    let created_at = now.to_rfc3339();
    let operation_id = Uuid::new_v4().to_string();
    let operation_dir_name = format!("{timestamp}-{operation_id}");
    let recovery_root = root.join(RECOVERY_DIRECTORY);
    let operation_dir = recovery_root.join(&operation_dir_name);
    ensure_private_directory_chain(root, &operation_dir)?;
    let originals_root = operation_dir.join("originals");
    ensure_private_directory_chain(root, &originals_root)?;
    let recovery_dir_relative_path = format!("{RECOVERY_DIRECTORY}/{operation_dir_name}");

    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    let mut recovered_items = Vec::new();
    let mut renamed_sources: Vec<(PathBuf, PathBuf)> = Vec::new();
    // 跨卷时登记 (staging, live_source, intent)，失败回滚只恢复仍可证明的 detached 源。
    let mut staged_sources: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::new();
    // 跨卷复制不能在 manifest 尚未持久化时删除原件；这里只登记 detached staging，绝不登记 live path。
    let mut pending_removals: Vec<(PathBuf, VerifiedTarget)> = Vec::new();

    let operation_result = (|| -> AppResult<()> {
        for plan in plans {
            let normalized = normalize_plan_relative(&plan.relative_path)?;
            if !seen.insert(normalized.clone()) {
                continue;
            }
            let Some(source) = checked_plan_source(root, &normalized)? else {
                continue;
            };
            let metadata = fs::symlink_metadata(&source).map_err(|source| {
                AppError::infrastructure_with_source("检查待隔离条目失败", source)
            })?;
            if metadata.file_type().is_symlink() {
                return Err(AppError::conflict("待隔离条目不能是符号链接"));
            }
            let dest = originals_root.join(&normalized);
            if let Some(parent) = dest.parent() {
                ensure_private_directory_chain(root, parent)?;
            }
            let original_relative_path = normalized
                .iter()
                .map(|part| part.to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            let backup_relative_path = format!(
                "{RECOVERY_DIRECTORY}/{operation_dir_name}/originals/{original_relative_path}"
            );
            let verified = if plan.remove_after_backup {
                // 同卷 rename 是原子目录项切换：并发新增/修改的文件要么随原树一起进入 originals，
                // 要么留在仍存在的活动路径上，绝不可能被“复制后再枚举删除”静默丢失。
                match fs::rename(&source, &dest) {
                    Ok(()) => {
                        renamed_sources.push((source.clone(), dest.clone()));
                        hash_target_at_path(&dest)?
                    }
                    Err(error) if is_cross_device_error(&error) => {
                        // 先选好同父目录 staging 并耐久写入意图，才允许 detach 源；崩溃后可据此续传。
                        let staging = prepare_staging_path(&source)?;
                        let intent = StagingIntent {
                            operation_id: operation_id.clone(),
                            original_relative_path: original_relative_path.clone(),
                            staging_relative_path: portable_relative_path(root, &staging)?,
                            backup_relative_path: backup_relative_path.clone(),
                        };
                        let intent_name = format!(
                            "{STAGING_INTENT_PREFIX}{}{STAGING_INTENT_SUFFIX}",
                            Uuid::new_v4().simple()
                        );
                        write_recovery_json(root, &operation_dir, &intent_name, &intent)?;
                        let intent_path = operation_dir.join(&intent_name);
                        // 先登记 intent，detach 失败也能在回滚时清理“尚未开始”的记录。
                        staged_sources.push((staging.clone(), source.clone(), intent_path));
                        // intent 已 fsync，随后才原子 detach；后续只读取/删除 detached 路径。
                        stage_source_at_path(&source, &staging)?;
                        let verified = copy_target_with_inventory(&staging, &dest)?;
                        pending_removals.push((staging, verified.clone()));
                        verified
                    }
                    Err(error) => {
                        return Err(AppError::infrastructure_with_source(
                            "移动待隔离条目失败",
                            error,
                        ));
                    }
                }
            } else {
                copy_target_with_inventory(&source, &dest)?
            };
            let reason_code = normalized_reason_code(&plan.reason_code);
            entries.push(RecoveryManifestEntry {
                subsystem: plan.subsystem,
                original_relative_path: original_relative_path.clone(),
                backup_relative_path: backup_relative_path.clone(),
                reason_code: reason_code.clone(),
                sha256: verified.sha256,
                size_bytes: verified.size_bytes,
            });
            recovered_items.push(RecoveredItem {
                subsystem: plan.subsystem,
                original_relative_path,
                backup_relative_path,
                reason_code,
                impact: plan.impact,
            });
        }

        let manifest = RecoveryManifest {
            schema: RECOVERY_SCHEMA,
            operation_id: operation_id.clone(),
            created_at: created_at.clone(),
            entries: entries.clone(),
        };
        write_recovery_json(root, &operation_dir, "manifest.json", &manifest)?;
        // 只有 manifest 已原子落盘，才允许二次摘要/库存复核并删除 detached staging。
        for (staging, expected) in &pending_removals {
            remove_original_verified(staging, expected)?;
        }
        // 先发布完成回执，再清除 intent；回执失败时现场仍可由 reconciler 续完。
        let receipt = RecoveryReceiptRef {
            schema: RECOVERY_SCHEMA,
            operation_id: &operation_id,
            created_at: &created_at,
            recovery_directory: recovery_dir_relative_path.clone(),
            completed: true,
            entries: &entries,
        };
        write_recovery_json(root, &operation_dir, "receipt.json", &receipt)?;
        // 备份、manifest、receipt 和 detached staging 都已完成，才清除对应 intent。
        for (_, _, intent_path) in &staged_sources {
            remove_recovery_metadata_file(intent_path)?;
        }
        Ok(())
    })();

    if let Err(error) = operation_result {
        // manifest 尚未发布时尽量把已 rename 的原项放回活动根；manifest 已存在则保留恢复现场。
        if !operation_dir.join("manifest.json").exists() {
            rollback_renamed_sources(&mut renamed_sources);
            rollback_staged_sources(&mut staged_sources);
        }
        return Err(error);
    }

    Ok(StartupRecoverySummary {
        recovery_dir_relative_path: Some(recovery_dir_relative_path),
        items: recovered_items,
        isolated_workspace: false,
        previous_root_backup_name: None,
    })
}

/// 只读验证全部 intent；迁移入口在取得任何锁前调用，畸形元数据因此也不会留下锁文件。
pub(super) fn validate_staging_intents(root: &Path) -> AppResult<()> {
    for intent_path in staging_intent_paths(root)? {
        read_staging_intent(root, &intent_path)?;
    }
    Ok(())
}

/// 只读发现未完成的 EXDEV intent；有记录时调用方必须先进入锁内 reconciler。
pub(super) fn has_staging_intents(root: &Path) -> AppResult<bool> {
    Ok(!staging_intent_paths(root)?.is_empty())
}

/// 扫描结果把“历史目录损坏”和“可能仍未完成的 intent”分开，避免用全局 `?`误阻断启动。
#[derive(Default)]
struct StagingIntentScan {
    paths: Vec<PathBuf>,
    degraded: Option<AppError>,
    active_evidence: bool,
}

impl StagingIntentScan {
    /// 只保留第一个底层错误作诊断源；后续损坏项继续扫描，寻找真正的活动证据。
    fn record(&mut self, error: AppError, active_evidence: bool) {
        self.active_evidence |= active_evidence;
        if self.degraded.is_none() {
            self.degraded = Some(error);
        }
    }
}

/// 扫描恢复目录中的 intent，跳过 originals 备份正文且绝不跟随链接。
fn staging_intent_paths(root: &Path) -> AppResult<Vec<PathBuf>> {
    let recovery_root = root.join(RECOVERY_DIRECTORY);
    let mut scan = StagingIntentScan::default();
    match fs::symlink_metadata(&recovery_root) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            scan.record(
                AppError::conflict("恢复目录不是普通目录"),
                active_migration_transaction(root),
            );
            return finish_staging_intent_scan(root, scan);
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            scan.record(
                AppError::infrastructure_with_source("检查恢复目录失败", source),
                active_migration_transaction(root),
            );
            return finish_staging_intent_scan(root, scan);
        }
    }
    collect_staging_intent_paths(&recovery_root, 0, &mut scan);
    finish_staging_intent_scan(root, scan)
}

/// 没有活动事务时，历史恢复目录的局部损坏只告警跳过；有 intent 或活跃 journal 时仍 fail closed。
fn finish_staging_intent_scan(root: &Path, scan: StagingIntentScan) -> AppResult<Vec<PathBuf>> {
    let StagingIntentScan {
        mut paths,
        degraded,
        active_evidence,
    } = scan;
    paths.sort();
    if let Some(error) = degraded {
        if active_evidence || !paths.is_empty() || active_migration_transaction(root) {
            return Err(error);
        }
        tracing::warn!(
            error_code = error.public_code().as_str(),
            message = error.public_message(),
            "历史恢复目录局部损坏，已跳过且不阻断启动"
        );
    }
    Ok(paths)
}

/// 活跃 migration journal 是恢复目录降级的独立保护信号；读取失败按未知活动事务处理。
fn active_migration_transaction(root: &Path) -> bool {
    match journal::read_active_journal(root) {
        Ok(Some(journal)) => journal.state != journal::JournalState::Committed,
        Ok(None) => false,
        Err(_) => true,
    }
}

fn collect_staging_intent_paths(directory: &Path, depth: usize, scan: &mut StagingIntentScan) {
    if depth >= 3 {
        return;
    }
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(source) => {
            scan.record(
                AppError::infrastructure_with_source("读取恢复目录失败", source),
                false,
            );
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(source) => {
                scan.record(
                    AppError::infrastructure_with_source("读取恢复目录失败", source),
                    false,
                );
                continue;
            }
        };
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(source) => {
                scan.record(
                    AppError::infrastructure_with_source("检查恢复目录项失败", source),
                    false,
                );
                continue;
            }
        };
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        let intent_name = name_text.starts_with(STAGING_INTENT_PREFIX)
            && name_text.ends_with(STAGING_INTENT_SUFFIX);
        if metadata.file_type().is_symlink() {
            // intent 同名链接可能隐藏未完成事务；普通历史归档链接则只降级跳过。
            scan.record(AppError::conflict("恢复目录包含链接"), intent_name);
            continue;
        }
        if metadata.is_dir() {
            if name_text == "originals" {
                continue;
            }
            collect_staging_intent_paths(&path, depth + 1, scan);
        } else if metadata.is_file() && intent_name {
            scan.active_evidence = true;
            scan.paths.push(path);
        }
    }
}

/// 读取 intent 并验证操作目录、UUID staging 名及三条路径之间的固定关系。
/// 所有检查都在返回可执行恢复动作前完成，畸形元数据不会触发复制或删除。
fn read_staging_intent(root: &Path, path: &Path) -> AppResult<ResolvedStagingIntent> {
    let intent: StagingIntent = read_recovery_json(path)?;
    let original_relative = normalize_plan_relative(Path::new(&intent.original_relative_path))?;
    let staging_relative = normalize_plan_relative(Path::new(&intent.staging_relative_path))?;
    let backup_relative = normalize_plan_relative(Path::new(&intent.backup_relative_path))?;
    let operation_dir = path
        .parent()
        .ok_or_else(|| AppError::conflict("暂存 intent 没有操作目录"))?
        .to_path_buf();
    let operation_relative = operation_dir
        .strip_prefix(root)
        .map_err(|_| AppError::conflict("暂存 intent 越过数据根"))?;

    // intent 只允许直接位于 .kerminal-recovery/<timestamp>-<operationId>/ 下，
    // 不能把 originals 或任意嵌套目录伪装成操作目录。
    let mut operation_components = operation_relative.components();
    let valid_recovery_parent = matches!(
        operation_components.next(),
        Some(Component::Normal(part)) if part.to_string_lossy() == RECOVERY_DIRECTORY
    );
    let operation_dir_name = match operation_components.next() {
        Some(Component::Normal(name)) => name
            .to_str()
            .filter(|name| !name.is_empty())
            .ok_or_else(|| AppError::conflict("暂存操作目录名无效"))?,
        _ => return Err(AppError::conflict("暂存 intent 不在操作目录中")),
    };
    if !valid_recovery_parent || operation_components.next().is_some() {
        return Err(AppError::conflict("暂存 intent 操作目录层级无效"));
    }

    // operationId 必须是 UUID，且目录名必须是生成的 timestamp-operationId 形式。
    let parsed_operation_id = Uuid::parse_str(&intent.operation_id)
        .map_err(|_| AppError::conflict("暂存 intent operationId 无效"))?;
    if intent.operation_id != parsed_operation_id.to_string()
        && intent.operation_id != parsed_operation_id.simple().to_string()
    {
        return Err(AppError::conflict("暂存 intent operationId 格式无效"));
    }
    let operation_suffix = format!("-{}", intent.operation_id);
    let timestamp = operation_dir_name
        .strip_suffix(&operation_suffix)
        .filter(|timestamp| timestamp.len() == 16)
        .ok_or_else(|| AppError::conflict("暂存操作目录与 operationId 不匹配"))?;
    NaiveDateTime::parse_from_str(timestamp, "%Y%m%dT%H%M%SZ")
        .map_err(|_| AppError::conflict("暂存操作目录时间戳无效"))?;

    let staging_name = staging_relative
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| AppError::conflict("暂存 staging 文件名无效"))?;
    if !valid_staging_file_name(staging_name) {
        return Err(AppError::conflict("暂存 staging 文件名不是受控 UUID 路径"));
    }

    let expected_backup = operation_relative
        .join("originals")
        .join(&original_relative);
    if backup_relative != expected_backup
        || is_recovery_relative(&original_relative)
        || is_recovery_relative(&staging_relative)
        || staging_relative == original_relative
        || original_relative.parent() != staging_relative.parent()
    {
        return Err(AppError::conflict("暂存 intent 路径关系无效"));
    }
    Ok(ResolvedStagingIntent {
        intent_path: path.to_path_buf(),
        operation_dir,
        operation_id: intent.operation_id,
        original_relative,
        staging_relative,
        backup_relative,
    })
}

/// 只接受生成器产生的小写 simple UUID：.kerminal-quarantine-<32hex>.staging。
fn valid_staging_file_name(name: &str) -> bool {
    name.strip_prefix(STAGING_PATH_PREFIX)
        .and_then(|rest| rest.strip_suffix(STAGING_PATH_SUFFIX))
        .is_some_and(|id| Uuid::parse_str(id).is_ok_and(|uuid| uuid.simple().to_string() == id))
}

fn is_recovery_relative(path: &Path) -> bool {
    path.components()
        .next()
        .is_some_and(|component| component.as_os_str().to_string_lossy() == RECOVERY_DIRECTORY)
}

/// 启动/维护前按操作目录完成中断的 EXDEV intent；所有 intent 先完成只读验证。
/// 每个操作只发布一次完整 manifest，随后才删除 detached staging 并交付 receipt。
pub(super) fn reconcile_staging_intents(root: &Path) -> AppResult<StartupRecoverySummary> {
    let mut groups: BTreeMap<PathBuf, Vec<ResolvedStagingIntent>> = BTreeMap::new();
    for intent_path in staging_intent_paths(root)? {
        let resolved = read_staging_intent(root, &intent_path)?;
        groups
            .entry(resolved.operation_dir.clone())
            .or_default()
            .push(resolved);
    }

    let mut summary = StartupRecoverySummary::default();
    for (operation_dir, intents) in groups {
        reconcile_staging_operation(root, &operation_dir, intents, &mut summary)?;
    }
    Ok(summary)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IntentBackupAction {
    UseExisting,
    CopyMissing,
    ReplaceMismatch,
    /// manifest 已发布且 backup 完整，staging 只剩已验证的目录子集待清理。
    ResumeSubset,
}

struct IntentSnapshot {
    resolved: ResolvedStagingIntent,
    original: Option<PathBuf>,
    staging: Option<PathBuf>,
    backup: Option<PathBuf>,
    staged_verified: Option<VerifiedTarget>,
    backup_verified: Option<VerifiedTarget>,
}

struct PlannedIntentRecovery {
    resolved: ResolvedStagingIntent,
    staging: Option<PathBuf>,
    backup: PathBuf,
    verified: VerifiedTarget,
    action: IntentBackupAction,
}

/// 先快照并验证整个操作，再修复备份；任何畸形 intent 都不会让前面的条目先发生写入。
fn reconcile_staging_operation(
    root: &Path,
    operation_dir: &Path,
    intents: Vec<ResolvedStagingIntent>,
    summary: &mut StartupRecoverySummary,
) -> AppResult<()> {
    let operation_id = intents
        .first()
        .map(|intent| intent.operation_id.clone())
        .ok_or_else(|| AppError::conflict("暂存操作没有 intent"))?;
    let mut seen_originals = HashSet::new();
    let mut seen_staging = HashSet::new();
    let mut seen_backups = HashSet::new();
    for intent in &intents {
        if intent.operation_id != operation_id
            || intent.operation_dir != operation_dir
            || !seen_originals.insert(intent.original_relative.clone())
            || !seen_staging.insert(intent.staging_relative.clone())
            || !seen_backups.insert(intent.backup_relative.clone())
        {
            return Err(AppError::conflict("暂存操作包含重复或不一致的 intent"));
        }
    }

    let manifest_path = operation_dir.join("manifest.json");
    let existing_manifest = read_optional_recovery_json::<RecoveryManifest>(&manifest_path)?;
    if let Some(manifest) = existing_manifest.as_ref()
        && (manifest.schema != RECOVERY_SCHEMA || manifest.operation_id != operation_id)
    {
        return Err(AppError::conflict("既有 manifest 与暂存操作不匹配"));
    }
    let receipt_path = operation_dir.join("receipt.json");
    let existing_receipt = read_optional_recovery_json::<serde_json::Value>(&receipt_path)?;
    if let Some(receipt) = existing_receipt.as_ref()
        && (receipt
            .get("completed")
            .and_then(serde_json::Value::as_bool)
            != Some(true)
            || receipt
                .get("operationId")
                .and_then(serde_json::Value::as_str)
                != Some(operation_id.as_str())
            || existing_manifest.is_none())
    {
        return Err(AppError::conflict("既有暂存 receipt 状态无效"));
    }

    // 所有路径、链接和摘要都在任何删除/复制前读取，失败时完整保留现场。
    let mut snapshots = Vec::with_capacity(intents.len());
    for resolved in intents {
        let original = checked_plan_source(root, &resolved.original_relative)?;
        let staging = checked_plan_source(root, &resolved.staging_relative)?;
        let backup = checked_plan_source(root, &resolved.backup_relative)?;
        let backup_verified = backup.as_deref().map(hash_target_at_path).transpose()?;
        // 已发布 manifest 时先验证完整 backup，再读取/比较可能已部分删除的 staging。
        if let (Some(manifest), Some(verified)) =
            (existing_manifest.as_ref(), backup_verified.as_ref())
        {
            validate_intent_manifest_entry(manifest, &resolved, verified)?;
        }
        let staged_verified = staging.as_deref().map(hash_target_at_path).transpose()?;
        snapshots.push(IntentSnapshot {
            resolved,
            original,
            staging,
            backup,
            staged_verified,
            backup_verified,
        });
    }

    let mut planned = Vec::new();
    let mut stale_intents = Vec::new();
    for snapshot in snapshots {
        let IntentSnapshot {
            resolved,
            original,
            staging,
            backup,
            staged_verified,
            backup_verified,
        } = snapshot;
        match (staging, backup) {
            (Some(staging_path), backup_path) => {
                let staged =
                    staged_verified.ok_or_else(|| AppError::outcome_unknown("暂存源摘要缺失"))?;
                let (backup_path, verified, action) = match backup_path {
                    Some(backup_path) => {
                        let backup_verified = backup_verified
                            .ok_or_else(|| AppError::outcome_unknown("暂存备份摘要缺失"))?;
                        // 完整 backup 已在快照阶段对照 manifest 验证；
                        // 这里只区分完整副本与可续删的目录子集。
                        if verified_targets_equal(&staged, &backup_verified) {
                            (
                                backup_path,
                                backup_verified,
                                IntentBackupAction::UseExisting,
                            )
                        } else if existing_manifest.is_some() {
                            // 崩溃可能发生在目录内逐文件删除之间；只接受备份中的精确子集。
                            verify_staging_directory_subset(&staged, &backup_verified)?;
                            (
                                backup_path,
                                backup_verified,
                                IntentBackupAction::ResumeSubset,
                            )
                        } else {
                            if existing_receipt.is_some() {
                                return Err(AppError::conflict(
                                    "暂存与已证明备份摘要不一致，保留现场",
                                ));
                            }
                            (backup_path, staged, IntentBackupAction::ReplaceMismatch)
                        }
                    }
                    None => {
                        if existing_manifest.is_some() || existing_receipt.is_some() {
                            return Err(AppError::outcome_unknown(
                                "已发布 manifest 的暂存备份缺失，保留 intent",
                            ));
                        }
                        (
                            root.join(&resolved.backup_relative),
                            staged,
                            IntentBackupAction::CopyMissing,
                        )
                    }
                };
                planned.push(PlannedIntentRecovery {
                    resolved,
                    staging: Some(staging_path),
                    backup: backup_path,
                    verified,
                    action,
                });
            }
            (None, Some(backup_path)) => {
                let manifest = existing_manifest.as_ref().ok_or_else(|| {
                    AppError::outcome_unknown("暂存备份缺少可验证 manifest，保留 intent")
                })?;
                let verified =
                    backup_verified.ok_or_else(|| AppError::outcome_unknown("暂存备份摘要缺失"))?;
                validate_intent_manifest_entry(manifest, &resolved, &verified)?;
                planned.push(PlannedIntentRecovery {
                    resolved,
                    staging: None,
                    backup: backup_path,
                    verified,
                    action: IntentBackupAction::UseExisting,
                });
            }
            (None, None)
                if original.is_some()
                    && existing_manifest
                        .as_ref()
                        .is_none_or(|manifest| !manifest_has_original(manifest, &resolved)) =>
            {
                // original 仍在且两份副本都不存在，证明 detach 尚未发生或已回滚。
                stale_intents.push(resolved.intent_path);
            }
            _ => {
                return Err(AppError::outcome_unknown(
                    "暂存 intent 的原始位置、staging 和备份状态无法证明",
                ));
            }
        }
    }

    // 既有 manifest 必须已经覆盖所有待完成条目；不接受静默改写已发布摘要。
    if let Some(manifest) = existing_manifest.as_ref() {
        for item in &planned {
            validate_intent_manifest_entry(manifest, &item.resolved, &item.verified)?;
        }
    }

    // 未开始/已回滚的 intent 只删除元数据，绝不触碰仍存在的 original。
    for intent_path in stale_intents {
        remove_recovery_metadata_file(&intent_path)?;
    }
    if planned.is_empty() {
        return Ok(());
    }

    // 先完成所有备份副本；部分复制失败会留下 staging + intent 供下次继续。
    let mut completed = Vec::with_capacity(planned.len());
    for item in planned {
        let PlannedIntentRecovery {
            resolved,
            staging,
            backup,
            verified,
            action,
        } = item;
        match action {
            IntentBackupAction::UseExisting | IntentBackupAction::ResumeSubset => {}
            IntentBackupAction::CopyMissing | IntentBackupAction::ReplaceMismatch => {
                if action == IntentBackupAction::ReplaceMismatch {
                    remove_incomplete_backup(&backup)?;
                }
                if let Some(parent) = backup.parent() {
                    ensure_private_directory_chain(root, parent)?;
                }
                let staging_path = staging
                    .as_deref()
                    .ok_or_else(|| AppError::outcome_unknown("复制备份时暂存源意外缺失"))?;
                copy_target_with_inventory(staging_path, &backup)?;
                let copied = hash_target_at_path(&backup)?;
                if !verified_targets_equal(&copied, &verified) {
                    return Err(AppError::conflict("重新复制的暂存备份摘要不一致"));
                }
            }
        }
        if let Some(manifest) = existing_manifest.as_ref() {
            validate_intent_manifest_entry(manifest, &resolved, &verified)?;
        }
        completed.push(PlannedIntentRecovery {
            resolved,
            staging,
            backup,
            verified,
            action,
        });
    }

    // 无 manifest 时在这里一次性写入本操作的全部条目；已有 manifest 只回读验证。
    let manifest = match existing_manifest {
        Some(manifest) => manifest,
        None => {
            let entries = completed
                .iter()
                .map(|item| intent_manifest_entry(&item.resolved, &item.verified))
                .collect();
            let manifest = RecoveryManifest {
                schema: RECOVERY_SCHEMA,
                operation_id: operation_id.clone(),
                created_at: Utc::now().to_rfc3339(),
                entries,
            };
            write_recovery_json(root, operation_dir, "manifest.json", &manifest)?;
            manifest
        }
    };

    // 完整 manifest 已落盘，才允许逐项复核并删除 detached staging，绝不删除 live path。
    for item in &completed {
        if let Some(staging) = item.staging.as_deref() {
            if item.action == IntentBackupAction::ResumeSubset {
                // 已发布 manifest 的目录续删只使用本次重新验证的 staging 子集清单。
                remove_staging_remnants_verified(staging, &item.backup, &item.verified)?;
            } else {
                remove_original_verified(staging, &item.verified)?;
            }
        }
    }
    write_intent_receipt(root, operation_dir, &manifest)?;
    for item in &completed {
        append_reconciled_summary(root, &item.resolved, &manifest, summary)?;
    }
    // receipt 与摘要所需 manifest 均已完成，最后才清除 intent。
    for item in &completed {
        remove_recovery_metadata_file(&item.resolved.intent_path)?;
    }
    Ok(())
}

/// 构造 reconciler 的恢复条目；已有普通 manifest 的业务分类在回读时保留。
fn intent_manifest_entry(
    resolved: &ResolvedStagingIntent,
    verified: &VerifiedTarget,
) -> RecoveryManifestEntry {
    RecoveryManifestEntry {
        subsystem: DataMigrationSubsystem::LegacyTransaction,
        original_relative_path: normalized_portable(&resolved.original_relative),
        backup_relative_path: normalized_portable(&resolved.backup_relative),
        reason_code: "interrupted_staging".to_owned(),
        sha256: verified.sha256.clone(),
        size_bytes: verified.size_bytes,
    }
}

/// 判断已发布 manifest 是否已经声称该 original，避免把有证明的条目误清理为 stale。
fn manifest_has_original(manifest: &RecoveryManifest, resolved: &ResolvedStagingIntent) -> bool {
    let original = normalized_portable(&resolved.original_relative);
    manifest
        .entries
        .iter()
        .any(|entry| entry.original_relative_path == original)
}

/// 已发布 manifest 只接受相同路径、SHA-256 和字节数，避免用新副本覆盖旧证明。
fn validate_intent_manifest_entry(
    manifest: &RecoveryManifest,
    resolved: &ResolvedStagingIntent,
    verified: &VerifiedTarget,
) -> AppResult<()> {
    let expected = intent_manifest_entry(resolved, verified);
    let matching = manifest
        .entries
        .iter()
        .find(|candidate| {
            candidate.original_relative_path == expected.original_relative_path
                && candidate.backup_relative_path == expected.backup_relative_path
        })
        .ok_or_else(|| AppError::conflict("既有 manifest 不包含当前暂存 intent"))?;
    if matching.sha256 != expected.sha256 || matching.size_bytes != expected.size_bytes {
        return Err(AppError::conflict("既有 manifest 摘要与备份不一致"));
    }
    Ok(())
}

/// 读取可缺失的恢复 JSON；存在但链接、非普通文件或格式错误一律 fail closed。
fn read_optional_recovery_json<T: DeserializeOwned>(path: &Path) -> AppResult<Option<T>> {
    match fs::symlink_metadata(path) {
        Ok(_) => read_recovery_json(path).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(AppError::infrastructure_with_source(
            "检查恢复元数据失败",
            source,
        )),
    }
}

/// 只删除已验证位于当前操作 originals 下的不完整备份，staging 原件始终保留。
fn remove_incomplete_backup(path: &Path) -> AppResult<()> {
    remove_tree_no_follow(path)
}

/// 备份及 manifest 验证完成后发布 receipt；已存在的完成回执只回读，不覆盖。
fn write_intent_receipt(
    root: &Path,
    operation_dir: &Path,
    manifest: &RecoveryManifest,
) -> AppResult<()> {
    let receipt_path = operation_dir.join("receipt.json");
    match fs::symlink_metadata(&receipt_path) {
        Ok(_) => {
            let receipt: serde_json::Value = read_recovery_json(&receipt_path)?;
            if receipt
                .get("completed")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
                && receipt
                    .get("operationId")
                    .and_then(serde_json::Value::as_str)
                    == Some(manifest.operation_id.as_str())
            {
                Ok(())
            } else {
                Err(AppError::conflict("既有暂存 receipt 尚未完成或操作不匹配"))
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let receipt = RecoveryReceiptRef {
                schema: RECOVERY_SCHEMA,
                operation_id: &manifest.operation_id,
                created_at: &manifest.created_at,
                recovery_directory: portable_relative_path(root, operation_dir)?,
                completed: true,
                entries: &manifest.entries,
            };
            write_recovery_json(root, operation_dir, "receipt.json", &receipt)
        }
        Err(source) => Err(AppError::infrastructure_with_source(
            "检查暂存 receipt 失败",
            source,
        )),
    }
}

/// 将完成的 intent 合入启动摘要；多个操作目录并存时回退到恢复根父目录。
fn append_reconciled_summary(
    root: &Path,
    resolved: &ResolvedStagingIntent,
    manifest: &RecoveryManifest,
    summary: &mut StartupRecoverySummary,
) -> AppResult<()> {
    let entry = manifest
        .entries
        .iter()
        .find(|candidate| {
            candidate.original_relative_path == normalized_portable(&resolved.original_relative)
                && candidate.backup_relative_path == normalized_portable(&resolved.backup_relative)
        })
        .ok_or_else(|| AppError::conflict("manifest 缺少已完成暂存项"))?;
    summary.items.push(RecoveredItem {
        subsystem: entry.subsystem,
        original_relative_path: entry.original_relative_path.clone(),
        backup_relative_path: entry.backup_relative_path.clone(),
        reason_code: entry.reason_code.clone(),
        impact: RecoveryImpact::Notice,
    });
    let operation_relative = resolved
        .operation_dir
        .strip_prefix(root)
        .map_err(|_| AppError::conflict("暂存操作目录越过数据根"))?;
    let operation_path = normalized_portable(operation_relative);
    match summary.recovery_dir_relative_path.as_deref() {
        None => summary.recovery_dir_relative_path = Some(operation_path),
        Some(existing) if existing != operation_path => {
            summary.recovery_dir_relative_path = Some(RECOVERY_DIRECTORY.to_owned());
        }
        _ => {}
    }
    Ok(())
}

/// 只读检查是否存在待交付的整根备份回执；损坏回执必须 fail closed，不能静默丢弃。
pub(super) fn has_pending_backup_receipt(root: &Path) -> AppResult<bool> {
    Ok(read_pending_backup_receipt(root)?.is_some())
}

/// 读取并校验 pending backup receipt，返回可安全展示的单一备份目录名。
///
/// 该文件只用于历史展示与重启回执交付，损坏、链接或超限时记录告警后忽略，
/// 绝不因展示型回执损坏而阻断启动；真实未完成的迁移事务仍由 staging/journal 校验保护。
pub(super) fn read_pending_backup_receipt(root: &Path) -> AppResult<Option<String>> {
    let relative = Path::new(RECOVERY_DIRECTORY).join(PENDING_BACKUP_RECEIPT_FILE);
    let path = match checked_plan_source(root, &relative) {
        Ok(Some(path)) => path,
        Ok(None) => return Ok(None),
        Err(error) => {
            tracing::warn!(
                error_code = error.public_code().as_str(),
                "历史备份展示回执路径不安全，已忽略"
            );
            return Ok(None);
        }
    };
    let receipt = match read_recovery_json::<PreviousRootBackupReceipt>(&path) {
        Ok(receipt) => receipt,
        Err(error) => {
            tracing::warn!(
                error_code = error.public_code().as_str(),
                "历史备份展示回执损坏或不可安全读取，已忽略"
            );
            return Ok(None);
        }
    };
    if let Err(error) = validate_backup_directory_name(&receipt.backup_directory_name) {
        tracing::warn!(
            error_code = error.public_code().as_str(),
            "历史备份展示回执目录名无效，已忽略"
        );
        return Ok(None);
    }
    Ok(Some(receipt.backup_directory_name))
}

/// 新根创建后立即耐久记录备份名；已有回执绝不覆盖，避免覆盖上次失败现场。
pub(super) fn write_pending_backup_receipt(
    root: &Path,
    backup_directory_name: &str,
) -> AppResult<()> {
    validate_backup_directory_name(backup_directory_name)?;
    let recovery_root = root.join(RECOVERY_DIRECTORY);
    ensure_private_directory_chain(root, &recovery_root)?;
    let receipt = PreviousRootBackupReceipt {
        backup_directory_name: backup_directory_name.to_owned(),
    };
    write_recovery_json(root, &recovery_root, PENDING_BACKUP_RECEIPT_FILE, &receipt)
}

/// 回执已包含进成功报告后才删除；删除失败返回错误，不能假装已经交付。
pub(super) fn clear_pending_backup_receipt(root: &Path) -> AppResult<()> {
    let relative = Path::new(RECOVERY_DIRECTORY).join(PENDING_BACKUP_RECEIPT_FILE);
    let Some(path) = checked_plan_source(root, &relative)? else {
        return Ok(());
    };
    match remove_file_with_parent_sync(&path) {
        Ok(()) => Ok(()),
        Err(AtomicCommitError::NotCommitted(source))
            if source.kind() == io::ErrorKind::NotFound =>
        {
            Ok(())
        }
        Err(AtomicCommitError::NotCommitted(source)) => Err(AppError::infrastructure_with_source(
            "清理备份回执失败",
            source,
        )),
        Err(AtomicCommitError::CommitUnknown(source)) => {
            // unlink 已不可见时，报告本体已携带备份名；目录 fsync 未知不能让调用方丢失回执。
            match fs::symlink_metadata(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                _ => Err(AppError::outcome_unknown_with_source(
                    "清理备份回执结果未知",
                    source,
                )),
            }
        }
    }
}

/// 备份目录名只是单一文件名，不能把路径分隔或父目录语义带进恢复元数据。
fn validate_backup_directory_name(name: &str) -> AppResult<()> {
    let mut components = Path::new(name).components();
    let valid = !name.is_empty()
        && !name.contains(['/', '\\', ':', '\0'])
        && matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none();
    if valid {
        Ok(())
    } else {
        Err(AppError::conflict("备份目录名无效"))
    }
}

/// rename 后失败时把精确备份名放进可解析 diagnostic detail，并保留原始 error source。
fn backup_failure<E>(context: &'static str, backup_directory_name: &str, source: E) -> AppError
where
    E: std::error::Error + Send + Sync + 'static,
{
    AppError::infrastructure_with_detail(
        context,
        format!("previous_root_backup_name={backup_directory_name}"),
        source,
    )
}

#[derive(Debug)]
struct BackupReceiptError {
    backup_directory_name: String,
}

impl std::fmt::Display for BackupReceiptError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "previous_root_backup_name={}",
            self.backup_directory_name
        )
    }
}

impl std::error::Error for BackupReceiptError {}

/// 将根租约竞争转换为可恢复的冲突，其它底层失败保留类型化 source。
fn acquire_exclusive_lease(root: &Path) -> AppResult<RootLease> {
    acquire_root_lease_exclusive(root).map_err(|source| match source {
        StorageLockError::Locked => {
            AppError::conflict("数据根正在被其他进程使用，无法执行整根备份")
        }
        source => AppError::infrastructure_with_source("获取根外独占租约失败", source),
    })
}

/// 用户显式确认的“备份并全新启动”：整根重命名到唯一兄弟目录后再初始化新根。
///
/// 不删除、不覆盖备份目录；初始化失败时原数据仍在备份目录中，且可回滚目录名。
///
/// @author kongweiguang
pub(super) fn backup_and_initialize(
    repository: &FileDataMigrationRepository,
) -> AppResult<BackupAndInitializeReport> {
    let root = &repository.root;
    validate_sibling_operation_root(root)?;
    let metadata = fs::symlink_metadata(root)
        .map_err(|source| AppError::infrastructure_with_source("检查待备份数据根失败", source))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(AppError::invalid("待备份数据根必须是普通目录"));
    }
    let parent = root
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| AppError::invalid("数据根没有可用的父目录"))?;
    let basename = root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| AppError::invalid("数据根名称无效"))?;

    // 独占根外租约在 rename 前取得，并一直持有到新根初始化完成；普通写者的共享租约会被它排除。
    let exclusive_lease = acquire_exclusive_lease(root)?;
    if repository.legacy_instance_check {
        super::offline_guard::ensure_legacy_instance_stopped()?;
    }
    // 复用独占租约检查旧版 `.storage.lock` 所有权，避免同一线程再次申请共享租约自锁。
    let storage_guard = repository
        .storage
        .lock_under_exclusive_lease(&exclusive_lease)
        .map_err(|_| AppError::conflict("数据根正在被其他进程使用，无法执行整根备份"))?;
    drop(storage_guard);
    // 释放内部锁后、rename 前再次确认根形状与锁文件状态，避免把新出现的活锁一起搬走。
    let metadata = fs::symlink_metadata(root)
        .map_err(|source| AppError::infrastructure_with_source("复核待备份数据根失败", source))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(AppError::conflict("数据根在备份前已变化"));
    }
    match fs::symlink_metadata(root.join(".storage.lock")) {
        Ok(_) => {
            return Err(AppError::conflict(
                "数据根锁在备份前再次出现，已取消整根备份",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(AppError::infrastructure_with_source(
                "复核数据根锁失败",
                source,
            ));
        }
    }

    let backup_dir_name = unique_sibling_name(parent, basename, "backup")?;
    let backup_dir = parent.join(&backup_dir_name);
    fs::rename(root, &backup_dir)
        .map_err(|source| AppError::infrastructure_with_source("备份原数据根失败", source))?;
    let backup_ok = fs::symlink_metadata(&backup_dir)
        .is_ok_and(|metadata| !metadata.file_type().is_symlink() && metadata.is_dir());
    let root_absent =
        matches!(fs::symlink_metadata(root), Err(error) if error.kind() == io::ErrorKind::NotFound);
    if !backup_ok || !root_absent {
        return Err(AppError::outcome_unknown_with_source(
            "原数据根重命名后的备份状态无法确认",
            BackupReceiptError {
                backup_directory_name: backup_dir_name.clone(),
            },
        ));
    }
    if let Err(source) = fs::create_dir(root) {
        // 能干净回滚时原根已经恢复；回滚失败则必须把仍存在的备份名交给调用方。
        return match fs::rename(&backup_dir, root) {
            Ok(()) => Err(AppError::infrastructure_with_source(
                "创建新数据根失败，原根已回滚",
                source,
            )),
            Err(rollback_error) => Err(backup_failure(
                "创建新数据根及回滚均失败，备份目录已保留",
                &backup_dir_name,
                rollback_error,
            )),
        };
    }
    //  rename 已成功：在任何后续失败前先持久化备份名，失败重试也能交付同一回执。
    write_pending_backup_receipt(root, &backup_dir_name)
        .map_err(|error| backup_failure("记录整根备份回执失败", &backup_dir_name, error))?;
    crate::vault::profile_migration::secure_directory(root).map_err(|error| {
        backup_failure("保护新数据根失败，备份目录已保留", &backup_dir_name, error)
    })?;
    // 新根初始化仍在独占租约内完成；内部 migrate 跳过共享租约，但仍取得新的 `.storage.lock`。
    let mut migration_report = repository
        .migrate_under_exclusive_lease(&exclusive_lease)
        .map_err(|error| {
            backup_failure("新根初始化失败，备份目录已保留", &backup_dir_name, error)
        })?;
    let mut recovery_summary = migration_report.recovery_summary.take().unwrap_or_default();
    recovery_summary.previous_root_backup_name = Some(backup_dir_name.clone());
    migration_report.recovery_summary = Some(recovery_summary);
    clear_pending_backup_receipt(root)
        .map_err(|error| backup_failure("交付整根备份回执后清理失败", &backup_dir_name, error))?;
    Ok(BackupAndInitializeReport {
        backup_directory_name: backup_dir_name,
        migration_report,
    })
}

/// 用户显式确认的“使用新目录启动”：只在父目录创建独立私有新根并初始化，不触碰原根。
///
/// 即使原根被未来格式或其它进程锁定，本操作也不读取、锁定或改写原根路径。
///
/// @author kongweiguang
pub(super) fn create_isolated_workspace(
    repository: &FileDataMigrationRepository,
) -> AppResult<IsolatedWorkspaceReport> {
    let root = &repository.root;
    let parent = root
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| AppError::invalid("数据根没有可用的父目录"))?;
    let basename = root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| AppError::invalid("数据根名称无效"))?;
    let parent_meta = fs::symlink_metadata(parent).map_err(|source| {
        AppError::infrastructure_with_source("检查隔离工作区父目录失败", source)
    })?;
    if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
        return Err(AppError::invalid("隔离工作区父目录必须是普通目录"));
    }
    let isolated_name = unique_sibling_name(parent, basename, "isolated")?;
    let isolated_root = parent.join(isolated_name);
    fs::create_dir(&isolated_root)
        .map_err(|source| AppError::infrastructure_with_source("创建隔离工作区失败", source))?;
    crate::vault::profile_migration::secure_directory(&isolated_root)
        .map_err(|source| AppError::infrastructure_with_source("保护隔离工作区失败", source))?;
    let mut isolated_repository = FileDataMigrationRepository::new(isolated_root.clone());
    if let Some(host_types) = &repository.host_types {
        isolated_repository = isolated_repository.with_host_types(host_types.clone());
    }
    let mut migration_report = match isolated_repository.migrate() {
        Ok(report) => report,
        Err(error) => {
            let _ = remove_tree_no_follow(&isolated_root);
            return Err(error);
        }
    };
    migration_report.recovery_summary = Some(StartupRecoverySummary {
        isolated_workspace: true,
        ..StartupRecoverySummary::default()
    });
    Ok(IsolatedWorkspaceReport {
        isolated_root,
        migration_report,
    })
}

/// 整根备份要求绝对、非文件系统根且名称有效的路径，拒绝相对路径与根目录避免误搬系统目录。
fn validate_sibling_operation_root(root: &Path) -> AppResult<()> {
    if !root.is_absolute()
        || root.parent().is_none()
        || root
            .file_name()
            .and_then(|name| name.to_str())
            .is_none_or(|name| name.is_empty())
    {
        return Err(AppError::invalid("数据根路径不适合执行整根备份"));
    }
    Ok(())
}

/// 生成同父目录内唯一 `<basename>-<kind>-<utc-ts>-<short-uuid>` 名称，绝不覆盖既有目录。
fn unique_sibling_name(parent: &Path, basename: &str, kind: &str) -> AppResult<String> {
    for _ in 0..16 {
        let timestamp = Utc::now().format("%Y%m%dT%H%M%SZ");
        let uuid = Uuid::new_v4().simple().to_string();
        let short = &uuid[..8];
        let name = format!("{basename}-{kind}-{timestamp}-{short}");
        let candidate = parent.join(&name);
        match fs::symlink_metadata(&candidate) {
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(name),
            Err(source) => {
                return Err(AppError::infrastructure_with_source(
                    "检查恢复目标目录名失败",
                    source,
                ));
            }
        }
    }
    Err(AppError::conflict("无法生成唯一的恢复目录名"))
}

/// 校验并归一化计划中的相对路径，拒绝绝对路径、父目录段、盘符与反斜杠。
fn normalize_plan_relative(relative: &Path) -> AppResult<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => {
                let text = part
                    .to_str()
                    .ok_or_else(|| AppError::conflict("隔离路径不是有效 UTF-8"))?;
                if text.is_empty()
                    || text == "."
                    || text == ".."
                    || text.contains('/')
                    || text.contains('\\')
                    || text.contains(':')
                {
                    return Err(AppError::conflict("隔离路径包含不安全字符"));
                }
                normalized.push(part);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(AppError::conflict("隔离路径越过数据根"));
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(AppError::conflict("隔离路径不能为空"));
    }
    Ok(normalized)
}

/// 逐段检查待隔离原始路径：任何已存在组件为链接即拒绝；缺失或中间非目录则安全跳过。
fn checked_plan_source(root: &Path, relative: &Path) -> AppResult<Option<PathBuf>> {
    let mut current = root.to_path_buf();
    let components = relative.components().collect::<Vec<_>>();
    for (index, component) in components.iter().enumerate() {
        let Component::Normal(part) = component else {
            return Err(AppError::conflict("隔离原始路径无效"));
        };
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(AppError::conflict("待隔离路径包含符号链接"));
                }
                let is_last = index + 1 == components.len();
                if !is_last {
                    if !metadata.is_dir() {
                        return Ok(None);
                    }
                } else if !metadata.is_dir() && !metadata.is_file() {
                    return Err(AppError::conflict("待隔离条目不是普通文件或目录"));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(AppError::infrastructure_with_source(
                    "检查待隔离路径失败",
                    source,
                ));
            }
        }
    }
    Ok(Some(current))
}

/// 只允许在真实目录根下创建私有恢复目录链，任何根内链接都会中止。
fn ensure_private_directory_chain(root: &Path, directory: &Path) -> AppResult<()> {
    let relative = directory
        .strip_prefix(root)
        .map_err(|_| AppError::conflict("恢复目录越过数据根"))?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(part) = component else {
            return Err(AppError::conflict("恢复目录路径无效"));
        };
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if !metadata.file_type().is_symlink() && metadata.is_dir() => {}
            Ok(_) => return Err(AppError::conflict("恢复目录包含链接或非目录项")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&current).map_err(|source| {
                    AppError::infrastructure_with_source("创建恢复目录失败", source)
                })?;
                crate::vault::profile_migration::secure_directory(&current).map_err(|source| {
                    AppError::infrastructure_with_source("保护恢复目录失败", source)
                })?;
            }
            Err(source) => {
                return Err(AppError::infrastructure_with_source(
                    "检查恢复目录失败",
                    source,
                ));
            }
        }
    }
    Ok(())
}

/// 校验根路径本身是、且仍是普通目录，避免隔离写入被链接重定向。
fn ensure_real_directory(path: &Path, context: &'static str) -> AppResult<()> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|source| AppError::infrastructure_with_source(context, source))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(AppError::conflict(context));
    }
    Ok(())
}

/// 复制计划目标并保留完整 inventory；文件摘要直接采用内容 SHA-256，目录采用排序文件树摘要。
fn copy_target_with_inventory(source: &Path, dest: &Path) -> AppResult<VerifiedTarget> {
    let metadata = fs::symlink_metadata(source).map_err(|source_err| {
        AppError::infrastructure_with_source("读取待隔离元数据失败", source_err)
    })?;
    if metadata.file_type().is_symlink() {
        return Err(AppError::conflict("待隔离条目不能是符号链接"));
    }
    if metadata.is_file() {
        let (hash, size) = copy_file_verified(source, dest)?;
        return Ok(VerifiedTarget {
            sha256: hash.clone(),
            size_bytes: size,
            entries: vec![VerifiedEntry {
                relative_path: String::new(),
                is_dir: false,
                sha256: Some(hash),
            }],
        });
    }
    if metadata.is_dir() {
        let mut entries = Vec::new();
        let mut total_size = 0u64;
        let mut count = 0usize;
        copy_directory_with_inventory(
            source,
            dest,
            "",
            &mut entries,
            &mut total_size,
            &mut count,
            0,
        )?;
        let sha256 = tree_digest(&entries);
        return Ok(VerifiedTarget {
            sha256,
            size_bytes: total_size,
            entries,
        });
    }
    Err(AppError::conflict("待隔离条目不是普通文件或目录"))
}

/// 递归复制目录并记录每个目录/文件的相对路径与摘要，拒绝链接、特殊文件、过深目录和过量条目。
#[allow(clippy::too_many_arguments)]
fn copy_directory_with_inventory(
    source: &Path,
    dest: &Path,
    prefix: &str,
    entries: &mut Vec<VerifiedEntry>,
    total_size: &mut u64,
    count: &mut usize,
    depth: usize,
) -> AppResult<()> {
    if depth > MAX_QUARANTINE_DEPTH {
        return Err(AppError::conflict("待隔离目录层级过深"));
    }
    fs::create_dir(dest)
        .map_err(|source| AppError::infrastructure_with_source("创建隔离备份目录失败", source))?;
    crate::vault::profile_migration::secure_directory(dest)
        .map_err(|source| AppError::infrastructure_with_source("保护隔离备份目录失败", source))?;
    entries.push(VerifiedEntry {
        relative_path: prefix.to_owned(),
        is_dir: true,
        sha256: None,
    });
    let mut children = fs::read_dir(source)
        .map_err(|source_err| {
            AppError::infrastructure_with_source("读取待隔离目录失败", source_err)
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source_err| {
            AppError::infrastructure_with_source("读取待隔离目录失败", source_err)
        })?;
    children.sort_by_key(|entry| entry.file_name());
    for entry in children {
        *count += 1;
        if *count > MAX_QUARANTINE_ENTRIES {
            return Err(AppError::conflict("待隔离目录条目过多"));
        }
        let name = entry.file_name();
        let name_text = name.to_string_lossy().into_owned();
        let relative = if prefix.is_empty() {
            name_text.clone()
        } else {
            format!("{prefix}/{name_text}")
        };
        let source_path = entry.path();
        let metadata = fs::symlink_metadata(&source_path).map_err(|source_err| {
            AppError::infrastructure_with_source("检查待隔离子项失败", source_err)
        })?;
        if metadata.file_type().is_symlink() {
            return Err(AppError::conflict("待隔离目录包含符号链接"));
        }
        let dest_path = dest.join(&name);
        if metadata.is_dir() {
            copy_directory_with_inventory(
                &source_path,
                &dest_path,
                &relative,
                entries,
                total_size,
                count,
                depth + 1,
            )?;
        } else if metadata.is_file() {
            let (hash, size) = copy_file_verified(&source_path, &dest_path)?;
            *total_size = total_size
                .checked_add(size)
                .ok_or_else(|| AppError::conflict("隔离备份大小溢出"))?;
            entries.push(VerifiedEntry {
                relative_path: relative,
                is_dir: false,
                sha256: Some(hash),
            });
        } else {
            return Err(AppError::conflict("待隔离目录包含非普通文件"));
        }
    }
    Ok(())
}

/// 对已移动到 originals 的目标重新计算摘要与 inventory，验证 rename 后内容仍完整可读。
fn hash_target_at_path(path: &Path) -> AppResult<VerifiedTarget> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|source| AppError::infrastructure_with_source("读取隔离备份元数据失败", source))?;
    if metadata.file_type().is_symlink() {
        return Err(AppError::conflict("隔离备份包含符号链接"));
    }
    if metadata.is_file() {
        let (hash, size) = hash_file_streaming(path)?;
        return Ok(VerifiedTarget {
            sha256: hash.clone(),
            size_bytes: size,
            entries: vec![VerifiedEntry {
                relative_path: String::new(),
                is_dir: false,
                sha256: Some(hash),
            }],
        });
    }
    if metadata.is_dir() {
        let mut entries = Vec::new();
        let mut total_size = 0u64;
        let mut count = 0usize;
        collect_target_inventory(path, "", &mut entries, &mut total_size, &mut count, 0)?;
        let sha256 = tree_digest(&entries);
        return Ok(VerifiedTarget {
            sha256,
            size_bytes: total_size,
            entries,
        });
    }
    Err(AppError::conflict("隔离备份不是普通文件或目录"))
}

/// 只读枚举目录树并计算每个文件的 SHA-256，供 rename 后校验与 EXDEV 删除前复核。
fn collect_target_inventory(
    source: &Path,
    prefix: &str,
    entries: &mut Vec<VerifiedEntry>,
    total_size: &mut u64,
    count: &mut usize,
    depth: usize,
) -> AppResult<()> {
    if depth > MAX_QUARANTINE_DEPTH {
        return Err(AppError::conflict("隔离备份目录层级过深"));
    }
    let metadata = fs::symlink_metadata(source).map_err(|source_err| {
        AppError::infrastructure_with_source("检查隔离备份条目失败", source_err)
    })?;
    if metadata.file_type().is_symlink() {
        return Err(AppError::conflict("隔离备份包含符号链接"));
    }
    if metadata.is_file() {
        let (hash, size) = hash_file_streaming(source)?;
        *total_size = total_size
            .checked_add(size)
            .ok_or_else(|| AppError::conflict("隔离备份大小溢出"))?;
        entries.push(VerifiedEntry {
            relative_path: prefix.to_owned(),
            is_dir: false,
            sha256: Some(hash),
        });
        return Ok(());
    }
    if !metadata.is_dir() {
        return Err(AppError::conflict("隔离备份包含非普通文件"));
    }
    entries.push(VerifiedEntry {
        relative_path: prefix.to_owned(),
        is_dir: true,
        sha256: None,
    });
    let mut children = fs::read_dir(source)
        .map_err(|source_err| {
            AppError::infrastructure_with_source("读取隔离备份目录失败", source_err)
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source_err| {
            AppError::infrastructure_with_source("读取隔离备份目录失败", source_err)
        })?;
    children.sort_by_key(|entry| entry.file_name());
    for entry in children {
        *count += 1;
        if *count > MAX_QUARANTINE_ENTRIES {
            return Err(AppError::conflict("隔离备份目录条目过多"));
        }
        let name = entry.file_name();
        let name_text = name.to_string_lossy().into_owned();
        let relative = if prefix.is_empty() {
            name_text
        } else {
            format!("{prefix}/{name_text}")
        };
        collect_target_inventory(
            &entry.path(),
            &relative,
            entries,
            total_size,
            count,
            depth + 1,
        )?;
    }
    Ok(())
}

/// 目录树摘要只覆盖文件路径与文件摘要，空目录不影响摘要但仍保留在 inventory 中。
fn tree_digest(entries: &[VerifiedEntry]) -> String {
    let mut files = entries
        .iter()
        .filter(|entry| !entry.is_dir)
        .collect::<Vec<_>>();
    files.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    let mut hasher = Sha256::new();
    for entry in files {
        hasher.update(entry.relative_path.as_bytes());
        hasher.update([0]);
        hasher.update(entry.sha256.as_deref().unwrap_or_default().as_bytes());
        hasher.update([0]);
    }
    hex_digest(hasher.finalize())
}

/// 私有方式创建目标文件，边读源边写副本并同步后重新流式读取副本验证摘要一致。
fn copy_file_verified(source: &Path, dest: &Path) -> AppResult<(String, u64)> {
    let source_metadata = fs::symlink_metadata(source).map_err(|source_err| {
        AppError::infrastructure_with_source("检查待隔离文件失败", source_err)
    })?;
    if source_metadata.file_type().is_symlink() || !source_metadata.is_file() {
        return Err(AppError::conflict("待隔离文件不是普通文件"));
    }
    let mut source_file = fs::File::open(source).map_err(|source_err| {
        AppError::infrastructure_with_source("打开待隔离文件失败", source_err)
    })?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    crate::vault::profile_migration::private_creation_mode(&mut options);
    let mut dest_file = options.open(dest).map_err(|source_err| {
        AppError::infrastructure_with_source("创建隔离备份文件失败", source_err)
    })?;
    crate::vault::profile_migration::secure_new_file(dest).map_err(|source_err| {
        AppError::infrastructure_with_source("保护隔离备份文件失败", source_err)
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; COPY_BUFFER_BYTES];
    let mut size = 0u64;
    loop {
        let read = source_file.read(&mut buffer).map_err(|source_err| {
            AppError::infrastructure_with_source("读取待隔离文件失败", source_err)
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        dest_file.write_all(&buffer[..read]).map_err(|source_err| {
            AppError::infrastructure_with_source("写入隔离备份文件失败", source_err)
        })?;
        size = size
            .checked_add(read as u64)
            .ok_or_else(|| AppError::conflict("隔离备份大小溢出"))?;
    }
    dest_file.sync_all().map_err(|source_err| {
        AppError::infrastructure_with_source("同步隔离备份文件失败", source_err)
    })?;
    drop(dest_file);
    let source_hash = hex_digest(hasher.finalize());
    let (dest_hash, dest_size) = hash_file_streaming(dest)?;
    if dest_hash != source_hash || dest_size != size {
        return Err(AppError::infrastructure("隔离备份校验摘要不一致"));
    }
    Ok((source_hash, size))
}

/// 流式计算文件 SHA-256 与字节数，用于副本回读校验，避免大备份整文件进内存。
fn hash_file_streaming(path: &Path) -> AppResult<(String, u64)> {
    let mut file = fs::File::open(path)
        .map_err(|source| AppError::infrastructure_with_source("读取隔离备份失败", source))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; COPY_BUFFER_BYTES];
    let mut size = 0u64;
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|source| AppError::infrastructure_with_source("读取隔离备份失败", source))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size = size
            .checked_add(read as u64)
            .ok_or_else(|| AppError::conflict("隔离备份大小溢出"))?;
    }
    Ok((hex_digest(hasher.finalize()), size))
}

/// 只读取有界、普通恢复 JSON，链接、目录和超大元数据一律拒绝。
fn read_recovery_json<T: DeserializeOwned>(path: &Path) -> AppResult<T> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|source| AppError::infrastructure_with_source("读取恢复元数据失败", source))?;
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.len() > MAX_RECOVERY_METADATA_BYTES
    {
        return Err(AppError::conflict("恢复元数据不是有界普通文件"));
    }
    let bytes = fs::read(path)
        .map_err(|source| AppError::infrastructure_with_source("读取恢复元数据失败", source))?;
    serde_json::from_slice(&bytes)
        .map_err(|source| AppError::infrastructure_with_source("解析恢复元数据失败", source))
}

/// 原子写入恢复目录内的 JSON，使用同目录 staging + CreateNew 提交并处理未知提交回读。
fn write_recovery_json<T: Serialize>(
    root: &Path,
    operation_dir: &Path,
    file_name: &str,
    value: &T,
) -> AppResult<()> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|_| AppError::infrastructure("编码恢复清单失败"))?;
    let stage = operation_dir.join(format!(".{file_name}-{}.tmp", Uuid::new_v4().simple()));
    journal::write_new_file(root, &stage, &bytes)?;
    let target = operation_dir.join(file_name);
    match commit_staged_file(&stage, &target, CommitMode::CreateNew) {
        Ok(()) => Ok(()),
        Err(AtomicCommitError::CommitUnknown(source)) => {
            if fs::read(&target).ok().as_deref() == Some(bytes.as_slice()) {
                Ok(())
            } else {
                Err(AppError::outcome_unknown_with_source(
                    "恢复清单提交结果未知",
                    source,
                ))
            }
        }
        Err(AtomicCommitError::NotCommitted(source)) => {
            if let Ok(metadata) = fs::symlink_metadata(&stage)
                && !metadata.file_type().is_symlink()
                && metadata.is_file()
            {
                let _ = fs::remove_file(&stage);
            }
            Err(AppError::infrastructure_with_source(
                "发布恢复清单失败",
                source,
            ))
        }
    }
}

/// EXDEV 退化删除：调用方必须传入 detached staging，先完整复核它与已备份 inventory 一致，
/// 再按清单逐项删除；任何摘要变化、新增条目或链接都会中止，绝不删除 live path 或未备份内容。
fn remove_original_verified(source: &Path, expected: &VerifiedTarget) -> AppResult<()> {
    let actual = hash_target_at_path(source)?;
    if !verified_targets_equal(&actual, expected) {
        return Err(AppError::conflict("隔离原项已变化，拒绝删除未备份内容"));
    }
    remove_verified_inventory(source, &actual)
}

/// 已发布 manifest 后崩溃的目录续删：完整 backup 必须仍匹配原摘要，
/// 且当前 staging 的每个剩余文件/子目录都只能是该 backup 的精确子集。
fn remove_staging_remnants_verified(
    source: &Path,
    backup: &Path,
    expected_backup: &VerifiedTarget,
) -> AppResult<()> {
    let actual_backup = hash_target_at_path(backup)?;
    if !verified_targets_equal(&actual_backup, expected_backup) {
        return Err(AppError::conflict(
            "已发布 manifest 的备份已变化，保留暂存现场",
        ));
    }
    let actual_staging = hash_target_at_path(source)?;
    verify_staging_directory_subset(&actual_staging, &actual_backup)?;
    // 只删除本次实际枚举到的 remnants，绝不能按完整 backup 清单去删已经缺失的 A。
    remove_verified_inventory(source, &actual_staging)
}

/// 按已经验证的实际 inventory 删除文件及空目录；目录倒序保证并发新增项会让删除失败。
fn remove_verified_inventory(source: &Path, actual: &VerifiedTarget) -> AppResult<()> {
    let mut files = actual
        .entries
        .iter()
        .filter(|entry| !entry.is_dir)
        .collect::<Vec<_>>();
    files.sort_by(|left, right| {
        path_depth(&right.relative_path).cmp(&path_depth(&left.relative_path))
    });
    for entry in files {
        let path = if entry.relative_path.is_empty() {
            source.to_path_buf()
        } else {
            source.join(&entry.relative_path)
        };
        let (hash, _) = hash_file_streaming(&path)?;
        if entry.sha256.as_deref() != Some(hash.as_str()) {
            return Err(AppError::conflict("隔离原文件摘要已变化，拒绝删除"));
        }
        remove_file_retry_readonly(&path)?;
    }

    let mut directories = actual
        .entries
        .iter()
        .filter(|entry| entry.is_dir)
        .collect::<Vec<_>>();
    directories.sort_by(|left, right| {
        path_depth(&right.relative_path).cmp(&path_depth(&left.relative_path))
    });
    for entry in directories {
        let path = if entry.relative_path.is_empty() {
            source.to_path_buf()
        } else {
            source.join(&entry.relative_path)
        };
        // 目录必须为空才能删除；并发新增条目会让 remove_dir 失败并中止，而不会被静默带走。
        fs::remove_dir(&path).map_err(|source_err| {
            AppError::infrastructure_with_source("移除隔离原目录失败", source_err)
        })?;
    }
    Ok(())
}

/// 比较树摘要、字节数和完整条目清单，任何一项差异都禁止删除原件。
fn verified_targets_equal(left: &VerifiedTarget, right: &VerifiedTarget) -> bool {
    if left.sha256 != right.sha256 || left.size_bytes != right.size_bytes {
        return false;
    }
    let mut left_entries = left.entries.clone();
    let mut right_entries = right.entries.clone();
    let order = |entry: &VerifiedEntry| (entry.relative_path.clone(), entry.is_dir);
    left_entries.sort_by_key(|entry| order(entry));
    right_entries.sort_by_key(|entry| order(entry));
    left_entries == right_entries
}

/// 检查目录 staging 是否为已验证 backup 的精确子集；额外、修改、类型变化及链接均拒绝。
/// 文件按相对路径和 SHA-256 比较，子目录也必须存在于 backup，空目录不能绕过检查。
fn verify_staging_directory_subset(
    staging: &VerifiedTarget,
    backup: &VerifiedTarget,
) -> AppResult<()> {
    let staging_root = staging
        .entries
        .iter()
        .find(|entry| entry.relative_path.is_empty());
    let backup_root = backup
        .entries
        .iter()
        .find(|entry| entry.relative_path.is_empty());
    if !staging_root.is_some_and(|entry| entry.is_dir)
        || !backup_root.is_some_and(|entry| entry.is_dir)
    {
        return Err(AppError::conflict("暂存续删只允许普通目录子集"));
    }
    for entry in &staging.entries {
        let Some(backup_entry) = backup
            .entries
            .iter()
            .find(|candidate| candidate.relative_path == entry.relative_path)
        else {
            return Err(AppError::conflict("暂存目录包含未备份的额外条目"));
        };
        if backup_entry.is_dir != entry.is_dir
            || backup_entry.sha256.as_deref() != entry.sha256.as_deref()
        {
            return Err(AppError::conflict("暂存目录与已验证备份的内容或类型不一致"));
        }
    }
    Ok(())
}

/// 按受控斜杠相对路径计算深度，保证删除时先文件、再子目录、最后根目录。
fn path_depth(path: &str) -> usize {
    if path.is_empty() {
        0
    } else {
        path.matches('/').count() + 1
    }
}

/// 选定源父文件系统内的唯一隐藏 staging 路径，但不移动源；调用方先持久化 intent。
fn prepare_staging_path(source: &Path) -> AppResult<PathBuf> {
    let parent = source
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| AppError::invalid("待隔离条目没有可用的父目录"))?;
    let parent_metadata = fs::symlink_metadata(parent)
        .map_err(|source| AppError::infrastructure_with_source("检查隔离暂存父目录失败", source))?;
    if parent_metadata.file_type().is_symlink() || !parent_metadata.is_dir() {
        return Err(AppError::conflict("隔离暂存父目录不是普通目录"));
    }
    for _ in 0..16 {
        let staging = parent.join(format!(
            "{STAGING_PATH_PREFIX}{}{STAGING_PATH_SUFFIX}",
            Uuid::new_v4().simple()
        ));
        match fs::symlink_metadata(&staging) {
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(staging),
            Err(source) => {
                return Err(AppError::infrastructure_with_source(
                    "检查隔离暂存路径失败",
                    source,
                ));
            }
        }
    }
    Err(AppError::conflict("无法生成唯一的隔离暂存路径"))
}

/// 在已经记录 intent 的固定 staging 路径上执行 no-replace 原子 detach。
fn stage_source_at_path(source: &Path, staging: &Path) -> AppResult<()> {
    if source.parent() != staging.parent() {
        return Err(AppError::conflict("隔离 staging 必须位于源父目录"));
    }
    match commit_staged_file(source, staging, CommitMode::MoveNoReplace) {
        Ok(()) => Ok(()),
        Err(AtomicCommitError::NotCommitted(source)) => Err(AppError::infrastructure_with_source(
            "同父目录暂存待隔离条目失败，已保留 live path",
            source,
        )),
        Err(AtomicCommitError::CommitUnknown(source)) => {
            Err(AppError::outcome_unknown_with_source(
                "同父目录暂存结果未知，已保留全部恢复现场",
                source,
            ))
        }
    }
}

/// 将已归一化路径转换为稳定的斜杠字符串，供 manifest 和摘要比较。
fn normalized_portable(path: &Path) -> String {
    path.iter()
        .map(|part| part.to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// 将根内路径转换为受控斜杠相对路径，供 intent 跨平台持久化和回读。
fn portable_relative_path(root: &Path, path: &Path) -> AppResult<String> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| AppError::conflict("暂存路径越过数据根"))?;
    let normalized = normalize_plan_relative(relative)?;
    Ok(normalized_portable(&normalized))
}

/// 删除恢复元数据并同步父目录；未知结果保留给下次 reconciler 重读，不伪装成功。
fn remove_recovery_metadata_file(path: &Path) -> AppResult<()> {
    match remove_file_with_parent_sync(path) {
        Ok(()) => Ok(()),
        Err(AtomicCommitError::NotCommitted(source))
            if source.kind() == io::ErrorKind::NotFound =>
        {
            Ok(())
        }
        Err(AtomicCommitError::NotCommitted(source)) => Err(AppError::infrastructure_with_source(
            "清理恢复元数据失败",
            source,
        )),
        Err(AtomicCommitError::CommitUnknown(source)) => Err(
            AppError::outcome_unknown_with_source("清理恢复元数据结果未知", source),
        ),
    }
}

/// 只把明确的跨卷错误交给复制退化路径，其它 rename 失败仍原样中止。
fn is_cross_device_error(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::CrossesDevices {
        return true;
    }
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(18) // EXDEV
    }
    #[cfg(windows)]
    {
        error.raw_os_error() == Some(17) // ERROR_NOT_SAME_DEVICE
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

/// manifest 发布前失败时，尽量把已 rename 的原项按相反顺序放回活动根。
fn rollback_renamed_sources(sources: &mut Vec<(PathBuf, PathBuf)>) {
    for (source, dest) in sources.drain(..).rev() {
        if fs::symlink_metadata(&source).is_err() && fs::symlink_metadata(&dest).is_ok() {
            // no-replace 回滚不能覆盖外部写者已经重建的 live path。
            let _ = commit_staged_file(&dest, &source, CommitMode::MoveNoReplace);
        }
    }
}

/// 跨卷暂存失败时只回滚 detached staging；恢复成功后才清理对应 intent。
/// live path 若已被重建或 staging 仍存在，则保留 intent 供启动 reconciler继续处理。
fn rollback_staged_sources(sources: &mut Vec<(PathBuf, PathBuf, PathBuf)>) {
    for (staging, source, intent) in sources.drain(..).rev() {
        let staging_exists = fs::symlink_metadata(&staging).is_ok();
        let source_exists = fs::symlink_metadata(&source).is_ok();
        if !source_exists && staging_exists {
            // no-replace 回滚不能覆盖外部写者已经重建的 live path。
            let _ = commit_staged_file(&staging, &source, CommitMode::MoveNoReplace);
        }
        let staging_remaining = fs::symlink_metadata(&staging).is_ok();
        let source_remaining = fs::symlink_metadata(&source).is_ok();
        if !staging_remaining && source_remaining {
            // detach 尚未发生，或 staging 已完整移回 live path，intent 不再是唯一恢复线索。
            let _ = remove_recovery_metadata_file(&intent);
        }
    }
}

/// 递归移除确认不含链接的目录树；仅用于已校验复制的原项与本次新建隔离根。
fn remove_tree_no_follow(path: &Path) -> AppResult<()> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|source| AppError::infrastructure_with_source("检查待移除目录失败", source))?;
    if metadata.file_type().is_symlink() {
        return Err(AppError::conflict("拒绝移除符号链接目录"));
    }
    if metadata.is_file() {
        return remove_file_retry_readonly(path);
    }
    if !metadata.is_dir() {
        return Err(AppError::conflict("拒绝移除非普通路径"));
    }
    let entries = fs::read_dir(path)
        .map_err(|source| AppError::infrastructure_with_source("读取待移除目录失败", source))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source| AppError::infrastructure_with_source("读取待移除目录失败", source))?;
    for entry in entries {
        let child = entry.path();
        let child_meta = fs::symlink_metadata(&child)
            .map_err(|source| AppError::infrastructure_with_source("检查待移除子项失败", source))?;
        if child_meta.file_type().is_symlink() {
            return Err(AppError::conflict("拒绝移除符号链接子项"));
        }
        if child_meta.is_dir() {
            remove_tree_no_follow(&child)?;
        } else if child_meta.is_file() {
            remove_file_retry_readonly(&child)?;
        } else {
            return Err(AppError::conflict("拒绝移除非普通子项"));
        }
    }
    fs::remove_dir(path)
        .map_err(|source| AppError::infrastructure_with_source("移除隔离原目录失败", source))
}

/// Windows 只读属性会阻止隔离清理，先清只读位再删除一次，仍失败则保留备份并报错。
#[allow(clippy::permissions_set_readonly_false)]
fn remove_file_retry_readonly(path: &Path) -> AppResult<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(first) if first.kind() == io::ErrorKind::PermissionDenied => {
            if let Ok(metadata) = fs::symlink_metadata(path) {
                let mut permissions = metadata.permissions();
                if permissions.readonly() {
                    permissions.set_readonly(false);
                    let _ = fs::set_permissions(path, permissions);
                }
            }
            fs::remove_file(path).map_err(|source| {
                AppError::infrastructure_with_source("移除隔离原文件失败", source)
            })
        }
        Err(source) => Err(AppError::infrastructure_with_source(
            "移除隔离原文件失败",
            source,
        )),
    }
}

/// reason code 只保留稳定 ASCII 标识，避免诊断字段夹带用户正文。
fn normalized_reason_code(value: &str) -> String {
    let normalized = value.trim();
    if !normalized.is_empty()
        && normalized.len() <= 128
        && normalized
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        normalized.to_owned()
    } else {
        "quarantined".to_owned()
    }
}

/// SHA-256 摘要统一为小写十六进制字符串。
fn hex_digest(digest: impl AsRef<[u8]>) -> String {
    digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 供上层在隔离前确认根尚可就绪；仅用于测试和迁移入口的状态判断。
#[allow(dead_code)]
pub(super) fn root_requires_recovery(result: &DataMigrationReadiness) -> bool {
    matches!(result, DataMigrationReadiness::Blocked)
}

#[cfg(test)]
#[path = "../../tests/support/data_migration_recovery_unit.rs"]
mod tests;
