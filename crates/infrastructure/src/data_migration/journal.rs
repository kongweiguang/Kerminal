//! 迁移 journal 的受控格式、路径边界与原子读写。
//!
//! @author kongweiguang

use std::{
    fs,
    io::{self, Write},
    path::{Component, Path, PathBuf},
};

use kerminal_application::{
    AppError, AppResult,
    data_migration::{DataMigrationBlocker, DataMigrationSubsystem, RecoveryImpact},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::storage::{AtomicCommitError, CommitMode, commit_staged_file};

use super::{FileEdit, marker, recovery::QuarantineItemPlan, sqlite};

pub(super) const MIGRATION_DIRECTORY: &str = ".kerminal-migration";
const ACTIVE_JOURNAL: &str = "active.json";
const COMMITTED_RECEIPT: &str = "committed.json";
const JOURNAL_SCHEMA: u32 = 1;
const MAX_JOURNAL_BYTES: u64 = 16 * 1024 * 1024;

/// 描述一次只前滚的迁移；目标与备份路径由 operation_id 和固定相对路径派生。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MigrationJournal {
    pub schema_version: u32,
    pub operation_id: String,
    pub state: JournalState,
    pub files: Vec<FileJournalEntry>,
    pub sqlite: Option<sqlite::SqliteJournalEntry>,
}

/// 迁移状态只允许预备、提交中和已提交，未知阶段绝不猜测恢复动作。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum JournalState {
    Prepared,
    Committing,
    Committed,
}

/// 一个固定受管文件的 before/after 内容摘要；正文只存放在隔离 staging 与 backup 文件。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FileJournalEntry {
    pub relative_path: String,
    pub before_sha256: Option<String>,
    pub after_sha256: String,
}

/// 迁移根扫描结果只包含受控状态与隔离计划，不包含用户路径或文件内容。
#[derive(Default)]
pub(super) struct JournalScan {
    pub blockers: Vec<DataMigrationBlocker>,
    pub recovery_pending: bool,
    pub committed: bool,
    pub target_migration_contract: Option<u32>,
    pub archived_operation_ids: Vec<String>,
    pub quarantine_plans: Vec<QuarantineItemPlan>,
}

/// 全量扫描迁移控制目录，把损坏 active、未发布 staging 与孤儿条目转成可自动隔离计划。
/// 历史 `committed.json` 只按存在性识别为完成存档，不在启动扫描中反复验证内容或阻断启动。
///
/// @author kongweiguang
pub(super) fn inspect_journals(root: &Path) -> AppResult<JournalScan> {
    inspect_journals_inner(root, false)
}

/// 当前格式快速路径只核对 active 与 `.active-*.tmp` 等未完成控制材料，不重放历史备份。
///
/// @author kongweiguang
pub(super) fn inspect_active_journals(root: &Path) -> AppResult<JournalScan> {
    inspect_journals_inner(root, true)
}

