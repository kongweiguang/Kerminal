//! Agent workspace 持久化事务 journal、崩溃前滚恢复与未发布首次创建预留回收。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    fs as sync_fs,
    path::{Path, PathBuf},
};

use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    agents::{AgentResumeCheckpointPhase, AgentWorkspaceRevision},
};
use kerminal_domain::identity::AgentSessionId;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::storage::{AtomicCommitError, CommitMode, commit_staged_file};

use super::{
    AgentWorkspaceFileKind, JOURNAL_FILE, JOURNAL_SCHEMA_VERSION, RESUME_CHECKPOINT_FILE,
    checkpoint::{AgentResumeCheckpointFile, checkpoint_revision},
    documents::{parse_workspace_file_kind, relative_workspace_file_path_string},
    fs_helpers::{
        ensure_existing_parent_sync, ensure_parent_sync, io_error, io_error_with_context,
        journal_stage_path, read_optional_file, relative_to_session, revision_for_bytes,
        sha256_hex, sha256_revision, stage_path_for, sync_committed_file, sync_directory,
        valid_sha256, validate_normal_relative_path, write_new_synced_file,
    },
};

/// 持久化 journal 只存固定路径与哈希，不重复写入包含 launch env 的文档正文。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct WorkspaceTransactionJournal {
    pub(super) schema_version: u32,
    pub(super) agent_session_id: AgentSessionId,
    pub(super) phase: WorkspaceTransactionPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) resume_attempt_id: Option<Uuid>,
    pub(super) entries: Vec<WorkspaceTransactionEntry>,
}

/// Preparing 只允许清理其登记的 staging；Prepared 才能按 CAS 顺序前滚目标文件。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum WorkspaceTransactionPhase {
    Preparing,
    Prepared,
}

/// 每项 journal 绑定固定文档类型、兄弟 staging 路径及提交前后的原始字节哈希。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct WorkspaceTransactionEntry {
    pub(super) kind: String,
    pub(super) target: String,
    pub(super) staging: String,
    pub(super) before_sha256: Option<String>,
    pub(super) after_sha256: String,
}

/// 发布失败时只用持锁回读判定首次创建未提交，不能依据 Win32 错误码推定结果。
///
/// @author kongweiguang
pub(super) fn publish_prepared_journal(
    root: &Path,
    session_root: &Path,
    id: &AgentSessionId,
    journal: &WorkspaceTransactionJournal,
    commit: impl FnOnce(&Path, &Path, CommitMode) -> Result<(), AtomicCommitError>,
) -> AppResult<()> {
    match write_journal_with_commit(session_root, journal, CommitMode::ReplaceExisting, commit) {
        Err(error) if error.public_code() == PublicErrorCode::OutcomeUnknown => {
            match discard_unpublished_creation(root, session_root, id, Some(journal)) {
                Ok(true) => Err(AppError::infrastructure_with_source(
                    "Agent creation did not commit; its workspace reservation was released",
                    error,
                )),
                Ok(false) => Err(error),
                Err(recovery_error) => Err(error.with_source(recovery_error)),
            }
        }
        result => result,
    }
}

/// 识别首次创建的私有事务形状，避免把历史更新或 resume 误判为可回收预留。
///
/// @author kongweiguang
fn is_initial_creation(journal: &WorkspaceTransactionJournal) -> bool {
    journal.phase == WorkspaceTransactionPhase::Prepared
        && journal.resume_attempt_id.is_none()
        && journal
            .entries
            .iter()
            .all(|entry| entry.before_sha256.is_none())
        && journal.entries.iter().any(|entry| entry.kind == "session")
        && journal.entries.iter().any(|entry| entry.kind == "provider")
}

