//! The current v3 reading classification and CAS atomic write adapter for `workspace/session.json`.
//!
//! @author kongweiguang

use std::io;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use kerminal_application::workspace::{
    WorkspaceSessionDocument, WorkspaceSessionExpectedRevision, WorkspaceSessionInvalidReason,
    WorkspaceSessionLoad, WorkspaceSessionRepository, WorkspaceSessionRevision,
};
use kerminal_application::{AppError, AppResult};
use serde_json::Value;
use tokio::task;
use tokio_util::sync::CancellationToken;

use crate::configuration::toml_store;
use crate::storage::{CommitMode, StorageCoordinator};

const SESSION_RELATIVE_PATH: &str = "workspace/session.json";

/// It is a unique session file storage system. Read operations can still be used in the read-only recovery interface, while write operations require the activation of the gate and CAS.
#[derive(Clone)]
pub struct WorkspaceSessionStore {
    root: PathBuf,
    storage: StorageCoordinator,
    writable: bool,
}

impl WorkspaceSessionStore {
    /// Reuse the user root and shared locks defined in the configuration storage, to prevent conflicts between updates to the workspace and those to the profile/vault.
    pub fn new(storage: StorageCoordinator, writable: bool) -> Self {
        Self {
            root: storage.root().to_path_buf(),
            storage,
            writable,
        }
    }

    /// Returns the actual user data root, which can be used for diagnostic purposes on the desktop. It does not expose any potentially exploitable relative paths within the workspace.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Read the original bytes within the lock. For directory and file operations, compatibility with symlinks is ensured, in accordance with existing configuration settings.
    fn load_locked(&self, cancellation: &CancellationToken) -> AppResult<WorkspaceSessionLoad> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("工作区读取已取消"));
        }
        let _lock = self
            .storage
            .lock()
            .map_err(|source| AppError::infrastructure_with_source("无法锁定工作区存储", source))?;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("工作区读取已取消"));
        }
        let path = self.root.join(SESSION_RELATIVE_PATH);
        let Some(bytes) = read_regular_file_following_symlink(&path).map_err(|source| {
            AppError::infrastructure_with_source("读取工作区 session 失败", source)
        })?
        else {
            return Ok(WorkspaceSessionLoad::Missing);
        };
        Ok(classify_session_bytes(&bytes))
    }

    /// Even after the writing process has begun, it is still necessary to confirm the CAS based on the final desired state. Any missing data can only be created using the “no-clobber” option.
    fn save_locked(
        &self,
        document: &WorkspaceSessionDocument,
        expected: WorkspaceSessionExpectedRevision,
        cancellation: &CancellationToken,
    ) -> AppResult<WorkspaceSessionRevision> {
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("工作区保存已取消"));
        }
        self.ensure_writable()?;
        let document = WorkspaceSessionDocument::try_from_value(document.as_value().clone())
            .map_err(map_invalid_document)?;
        let bytes = serde_json::to_vec(document.as_value()).map_err(|source| {
            AppError::infrastructure_with_source("编码工作区 session 失败", source)
        })?;
        let path = self.root.join(SESSION_RELATIVE_PATH);
        let _lock = self
            .storage
            .lock()
            .map_err(|source| AppError::infrastructure_with_source("无法锁定工作区存储", source))?;
        if cancellation.is_cancelled() {
            return Err(AppError::cancelled("工作区保存已取消"));
        }
        let current = read_regular_file_following_symlink(&path).map_err(|source| {
            AppError::infrastructure_with_source("读取工作区 session 失败", source)
        })?;
        // First, check the existing content types and reject any corrupted or outdated versions before submission. The closure mechanism will still cause duplicate CAS requests during the submission process.
        commit_mode_for_expected(&path, current.as_deref(), &expected)?;

        stage_and_commit(&path, &bytes, cancellation, || {
            if final_path_is_symlink(&path).map_err(|source| {
                AppError::infrastructure_with_source("检查工作区 session 目标失败", source)
            })? {
                return Err(AppError::conflict(
                    "符号链接工作区 session 可以读取，但不能覆盖",
                ));
            }
            let latest = read_regular_file_following_symlink(&path).map_err(|source| {
                AppError::infrastructure_with_source("重新读取工作区 session 失败", source)
            })?;
            if cancellation.is_cancelled() {
                return Err(AppError::cancelled("工作区写入已在提交前取消"));
            }
            commit_mode_for_expected(&path, latest.as_deref(), &expected)
        })?;
        Ok(revision_for_bytes(&bytes))
    }

    /// The read-only recovery state is enforced by the storage layer, ensuring that the UI button states remain protected from accidental modifications.
    fn ensure_writable(&self) -> AppResult<()> {
        if self.writable {
            Ok(())
        } else {
            Err(AppError::configuration_corrupt("工作区 session")
                .with_source(WorkspaceWriteBlocked))
        }
    }
}

