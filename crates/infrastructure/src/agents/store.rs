//! Agent 会话文件存储与可恢复的受限文档提交。
//!
//! @author kongweiguang

#[cfg(test)]
use std::fs::OpenOptions;
use std::{
    collections::HashSet,
    fs as sync_fs,
    path::{Component, Path, PathBuf},
};

use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    agents::{
        AgentProviderSessionSnapshot, AgentProviderSessionStatus, AgentResumeCheckpoint,
        AgentResumeCheckpointPhase, AgentResumeCheckpointSnapshot, AgentWorkspaceDocumentKind,
        AgentWorkspaceRevision, AgentWorkspaceWriteReceipt, CommitAgentResumeCheckpointRequest,
        PrepareAgentResumeCheckpointRequest,
    },
};
use kerminal_domain::{agents::AgentSession, identity::AgentSessionId};
use tokio::fs;
use uuid::Uuid;

use crate::storage::{AtomicCommitError, CommitMode, StorageCoordinator, commit_staged_file};

mod checkpoint;
#[cfg(test)]
use checkpoint::AgentResumeCheckpointFilePhase;
use checkpoint::{
    AgentResumeCheckpointFile, checkpoint_revision, decode_resume_checkpoint_snapshot,
    encode_resume_checkpoint_file, read_resume_checkpoint_snapshot,
};
mod documents;
use documents::{
    AgentSessionFile, classify_provider_session, ensure_session_id,
    normalize_and_validate_agent_documents, parse_agent_session_file, parse_workspace_file_kind,
    validate_document_path, validate_workspace_file_path, workspace_file_kind_id,
};
#[cfg(test)]
use documents::{document_kind_id, relative_document_path_string};
pub(super) use documents::{
    encode_agent_provider_document, encode_agent_session_document, relative_document_path,
};
mod fs_helpers;
#[cfg(test)]
use fs_helpers::journal_stage_path;
use fs_helpers::{
    classify_metadata_error, classify_missing_session_directory, ensure_existing_session_directory,
    ensure_parent_sync, io_error, io_error_with_context, join_error, read_optional_file,
    read_required_file, relative_to_session, revision_for_bytes, sha256_hex, sha256_revision,
    stage_path_for, storage_lock_error, sync_directory, validate_path_id, write_new_synced_file,
};
mod journal;
#[cfg(test)]
use journal::validate_journal;
use journal::{
    WorkspaceTransactionEntry, WorkspaceTransactionJournal, WorkspaceTransactionPhase,
    discard_unpublished_creation, publish_prepared_journal, recover_workspace_transaction,
    remove_prepared_stage, remove_stage_if_matching, write_journal,
};

const SESSION_DIRECTORY: &str = "agents/sessions";
const JOURNAL_FILE: &str = ".agent-workspace-transaction.json";
const JOURNAL_SCHEMA_VERSION: u32 = 1;
const RESUME_CHECKPOINT_FILE: &str = ".agent-resume-checkpoint.json";
const RESUME_CHECKPOINT_SCHEMA_VERSION: u32 = 1;

/// 将一个会话工作区限制在 Kerminal 配置根内。
#[derive(Clone)]
pub(super) struct AgentSessionStore {
    workspace_root: PathBuf,
    sessions_root: PathBuf,
    storage: StorageCoordinator,
}

/// 锁内按真实读取阶段分类单会话结果，避免调用方再用文件存在性反推错误根因。
enum SessionEntryLoad {
    Loaded(Box<(AgentSession, AgentWorkspaceRevision)>),
    EmptyOrUnpublished,
    CorruptMetadata(AppError),
    TemporarilyUnavailable(AppError),
    TransactionProtected(AppError),
}

/// 已校验的固定 kind、目标路径、正文与读取时 CAS 基线。
pub(super) struct AgentWorkspaceFile {
    pub kind: AgentWorkspaceFileKind,
    pub path: PathBuf,
    pub contents: Vec<u8>,
    pub expected_revision: AgentWorkspaceRevision,
}

/// 内部文档类型让恢复 checkpoint 复用受限 journal，而不伪装成用户可编辑的 workspace 文档。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum AgentWorkspaceFileKind {
    Document(AgentWorkspaceDocumentKind),
    ResumeCheckpoint,
}

impl AgentSessionStore {
    /// 把正式配置根绑定到固定 sessions 子目录，避免会话路径由调用方拼接。
    pub(super) fn new(workspace_root: PathBuf) -> Self {
        let storage = StorageCoordinator::new(workspace_root.clone());
        Self::with_storage_coordinator(workspace_root, storage)
    }

    /// 共用应用已装配的用户数据锁，使 Agent journal 与配置、vault 等持久化写入串行。
    pub(super) fn with_storage_coordinator(
        workspace_root: PathBuf,
        storage: StorageCoordinator,
    ) -> Self {
        let sessions_root = workspace_root.join(SESSION_DIRECTORY);
        Self {
            workspace_root,
            sessions_root,
            storage,
        }
    }

    /// 返回配置根的稳定路径表示，供 session 元数据持久化。
    pub(super) fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// 返回经过路径组件校验的会话目录，不接受分隔符或相对路径 ID。
    pub(super) fn session_root(&self, id: &AgentSessionId) -> AppResult<PathBuf> {
        validate_path_id(id)?;
        Ok(self.sessions_root.join(id.as_str()))
    }