/// 仅在 Prepared 没有发布、所有目标仍缺失且目录只含本次记录的材料时回收预留。
/// 同时兼容旧读路径先清掉 Preparing 及文档 staging 后只剩 Prepared 暂存的现场。
///
/// @author kongweiguang
pub(super) fn discard_unpublished_creation(
    root: &Path,
    session_root: &Path,
    id: &AgentSessionId,
    expected: Option<&WorkspaceTransactionJournal>,
) -> AppResult<bool> {
    if expected.is_some_and(|journal| !is_initial_creation(journal)) {
        return Ok(false);
    }
    match sync_fs::symlink_metadata(session_root.join("session.toml")) {
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(error)),
    }
    // 只接受创建入口生成的 UUID，历史 opaque ID 继续走普通损坏校验。
    if !Uuid::parse_str(id.as_str()).is_ok_and(|uuid| uuid.to_string() == id.as_str()) {
        return Ok(false);
    }

    let journal_path = session_root.join(JOURNAL_FILE);
    let mut owned_paths = HashSet::new();
    let active = if let Some(bytes) = read_optional_file(root, session_root, &journal_path)? {
        let Ok(mut active) = serde_json::from_slice::<WorkspaceTransactionJournal>(&bytes) else {
            return Ok(false);
        };
        if active.phase != WorkspaceTransactionPhase::Preparing {
            return Ok(false);
        }
        active.phase = WorkspaceTransactionPhase::Prepared;
        owned_paths.insert(journal_path);
        Some(active)
    } else {
        None
    };
    let journal = if let Some(journal_stage) = find_unpublished_journal_stage(session_root)? {
        let Some(bytes) = read_optional_file(root, session_root, &journal_stage)? else {
            return Ok(false);
        };
        let Ok(staged) = serde_json::from_slice::<WorkspaceTransactionJournal>(&bytes) else {
            return Ok(false);
        };
        if staged.phase != WorkspaceTransactionPhase::Prepared
            || active.as_ref().is_some_and(|active| *active != staged)
        {
            return Ok(false);
        }
        owned_paths.insert(journal_stage);
        staged
    } else if let Some(active) = active {
        // 进程可能在写 Prepared 暂存之前退出，活 Preparing 同样禁止提交任何目标。
        active
    } else {
        return Ok(false);
    };
    if !is_initial_creation(&journal)
        || validate_journal(&journal, session_root, id).is_err()
        || expected.is_some_and(|expected| *expected != journal)
    {
        return Ok(false);
    }

    let mut owned_dirs = HashSet::new();
    for entry in &journal.entries {
        let (_, target, stage) = validated_entry_paths_with_target(session_root, entry)?;
        if read_optional_file(root, session_root, &target)?.is_some()
            || read_optional_file(root, session_root, &stage)?
                .is_some_and(|bytes| sha256_hex(&bytes) != entry.after_sha256)
        {
            return Ok(false);
        }
        for parent in stage
            .ancestors()
            .skip(1)
            .take_while(|path| *path != session_root)
        {
            owned_dirs.insert(parent.to_path_buf());
        }
        owned_paths.insert(stage);
    }
    if !contains_only_creation_paths(session_root, &owned_paths, &owned_dirs)? {
        return Ok(false);
    }

    // 在删除任何证据前原子移出列表目录；中途失败仍保留可诊断材料，且不能覆盖其他目录。
    // temp 属于配置同步保护范围，删除受阻时私有暂存也不会进入 Git。
    let archive = root
        .join("temp")
        .join(format!(".aborted-agent-creation-{}", Uuid::new_v4()));
    ensure_parent_sync(root, root, &archive)?;
    commit_staged_file(session_root, &archive, CommitMode::MoveNoReplace).map_err(|error| {
        AppError::outcome_unknown_with_source(
            "Agent creation reservation cleanup is pending",
            error,
        )
    })?;
    remove_archived_creation(root, session_root, &archive, owned_paths, owned_dirs)?;
    sync_directory(archive.parent().unwrap_or(root)).map_err(|error| {
        AppError::outcome_unknown_with_source(
            "Agent creation staging cleanup durability is unknown",
            error,
        )
    })?;
    Ok(true)
}