#[async_trait]
impl WorkspaceSessionRepository for WorkspaceSessionStore {
    /// Canceling the blocking file read operations and moving them to the Tokio blocking pool; the coordination cancel operation will not affect the persisted data.
    async fn load(&self, cancellation: CancellationToken) -> AppResult<WorkspaceSessionLoad> {
        let store = self.clone();
        task::spawn_blocking(move || store.load_locked(&cancellation))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("读取工作区 session 任务意外终止", source)
            })?
    }

    /// Writes only validated v3 documents, mapping Missing and existing revisions to no-clobber/create or replace respectively.
    async fn save(
        &self,
        cancellation: CancellationToken,
        document: &WorkspaceSessionDocument,
        expected_revision: WorkspaceSessionExpectedRevision,
    ) -> AppResult<WorkspaceSessionRevision> {
        let store = self.clone();
        let document = document.clone();
        task::spawn_blocking(move || store.save_locked(&document, expected_revision, &cancellation))
            .await
            .map_err(|source| {
                AppError::infrastructure_with_source("保存工作区 session 任务意外终止", source)
            })?
    }
}

/// Only current version V3 is accepted. Older versions, incomplete files, and damaged data will be kept on the disk for future migration or recovery purposes.
fn classify_session_bytes(bytes: &[u8]) -> WorkspaceSessionLoad {
    let revision = revision_for_bytes(bytes);
    let value: Value = match serde_json::from_slice(bytes) {
        Ok(value) => value,
        Err(_) => {
            return WorkspaceSessionLoad::Invalid {
                reason: WorkspaceSessionInvalidReason::MalformedJson,
            };
        }
    };
    let Some(object) = value.as_object() else {
        return WorkspaceSessionLoad::Invalid {
            reason: WorkspaceSessionInvalidReason::InvalidRoot,
        };
    };
    match object.get("version").and_then(Value::as_u64) {
        Some(3) => match WorkspaceSessionDocument::try_from_value(value) {
            Ok(document) => WorkspaceSessionLoad::Loaded { document, revision },
            Err(reason) => WorkspaceSessionLoad::Invalid { reason },
        },
        Some(version @ (1 | 2)) => WorkspaceSessionLoad::Unsupported { version },
        Some(version) if version > 3 => WorkspaceSessionLoad::Unsupported { version },
        _ => WorkspaceSessionLoad::Invalid {
            reason: WorkspaceSessionInvalidReason::InvalidSchema,
        },
    }
}