/// 两个公开扫描入口共享同一分类逻辑，仅对当前契约根的旧合同待恢复 active 更严格。
fn inspect_journals_inner(root: &Path, current_only: bool) -> AppResult<JournalScan> {
    let migration_root = root.join(MIGRATION_DIRECTORY);
    let metadata = match fs::symlink_metadata(&migration_root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(JournalScan::default());
        }
        Err(source) => return Err(io_error("读取迁移恢复目录失败", source)),
    };
    let mut scan = JournalScan::default();
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        scan.quarantine_plans.push(journal_plan(
            MIGRATION_DIRECTORY.to_owned(),
            "corrupt_migration_journal",
            Some("迁移控制目录不是普通目录".to_owned()),
        ));
        return Ok(scan);
    }

    let mut items = Vec::new();
    for item in
        fs::read_dir(&migration_root).map_err(|source| io_error("读取迁移恢复目录失败", source))?
    {
        let item = item.map_err(|source| io_error("读取迁移恢复目录失败", source))?;
        let name = item.file_name().to_string_lossy().into_owned();
        let file_type = item
            .file_type()
            .map_err(|source| io_error("读取迁移 journal 类型失败", source))?;
        items.push((name, item.path(), file_type));
    }
    items.sort_by(|left, right| left.0.cmp(&right.0));

    let mut active_op_id = None;
    for (name, _path, file_type) in &items {
        if name != ACTIVE_JOURNAL {
            continue;
        }
        if file_type.is_symlink() || !file_type.is_file() {
            scan.quarantine_plans.push(journal_plan(
                format!("{MIGRATION_DIRECTORY}/{ACTIVE_JOURNAL}"),
                "corrupt_migration_journal",
                Some("active journal 不是普通文件".to_owned()),
            ));
            continue;
        }
        match read_active_journal(root) {
            Ok(Some(journal)) => {
                if require_operation_directory(root, &journal.operation_id).is_err() {
                    scan.quarantine_plans.push(journal_plan(
                        format!("{MIGRATION_DIRECTORY}/{ACTIVE_JOURNAL}"),
                        "corrupt_migration_journal",
                        Some("active journal 的操作目录缺失或不安全".to_owned()),
                    ));
                    continue;
                }
                let target = target_migration_contract(&journal);
                if current_only
                    && journal.state != JournalState::Committed
                    && target != Some(marker::CURRENT_MIGRATION_CONTRACT)
                {
                    scan.quarantine_plans.push(journal_plan(
                        format!("{MIGRATION_DIRECTORY}/{ACTIVE_JOURNAL}"),
                        "corrupt_migration_journal",
                        Some("当前格式根遗留旧契约恢复计划".to_owned()),
                    ));
                    continue;
                }
                scan.recovery_pending = journal.state != JournalState::Committed;
                scan.committed = journal.state == JournalState::Committed;
                scan.target_migration_contract = target;
                active_op_id = Some(journal.operation_id.clone());
            }
            Ok(None) => {}
            Err(_) => scan.quarantine_plans.push(journal_plan(
                format!("{MIGRATION_DIRECTORY}/{ACTIVE_JOURNAL}"),
                "corrupt_migration_journal",
                Some("active journal 无法安全解析".to_owned()),
            )),
        }
    }

    for (name, path, file_type) in &items {
        if name == ACTIVE_JOURNAL {
            continue;
        }
        if name.starts_with(".active-") && name.ends_with(".tmp") {
            scan.quarantine_plans.push(journal_plan(
                format!("{MIGRATION_DIRECTORY}/{name}"),
                "corrupt_migration_journal",
                Some("未发布的迁移 staging 文件".to_owned()),
            ));
            continue;
        }
        let relative = format!("{MIGRATION_DIRECTORY}/{name}");
        if file_type.is_dir() && !file_type.is_symlink() && Uuid::parse_str(name).is_ok() {
            if active_op_id.as_deref() == Some(name.as_str()) {
                continue;
            }
            let receipt = path.join(COMMITTED_RECEIPT);
            let historical_archive = matches!(
                fs::symlink_metadata(&receipt),
                Ok(meta) if !meta.file_type().is_symlink() && meta.is_file()
            );
            if historical_archive {
                scan.archived_operation_ids.push(name.clone());
            } else {
                scan.quarantine_plans.push(journal_plan(
                    relative,
                    "orphaned_migration_data",
                    Some("未被 active journal 引用的迁移材料".to_owned()),
                ));
            }
        } else {
            scan.quarantine_plans.push(journal_plan(
                relative,
                "orphaned_migration_data",
                Some("迁移目录内的未知条目".to_owned()),
            ));
        }
    }
    Ok(scan)
}

/// 从 journal 最后的 marker after 摘要还原目标契约，供旧事务前滚后继续升级。
fn target_migration_contract(journal: &MigrationJournal) -> Option<u32> {
    journal.files.last().map(|entry| {
        if entry.after_sha256 == sha256(&marker::earliest_marker_bytes()) {
            marker::EARLIEST_MIGRATION_CONTRACT
        } else if entry.after_sha256 == sha256(&marker::previous_marker_bytes()) {
            marker::PREVIOUS_MIGRATION_CONTRACT
        } else if entry.after_sha256 == sha256(&marker::file_tabs_marker_bytes()) {
            marker::FILE_TABS_MIGRATION_CONTRACT
        } else if entry.after_sha256 == sha256(&marker::legacy_git_sync_marker_bytes()) {
            marker::LEGACY_GIT_SYNC_MIGRATION_CONTRACT
        } else {
            marker::CURRENT_MIGRATION_CONTRACT
        }
    })
}