/// 逐项移除登记的材料，避免并发写入的未登记文件随隔离目录一起删除。
///
/// @author kongweiguang
fn remove_archived_creation(
    root: &Path,
    session_root: &Path,
    archive: &Path,
    owned_paths: HashSet<PathBuf>,
    owned_dirs: HashSet<PathBuf>,
) -> AppResult<()> {
    let archived_path = |path: &Path| {
        path.strip_prefix(session_root)
            .map(|relative| archive.join(relative))
            .map_err(|_| AppError::invalid("Agent creation staging path escaped its reservation"))
    };
    let pending = |error| {
        AppError::outcome_unknown_with_source("Agent creation staging cleanup is pending", error)
    };
    for path in owned_paths {
        let path = archived_path(&path)?;
        if ensure_existing_parent_sync(root, archive, &path)? {
            remove_prepared_stage(&path).map_err(pending)?;
        }
    }
    let mut directories: Vec<_> = owned_dirs.into_iter().collect();
    directories.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    for directory in directories {
        match sync_fs::remove_dir(archived_path(&directory)?) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(pending(error)),
        }
    }
    sync_fs::remove_dir(archive).map_err(pending)
}

/// 仅接受唯一且由 journal 写入器格式化的暂存名，避免多笔事务之间借用证据。
///
/// @author kongweiguang
fn find_unpublished_journal_stage(session_root: &Path) -> AppResult<Option<PathBuf>> {
    let mut stage = None;
    for entry in sync_fs::read_dir(session_root).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        let name = entry.file_name();
        let Some(candidate) = name.to_str().and_then(|name| {
            name.strip_prefix(JOURNAL_FILE)?
                .strip_prefix('.')?
                .strip_suffix(".agent-stage")
        }) else {
            continue;
        };
        let Ok(nonce) = Uuid::parse_str(candidate) else {
            continue;
        };
        if journal_stage_path(session_root, &nonce) != entry.path() || stage.is_some() {
            return Ok(None);
        }
        stage = Some(entry.path());
    }
    Ok(stage)
}

/// 清理前枚举实际目录，避免把未登记的文件、目录或链接当作本次创建的副产物。
///
/// @author kongweiguang
fn contains_only_creation_paths(
    directory: &Path,
    owned_files: &HashSet<PathBuf>,
    owned_dirs: &HashSet<PathBuf>,
) -> AppResult<bool> {
    for entry in sync_fs::read_dir(directory).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        let kind = entry.file_type().map_err(io_error)?;
        let path = entry.path();
        if kind.is_file() && owned_files.contains(&path) {
            continue;
        }
        if kind.is_dir()
            && owned_dirs.contains(&path)
            && contains_only_creation_paths(&path, owned_files, owned_dirs)?
        {
            continue;
        }
        return Ok(false);
    }
    Ok(true)
}

