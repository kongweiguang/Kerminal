//! File storage for Agent sessions with recoverable, confined document commits.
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

use kerminal_storage::storage::{
    AtomicCommitError, CommitMode, StorageCoordinator, commit_staged_file,
};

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

/// Confine a session workspace inside the Kerminal config root.
#[derive(Clone)]
pub(super) struct AgentSessionStore {
    workspace_root: PathBuf,
    sessions_root: PathBuf,
    storage: StorageCoordinator,
}

/// Classify single-session results inside the lock by the real read stage, so callers do not infer error causes from file existence.
enum SessionEntryLoad {
    Loaded(Box<(AgentSession, AgentWorkspaceRevision)>),
    EmptyOrUnpublished,
    CorruptMetadata(AppError),
    TemporarilyUnavailable(AppError),
    TransactionProtected(AppError),
}

/// Validated fixed kind, target path, body and read-time CAS baseline.
pub(super) struct AgentWorkspaceFile {
    pub kind: AgentWorkspaceFileKind,
    pub path: PathBuf,
    pub contents: Vec<u8>,
    pub expected_revision: AgentWorkspaceRevision,
}

/// Internal document type lets recovery checkpoints reuse the confined journal without masquerading as user-editable workspace documents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum AgentWorkspaceFileKind {
    Document(AgentWorkspaceDocumentKind),
    ResumeCheckpoint,
}

impl AgentSessionStore {
    /// Bind the production config root to the fixed sessions subdirectory, so session paths are never concatenated by callers.
    pub(super) fn new(workspace_root: PathBuf) -> Self {
        let storage = StorageCoordinator::new(workspace_root.clone());
        Self::with_storage_coordinator(workspace_root, storage)
    }

    /// Share the application-assembled user data lock, so Agent journal writes serialize with config, vault and other persistent writes.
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

    /// Return a stable path representation of the config root for session metadata persistence.
    pub(super) fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Return the session directory after path-component validation; separators or relative-path IDs are rejected.
    pub(super) fn session_root(&self, id: &AgentSessionId) -> AppResult<PathBuf> {
        validate_path_id(id)?;
        Ok(self.sessions_root.join(id.as_str()))
    }

    /// Create a brand-new session directory; UUID collisions are treated as conflicts instead of reusing existing user content.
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

    /// Only roll back directories exclusively created by this operation; restore the journal before deletion and keep all evidence on recovery conflicts.
    pub(super) async fn remove_created_session_root(&self, id: &AgentSessionId) -> AppResult<()> {
        let store = self.clone();
        let id = id.clone();
        tokio::task::spawn_blocking(move || store.remove_created_session_root_blocking(&id))
            .await
            .map_err(join_error)?
    }

    /// Read and recover one session.toml after path-safety checks; single-session access preserves all explicit errors.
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

    /// Classify by the real stage of transaction recovery, metadata I/O and domain parsing within the same storage lock, never guessing error causes.
    ///
    /// @author kongweiguang
    async fn read_session_entry(&self, id: &AgentSessionId) -> AppResult<SessionEntryLoad> {
        let store = self.clone();
        let id = id.clone();
        tokio::task::spawn_blocking(move || store.read_session_blocking(&id))
            .await
            .map_err(join_error)?
    }

    /// Read provider.toml and its session ownership; bad versions are classified and returned instead of auto-repairing files.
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

    /// Atomically write a single-file checkpoint before any CLI/PTY creation, verifying session/provider baselines within the same storage lock.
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

    /// Reuse the workspace journal per the original attempt's typed intent; the Committed marker is always the last entry of the transaction.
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

    /// Within the same lock, first recover the existing journal, then read the current managed checkpoint and its original byte revision.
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

    /// CAS-delete only by the snapshot's attempt and original checkpoint revision; never infer whether the terminal is safe to close.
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

    /// Recover the pending journal under the same storage lock, then read the body and exact on-disk revision.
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

    /// Enumerate saved sessions and run schema recovery validation one by one; explicit empty directories, ordinary metadata corruption and transient I/O
    /// only skip the current session with a warning, while protected transaction scenes stay fail-closed and are never swallowed as ordinary content corruption.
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
        // Finish enumeration before recovering individual sessions, so directory renames cannot interfere with the Windows enumerator.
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

    /// Within a single blocking closure, take the shared lock, recover stale transactions and perform the recoverable journal commit.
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

    /// Within the same shared lock, resolve pending recovery commits first, then delete the session directory created only by this operation.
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

    /// Journal read-back, reservation reclamation and session reads share one lock; any error in the recovery stage keeps the transaction protection boundary.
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
            // Deterministic I/O failures before the session directory has been moved can be retried later; unknown commit results stay protected.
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

    /// Read session and provider within the same lock, so state, paths and revisions point at the same on-disk snapshot.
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

    /// Document snapshots recover the transaction under the same lock and read raw content, avoiding body and CAS revision coming from different versions.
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

    /// Verify base revisions inside the lock and install a short metadata marker with CreateNew; unknown persistence results must not start the CLI.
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

    /// Only commit typed intents that exactly match the durable Prepared attempt, and CAS the original session/provider within the same lock.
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

    /// Shared locked marker decode for reads and clears; corrupt data must be reported rather than masquerading as "no recovery to verify".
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

    /// Perform double CAS of attempt and original revision against the current marker, then report directory deletion results for application verification.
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

    /// Within one blocking-thread closure, hold the lock to complete CAS, staging, journal persistence and idempotent roll-forward.
    /// The before hash only captures the original snapshot; if CAS fails, neither the journal is written nor staging started.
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

    /// Only for callers already holding the storage lock with stale transactions resolved, reusing the same journal/CAS commit path.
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

    /// The resume three-document transaction only accepts Prepared-derived content of the original attempt, ensuring the Committed marker comes last and intended bytes can be validated.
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

    /// Canonicalize only the real user data root; reading a non-existent config root must not accidentally create empty directories.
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

    /// Create the data root before writing and return its canonical identity; all later path checks use this root uniformly.
    fn canonical_root_for_write(&self) -> AppResult<PathBuf> {
        sync_fs::create_dir_all(&self.workspace_root).map_err(|error| {
            io_error_with_context("Agent workspace root creation failed", error)
        })?;
        sync_fs::canonicalize(&self.workspace_root)
            .map_err(|error| io_error_with_context("Agent workspace root inspection failed", error))
    }

    /// Validate the canonical path of an existing directory, so reading historical sessions cannot follow external directory links inside the config root.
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

    /// Compare the canonical parent directory with the workspace root, blocking custom link directories from writing files outside.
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

    /// Create missing directories segment by segment, rejecting symlinks at every step, so create_dir_all cannot escape the data root through links.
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

/// File reads only accept regular files inside the fixed session subtree; missing parent directories return as Missing revision.
#[cfg(test)]
#[path = "../tests/support/agent_store_transaction_unit.rs"]
mod transaction_tests;