    /// 创建全新 session 目录；UUID 碰撞按冲突处理，不复用已有用户内容。
    pub(super) async fn create_session_root(&self, id: &AgentSessionId) -> AppResult<PathBuf> {
        let path = self.session_root(id)?;
        fs::create_dir_all(&self.workspace_root)
            .await
            .map_err(io_error)?;
        let canonical_root = fs::canonicalize(&self.workspace_root)
            .await
            .map_err(io_error)?;
        self.create_contained_parent(&path, &canonical_root).await?;
        fs::create_dir(&path).await.map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                AppError::conflict("Agent session directory already exists")
            } else {
                io_error(error)
            }
        })?;
        Ok(path)
    }

    /// 只回滚本次独占创建的目录；删除前先恢复 journal，恢复冲突时保留全部证据。
    pub(super) async fn remove_created_session_root(&self, id: &AgentSessionId) -> AppResult<()> {
        let store = self.clone();
        let id = id.clone();
        tokio::task::spawn_blocking(move || store.remove_created_session_root_blocking(&id))
            .await
            .map_err(join_error)?
    }

    /// 按路径安全检查读取并恢复一个 session.toml；单会话访问保留所有显式错误。
    pub(super) async fn read_session(
        &self,
        id: &AgentSessionId,
    ) -> AppResult<(AgentSession, AgentWorkspaceRevision)> {
        match self.read_session_entry(id).await? {
            SessionEntryLoad::Loaded(entry) => Ok(*entry),
            SessionEntryLoad::EmptyOrUnpublished => {
                Err(AppError::not_found("Agent session not found"))
            }
            SessionEntryLoad::CorruptMetadata(error)
            | SessionEntryLoad::TemporarilyUnavailable(error)
            | SessionEntryLoad::TransactionProtected(error) => Err(error),
        }
    }

    /// 在同一存储锁内按事务恢复、元数据 I/O 和领域解析的真实阶段分类，不猜测错误原因。
    ///
    /// @author kongweiguang
    async fn read_session_entry(&self, id: &AgentSessionId) -> AppResult<SessionEntryLoad> {
        let store = self.clone();
        let id = id.clone();
        tokio::task::spawn_blocking(move || store.read_session_blocking(&id))
            .await
            .map_err(join_error)?
    }

    /// 读取 provider.toml 及其 session 归属，坏版本分类返回而不自动修复文件。
    pub(super) async fn read_provider_session(
        &self,
        id: &AgentSessionId,
    ) -> AppResult<AgentProviderSessionSnapshot> {
        let store = self.clone();
        let id = id.clone();
        tokio::task::spawn_blocking(move || store.read_provider_session_blocking(&id))
            .await
            .map_err(join_error)?
    }

    /// 在任何 CLI/PTY 创建前原子写入单文件 checkpoint，并在同一存储锁内核对 session/provider 基线。
    ///
    /// @author kongweiguang
    pub(super) async fn prepare_resume_checkpoint(
        &self,
        request: PrepareAgentResumeCheckpointRequest,
    ) -> AppResult<AgentResumeCheckpointSnapshot> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.prepare_resume_checkpoint_blocking(request))
            .await
            .map_err(join_error)?
    }

    /// 按原 attempt typed 意图复用 workspace journal，Committed marker 始终为该事务最后一项。
    ///
    /// @author kongweiguang
    pub(super) async fn commit_resume_checkpoint(
        &self,
        request: CommitAgentResumeCheckpointRequest,
    ) -> AppResult<AgentResumeCheckpointSnapshot> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.commit_resume_checkpoint_blocking(request))
            .await
            .map_err(join_error)?
    }

    /// 在同一锁内先恢复现有 journal，再读取当前受管 checkpoint 与其原始字节 revision。
    ///
    /// @author kongweiguang
    pub(super) async fn read_resume_checkpoint(
        &self,
        id: &AgentSessionId,
    ) -> AppResult<Option<AgentResumeCheckpointSnapshot>> {
        let store = self.clone();
        let id = id.clone();
        tokio::task::spawn_blocking(move || store.read_resume_checkpoint_blocking(&id))
            .await
            .map_err(join_error)?
    }

    /// 只按 snapshot 的 attempt 与原始 checkpoint revision 做 CAS 删除，不自行推断 terminal 是否安全关闭。
    ///
    /// @author kongweiguang
    pub(super) async fn clear_resume_checkpoint(
        &self,
        id: &AgentSessionId,
        expected: AgentResumeCheckpointSnapshot,
    ) -> AppResult<()> {
        let store = self.clone();
        let id = id.clone();
        tokio::task::spawn_blocking(move || store.clear_resume_checkpoint_blocking(&id, &expected))
            .await
            .map_err(join_error)?
    }

    /// 受同一 storage lock 保护地恢复待提交 journal，再读取正文和精确磁盘 revision。
    pub(super) async fn read_document(
        &self,
        id: &AgentSessionId,
        kind: AgentWorkspaceDocumentKind,
        path: PathBuf,
    ) -> AppResult<(Option<String>, AgentWorkspaceRevision)> {
        let store = self.clone();
        let id = id.clone();
        tokio::task::spawn_blocking(move || store.read_document_blocking(&id, kind, &path))
            .await
            .map_err(join_error)?
    }

    /// 枚举已保存会话并逐一执行 schema 恢复校验；明确的空目录、普通元数据损坏和临时 I/O
    /// 只跳过当前会话并记录警告，受保护事务现场仍 fail-closed，绝不吞成普通内容损坏。
    ///
    /// @author kongweiguang
    pub(super) async fn list_sessions(
        &self,
    ) -> AppResult<Vec<(AgentSession, AgentWorkspaceRevision)>> {
        if let Err(error) = self
            .ensure_directory_is_contained(&self.sessions_root)
            .await
        {
            if error.public_code() == kerminal_application::PublicErrorCode::NotFound {
                return Ok(Vec::new());
            }
            return Err(error);
        }
        let mut entries = match fs::read_dir(&self.sessions_root).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(io_error(error)),
        };
        // 先完成枚举，再恢复单个会话，避免目录重命名干扰 Windows 枚举器。
        let mut ids = Vec::new();
        while let Some(entry) = entries.next_entry().await.map_err(io_error)? {
            let entry_type = match entry.file_type().await {
                Ok(entry_type) => entry_type,
                Err(error) => {
                    tracing::warn!(
                        path = %entry.path().display(),
                        error = %error,
                        "跳过无法读取类型的 Agent 会话目录项"
                    );
                    continue;
                }
            };
            if entry_type.is_symlink() {
                tracing::warn!(
                    path = %entry.path().display(),
                    "跳过包含符号链接的 Agent 会话目录项"
                );
                continue;
            }
            if !entry_type.is_dir() {
                continue;
            }
            let Some(raw_id) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Ok(id) = AgentSessionId::parse(&raw_id) else {
                continue;
            };
            if validate_path_id(&id).is_err() {
                continue;
            }
            ids.push(id);
        }
        drop(entries);
        let mut sessions = Vec::new();
        for id in ids {
            match self.read_session_entry(&id).await? {
                SessionEntryLoad::Loaded(entry) => sessions.push(*entry),
                SessionEntryLoad::EmptyOrUnpublished => {
                    tracing::warn!(
                        session_id = %id.as_str(),
                        "跳过没有已发布元数据的空 Agent 会话目录"
                    );
                }
                SessionEntryLoad::CorruptMetadata(error) => {
                    tracing::warn!(
                        session_id = %id.as_str(),
                        error_code = error.public_code().as_str(),
                        message = error.public_message(),
                        "跳过元数据损坏的 Agent 会话"
                    );
                }
                SessionEntryLoad::TemporarilyUnavailable(error) => {
                    tracing::warn!(
                        session_id = %id.as_str(),
                        error_code = error.public_code().as_str(),
                        message = error.public_message(),
                        "暂时跳过无法读取的 Agent 会话"
                    );
                }
                SessionEntryLoad::TransactionProtected(error) => return Err(error),
            }
        }
        sessions.sort_by(|left, right| right.0.updated_at.cmp(&left.0.updated_at));
        Ok(sessions)
    }

    /// 在单一阻塞闭包内加共享锁、恢复旧事务并执行可恢复的 journal 提交。
    pub(super) async fn write_files(
        &self,
        id: AgentSessionId,
        files: Vec<AgentWorkspaceFile>,
    ) -> AppResult<Vec<AgentWorkspaceWriteReceipt>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.write_files_blocking(&id, files))
            .await
            .map_err(join_error)?
    }

    /// 在同一共享锁内先解决待恢复提交，再删除只由本次创建的会话目录。
    fn remove_created_session_root_blocking(&self, id: &AgentSessionId) -> AppResult<()> {
        let Some(root) = self.canonical_root_if_present()? else {
            return Ok(());
        };
        let _lock = self.storage.lock().map_err(storage_lock_error)?;
        let session_root = self.session_root(id)?;
        match sync_fs::symlink_metadata(&session_root) {
            Ok(_) => ensure_existing_session_directory(&root, &session_root)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(io_error_with_context(
                    "Agent session directory inspection failed",
                    error,
                ));
            }
        }
        recover_workspace_transaction(&root, &session_root, id)?;
        sync_fs::remove_dir_all(&session_root)
            .map_err(|error| io_error_with_context("Agent workspace rollback failed", error))?;
        if let Some(parent) = session_root.parent() {
            sync_directory(parent).map_err(|error| {
                AppError::outcome_unknown_with_source(
                    "Agent workspace rollback durability is unresolved",
                    error,
                )
            })?;
        }
        Ok(())
    }

    /// journal 回读、预留回收与 session 读取共享锁；恢复阶段的任何错误都保持事务保护边界。
    ///
    /// @author kongweiguang
    fn read_session_blocking(&self, id: &AgentSessionId) -> AppResult<SessionEntryLoad> {
        let Some(root) = self.canonical_root_if_present()? else {
            return Ok(SessionEntryLoad::EmptyOrUnpublished);
        };
        let _lock = self.storage.lock().map_err(storage_lock_error)?;
        let session_root = self.session_root(id)?;
        match ensure_existing_session_directory(&root, &session_root) {
            Ok(()) => {}
            Err(error) if error.public_code() == PublicErrorCode::NotFound => {
                return Ok(SessionEntryLoad::EmptyOrUnpublished);
            }
            Err(error) => return classify_metadata_error(error),
        }
        match discard_unpublished_creation(&root, &session_root, id, None) {
            Ok(true) => return Ok(SessionEntryLoad::EmptyOrUnpublished),
            Ok(false) => {}
            // 清理尚未移动会话目录时的确定 I/O 失败可稍后重试；未知提交结果仍受保护。
            Err(error)
                if matches!(
                    error.public_code(),
                    PublicErrorCode::Infrastructure | PublicErrorCode::Timeout
                ) =>
            {
                return Ok(SessionEntryLoad::TemporarilyUnavailable(error));
            }
            Err(error) => return Ok(SessionEntryLoad::TransactionProtected(error)),
        }
        if let Err(error) = recover_workspace_transaction(&root, &session_root, id) {
            return Ok(SessionEntryLoad::TransactionProtected(error));
        }

        let metadata_path = session_root.join("session.toml");
        let bytes = match read_required_file(&root, &session_root, &metadata_path) {
            Ok(bytes) => bytes,
            Err(error) if error.public_code() == PublicErrorCode::NotFound => {
                return Ok(classify_missing_session_directory(&session_root));
            }
            Err(error) => return classify_metadata_error(error),
        };
        let revision = revision_for_bytes(&bytes);
        let session = match parse_agent_session_file(&bytes)
            .and_then(|session| ensure_session_id(session, id))
        {
            Ok(session) => session,
            Err(error) => return classify_metadata_error(error),
        };
        Ok(SessionEntryLoad::Loaded(Box::new((session, revision))))
    }

    /// 在同一锁内读取 session 与 provider，确保状态、路径和 revision 指向同一磁盘快照。
    fn read_provider_session_blocking(
        &self,
        id: &AgentSessionId,
    ) -> AppResult<AgentProviderSessionSnapshot> {
        let root = self
            .canonical_root_if_present()?
            .ok_or_else(|| AppError::not_found("Agent session not found"))?;
        let _lock = self.storage.lock().map_err(storage_lock_error)?;
        let session_root = self.session_root(id)?;
        ensure_existing_session_directory(&root, &session_root)?;
        recover_workspace_transaction(&root, &session_root, id)?;

        let session_path = session_root.join("session.toml");
        let session_bytes = read_required_file(&root, &session_root, &session_path)?;
        let session_text = std::str::from_utf8(&session_bytes)
            .map_err(|error| AppError::configuration_corrupt("Agent session").with_source(error))?;
        let session_file = toml::from_str::<AgentSessionFile>(session_text)
            .map_err(|error| AppError::configuration_corrupt("Agent session").with_source(error))?;
        let session = session_file.restore()?;
        if session.agent_session_id != *id {
            return Err(AppError::configuration_corrupt("Agent session"));
        }

        let path = session_root.join("provider.toml");
        let Some(bytes) = read_optional_file(&root, &session_root, &path)? else {
            return Ok(AgentProviderSessionSnapshot {
                status: AgentProviderSessionStatus::Missing,
                revision: AgentWorkspaceRevision::Missing,
                path: path.to_string_lossy().into_owned(),
            });
        };
        let revision = revision_for_bytes(&bytes);
        let status = match std::str::from_utf8(&bytes) {
            Err(_) => AgentProviderSessionStatus::Malformed,
            Ok(text) => classify_provider_session(text, &session.agent_id),
        };
        Ok(AgentProviderSessionSnapshot {
            status,
            revision,
            path: path.to_string_lossy().into_owned(),
        })
    }

    /// 文档快照采用同一锁恢复事务并读取原始内容，避免正文与 CAS revision 来自不同版本。
    fn read_document_blocking(
        &self,
        id: &AgentSessionId,
        kind: AgentWorkspaceDocumentKind,
        path: &Path,
    ) -> AppResult<(Option<String>, AgentWorkspaceRevision)> {
        let Some(root) = self.canonical_root_if_present()? else {
            return Ok((None, AgentWorkspaceRevision::Missing));
        };
        let _lock = self.storage.lock().map_err(storage_lock_error)?;
        let session_root = self.session_root(id)?;
        match sync_fs::symlink_metadata(&session_root) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok((None, AgentWorkspaceRevision::Missing));
            }
            Err(error) => {
                return Err(io_error_with_context(
                    "Agent session directory inspection failed",
                    error,
                ));
            }
        }
        ensure_existing_session_directory(&root, &session_root)?;
        recover_workspace_transaction(&root, &session_root, id)?;
        validate_document_path(&session_root, kind, path)?;
        let Some(bytes) = read_optional_file(&root, &session_root, path)? else {
            return Ok((None, AgentWorkspaceRevision::Missing));
        };
        let revision = revision_for_bytes(&bytes);
        let text = String::from_utf8(bytes).map_err(|error| {
            AppError::configuration_corrupt("Agent document").with_source(error)
        })?;
        Ok((Some(text), revision))
    }

    /// 锁内核对 base revisions 并以 CreateNew 安装短 metadata marker；未知落盘结果不允许启动 CLI。
    ///
    /// @author kongweiguang
    fn prepare_resume_checkpoint_blocking(
        &self,
        request: PrepareAgentResumeCheckpointRequest,
    ) -> AppResult<AgentResumeCheckpointSnapshot> {
        let root = self.canonical_root_for_write()?;
        let _lock = self.storage.lock().map_err(storage_lock_error)?;
        let session_root = self.session_root(&request.agent_session_id)?;
        ensure_existing_session_directory(&root, &session_root)?;
        recover_workspace_transaction(&root, &session_root, &request.agent_session_id)?;

        let session_path = session_root.join("session.toml");
        let session_bytes = read_required_file(&root, &session_root, &session_path)?;
        let session_revision = revision_for_bytes(&session_bytes);
        let provider_path = session_root.join("provider.toml");
        let provider_bytes = read_optional_file(&root, &session_root, &provider_path)?;
        let provider_revision = provider_bytes
            .as_deref()
            .map(revision_for_bytes)
            .unwrap_or(AgentWorkspaceRevision::Missing);
        if session_revision != request.base_session_revision
            || provider_revision != request.base_provider_revision
        {
            return Err(AppError::conflict(
                "Agent resume metadata changed before its checkpoint was prepared",
            ));
        }

        let mut intended = vec![
            AgentWorkspaceFile {
                kind: AgentWorkspaceFileKind::Document(AgentWorkspaceDocumentKind::Session),
                path: session_path,
                contents: encode_agent_session_document(&request.intended_session)?,
                expected_revision: request.base_session_revision.clone(),
            },
            AgentWorkspaceFile {
                kind: AgentWorkspaceFileKind::Document(AgentWorkspaceDocumentKind::Provider),
                path: provider_path,
                contents: encode_agent_provider_document(&request.intended_provider)?,
                expected_revision: request.base_provider_revision.clone(),
            },
        ];
        normalize_and_validate_agent_documents(
            &root,
            &session_root,
            &request.agent_session_id,
            &mut intended,
        )?;
        let intended_session_revision = revision_for_bytes(&intended[0].contents);
        let intended_provider_revision = revision_for_bytes(&intended[1].contents);
        let checkpoint_file = AgentResumeCheckpointFile::from_checkpoint(
            &request.agent_session_id,
            AgentResumeCheckpoint {
                attempt_id: request.attempt_id,
                terminal_session_id: request.terminal_session_id,
                base_session_revision: request.base_session_revision.clone(),
                base_provider_revision: request.base_provider_revision.clone(),
                intended_session_revision,
                intended_provider_revision,
                phase: AgentResumeCheckpointPhase::Prepared,
            },
        )?;
        let checkpoint_bytes = encode_resume_checkpoint_file(&checkpoint_file)?;
        let checkpoint_path = session_root.join(RESUME_CHECKPOINT_FILE);

        if let Some(existing) = read_optional_file(&root, &session_root, &checkpoint_path)? {
            let snapshot = decode_resume_checkpoint_snapshot(&existing, &request.agent_session_id)?;
            if checkpoint_file.matches_snapshot(&snapshot)
                && snapshot.checkpoint.phase == AgentResumeCheckpointPhase::Prepared
            {
                return Ok(snapshot);
            }
            return Err(AppError::conflict(
                "Another Agent resume checkpoint already exists",
            ));
        }

        ensure_parent_sync(&root, &session_root, &checkpoint_path)?;
        let stage = stage_path_for(&checkpoint_path, &request.attempt_id)?;
        if let Some(existing_stage) = read_optional_file(&root, &session_root, &stage)? {
            if existing_stage != checkpoint_bytes {
                return Err(AppError::conflict(
                    "Agent resume checkpoint retry does not match its prepared staging file",
                ));
            }
        } else {
            write_new_synced_file(&stage, &checkpoint_bytes).map_err(|error| {
                io_error_with_context("Agent resume checkpoint staging failed", error)
            })?;
            if let Some(parent) = stage.parent() {
                sync_directory(parent).map_err(|error| {
                    io_error_with_context(
                        "Agent resume checkpoint staging durability failed",
                        error,
                    )
                })?;
            }
        }
        let latest_session =
            read_required_file(&root, &session_root, &session_root.join("session.toml"))?;
        let latest_provider =
            read_optional_file(&root, &session_root, &session_root.join("provider.toml"))?
                .as_deref()
                .map(revision_for_bytes)
                .unwrap_or(AgentWorkspaceRevision::Missing);
        if revision_for_bytes(&latest_session) != request.base_session_revision
            || latest_provider != request.base_provider_revision
        {
            remove_stage_if_matching(&root, &session_root, &stage, &sha256_hex(&checkpoint_bytes))?;
            return Err(AppError::conflict(
                "Agent resume metadata changed before its checkpoint was prepared",
            ));
        }
        match commit_staged_file(&stage, &checkpoint_path, CommitMode::CreateNew) {
            Ok(()) => {}
            Err(error @ AtomicCommitError::CommitUnknown(_)) => {
                return Err(AppError::outcome_unknown_with_source(
                    "Agent resume checkpoint durability is unknown; CLI startup must not continue",
                    error,
                ));
            }
            Err(AtomicCommitError::NotCommitted(error)) => {
                if let Err(cleanup) = remove_prepared_stage(&stage) {
                    return Err(AppError::outcome_unknown_with_source(
                        "Agent resume checkpoint staging cleanup is unresolved",
                        cleanup,
                    ));
                }
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    return Err(AppError::conflict(
                        "Another Agent resume checkpoint already exists",
                    ));
                }
                return Err(io_error_with_context(
                    "Agent resume checkpoint commit failed",
                    error,
                ));
            }
        }
        let committed = read_optional_file(&root, &session_root, &checkpoint_path)
            .map_err(|error| {
                AppError::outcome_unknown_with_source(
                    "Agent resume checkpoint commit requires readback before CLI startup",
                    error,
                )
            })?
            .ok_or_else(|| {
                AppError::outcome_unknown(
                    "Agent resume checkpoint commit requires readback before CLI startup",
                )
            })?;
        if committed != checkpoint_bytes {
            return Err(AppError::outcome_unknown(
                "Agent resume checkpoint differs from its prepared intent",
            ));
        }
        decode_resume_checkpoint_snapshot(&committed, &request.agent_session_id)
    }

    /// 只提交与 durable Prepared attempt 完全匹配的 typed 意图，且在同一锁内 CAS 原始 session/provider。
    ///
    /// @author kongweiguang
    fn commit_resume_checkpoint_blocking(
        &self,
        request: CommitAgentResumeCheckpointRequest,
    ) -> AppResult<AgentResumeCheckpointSnapshot> {
        let root = self.canonical_root_for_write()?;
        let _lock = self.storage.lock().map_err(storage_lock_error)?;
        let session_root = self.session_root(&request.agent_session_id)?;
        ensure_existing_session_directory(&root, &session_root)?;
        recover_workspace_transaction(&root, &session_root, &request.agent_session_id)?;
        let current =
            read_resume_checkpoint_snapshot(&root, &session_root, &request.agent_session_id)?
                .ok_or_else(|| AppError::conflict("Agent resume checkpoint no longer exists"))?;
        if current != request.prepared
            || current.checkpoint.phase != AgentResumeCheckpointPhase::Prepared
        {
            return Err(AppError::conflict(
                "Agent resume checkpoint changed before commit",
            ));
        }

        let session_bytes = encode_agent_session_document(&request.intended_session)?;
        let provider_bytes = encode_agent_provider_document(&request.intended_provider)?;
        let mut committed_checkpoint = current.checkpoint.clone();
        committed_checkpoint.phase = AgentResumeCheckpointPhase::Committed;
        let checkpoint_file = AgentResumeCheckpointFile::from_checkpoint(
            &request.agent_session_id,
            committed_checkpoint.clone(),
        )?;
        let checkpoint_bytes = encode_resume_checkpoint_file(&checkpoint_file)?;
        let files = vec![
            AgentWorkspaceFile {
                kind: AgentWorkspaceFileKind::Document(AgentWorkspaceDocumentKind::Session),
                path: session_root.join("session.toml"),
                contents: session_bytes,
                expected_revision: current.checkpoint.base_session_revision.clone(),
            },
            AgentWorkspaceFile {
                kind: AgentWorkspaceFileKind::Document(AgentWorkspaceDocumentKind::Provider),
                path: session_root.join("provider.toml"),
                contents: provider_bytes,
                expected_revision: current.checkpoint.base_provider_revision.clone(),
            },
            AgentWorkspaceFile {
                kind: AgentWorkspaceFileKind::ResumeCheckpoint,
                path: session_root.join(RESUME_CHECKPOINT_FILE),
                contents: checkpoint_bytes.clone(),
                expected_revision: current.revision,
            },
        ];
        self.write_files_locked(
            &root,
            &session_root,
            &request.agent_session_id,
            files,
            Some(current.checkpoint.attempt_id),
        )?;
        let committed =
            read_resume_checkpoint_snapshot(&root, &session_root, &request.agent_session_id)
                .map_err(|error| {
                    AppError::outcome_unknown_with_source(
                        "Agent resume checkpoint commit requires durable readback",
                        error,
                    )
                })?
                .ok_or_else(|| {
                    AppError::outcome_unknown(
                        "Agent resume checkpoint commit requires durable readback",
                    )
                })?;
        let expected_revision = revision_for_bytes(&checkpoint_bytes);
        if committed.checkpoint != committed_checkpoint || committed.revision != expected_revision {
            return Err(AppError::outcome_unknown(
                "Agent resume checkpoint commit differs from its typed intent",
            ));
        }
        Ok(committed)
    }

    /// 读取与清除共享的受锁 marker 解码，坏数据必须报告而不能伪装成“无待核对恢复”。
    ///
    /// @author kongweiguang
    fn read_resume_checkpoint_blocking(
        &self,
        id: &AgentSessionId,
    ) -> AppResult<Option<AgentResumeCheckpointSnapshot>> {
        let Some(root) = self.canonical_root_if_present()? else {
            return Ok(None);
        };
        let _lock = self.storage.lock().map_err(storage_lock_error)?;
        let session_root = self.session_root(id)?;
        match sync_fs::symlink_metadata(&session_root) {
            Ok(_) => ensure_existing_session_directory(&root, &session_root)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(io_error_with_context(
                    "Agent session directory inspection failed",
                    error,
                ));
            }
        }
        recover_workspace_transaction(&root, &session_root, id)?;
        read_resume_checkpoint_snapshot(&root, &session_root, id)
    }

    /// 对当前 marker 执行 attempt 与原始 revision 双重 CAS，再同步目录删除结果供 application 核验。
    ///
    /// @author kongweiguang
    fn clear_resume_checkpoint_blocking(
        &self,
        id: &AgentSessionId,
        expected: &AgentResumeCheckpointSnapshot,
    ) -> AppResult<()> {
        let Some(root) = self.canonical_root_if_present()? else {
            return Err(AppError::conflict(
                "Agent resume checkpoint no longer exists",
            ));
        };
        let _lock = self.storage.lock().map_err(storage_lock_error)?;
        let session_root = self.session_root(id)?;
        ensure_existing_session_directory(&root, &session_root)?;
        recover_workspace_transaction(&root, &session_root, id)?;
        let current = read_resume_checkpoint_snapshot(&root, &session_root, id)?
            .ok_or_else(|| AppError::conflict("Agent resume checkpoint no longer exists"))?;
        if &current != expected || current.checkpoint.attempt_id != expected.checkpoint.attempt_id {
            return Err(AppError::conflict(
                "Agent resume checkpoint changed before cleanup",
            ));
        }
        let session_path = session_root.join("session.toml");
        let session_bytes = read_optional_file(&root, &session_root, &session_path)?
            .ok_or_else(|| AppError::conflict("Agent session changed before checkpoint cleanup"))?;
        let provider_path = session_root.join("provider.toml");
        let provider_revision = read_optional_file(&root, &session_root, &provider_path)?
            .as_deref()
            .map(revision_for_bytes)
            .unwrap_or(AgentWorkspaceRevision::Missing);
        let (expected_session_revision, expected_provider_revision) =
            match expected.checkpoint.phase {
                AgentResumeCheckpointPhase::Prepared => (
                    &expected.checkpoint.base_session_revision,
                    &expected.checkpoint.base_provider_revision,
                ),
                AgentResumeCheckpointPhase::Committed => (
                    &expected.checkpoint.intended_session_revision,
                    &expected.checkpoint.intended_provider_revision,
                ),
            };
        if &revision_for_bytes(&session_bytes) != expected_session_revision
            || &provider_revision != expected_provider_revision
        {
            return Err(AppError::conflict(
                "Agent session or provider changed before checkpoint cleanup",
            ));
        }
        let path = session_root.join(RESUME_CHECKPOINT_FILE);
        sync_fs::remove_file(&path).map_err(|error| {
            AppError::outcome_unknown_with_source(
                "Agent resume checkpoint cleanup is unresolved",
                error,
            )
        })?;
        sync_directory(&session_root).map_err(|error| {
            AppError::outcome_unknown_with_source(
                "Agent resume checkpoint cleanup durability is unresolved",
                error,
            )
        })
    }

    /// 在一个阻塞线程闭包内持锁完成 CAS、staging、journal 持久化和幂等前滚。
    /// before 哈希只取原始快照；未通过 CAS 不写 journal，也不启动 staging。
    ///
    /// @author kongweiguang
    fn write_files_blocking(
        &self,
        id: &AgentSessionId,
        files: Vec<AgentWorkspaceFile>,
    ) -> AppResult<Vec<AgentWorkspaceWriteReceipt>> {
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let root = self.canonical_root_for_write()?;
        let _lock = self.storage.lock().map_err(storage_lock_error)?;
        let session_root = self.session_root(id)?;
        ensure_existing_session_directory(&root, &session_root)?;
        recover_workspace_transaction(&root, &session_root, id)?;
        self.write_files_locked(&root, &session_root, id, files, None)
    }

    /// 仅供已持有 storage lock 且已解决旧事务的调用者复用同一 journal/CAS 提交路径。
    ///
    /// @author kongweiguang
    fn write_files_locked(
        &self,
        root: &Path,
        session_root: &Path,
        id: &AgentSessionId,
        mut files: Vec<AgentWorkspaceFile>,
        resume_attempt_id: Option<Uuid>,
    ) -> AppResult<Vec<AgentWorkspaceWriteReceipt>> {
        if files.is_empty() {
            return Ok(Vec::new());
        }
        normalize_and_validate_agent_documents(root, session_root, id, &mut files)?;
        let mut kinds = HashSet::with_capacity(files.len());
        let mut entries = Vec::with_capacity(files.len());
        let mut contents = Vec::with_capacity(files.len());
        for file in files {
            if !kinds.insert(file.kind) {
                return Err(AppError::invalid(
                    "Agent workspace transaction contains a duplicate document kind",
                ));
            }
            validate_workspace_file_path(session_root, file.kind, &file.path)?;
            ensure_parent_sync(root, session_root, &file.path)?;
            let before = read_optional_file(root, session_root, &file.path)?;
            let actual_revision = before
                .as_deref()
                .map(sha256_revision)
                .unwrap_or(AgentWorkspaceRevision::Missing);
            if actual_revision != file.expected_revision {
                return Err(AppError::conflict(
                    "Agent workspace document changed since it was read",
                ));
            }
            let after_hash = sha256_hex(&file.contents);
            let stage = stage_path_for(&file.path, &Uuid::new_v4())?;
            entries.push(WorkspaceTransactionEntry {
                kind: workspace_file_kind_id(file.kind).to_owned(),
                target: relative_to_session(session_root, &file.path)?,
                staging: relative_to_session(session_root, &stage)?,
                before_sha256: before.as_deref().map(sha256_hex),
                after_sha256: after_hash,
            });
            contents.push(file.contents);
        }
        if let Some(attempt_id) = resume_attempt_id {
            Self::validate_resume_checkpoint_transaction(id, attempt_id, &entries, &contents)?;
        } else if entries
            .iter()
            .any(|entry| entry.kind == "resume_checkpoint")
        {
            return Err(AppError::invalid(
                "Agent resume checkpoint must commit with its matching attempt",
            ));
        }

        let mut journal = WorkspaceTransactionJournal {
            schema_version: JOURNAL_SCHEMA_VERSION,
            agent_session_id: id.clone(),
            phase: WorkspaceTransactionPhase::Preparing,
            resume_attempt_id,
            entries,
        };
        write_journal(session_root, &journal, CommitMode::CreateNew)?;
        for (entry, bytes) in journal.entries.iter().zip(contents.iter()) {
            let stage = session_root.join(&entry.staging);
            if let Err(error) = write_new_synced_file(&stage, bytes) {
                return Err(io_error_with_context(
                    "Agent workspace staging failed",
                    error,
                ));
            }
            if let Some(parent) = stage.parent() {
                sync_directory(parent).map_err(|error| {
                    io_error_with_context("Agent workspace staging durability failed", error)
                })?;
            }
        }
        journal.phase = WorkspaceTransactionPhase::Prepared;
        publish_prepared_journal(root, session_root, id, &journal, commit_staged_file)?;
        recover_workspace_transaction(root, session_root, id)?;

        let mut receipts = Vec::with_capacity(journal.entries.len());
        for entry in journal.entries {
            if let Some(AgentWorkspaceFileKind::Document(kind)) =
                parse_workspace_file_kind(&entry.kind)
            {
                receipts.push(AgentWorkspaceWriteReceipt {
                    kind,
                    revision: AgentWorkspaceRevision::Sha256(entry.after_sha256),
                });
            }
        }
        Ok(receipts)
    }

    /// resume 三文档事务只接受原 attempt 的 Prepared 派生内容，确保 Committed marker 最后且能校验 intended bytes。
    ///
    /// @author kongweiguang
    fn validate_resume_checkpoint_transaction(
        id: &AgentSessionId,
        attempt_id: Uuid,
        entries: &[WorkspaceTransactionEntry],
        contents: &[Vec<u8>],
    ) -> AppResult<()> {
        if entries.len() != 3
            || contents.len() != 3
            || entries[0].kind != "session"
            || entries[1].kind != "provider"
            || entries[2].kind != "resume_checkpoint"
        {
            return Err(AppError::invalid(
                "Agent resume transaction must commit session, provider, then checkpoint",
            ));
        }
        let file =
            serde_json::from_slice::<AgentResumeCheckpointFile>(&contents[2]).map_err(|error| {
                AppError::invalid("Agent resume checkpoint intent is invalid").with_source(error)
            })?;
        let checkpoint = file.to_checkpoint(id)?;
        if checkpoint.attempt_id != attempt_id
            || checkpoint.phase != AgentResumeCheckpointPhase::Committed
            || checkpoint.intended_session_revision != revision_for_bytes(&contents[0])
            || checkpoint.intended_provider_revision != revision_for_bytes(&contents[1])
            || checkpoint.base_session_revision
                != checkpoint_revision(entries[0].before_sha256.as_deref())?
            || checkpoint.base_provider_revision
                != checkpoint_revision(entries[1].before_sha256.as_deref())?
        {
            return Err(AppError::invalid(
                "Agent resume checkpoint intent does not match its transaction",
            ));
        }
        Ok(())
    }

    /// 仅将实际用户数据根 canonicalize；读取不存在的配置根不能意外创建空目录。
    fn canonical_root_if_present(&self) -> AppResult<Option<PathBuf>> {
        match sync_fs::canonicalize(&self.workspace_root) {
            Ok(root) => Ok(Some(root)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io_error_with_context(
                "Agent workspace root inspection failed",
                error,
            )),
        }
    }

    /// 写入前建立数据根并返回 canonical identity，后续路径检查统一使用该根。
    fn canonical_root_for_write(&self) -> AppResult<PathBuf> {
        sync_fs::create_dir_all(&self.workspace_root).map_err(|error| {
            io_error_with_context("Agent workspace root creation failed", error)
        })?;
        sync_fs::canonicalize(&self.workspace_root)
            .map_err(|error| io_error_with_context("Agent workspace root inspection failed", error))
    }

    /// 校验现有目录的 canonical path，避免读历史会话时跟随配置根内的外部目录链接。
    async fn ensure_directory_is_contained(&self, path: &Path) -> AppResult<()> {
        let canonical_root = fs::canonicalize(&self.workspace_root)
            .await
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    AppError::not_found("Agent workspace root not found")
                } else {
                    io_error(error)
                }
            })?;
        let canonical_path = fs::canonicalize(path).await.map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                AppError::not_found("Agent session directory not found")
            } else {
                io_error(error)
            }
        })?;
        if !canonical_path.starts_with(canonical_root) {
            return Err(AppError::invalid(
                "Agent sessions directory escapes the workspace",
            ));
        }
        Ok(())
    }

    /// 比较 canonical 父目录与 workspace 根，阻断自定义链接目录向外写文件。
    async fn ensure_parent_is_contained_from(
        &self,
        path: &Path,
        canonical_root: &Path,
    ) -> AppResult<()> {
        let parent = path
            .parent()
            .ok_or_else(|| AppError::invalid("Agent document has no parent"))?;
        let canonical_parent = fs::canonicalize(parent).await.map_err(io_error)?;
        if !canonical_parent.starts_with(canonical_root) {
            return Err(AppError::invalid(
                "Agent document parent escapes the workspace",
            ));
        }
        Ok(())
    }

    /// 逐段创建缺失目录并在每一步拒绝符号链接，避免 create_dir_all 沿链接越出数据根。
    async fn create_contained_parent(&self, path: &Path, canonical_root: &Path) -> AppResult<()> {
        let parent = path
            .parent()
            .ok_or_else(|| AppError::invalid("Agent document has no parent"))?;
        let relative = parent
            .strip_prefix(&self.workspace_root)
            .map_err(|_| AppError::invalid("Agent document path escapes the workspace"))?;
        let mut current = self.workspace_root.clone();
        for component in relative.components() {
            let Component::Normal(segment) = component else {
                return Err(AppError::invalid("Agent document path is not normalized"));
            };
            current.push(segment);
            match fs::symlink_metadata(&current).await {
                Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                    return Err(AppError::invalid(
                        "Agent workspace contains an unsafe path component",
                    ));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    fs::create_dir(&current).await.map_err(io_error)?;
                }
                Err(error) => return Err(io_error(error)),
            }
        }
        self.ensure_parent_is_contained_from(path, canonical_root)
            .await
    }
}

/// 读文件只接受固定 session 子树内的普通文件，缺失父目录按 Missing revision 返回。
#[cfg(test)]
#[path = "../../tests/support/agent_store_transaction_unit.rs"]
mod transaction_tests;