/// 在锁内幂等恢复一个 session journal；第三方内容不匹配时保留 journal 与 staging。
///
/// @author kongweiguang
pub(super) fn recover_workspace_transaction(
    root: &Path,
    session_root: &Path,
    id: &AgentSessionId,
) -> AppResult<()> {
    let journal_path = session_root.join(JOURNAL_FILE);
    let metadata = match sync_fs::symlink_metadata(&journal_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(io_error_with_context(
                "Agent transaction journal read failed",
                error,
            ));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(AppError::configuration_corrupt(
            "Agent workspace transaction journal",
        ));
    }
    let bytes = sync_fs::read(&journal_path)
        .map_err(|error| io_error_with_context("Agent transaction journal read failed", error))?;
    let journal =
        serde_json::from_slice::<WorkspaceTransactionJournal>(&bytes).map_err(|error| {
            AppError::configuration_corrupt("Agent workspace transaction journal")
                .with_source(error)
        })?;
    validate_journal(&journal, session_root, id)?;

    if journal.phase == WorkspaceTransactionPhase::Prepared && journal.resume_attempt_id.is_some() {
        validate_resume_checkpoint_journal_intent(root, session_root, id, &journal)?;
    }

    if journal.phase == WorkspaceTransactionPhase::Preparing {
        for entry in &journal.entries {
            let (_, stage) = validated_entry_paths(session_root, entry)?;
            remove_prepared_stage(&stage).map_err(|error| {
                AppError::outcome_unknown_with_source(
                    "Agent workspace preparing recovery cleanup is pending",
                    error,
                )
            })?;
        }
        remove_journal(session_root, &journal_path)?;
        return Ok(());
    }

    for entry in &journal.entries {
        let (kind, target, stage) = validated_entry_paths_with_target(session_root, entry)?;
        let current = read_optional_file(root, session_root, &target)?;
        let current_revision = current
            .as_deref()
            .map(sha256_revision)
            .unwrap_or(AgentWorkspaceRevision::Missing);
        let before_revision = entry
            .before_sha256
            .as_deref()
            .map(|hash| AgentWorkspaceRevision::Sha256(hash.to_owned()))
            .unwrap_or(AgentWorkspaceRevision::Missing);
        let after_revision = AgentWorkspaceRevision::Sha256(entry.after_sha256.clone());

        if kind == AgentWorkspaceFileKind::ResumeCheckpoint {
            validate_resume_checkpoint_journal_entry(
                root,
                session_root,
                id,
                &journal,
                entry,
                current.as_deref(),
            )?;
        }

        if current_revision == after_revision {
            verify_staging_after_hash(root, session_root, &stage, &entry.after_sha256)?;
            sync_committed_file(&target)?;
            continue;
        }
        if current_revision != before_revision {
            return Err(AppError::conflict(
                "Agent workspace transaction conflicts with an external document edit; recovery files were retained",
            ));
        }

        let staged = read_optional_file(root, session_root, &stage)?.ok_or_else(|| {
            AppError::outcome_unknown(
                "Agent workspace transaction is pending but a staged document is missing",
            )
        })?;
        if sha256_hex(&staged) != entry.after_sha256 {
            return Err(AppError::configuration_corrupt(
                "Agent workspace transaction staging file",
            ));
        }
        let mode = if entry.before_sha256.is_some() {
            CommitMode::ReplaceExisting
        } else {
            CommitMode::CreateNew
        };
        if let Err(error) = commit_staged_file(&stage, &target, mode) {
            return Err(AppError::outcome_unknown_with_source(
                "Agent workspace transaction commit is unresolved; recovery files were retained",
                error,
            ));
        }
        let committed = read_optional_file(root, session_root, &target)?
            .is_some_and(|bytes| sha256_hex(&bytes) == entry.after_sha256);
        if !committed {
            return Err(AppError::outcome_unknown(
                "Agent workspace transaction commit requires recovery",
            ));
        }
    }

    for entry in &journal.entries {
        let (_, stage) = validated_entry_paths(session_root, entry)?;
        remove_stage_if_matching(root, session_root, &stage, &entry.after_sha256)?;
    }
    remove_journal(session_root, &journal_path)?;
    Ok(())
}

/// 写入或替换 journal 时也用固定兄弟 staging，提交未知时绝不继续改用户文档。
pub(super) fn write_journal(
    session_root: &Path,
    journal: &WorkspaceTransactionJournal,
    mode: CommitMode,
) -> AppResult<()> {
    write_journal_with_commit(session_root, journal, mode, commit_staged_file)
}

/// 保持失败路径与真实临时文件一致，使测试能在原子发布边界注入未知结果。
///
/// @author kongweiguang
fn write_journal_with_commit(
    session_root: &Path,
    journal: &WorkspaceTransactionJournal,
    mode: CommitMode,
    commit: impl FnOnce(&Path, &Path, CommitMode) -> Result<(), AtomicCommitError>,
) -> AppResult<()> {
    let bytes = serde_json::to_vec(journal).map_err(|error| {
        AppError::infrastructure_with_source(
            "Agent transaction journal serialization failed",
            error,
        )
    })?;
    let stage = journal_stage_path(session_root, &Uuid::new_v4());
    write_new_synced_file(&stage, &bytes).map_err(|error| {
        io_error_with_context("Agent transaction journal staging failed", error)
    })?;
    match commit(&stage, &session_root.join(JOURNAL_FILE), mode) {
        Ok(()) => Ok(()),
        Err(error @ AtomicCommitError::CommitUnknown(_)) => {
            Err(AppError::outcome_unknown_with_source(
                "Agent transaction journal durability is unknown; no further document commit was started",
                error,
            ))
        }
        Err(AtomicCommitError::NotCommitted(error)) => {
            if let Err(cleanup) = remove_prepared_stage(&stage) {
                return Err(AppError::infrastructure_with_source(
                    "Agent transaction journal staging cleanup failed",
                    cleanup,
                ));
            }
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                Err(AppError::conflict(
                    "Agent workspace transaction journal already exists",
                ))
            } else {
                Err(io_error_with_context(
                    "Agent transaction journal commit failed",
                    error,
                ))
            }
        }
    }
}