/// 构造只读扫描得到的隔离计划；默认移出活动根前先校验复制与 manifest。
fn journal_plan(
    relative_path: String,
    reason_code: &str,
    detail: Option<String>,
) -> QuarantineItemPlan {
    QuarantineItemPlan {
        subsystem: DataMigrationSubsystem::MigrationJournal,
        relative_path: PathBuf::from(relative_path),
        reason_code: reason_code.to_owned(),
        impact: RecoveryImpact::Notice,
        detail,
        remove_after_backup: true,
    }
}

/// 在替换 active 之前原子保存原 journal；失败时保留原 active 与全部恢复材料而不删除备份。
pub(super) fn archive_committed_journal(root: &Path, journal: &MigrationJournal) -> AppResult<()> {
    if journal.state != JournalState::Committed || !validate_journal(journal) {
        return Err(AppError::conflict("只能归档已完成的迁移 journal"));
    }
    if let Some(receipt) = read_committed_receipt(root, &journal.operation_id)? {
        return if same_journal(&receipt, journal) {
            Ok(())
        } else {
            Err(AppError::conflict("迁移完成收据与 active 内容冲突"))
        };
    }
    let directory = require_operation_directory(root, &journal.operation_id)?;
    let target = directory.join(COMMITTED_RECEIPT);
    let stage = directory.join(format!(".committed-{}.tmp", Uuid::new_v4().simple()));
    let bytes = serde_json::to_vec(journal)
        .map_err(|_| AppError::infrastructure("编码迁移完成收据失败"))?;
    if let Err(error) = write_new_file(root, &stage, &bytes) {
        remove_owned_stage(&stage);
        return Err(error);
    }
    match commit_staged_file(&stage, &target, CommitMode::CreateNew) {
        Ok(()) => {}
        Err(AtomicCommitError::CommitUnknown(source)) => {
            if !matches!(
                read_committed_receipt(root, &journal.operation_id),
                Ok(Some(ref actual)) if same_journal(actual, journal)
            ) {
                return Err(AppError::outcome_unknown_with_source(
                    "迁移完成收据发布结果未知",
                    source,
                ));
            }
        }
        Err(AtomicCommitError::NotCommitted(source)) => {
            remove_owned_stage(&stage);
            return Err(io_error("发布迁移完成收据失败", source));
        }
    }
    if !matches!(
        read_committed_receipt(root, &journal.operation_id),
        Ok(Some(ref actual)) if same_journal(actual, journal)
    ) {
        return Err(AppError::outcome_unknown("迁移完成收据发布后回读失败"));
    }
    Ok(())
}

/// 只有原 active 与不可变收据均匹配才替换；根锁外的第三值不被新事务误覆盖。
pub(super) fn replace_archived_journal(
    root: &Path,
    previous: &MigrationJournal,
    next: &MigrationJournal,
) -> AppResult<()> {
    if previous.state != JournalState::Committed
        || !matches!(read_active_journal(root), Ok(Some(ref active)) if same_journal(active, previous))
        || !matches!(
            read_committed_receipt(root, &previous.operation_id),
            Ok(Some(ref receipt)) if same_journal(receipt, previous)
        )
    {
        return Err(AppError::conflict("迁移 active 或完成收据已变化"));
    }
    write_journal(root, next, false)
}

/// 历史收据只证明备份的原事务归属，不回放或用旧 after 覆盖后续升级后的业务文件。
fn read_committed_receipt(root: &Path, operation_id: &str) -> AppResult<Option<MigrationJournal>> {
    let directory = require_operation_directory(root, operation_id)?;
    let path = directory.join(COMMITTED_RECEIPT);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_error("读取迁移完成收据失败", source)),
    };
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.len() > MAX_JOURNAL_BYTES
    {
        return Err(AppError::conflict("迁移完成收据不是安全普通文件"));
    }
    let bytes = fs::read(path).map_err(|source| io_error("读取迁移完成收据失败", source))?;
    let journal: MigrationJournal =
        serde_json::from_slice(&bytes).map_err(|_| AppError::conflict("迁移完成收据内容损坏"))?;
    if journal.operation_id != operation_id
        || journal.state != JournalState::Committed
        || !validate_journal(&journal)
    {
        return Err(AppError::conflict("迁移完成收据与操作目录不匹配"));
    }
    Ok(Some(journal))
}

