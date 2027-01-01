//! The agent workspace persists the transaction journal, performs crash-consistent rollback recovery, and reclaims unused resources that were reserved during the initial creation process.
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    fs as sync_fs,
    path::{Path, PathBuf},
};

use kerminal_application::{AppError, AppResult, PublicErrorCode};
use kerminal_domain::identity::AgentSessionId;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use kerminal_storage::storage::{AtomicCommitError, CommitMode, commit_staged_file};

use crate::repository::{AgentResumeCheckpointPhase, AgentWorkspaceRevision};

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

/// The persistent journal only stores the fixed path and hash values. It does not re-write the document content that includes the launch environment information.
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

/// Only those with the “Preparing” status are allowed to clean up the staging areas they have registered with. Only those with the “Prepared” status can roll back target files in accordance with the specified CAS order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum WorkspaceTransactionPhase {
    Preparing,
    Prepared,
}

/// Each journal is associated with a specific document type, as well as the corresponding staging path. Additionally, the original byte hash of the file before and after submission is also recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct WorkspaceTransactionEntry {
    pub(super) kind: String,
    pub(super) target: String,
    pub(super) staging: String,
    pub(super) before_sha256: Option<String>,
    pub(super) after_sha256: String,
}

/// When the release fails, only read-back with a lock can be used to determine whether the first creation was not committed. It is not possible to infer the result based on the Win32 error code.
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

/// Identify the shape of the first-created private transaction to avoid misclassifying historical updates or resumes as recyclable reservations.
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

/// The reclamation will only occur when “Prepared” has not been released, all targets are still
/// missing, and the directory contains only materials from this recording. It is also compatible
/// with scenarios where the old read paths have cleared “Preparing” and “Document Staging”, leaving
/// only “Prepared” materials stored temporarily.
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
    // Only UUIDs generated during the creation of entry points are accepted. Historical opaque IDs will still undergo standard corruption verification processes.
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
        // The process may exit before it can write to the Prepared cache. Similarly, any attempts to commit changes during the Preparing phase are also prohibited.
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

    // Before deleting any evidence, the atom should be removed from the list directory. If the
    // deletion fails during the process, diagnostic materials should still be retained, and no
    // other directories should be overwritten. The “temp” directory is part of the configuration
    // synchronization protection mechanism; if deletion is blocked, temporary files will not be
    // moved to Git.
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

/// Remove the registered materials one by one. Avoid deleting any unregistered files that are being written concurrently, as they might also be deleted along with the isolated directories.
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

/// Only accepts unique temporary names formatted by the journal writer, to avoid borrowing evidence between multiple transactions.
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

/// Enumerate the actual directories before cleaning up, to avoid including unregistered files, directories, or links as part of the created results.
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

/// Within the lock, idempotent operations are used to restore a session journal; when third-party content does not match, the journal and staging environments are retained.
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

/// When writing or replacing entries in the journal, it is always done using the fixed-staging directory. If the submission fails to complete successfully, no further changes will be made to the user’s documentation.
pub(super) fn write_journal(
    session_root: &Path,
    journal: &WorkspaceTransactionJournal,
    mode: CommitMode,
) -> AppResult<()> {
    write_journal_with_commit(session_root, journal, mode, commit_staged_file)
}

/// Keep the failure paths consistent with the actual temporary files, allowing tests to inject unknown results at the atomic release boundary.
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

/// The file can be restored only after verifying the journal schema, session ownership, fixed document type, and hash format.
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

/// It is necessary to ensure that the intended hashes recorded in the resume journal exactly match those obtained from the three subsequent byte samples. This helps prevent any overwriting of external data due to reconfiguration processes.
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

/// After bytes are retrieved from the submitted targets or those registered in the staging phase. If it is missing, the result is unknown, and it cannot be assumed to have been cleared.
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

/// During the recovery process, it is confirmed that the checkpoint stage/target still belongs to the same attempt, as indicated by the Committed marker.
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

/// Parse the relative target/staging information of the journal entry into fixed paths within the restricted session directory.
///
/// @author kongweiguang
fn validated_entry_paths(
    session_root: &Path,
    entry: &WorkspaceTransactionEntry,
) -> AppResult<(AgentWorkspaceFileKind, PathBuf)> {
    let (kind, _, stage) = validated_entry_paths_with_target(session_root, entry)?;
    Ok((kind, stage))
}

/// Only accepts targets corresponding to the `kind` allowlist and directories named with UUIDs in the staging directory. No explanation for any journal paths is required.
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

/// The generated staging files are only cleared in the Prepared Journal after the submission is complete.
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

/// After deleting a submitted transaction, verify the hash of the text again in the staging environment to ensure that external files are not accidentally removed.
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

/// Cleared the partially processed data registered during the Preparing stage. The target document has not been accessed yet; in case of any errors, a journal will be retained for retry purposes.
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

/// Delete the fixed journal and synchronize the session directory. If there is a failure, the caller should retain the previous state or return an unknown result.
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