/// 校验 journal schema、会话归属、固定 document kind 与哈希格式后才允许恢复文件。
///
/// @author kongweiguang
pub(super) fn validate_journal(
    journal: &WorkspaceTransactionJournal,
    session_root: &Path,
    id: &AgentSessionId,
) -> AppResult<()> {
    if journal.schema_version != JOURNAL_SCHEMA_VERSION
        || journal.agent_session_id != *id
        || journal.entries.is_empty()
    {
        return Err(AppError::configuration_corrupt(
            "Agent workspace transaction journal",
        ));
    }
    let mut kinds = HashSet::with_capacity(journal.entries.len());
    for entry in &journal.entries {
        let kind = parse_workspace_file_kind(&entry.kind).ok_or_else(|| {
            AppError::configuration_corrupt("Agent workspace transaction journal")
        })?;
        if !kinds.insert(kind)
            || entry.target != relative_workspace_file_path_string(kind)
            || !valid_sha256(&entry.after_sha256)
            || entry
                .before_sha256
                .as_deref()
                .is_some_and(|hash| !valid_sha256(hash))
        {
            return Err(AppError::configuration_corrupt(
                "Agent workspace transaction journal",
            ));
        }
        let _ = validated_entry_paths(session_root, entry)?;
    }
    let has_checkpoint = journal
        .entries
        .iter()
        .any(|entry| entry.kind == "resume_checkpoint");
    match journal.resume_attempt_id {
        Some(_) => {
            if journal.entries.len() != 3
                || journal.entries[0].kind != "session"
                || journal.entries[1].kind != "provider"
                || journal.entries[2].kind != "resume_checkpoint"
            {
                return Err(AppError::configuration_corrupt(
                    "Agent workspace transaction journal",
                ));
            }
        }
        None if has_checkpoint => {
            return Err(AppError::configuration_corrupt(
                "Agent workspace transaction journal",
            ));
        }
        None => {}
    }
    Ok(())
}

/// 校验 resume journal 的 intended hashes 与三份 after bytes 精确一致，防止前滚重构后的参数覆盖外部写入。
///
/// @author kongweiguang
fn validate_resume_checkpoint_journal_intent(
    root: &Path,
    session_root: &Path,
    id: &AgentSessionId,
    journal: &WorkspaceTransactionJournal,
) -> AppResult<()> {
    let attempt_id = journal
        .resume_attempt_id
        .ok_or_else(|| AppError::configuration_corrupt("Agent workspace transaction journal"))?;
    let session_bytes = read_entry_after_bytes(root, session_root, &journal.entries[0])?;
    let provider_bytes = read_entry_after_bytes(root, session_root, &journal.entries[1])?;
    let checkpoint_bytes = read_entry_after_bytes(root, session_root, &journal.entries[2])?;
    let checkpoint_file = serde_json::from_slice::<AgentResumeCheckpointFile>(&checkpoint_bytes)
        .map_err(|error| {
            AppError::configuration_corrupt("Agent resume checkpoint").with_source(error)
        })?;
    let checkpoint = checkpoint_file.to_checkpoint(id)?;
    if checkpoint.attempt_id != attempt_id
        || checkpoint.phase != AgentResumeCheckpointPhase::Committed
        || checkpoint.intended_session_revision != revision_for_bytes(&session_bytes)
        || checkpoint.intended_provider_revision != revision_for_bytes(&provider_bytes)
        || checkpoint.base_session_revision
            != checkpoint_revision(journal.entries[0].before_sha256.as_deref())?
        || checkpoint.base_provider_revision
            != checkpoint_revision(journal.entries[1].before_sha256.as_deref())?
    {
        return Err(AppError::configuration_corrupt(
            "Agent resume checkpoint transaction intent",
        ));
    }
    Ok(())
}