/// 读取 active journal 并校验全部路径、摘要和 SQLite 字段后才允许其驱动恢复。
pub(super) fn read_active_journal(root: &Path) -> AppResult<Option<MigrationJournal>> {
    let path = root.join(MIGRATION_DIRECTORY).join(ACTIVE_JOURNAL);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_error("读取迁移 journal 失败", source)),
    };
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.len() > MAX_JOURNAL_BYTES
    {
        return Err(AppError::conflict("迁移 journal 路径不是安全普通文件"));
    }
    let bytes = fs::read(path).map_err(|source| io_error("读取迁移 journal 失败", source))?;
    let journal = match serde_json::from_slice::<MigrationJournal>(&bytes) {
        Ok(journal) if validate_journal(&journal) => journal,
        _ => return Err(AppError::conflict("迁移 journal 无法安全恢复")),
    };
    Ok(Some(journal))
}

/// 首次以 CreateNew 发布，后续状态改用同目录原子替换，并回读处理未知提交结果。
pub(super) fn write_journal(
    root: &Path,
    journal: &MigrationJournal,
    create: bool,
) -> AppResult<()> {
    write_journal_with_commit(root, journal, create, commit_staged_file)
}

/// 把原子替换作为边界参数，生产复用存储 adapter，测试可精确注入提交阶段故障。
fn write_journal_with_commit(
    root: &Path,
    journal: &MigrationJournal,
    create: bool,
    commit: impl FnOnce(&Path, &Path, CommitMode) -> Result<(), AtomicCommitError>,
) -> AppResult<()> {
    if !validate_journal(journal) {
        return Err(AppError::conflict("迁移 journal 内容不符合当前格式"));
    }
    let directory = root.join(MIGRATION_DIRECTORY);
    ensure_directory(root, &directory)?;
    let target = directory.join(ACTIVE_JOURNAL);
    let stage = directory.join(format!(".active-{}.tmp", Uuid::new_v4().simple()));
    let bytes = serde_json::to_vec(journal)
        .map_err(|_| AppError::infrastructure("编码迁移 journal 失败"))?;
    if let Err(error) = write_new_file(root, &stage, &bytes) {
        remove_owned_stage(&stage);
        return Err(error);
    }
    let mode = if create {
        CommitMode::CreateNew
    } else {
        CommitMode::ReplaceExisting
    };
    match commit(&stage, &target, mode) {
        Ok(()) => Ok(()),
        Err(AtomicCommitError::CommitUnknown(source)) => {
            let committed = matches!(
                read_active_journal(root),
                Ok(Some(actual)) if same_journal(&actual, journal)
            );
            if committed {
                Ok(())
            } else {
                Err(AppError::outcome_unknown_with_source(
                    "迁移 journal 提交结果未知",
                    source,
                ))
            }
        }
        Err(AtomicCommitError::NotCommitted(source)) => {
            remove_owned_stage(&stage);
            Err(AppError::infrastructure_with_source(
                "迁移 journal 提交失败",
                source,
            ))
        }
    }
}

/// 在固定 UUID 目录内构造本次 staging 与 before 路径。
pub(super) fn operation_directory(root: &Path, operation_id: &str) -> PathBuf {
    root.join(MIGRATION_DIRECTORY).join(operation_id)
}

/// 恢复前只验证 journal 指向的 UUID 目录已存在且无链接，不为丢失的证据新建空目录。
pub(super) fn require_operation_directory(root: &Path, operation_id: &str) -> AppResult<PathBuf> {
    let parsed =
        Uuid::parse_str(operation_id).map_err(|_| AppError::conflict("迁移操作目录 ID 无效"))?;
    if parsed.hyphenated().to_string() != operation_id {
        return Err(AppError::conflict("迁移操作目录 ID 格式无效"));
    }
    let path = operation_directory(root, operation_id);
    let migration_root = root.join(MIGRATION_DIRECTORY);
    for directory in [root, migration_root.as_path(), path.as_path()] {
        let metadata = match fs::symlink_metadata(directory) {
            Ok(metadata) => metadata,
            Err(source) if source.kind() == io::ErrorKind::NotFound => {
                return Err(AppError::conflict("迁移恢复目录或其父目录缺失"));
            }
            Err(source) => return Err(io_error("检查迁移操作目录失败", source)),
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(AppError::conflict("迁移操作目录缺失或包含链接"));
        }
    }
    Ok(path)
}