/// The atomic operation is determined based on the target byte when the lock is held. It is not allowed for revisions to overwrite existing files without proper semantic coverage.
fn commit_mode_for_expected(
    path: &Path,
    current: Option<&[u8]>,
    expected: &WorkspaceSessionExpectedRevision,
) -> AppResult<CommitMode> {
    if final_path_is_symlink(path).map_err(|source| {
        AppError::infrastructure_with_source("检查工作区 session 目标失败", source)
    })? {
        return Err(AppError::conflict(
            "符号链接工作区 session 可以读取，但不能覆盖",
        ));
    }
    match (expected, current) {
        (WorkspaceSessionExpectedRevision::Missing, None) => Ok(CommitMode::CreateNew),
        (WorkspaceSessionExpectedRevision::Revision(expected), Some(current))
            if revision_for_bytes(current).as_str() == expected.as_str() =>
        {
            match classify_session_bytes(current) {
                WorkspaceSessionLoad::Loaded { .. } => Ok(CommitMode::ReplaceExisting),
                WorkspaceSessionLoad::Invalid { .. } => {
                    Err(AppError::configuration_corrupt("工作区 session 格式无效"))
                }
                WorkspaceSessionLoad::Unsupported { .. } => Err(AppError::unsupported(
                    "此版本工作区 session 不能由当前版本覆盖",
                )),
                WorkspaceSessionLoad::Missing => Err(AppError::conflict(
                    "工作区 session 已被其它操作修改，请重新读取后保存",
                )),
            }
        }
        _ => Err(AppError::conflict(
            "工作区 session 已被其它操作修改，请重新读取后保存",
        )),
    }
}

/// Hands the complete staging file to the shared `toml_store` atomic commit primitive, uniformly preserving no-clobber, replace and the narrow 1175 retry semantics.
fn stage_and_commit(
    destination: &Path,
    bytes: &[u8],
    cancellation: &CancellationToken,
    before_commit: impl Fn() -> AppResult<CommitMode>,
) -> AppResult<()> {
    toml_store::atomic_write_bytes(
        destination,
        bytes,
        toml_store::AtomicWriteOptions {
            replace_retry: true,
            verify_unknown_by_readback: false,
            owner_only_permissions: true,
        },
        || {
            let mode = before_commit()?;
            // Check for cancellation before making any atomic replacement calls. After that, it is necessary to wait for a complete commit receipt or until the status becomes unknown.
            if cancellation.is_cancelled() {
                return Err(AppError::cancelled("工作区写入已在提交前取消"));
            }
            Ok(mode)
        },
        "工作区 session",
    )
}

/// Read the regular file and follow the target symlink, ensuring that the current workspace configuration path remains accessible.
fn read_regular_file_following_symlink(path: &Path) -> io::Result<Option<Vec<u8>>> {
    toml_store::read_regular_file_bytes(path, None, true)
}

/// Only the final symlink path is rejected during writing process. The existing usage of symlinks in parent directories remains unchanged.
fn final_path_is_symlink(path: &Path) -> io::Result<bool> {
    toml_store::final_path_is_symlink(path)
}

/// The revision is bound to the actual file bytes. Comments and blank spaces are left unchanged, thereby avoiding any differences in the decoded content.
fn revision_for_bytes(bytes: &[u8]) -> WorkspaceSessionRevision {
    WorkspaceSessionRevision::new(toml_store::sha256_hex(bytes))
}

/// Leave the incorrect format of the non-displayable workspace fields within the application security code, without exposing the original JSON fields to the UI.
fn map_invalid_document(reason: WorkspaceSessionInvalidReason) -> AppError {
    match reason {
        WorkspaceSessionInvalidReason::CredentialMaterial => {
            AppError::configuration_corrupt("工作区 session 含凭据正文")
        }
        WorkspaceSessionInvalidReason::MalformedJson
        | WorkspaceSessionInvalidReason::InvalidRoot
        | WorkspaceSessionInvalidReason::InvalidSchema => {
            AppError::configuration_corrupt("工作区 session 格式无效")
        }
    }
}

/// Marked as a diagnostic issue related to read-only protection and write access restrictions. The details of this issue will not be included in the stable, publicly available error messages.
#[derive(Debug)]
struct WorkspaceWriteBlocked;

impl std::fmt::Display for WorkspaceWriteBlocked {
    /// It indicates that the write operation has been initiated, and the gate is activated to restore the blocked state. The user path or data content will not be displayed.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("workspace persistence is disabled during recovery")
    }
}

impl std::error::Error for WorkspaceWriteBlocked {}