/// 从已提交目标或登记 staging 取出 after bytes；缺失时结果未知，不把它推断为已清理。
///
/// @author kongweiguang
fn read_entry_after_bytes(
    root: &Path,
    session_root: &Path,
    entry: &WorkspaceTransactionEntry,
) -> AppResult<Vec<u8>> {
    let (_, target, stage) = validated_entry_paths_with_target(session_root, entry)?;
    if let Some(bytes) = read_optional_file(root, session_root, &target)?
        && sha256_hex(&bytes) == entry.after_sha256
    {
        return Ok(bytes);
    }
    if let Some(bytes) = read_optional_file(root, session_root, &stage)?
        && sha256_hex(&bytes) == entry.after_sha256
    {
        return Ok(bytes);
    }
    Err(AppError::outcome_unknown(
        "Agent workspace transaction after data is missing or changed",
    ))
}

/// Journal 恢复前核验 checkpoint stage/target 仍属于同 attempt 的 Committed marker。
///
/// @author kongweiguang
fn validate_resume_checkpoint_journal_entry(
    root: &Path,
    session_root: &Path,
    id: &AgentSessionId,
    journal: &WorkspaceTransactionJournal,
    entry: &WorkspaceTransactionEntry,
    current: Option<&[u8]>,
) -> AppResult<()> {
    let attempt_id = journal
        .resume_attempt_id
        .ok_or_else(|| AppError::configuration_corrupt("Agent workspace transaction journal"))?;
    let (_, target, stage) = validated_entry_paths_with_target(session_root, entry)?;
    let current_revision = current
        .map(sha256_revision)
        .unwrap_or(AgentWorkspaceRevision::Missing);
    let after_revision = AgentWorkspaceRevision::Sha256(entry.after_sha256.clone());
    let bytes = if current_revision == after_revision {
        current.map(ToOwned::to_owned).ok_or_else(|| {
            AppError::outcome_unknown("Agent resume checkpoint target cannot be read back")
        })?
    } else {
        read_optional_file(root, session_root, &stage)?.ok_or_else(|| {
            AppError::outcome_unknown(
                "Agent resume checkpoint staging is missing; recovery is unresolved",
            )
        })?
    };
    if sha256_hex(&bytes) != entry.after_sha256 {
        return Err(AppError::configuration_corrupt(
            "Agent resume checkpoint transaction staging",
        ));
    }
    let file = serde_json::from_slice::<AgentResumeCheckpointFile>(&bytes).map_err(|error| {
        AppError::configuration_corrupt("Agent resume checkpoint").with_source(error)
    })?;
    let checkpoint = file.to_checkpoint(id)?;
    if checkpoint.attempt_id != attempt_id
        || checkpoint.phase != AgentResumeCheckpointPhase::Committed
        || target != session_root.join(RESUME_CHECKPOINT_FILE)
    {
        return Err(AppError::configuration_corrupt(
            "Agent resume checkpoint transaction identity",
        ));
    }
    Ok(())
}

/// 将 journal entry 的相对 target/staging 解析回受限 session 目录内的固定路径。
///
/// @author kongweiguang
fn validated_entry_paths(
    session_root: &Path,
    entry: &WorkspaceTransactionEntry,
) -> AppResult<(AgentWorkspaceFileKind, PathBuf)> {
    let (kind, _, stage) = validated_entry_paths_with_target(session_root, entry)?;
    Ok((kind, stage))
}