/// 保留已发布 contract 1、2、3 的精确摘要，以便旧计划前滚后再进入当前契约。
/// @author kongweiguang
pub(super) fn validate_journal(journal: &MigrationJournal) -> bool {
    let operation_id = Uuid::parse_str(&journal.operation_id);
    if journal.schema_version != JOURNAL_SCHEMA
        || operation_id.is_err()
        || operation_id.is_ok_and(|id| id.hyphenated().to_string() != journal.operation_id)
        || journal.files.is_empty()
        || journal.files.len() > 4096
    {
        return false;
    }
    let mut seen = std::collections::BTreeSet::new();
    for entry in &journal.files {
        if !is_managed_path(&entry.relative_path)
            || !seen.insert(entry.relative_path.as_str())
            || !valid_hash(&entry.after_sha256)
            || (entry.relative_path == "data/port-forwards/sessions.json"
                && entry.before_sha256.as_deref() != Some(entry.after_sha256.as_str()))
            || entry
                .before_sha256
                .as_deref()
                .is_some_and(|hash| !valid_hash(hash))
        {
            return false;
        }
    }
    if let Some(key) = journal
        .files
        .iter()
        .find(|entry| entry.relative_path == "secrets/vault-key.toml")
        && (key.before_sha256.is_some()
            || !journal.files.iter().any(|entry| {
                entry.relative_path == "secrets/vault.toml" && entry.before_sha256.is_none()
            }))
    {
        return false;
    }
    let Some(marker_entry) = journal.files.last() else {
        return false;
    };
    let current_after = marker_entry.after_sha256 == sha256(&marker::current_marker_bytes());
    let legacy_git_sync_after =
        marker_entry.after_sha256 == sha256(&marker::legacy_git_sync_marker_bytes());
    let previous_after = marker_entry.after_sha256 == sha256(&marker::previous_marker_bytes());
    let file_tabs_after = marker_entry.after_sha256 == sha256(&marker::file_tabs_marker_bytes());
    let earliest_after = marker_entry.after_sha256 == sha256(&marker::earliest_marker_bytes());
    // 当前契约维护事务保留用户原始 marker 字节（含 CRLF/注释），通过同值哨兵与其摘要校验；
    // 真正升级仍必须把 after 固定为已发布 canonical 摘要之一。
    let same_value_sentinel =
        marker_entry.before_sha256.as_deref() == Some(marker_entry.after_sha256.as_str());
    if marker_entry.relative_path != marker::MARKER_FILE_NAME
        || !current_after
            && !legacy_git_sync_after
            && !previous_after
            && !earliest_after
            && !file_tabs_after
            && !same_value_sentinel
        || earliest_after && marker_entry.before_sha256.is_some()
    {
        return false;
    }
    if journal.files[..journal.files.len() - 1]
        .iter()
        .any(|entry| entry.relative_path == marker::MARKER_FILE_NAME)
    {
        return false;
    }
    journal
        .sqlite
        .as_ref()
        .is_none_or(|entry| sqlite::validate_journal(entry).is_ok())
}

/// 限定迁移目标到受控配置、Agent/workspace 和 vault 元数据，避免通用事务触碰任意秘密路径。
pub(super) fn is_managed_path(path: &str) -> bool {
    if path.contains('\\')
        || path.starts_with('/')
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return false;
    }
    if path == "settings.toml"
        || path == "hosts/groups.toml"
        || path == "secrets/vault.toml"
        || path == "secrets/vault-key.toml"
        || path == "kerminal-config.md"
        || path == "window-state.json"
        || path == "workspace/session.json"
        || path == "data/port-forwards/definitions.json"
        || path == "data/port-forwards/sessions.json"
        || path == "sync/legacy-git-notice.json"
        || path == marker::MARKER_FILE_NAME
    {
        return true;
    }
    let parts = path.split('/').collect::<Vec<_>>();
    match parts.as_slice() {
        [directory, file]
            if matches!(*directory, "profiles" | "hosts" | "snippets" | "workflows") =>
        {
            file.ends_with(".toml") && *file != ".toml" && *file != "groups.toml"
        }
        ["agents", "sessions", id, file] if !id.is_empty() => {
            matches!(*file, "session.toml" | "provider.toml")
        }
        ["agents", "sessions", id, "context", file] if !id.is_empty() => matches!(
            *file,
            "mcp-endpoint.json" | "target-binding.json" | "terminal-snapshot.json"
        ),
        _ => false,
    }
}

/// 将原始 planner DTO 转为仅含路径与摘要的 journal 项。
pub(super) fn file_entry(edit: &FileEdit) -> FileJournalEntry {
    FileJournalEntry {
        relative_path: edit.relative_path.to_string_lossy().replace('\\', "/"),
        before_sha256: edit.before.as_deref().map(sha256),
        after_sha256: sha256(&edit.after),
    }
}