/// 只接受 `kind` 白名单对应目标和 UUID 命名的同目录 staging，不解释任意 journal 路径。
///
/// @author kongweiguang
fn validated_entry_paths_with_target(
    session_root: &Path,
    entry: &WorkspaceTransactionEntry,
) -> AppResult<(AgentWorkspaceFileKind, PathBuf, PathBuf)> {
    let kind = parse_workspace_file_kind(&entry.kind)
        .ok_or_else(|| AppError::configuration_corrupt("Agent workspace transaction journal"))?;
    let target_relative = PathBuf::from(relative_workspace_file_path_string(kind));
    if entry.target != relative_workspace_file_path_string(kind) {
        return Err(AppError::configuration_corrupt(
            "Agent workspace transaction journal",
        ));
    }
    let staging_relative = PathBuf::from(&entry.staging);
    validate_normal_relative_path(&staging_relative)?;
    let target = session_root.join(&target_relative);
    let staging = session_root.join(&staging_relative);
    let target_name = target
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| AppError::configuration_corrupt("Agent workspace transaction journal"))?;
    let staging_name = staging
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| AppError::configuration_corrupt("Agent workspace transaction journal"))?;
    let prefix = format!("{target_name}.");
    let nonce = staging_name
        .strip_prefix(&prefix)
        .and_then(|name| name.strip_suffix(".agent-stage"))
        .and_then(|nonce| Uuid::parse_str(nonce).ok())
        .ok_or_else(|| AppError::configuration_corrupt("Agent workspace transaction journal"))?;
    if staging_relative.parent() != target_relative.parent()
        || relative_to_session(session_root, &stage_path_for(&target, &nonce)?)? != entry.staging
    {
        return Err(AppError::configuration_corrupt(
            "Agent workspace transaction journal",
        ));
    }
    Ok((kind, target, staging))
}

/// 只在完整提交后的 Prepared journal 中清理生成的 staging 文件。
fn verify_staging_after_hash(
    root: &Path,
    session_root: &Path,
    stage: &Path,
    expected_hash: &str,
) -> AppResult<()> {
    if let Some(bytes) = read_optional_file(root, session_root, stage)?
        && sha256_hex(&bytes) != expected_hash
    {
        return Err(AppError::conflict(
            "Agent workspace recovery staging file was externally changed",
        ));
    }
    Ok(())
}

/// 删除已提交 transaction 的残留 staging 前再次验证正文哈希，外部文件不会被误删。
pub(super) fn remove_stage_if_matching(
    root: &Path,
    session_root: &Path,
    stage: &Path,
    expected_hash: &str,
) -> AppResult<()> {
    let Some(bytes) = read_optional_file(root, session_root, stage)? else {
        return Ok(());
    };
    if sha256_hex(&bytes) != expected_hash {
        return Err(AppError::conflict(
            "Agent workspace recovery staging file was externally changed",
        ));
    }
    remove_prepared_stage(stage).map_err(|error| {
        AppError::outcome_unknown_with_source("Agent workspace recovery cleanup is pending", error)
    })
}

/// 清除 Preparing 阶段登记的部分 staging；目标文档尚未触碰，异常时保留 journal 重试恢复。
pub(super) fn remove_prepared_stage(stage: &Path) -> std::io::Result<()> {
    match sync_fs::symlink_metadata(stage) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "agent stage path is not a regular file",
            ))
        }
        Ok(_) => {
            sync_fs::remove_file(stage)?;
            if let Some(parent) = stage.parent() {
                sync_directory(parent)?;
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// 删除固定 journal 并同步 session 目录；失败时调用方保留恢复态或返回未知结果。
pub(super) fn remove_journal(session_root: &Path, journal_path: &Path) -> AppResult<()> {
    sync_fs::remove_file(journal_path).map_err(|error| {
        AppError::outcome_unknown_with_source("Agent transaction cleanup is pending", error)
    })?;
    sync_directory(session_root).map_err(|error| {
        AppError::outcome_unknown_with_source(
            "Agent transaction journal removal result is unknown",
            error,
        )
    })
}