/// 对完整文件字节生成稳定的小写 SHA-256，用于提交和恢复时比较实际状态。
pub(super) fn sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 以独占方式创建 journal、staging 或备份文件，并同步其内容后才返回。
///
/// 受信根必须由调用方传入：链接检查只覆盖根以下分量，根之上的系统路径
/// （如 macOS 的 `/var` 指向 `/private/var`）不归应用控制，逐级检查会误伤所有迁移写入。
pub(super) fn write_new_file(root: &Path, path: &Path, bytes: &[u8]) -> AppResult<()> {
    ensure_parent_directories(root, path)?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    crate::vault::profile_migration::private_creation_mode(&mut options);
    let mut file = options
        .open(path)
        .map_err(|source| io_error("创建迁移文件失败", source))?;
    crate::vault::profile_migration::secure_new_file(path)
        .map_err(|source| AppError::infrastructure_with_source("保护迁移文件失败", source))?;
    file.write_all(bytes)
        .map_err(|source| io_error("写入迁移文件失败", source))?;
    file.sync_all()
        .map_err(|source| io_error("同步迁移文件失败", source))
}

/// 逐层拒绝链接和非目录项，避免 staging/backup 路径穿过用户控制的重解析点。
pub(super) fn ensure_directory(root: &Path, directory: &Path) -> AppResult<()> {
    let relative = directory
        .strip_prefix(root)
        .map_err(|_| AppError::conflict("迁移目录越过数据根"))?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(part) = component else {
            return Err(AppError::conflict("迁移目录路径无效"));
        };
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if !metadata.file_type().is_symlink() && metadata.is_dir() => {}
            Ok(_) => return Err(AppError::conflict("迁移目录包含链接或非目录项")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&current).map_err(|source| io_error("创建迁移目录失败", source))?;
            }
            Err(source) => return Err(io_error("检查迁移目录失败", source)),
        }
    }
    Ok(())
}

/// 从受信根开始创建父目录链，只拒绝根以下的链接，避免 staging 被重定向到数据根之外。
///
/// 根之上的系统路径可能天然包含链接（macOS 的 `/var` 即指向 `/private/var`），
/// 这些分量在应用权限之外且不会把写入引出数据根，因此不再逐级检查；
/// 根以下的分量仍必须是真实目录，否则链接目标可能落在数据根之外，必须拒绝。
fn ensure_parent_directories(root: &Path, file: &Path) -> AppResult<()> {
    let parent = file
        .parent()
        .ok_or_else(|| AppError::invalid("迁移文件没有父目录"))?;
    let relative = parent
        .strip_prefix(root)
        .map_err(|_| AppError::conflict("迁移文件越过数据根"))?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(part) = component else {
            return Err(AppError::conflict("迁移文件父目录路径无效"));
        };
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if !metadata.file_type().is_symlink() && metadata.is_dir() => {}
            Ok(_) => return Err(AppError::conflict("迁移文件父目录包含链接或非目录项")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&current).map_err(|source| io_error("创建迁移目录失败", source))?;
            }
            Err(source) => return Err(io_error("检查迁移目录失败", source)),
        }
    }
    Ok(())
}

/// 仅删除本次 CreateNew 产生且原子提交明确未发生的 journal staging 文件。
fn remove_owned_stage(stage: &Path) {
    match fs::symlink_metadata(stage) {
        Ok(metadata) if !metadata.file_type().is_symlink() && metadata.is_file() => {
            let _ = fs::remove_file(stage);
        }
        _ => {}
    }
}

/// 比较完整的规范 journal 值，便于处理原子提交后目录同步失败的未知结果。
fn same_journal(left: &MigrationJournal, right: &MigrationJournal) -> bool {
    serde_json::to_vec(left).ok() == serde_json::to_vec(right).ok()
}

/// 摘要必须是 64 位小写十六进制；拒绝短摘要和路径注入载荷。
fn valid_hash(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

/// 保留底层 I/O source 供诊断，同时不在公开错误里带出用户路径。
fn io_error(context: &'static str, source: io::Error) -> AppError {
    AppError::infrastructure_with_source(context, source)
}

#[cfg(test)]
#[path = "../../tests/support/data_migration_journal_unit.rs"]
mod tests;
